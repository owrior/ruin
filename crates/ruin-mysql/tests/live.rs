//! Shared fixture corpus against a live MySQL server.
//!
//! Needs `RUIN_MYSQL_URL` pointing at a server where the user may create databases; each test
//! gets its own database, dropped afterwards. Ignored by default: run with `--include-ignored`,
//! or use `scripts/test-mysql.sh` to test against several versions in Docker.

use std::sync::atomic::{AtomicUsize, Ordering};

use ruin_core::state::{current_state, dump_state};
use ruin_core::{Database, Dialect, ExecReport, PhysicalPlan, PlanOptions, Result, Schema};
use ruin_mysql::MysqlDatabase;
use ruin_testkit::apply_converged;

const NEEDS_SERVER: &str = "set RUIN_MYSQL_URL to a MySQL server (see scripts/test-mysql.sh)";

static NEXT_DB: AtomicUsize = AtomicUsize::new(0);

struct TempDb {
    db: MysqlDatabase,
    admin_url: String,
    name: String,
}

impl Database for TempDb {
    fn dialect(&self) -> &dyn Dialect {
        self.db.dialect()
    }
    fn introspect(&mut self) -> Result<Schema> {
        self.db.introspect()
    }
    fn normalize_recorded_view(&mut self, sql: &str) -> Result<String> {
        self.db.normalize_recorded_view(sql)
    }
    fn execute(&mut self, plan: &PhysicalPlan) -> Result<ExecReport> {
        self.db.execute(plan)
    }
    fn execute_script(&mut self, sql: &str) -> Result<()> {
        self.db.execute_script(sql)
    }

    fn set_lock_timeout(&mut self, policy: ruin_core::locks::LockTimeout) {
        self.db.set_lock_timeout(policy)
    }
    fn lock_apply(&mut self) -> Result<()> {
        self.db.lock_apply()
    }
    fn unlock_apply(&mut self) -> Result<()> {
        self.db.unlock_apply()
    }
    fn query_scalar(&mut self, sql: &str) -> Result<Option<String>> {
        self.db.query_scalar(sql)
    }

    fn query_rows(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        self.db.query_rows(sql)
    }
    fn has_table(&mut self, name: &str) -> Result<bool> {
        self.db.has_table(name)
    }
    fn read_meta(&mut self, key: &str) -> Result<Option<String>> {
        self.db.read_meta(key)
    }
    fn write_meta(&mut self, key: &str, value: &str) -> Result<()> {
        self.db.write_meta(key, value)
    }
    fn read_meta_prefix(&mut self, prefix: &str) -> Result<Vec<(String, String)>> {
        self.db.read_meta_prefix(prefix)
    }
    fn run_step_unit(&mut self, unit: &ruin_core::steps::StepUnit<'_>) -> Result<u64> {
        self.db.run_step_unit(unit)
    }

    fn read_roles(&mut self, managed: &[String]) -> Result<ruin_core::roles::RoleState> {
        self.db.read_roles(managed)
    }

    fn table_sizes(&mut self, tables: &[String]) -> Result<std::collections::BTreeMap<String, u64>> {
        self.db.table_sizes(tables)
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        if let Ok(mut admin) = MysqlDatabase::connect(&self.admin_url) {
            let _ = admin.execute_script(&format!("DROP DATABASE IF EXISTS `{}`", self.name));
        }
    }
}

/// Replaces the database name in a connection URL, keeping any query parameters.
fn with_database(url: &str, name: &str) -> String {
    let authority = url.find("://").map_or(0, |i| i + 3);
    let (head, tail) = match url[authority..].find('/') {
        Some(i) => url.split_at(authority + i),
        None => (url, ""),
    };
    let query = tail.find('?').map_or("", |i| &tail[i..]);
    format!("{head}/{name}{query}")
}

fn fresh_db() -> Box<dyn Database> {
    fresh_db_and_url().0
}

/// A fresh database and its URL (with the server's password in it).
fn fresh_db_and_url() -> (Box<dyn Database>, String) {
    let admin_url = std::env::var("RUIN_MYSQL_URL").expect(NEEDS_SERVER);
    let name = format!("ruin_test_{}_{}", std::process::id(), NEXT_DB.fetch_add(1, Ordering::SeqCst));
    let mut admin = MysqlDatabase::connect(&admin_url).unwrap_or_else(|e| panic!("{e}"));
    admin.execute_script(&format!("CREATE DATABASE `{name}`")).unwrap();
    let url = with_database(&admin_url, &name);
    let db = MysqlDatabase::connect(&url).unwrap();
    (Box::new(TempDb { db, admin_url, name }), url)
}

ruin_testkit::fixture_tests!(fresh_db(), #[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]);

/// DDL commits statement by statement: a table rename stopped anywhere resumes (or is undone).
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn table_rename_resumes_after_each_statement() {
    ruin_testkit::table_rename_resumes_after_each_statement(&mut fresh_db);
}

/// DDL commits statement by statement: a rebuild's swap stopped anywhere, either way, resumes
/// (or, stopped before its `RENAME`, rolls back).
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn table_rebuild_swap_resumes_after_each_statement() {
    ruin_testkit::table_rebuild_swap_resumes_after_each_statement(&mut fresh_db);
}

/// Concurrent writers through a rebuild's stages: the triggers' writes never deadlock.
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn table_rebuild_concurrent_writers() {
    let (mut db, url) = fresh_db_and_url();
    let connect = || -> Box<dyn Database> { Box::new(MysqlDatabase::connect(&url).unwrap()) };
    ruin_testkit::table_rebuild_concurrent_writers(&mut *db, &connect);
}

/// Polls `sql` (a count) on `conn` until it is not 0: another session is waiting for a lock.
/// Deadlock tests use it so that the application takes its second lock only once ruin waits.
fn wait_for_lock_wait(conn: &mut dyn Database, sql: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while conn.query_scalar(sql).unwrap().as_deref() == Some("0") {
        assert!(std::time::Instant::now() < deadline, "nothing waited for a lock: {sql}");
        // Not faster: MySQL refreshes `innodb_trx` only when it was last read 0.1s ago or more.
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// A table `dl (id, n, m)` of 50 rows, and an application transaction that has updated rows
/// 3.. and, once ruin's statement starting with `waiter` waits for one of them (holding rows 1
/// and 2, locked in key order), updates row 1 and commits: a deadlock, whose victim is ruin's
/// statement (InnoDB rolls back the transaction that changed fewer rows). Returns the application's thread.
fn deadlock_dl(db: &mut dyn Database, url: &str, waiter: &str) -> std::thread::JoinHandle<Result<()>> {
    let values: Vec<String> = (1..=50).map(|i| format!("({i}, NULL, 0)")).collect();
    db.execute_script(&format!(
        "CREATE TABLE dl (id int PRIMARY KEY, n int, m int); INSERT INTO dl VALUES {}",
        values.join(", ")
    ))
    .unwrap();
    let (url, waiting) = (
        url.to_string(),
        format!(
            "SELECT count(*) FROM information_schema.innodb_trx t JOIN information_schema.processlist p ON p.id = \
             t.trx_mysql_thread_id WHERE p.db = DATABASE() AND t.trx_state = 'LOCK WAIT' AND t.trx_query = '{}'",
            waiter.replace('\'', "''")
        ),
    );
    let (started, ready) = std::sync::mpsc::channel();
    let app = std::thread::spawn(move || {
        let mut app = MysqlDatabase::connect(&url).unwrap();
        let mut watch = MysqlDatabase::connect(&url).unwrap();
        app.execute_script("BEGIN; UPDATE dl SET m = m + 1 WHERE id >= 3").unwrap();
        started.send(()).unwrap();
        wait_for_lock_wait(&mut watch, &waiting);
        app.execute_script("UPDATE dl SET m = m + 10 WHERE id = 1; COMMIT")
    });
    ready.recv().unwrap();
    app
}

fn count(db: &mut dyn Database, sql: &str) -> String {
    db.query_scalar(sql).unwrap().unwrap_or_default()
}

/// Issue #87: outside a transaction, a backfill's batch chosen as a deadlock's victim (by an
/// application transaction locking the same rows in another order) is rolled back alone and run
/// again in place, after a pause: the batches before it stay committed, nothing runs twice, and
/// the application's transaction goes through.
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn batched_step_deadlock_is_retried_in_place() {
    use ruin_core::physical::{Step, StepKind};
    let (mut db, url) = fresh_db_and_url();
    let sql = "UPDATE dl SET n = id WHERE n IS NULL ORDER BY id LIMIT 100";
    let app = deadlock_dl(&mut *db, &url, sql);
    let plan = PhysicalPlan {
        dialect: db.dialect().name().into(),
        steps: vec![Step {
            node: 0,
            sql: sql.into(),
            transactional: false,
            kind: StepKind::Batched { label: "backfill dl.n".into(), pending: None },
            locks: Vec::new(),
            writes: Vec::new(),
        }],
    };
    let report = db.execute(&plan).unwrap();
    app.join().unwrap().unwrap();
    assert_eq!(report.deadlock_retries, 1, "{report:?}");
    assert_eq!(report.rows, 50, "{report:?}");
    assert_eq!(count(&mut *db, "SELECT count(*) FROM dl WHERE n = id"), "50");
    assert_eq!(count(&mut *db, "SELECT m FROM dl WHERE id = 1"), "10");
    assert_eq!(count(&mut *db, "SELECT count(*) FROM dl WHERE m = 1"), "48");
}

/// Issue #87: a data step's unit (its SQL and its `_ruin_meta` record, one transaction) chosen
/// as a deadlock's victim is rolled back whole and run again, and the retry is counted: the rows
/// change once and the record is written once, with the second attempt's count.
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn data_step_unit_deadlock_is_retried() {
    let (mut db, url) = fresh_db_and_url();
    let sql = "UPDATE dl SET n = 1 ORDER BY id";
    let app = deadlock_dl(&mut *db, &url, sql);
    let record = |rows: u64| format!("done {rows}");
    let unit = ruin_core::steps::StepUnit {
        sql: Some(sql),
        single: true,
        check: None,
        key: "step:dl",
        record: &record,
        retried: Default::default(),
    };
    let rows = db.run_step_unit(&unit).unwrap();
    app.join().unwrap().unwrap();
    assert_eq!(unit.retried.get().deadlocks, 1);
    assert_eq!(rows, 50);
    assert_eq!(db.read_meta("step:dl").unwrap().as_deref(), Some("done 50"));
    // Every row got the step's change once, and the application's.
    assert_eq!(count(&mut *db, "SELECT count(*) FROM dl WHERE n = 1"), "50");
    assert_eq!(count(&mut *db, "SELECT m FROM dl WHERE id = 1"), "10");
}

/// Issue #87: DDL commits statement by statement, so a step whose later statement deadlocks is
/// not retried: its first statement committed, and running the step again would repeat it. The
/// apply fails with the deadlock; `other` was changed once.
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn deadlock_in_a_later_statement_is_not_retried() {
    use ruin_core::physical::{Step, StepKind};
    let (mut db, url) = fresh_db_and_url();
    db.execute_script("CREATE TABLE other (v int); INSERT INTO other VALUES (0)").unwrap();
    let second = "UPDATE dl SET n = 1 ORDER BY id";
    let app = deadlock_dl(&mut *db, &url, second);
    let plan = PhysicalPlan {
        dialect: "mysql".into(),
        steps: vec![Step {
            node: 0,
            sql: format!("UPDATE other SET v = v + 1; {second}"),
            transactional: false,
            kind: StepKind::Exec,
            locks: Vec::new(),
            writes: Vec::new(),
        }],
    };
    let err = db.execute(&plan).unwrap_err().to_string();
    app.join().unwrap().unwrap();
    assert!(err.contains("ERROR 1213") && !err.contains("gave up"), "{err}");
    assert_eq!(count(&mut *db, "SELECT v FROM other"), "1");
    assert_eq!(count(&mut *db, "SELECT count(*) FROM dl WHERE n IS NULL"), "50");
}

/// Issue #87: a data step whose SQL is a procedure call is not retried after a deadlock: the
/// procedure may have committed inside before it.
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn data_step_procedure_call_deadlock_is_not_retried() {
    let (mut db, url) = fresh_db_and_url();
    db.execute_script("CREATE TABLE other (v int); INSERT INTO other VALUES (0)").unwrap();
    db.execute_script(
        "CREATE PROCEDURE bump() BEGIN UPDATE other SET v = v + 1; COMMIT; UPDATE dl SET n = 1 ORDER BY id; END",
    )
    .unwrap();
    let app = deadlock_dl(&mut *db, &url, "UPDATE dl SET n = 1 ORDER BY id");
    let record = |rows: u64| format!("done {rows}");
    let unit = ruin_core::steps::StepUnit {
        sql: Some("CALL bump()"),
        single: false,
        check: None,
        key: "step:bump",
        record: &record,
        retried: Default::default(),
    };
    let err = db.run_step_unit(&unit).unwrap_err().to_string();
    app.join().unwrap().unwrap();
    assert!(err.contains("ERROR 1213") && !err.contains("gave up"), "{err}");
    assert_eq!(unit.retried.get().deadlocks, 0);
    assert_eq!(count(&mut *db, "SELECT v FROM other"), "1");
    assert_eq!(db.read_meta("step:bump").unwrap(), None);
}

#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn table_rename_progress_record_is_checked() {
    ruin_testkit::table_rename_progress_record_is_checked(&mut *fresh_db());
}

// ---------------------------------------------------------------------------------------------
// Adopting an existing database: `dump`, then plan the dump against the database (and against a
// fresh one). Nothing may be misread or silently changed.
// ---------------------------------------------------------------------------------------------

/// Dumps `db` as HCL, and checks that the dump plans clean against it.
fn dump_and_replan(db: &mut dyn Database) -> (String, Schema) {
    let dumped = ruin_hcl::to_hcl(&dump_state(db).unwrap());
    let desired = ruin_hcl::parse_str(&dumped).unwrap_or_else(|e| panic!("{e}\n\n{dumped}"));
    let plan = ruin_core::plan(&current_state(db).unwrap(), &desired, db.dialect(), &PlanOptions::default())
        .unwrap_or_else(|e| panic!("{e}\n\n{dumped}"));
    assert!(plan.is_empty(), "dump does not plan clean:\n{}\n\n{dumped}", plan.logical.explain());
    (dumped, desired)
}

const LEGACY: &str = r"
CREATE TABLE customers (
  id INT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY,
  email VARCHAR(191) NOT NULL,
  age TINYINT DEFAULT NULL,
  active TINYINT(1) NOT NULL DEFAULT 1,
  bio MEDIUMTEXT,
  token BINARY(16),
  code INT(6) ZEROFILL,
  created_at DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
  updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
  status ENUM('open','closed','on hold') NOT NULL DEFAULT 'open',
  flags SET('a','b','c') DEFAULT 'a,b',
  UNIQUE KEY uq_email (email)
);
CREATE TABLE orders (
  id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
  customer_id INT UNSIGNED NOT NULL,
  amount DECIMAL(10,2) NOT NULL DEFAULT '0.00',
  note VARCHAR(50) DEFAULT 'it''s C:\\temp',
  CONSTRAINT fk_orders_customer FOREIGN KEY (customer_id) REFERENCES customers (id) ON DELETE CASCADE,
  CONSTRAINT chk_amount CHECK (amount >= 0),
  CONSTRAINT chk_note CHECK (note IN ('it''s C:\\temp', 'none'))
);
CREATE VIEW big_orders AS SELECT o.id, c.email FROM orders o JOIN customers c ON c.id = o.customer_id WHERE o.amount > 100;
";

/// A script fails when any of its statements does, not only the first (found by `ruin-sim`:
/// a failed write later in a batch was silently dropped).
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn scripts_fail_on_any_statement() {
    let mut db = fresh_db();
    db.execute_script("CREATE TABLE s (id BIGINT PRIMARY KEY)").unwrap();
    let err = db
        .execute_script("INSERT INTO s VALUES (1); INSERT INTO s VALUES (2); INSERT INTO s VALUES (1)")
        .unwrap_err();
    assert!(err.to_string().contains("Duplicate entry"), "{err}");
}

/// Shortening a column: strict mode refuses a value that doesn't fit (`ERROR 1406`) instead of
/// truncating it, so the pre-checks find those values before the apply (found by `ruin-sim`:
/// the plan promised truncation and the apply failed half-way).
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn shortening_a_column_is_prechecked() {
    let mut db = fresh_db();
    let before = r#"
table "t" {
  column "id" { type = bigint }
  column "name" { type = text }
  primary_key { columns = [column.id] }
}
"#;
    ruin_testkit::apply_converged(
        db.as_mut(),
        &ruin_hcl::parse_str(before).unwrap(),
        &PlanOptions::default(),
    );
    db.execute_script("INSERT INTO t VALUES (1, 'abc'), (2, 'abcdef'), (3, NULL)").unwrap();
    let desired = ruin_hcl::parse_str(&before.replace("type = text", "type = varchar(3)")).unwrap();
    let current = current_state(db.as_mut()).unwrap();
    let p = ruin_core::plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    assert!(!p.is_destructive(), "{}", p.logical.explain());
    assert!(p.logical.explain().contains("may fail: t.name"), "{}", p.logical.explain());
    let report = ruin_core::prechecks::run(db.as_mut(), &p.logical, &current, 5).unwrap();
    let text = report.to_string();
    assert!(text.contains("FAILS  t: name from text to varchar(3): 1 value"), "{text}");
    assert!(text.contains("'abcdef'"), "{text}");

    db.execute_script("UPDATE t SET name = 'abc' WHERE id = 2").unwrap();
    let report = ruin_core::prechecks::run(db.as_mut(), &p.logical, &current, 5).unwrap();
    assert!(!report.has_violations(), "{report}");
    ruin_core::state::apply(db.as_mut(), &p).unwrap();
}

/// Exact column types (unsigned, zerofill, tinyint, mediumtext, fractional seconds),
/// `ON UPDATE`, numeric and quoted defaults, checks with string literals, native ENUM and SET,
/// and views all survive dump and replan, on the same database and on a fresh one.
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn legacy_schema_dumps_losslessly() {
    let mut db = fresh_db();
    db.execute_script(LEGACY).unwrap();
    let (dumped, desired) = dump_and_replan(&mut *db);
    for expected in [
        r#"type = native("int unsigned")"#,
        r#"type = native("tinyint")"#,
        r#"type = native("int(6) unsigned zerofill")"#,
        r#"default = sql("CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP")"#,
        // MySQL SQL (`\\` is one backslash), escaped again as an HCL string.
        r#"expr = sql("(`note` in ('it''s C:\\\\temp','none'))")"#,
        "from (`orders` `o` join `customers` `c`",
    ] {
        assert!(dumped.contains(expected), "missing {expected}:\n{dumped}");
    }

    // The dump recreates the same schema elsewhere: views read that database's tables.
    let mut copy = fresh_db();
    apply_converged(&mut *copy, &desired, &PlanOptions::default());
    let (copied, _) = dump_and_replan(&mut *copy);
    assert!(copied.contains("from (`orders` `o` join `customers` `c`"), "{copied}");
}

/// Changing a column restates it (`MODIFY COLUMN`); nothing introspection read may be lost.
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn modify_column_keeps_what_it_restates() {
    let mut db = fresh_db();
    db.execute_script(LEGACY).unwrap();
    let (dumped, _) = dump_and_replan(&mut *db);
    let edited = dumped
        .replace("type = native(\"tinyint\")\n", "type = native(\"tinyint\")\n    default = 0\n")
        .replace(
            "type = native(\"int(6) unsigned zerofill\")\n",
            "type = native(\"int(6) unsigned zerofill\")\n    default = 7\n",
        )
        .replace("type = timestamptz\n    null = false\n", "type = timestamptz\n");
    apply_converged(&mut *db, &ruin_hcl::parse_str(&edited).unwrap(), &PlanOptions::default());
    let row = |db: &mut Box<dyn Database>, col: &str| {
        db.query_scalar(&format!(
            "SELECT CONCAT(COLUMN_TYPE, ' ', EXTRA) FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'customers' AND COLUMN_NAME = '{col}'"
        ))
        .unwrap()
        .unwrap()
    };
    assert_eq!(row(&mut db, "age").trim(), "tinyint");
    assert_eq!(row(&mut db, "code").trim(), "int(6) unsigned zerofill");
    assert_eq!(row(&mut db, "updated_at").trim(), "timestamp DEFAULT_GENERATED on update CURRENT_TIMESTAMP");
}

/// What ruin cannot represent is refused when planning, naming the object, rather than dumped
/// as something else.
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn unmodelled_features_are_refused() {
    for (ddl, message) in [
        ("CREATE TABLE t (a INT, KEY t_inv (a) INVISIBLE)", "index t.t_inv is invisible"),
        ("CREATE TABLE t (a VARCHAR(10) CHARACTER SET latin1)", "column t.a has collation latin1_swedish_ci"),
        ("CREATE TABLE t (a INT COMMENT 'hello')", "column t.a has a column comment"),
        ("CREATE TABLE t (a INT, b INT INVISIBLE)", "column t.b is an invisible column"),
    ] {
        let mut db = fresh_db();
        db.execute_script(ddl).unwrap();
        let mut schema = current_state(&mut *db).unwrap();
        let err =
            ruin_core::ignore::isolate_or_err(&mut schema, &Default::default()).unwrap_err().to_string();
        assert!(err.contains(message) && err.contains("ruin does not model"), "{ddl}: {err}");
    }
}

/// The adopter's legacy MySQL database: the dump leaves the unmodelled objects unmanaged and
/// plans clean, and changes that would drop one are refused.
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn unmodelled_objects_can_be_ignored() {
    let mut db = fresh_db();
    db.execute_script(
        "CREATE TABLE customers (
           id INT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY,
           email VARCHAR(191) NOT NULL,
           bio MEDIUMTEXT,
           UNIQUE KEY uq_email (email),
           KEY idx_email_prefix (email(10)),
           KEY idx_email_inv (email) INVISIBLE,
           FULLTEXT KEY ft_bio (bio)
         ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
         CREATE TABLE orders (
           id BIGINT NOT NULL AUTO_INCREMENT,
           customer_id INT UNSIGNED NOT NULL,
           note VARCHAR(50) CHARACTER SET latin1 COLLATE latin1_bin DEFAULT 'none',
           memo VARCHAR(20) COMMENT 'free text',
           PRIMARY KEY (id),
           KEY orders_note (note),
           CONSTRAINT fk_orders_customer FOREIGN KEY (customer_id) REFERENCES customers (id) ON DELETE CASCADE
         );
         INSERT INTO customers (email, bio) VALUES ('a@b.c', 'hello');
         INSERT INTO orders (customer_id) VALUES (1);",
    )
    .unwrap();
    let (dumped, _) = dump_and_replan(&mut *db);
    for expected in [
        "\"customers.idx_email_inv\",",
        "\"orders.note\",",
        "\"orders.memo\",",
        "index orders.orders_note uses column orders.note",
    ] {
        assert!(dumped.contains(expected), "missing {expected:?} in:\n{dumped}");
    }

    // Prefix and fulltext indexes are modelled.
    assert!(dumped.contains("prefix = 10") && dumped.contains("using   = fulltext"), "{dumped}");

    // Dropping email would drop the ignored invisible index on it (and the prefix index, which
    // the edited schema no longer declares).
    let current = current_state(&mut *db).unwrap();
    let without_email =
        dumped.replace("  column \"email\" {\n    type = varchar(191)\n    null = false\n  }\n", "");
    let without_email =
        without_email.replace("\n  unique \"uq_email\" {\n    columns = [column.email]\n  }\n", "");
    let without_email = drop_block(&without_email, "  index \"idx_email_prefix\" {");
    assert_ne!(without_email, dumped);
    let desired = ruin_hcl::parse_str(&without_email).unwrap_or_else(|e| panic!("{e}\n{without_email}"));
    let err =
        ruin_core::plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap_err().to_string();
    assert!(
        err.contains("dropping column customers.email would drop index customers.idx_email_inv"),
        "{err}"
    );

    // Other changes go ahead and leave them be.
    let widened = dumped.replace("native(\"mediumtext\")", "native(\"longtext\")");
    assert_ne!(widened, dumped);
    apply_converged(&mut *db, &ruin_hcl::parse_str(&widened).unwrap(), &PlanOptions::default());
    let kept = db
        .query_scalar("SELECT count(*) FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = DATABASE() AND INDEX_NAME IN ('idx_email_inv', 'ft_bio')")
        .unwrap();
    assert_eq!(kept.as_deref(), Some("2"));
}

/// Enum columns are text plus a generated check on MySQL; the dump puts the enum back.
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn dump_restores_enums() {
    let mut db = fresh_db();
    let schema = r#"
enum "role" { values = ["member", "it's", "C:\\x"] }
table "members" {
  column "id" { type = int }
  column "role" {
    type    = enum.role
    null    = false
    default = "member"
  }
  column "previous" { type = enum.role }
}
"#;
    apply_converged(&mut *db, &ruin_hcl::parse_str(schema).unwrap(), &PlanOptions::default());
    let (dumped, _) = dump_and_replan(&mut *db);
    assert!(
        dumped.contains("enum \"role\" {\n  values = [\"member\", \"it's\", \"C:\\\\x\"]\n}"),
        "{dumped}"
    );
    assert!(dumped.contains("type = enum.role"), "{dumped}");
    assert!(!dumped.contains("check"), "{dumped}");
}

/// Server errors read as MySQL prints them, not as the driver's debug output.
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn errors_read_like_mysql() {
    let mut db = fresh_db();
    let err = db.execute_script("SELECT * FROM missing").unwrap_err().to_string();
    assert!(err.contains("ERROR 1146 (42S02): Table") && !err.contains("MySqlError"), "{err}");
}

/// A key MySQL named itself (`<table>_ibfk_<n>`) is a real name: the dump keeps it and plans
/// clean, and renaming it in the schema drops and re-adds it under the new name.
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn foreign_key_renames_apply() {
    let mut db = fresh_db();
    db.execute_script(
        "CREATE TABLE customers (id INT PRIMARY KEY);
         CREATE TABLE orders (id INT PRIMARY KEY, customer_id INT, FOREIGN KEY (customer_id) REFERENCES customers (id));
         INSERT INTO customers VALUES (1);
         INSERT INTO orders VALUES (1, 1);",
    )
    .unwrap();
    let (dumped, _) = dump_and_replan(&mut *db);
    assert!(dumped.contains("foreign_key \"orders_ibfk_1\""), "{dumped}");

    let renamed = ruin_hcl::parse_str(&dumped.replace("orders_ibfk_1", "orders_customer_fk")).unwrap();
    let plan = apply_converged(&mut *db, &renamed, &PlanOptions::default());
    assert_eq!(plan.logical.summary().replace, 1, "{}", plan.logical.explain());
    let names = db
        .query_scalar(
            "SELECT GROUP_CONCAT(CONSTRAINT_NAME) FROM information_schema.REFERENTIAL_CONSTRAINTS \
             WHERE CONSTRAINT_SCHEMA = DATABASE()",
        )
        .unwrap();
    assert_eq!(names.as_deref(), Some("orders_customer_fk"));
}

/// The password in a `scheme://user:password@host/...` URL.
fn url_password(url: &str) -> String {
    let userinfo = url.split_once("://").unwrap().1.split_once('@').unwrap().0;
    userinfo.split_once(':').unwrap().1.to_string()
}

/// `ruin init --from-db` end to end, through the binary: a legacy database with a view, a
/// fulltext index ruin can't model, Alembic's table and a table left for later is adopted; the
/// password stays out of ruin.toml (query parameters kept); the files plan clean.
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn init_adopts_a_legacy_database() {
    use ruin_testkit::run_ruin;
    let (mut db, url) = fresh_db_and_url();
    db.execute_script(
        "CREATE TABLE users (
           id INT NOT NULL AUTO_INCREMENT PRIMARY KEY,
           email VARCHAR(191) NOT NULL UNIQUE,
           bio TEXT,
           status VARCHAR(16) NOT NULL DEFAULT 'active',
           CONSTRAINT users_status_ck CHECK (status IN ('active', 'gone')),
           FULLTEXT INDEX users_bio_ft (bio)
         );
         CREATE TABLE orders (
           id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
           user_id INT NOT NULL,
           total DECIMAL(10, 2) NOT NULL DEFAULT 0,
           CONSTRAINT orders_user_fk FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
         );
         CREATE TABLE legacy_events (
           id INT PRIMARY KEY,
           user_id INT,
           CONSTRAINT legacy_events_user_fk FOREIGN KEY (user_id) REFERENCES users (id)
         );
         CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL PRIMARY KEY);
         INSERT INTO alembic_version VALUES ('ae1027a6acf');
         CREATE VIEW user_orders AS SELECT u.email, o.total FROM users u JOIN orders o ON o.user_id = u.id;
         CREATE VIEW event_users AS
           SELECT e.id, u.email FROM legacy_events e JOIN users u ON u.id = e.user_id;",
    )
    .unwrap();
    let password = url_password(&url);
    let secret = format!(":{password}@");

    let dir = ruin_testkit::scratch_dir("mysql-init");
    let args = ["init", "--from-db", &url, "--exclude", "legacy_*", "-e", "staging"];
    let (code, stdout, stderr) = run_ruin(&dir, &args, &[]);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    let read = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap();

    let toml = read("ruin.toml");
    assert!(toml.contains("[env.staging]") && toml.contains(":${RUIN_STAGING_DB_PASSWORD}@"), "{toml}");
    assert!(toml.contains("?danger_accept_invalid_certs=true"), "{toml}");
    assert!(!toml.contains(&secret), "{toml}");
    assert!(!stdout.contains(&secret) && !stderr.contains(&secret));
    assert!(stdout.contains("export RUIN_STAGING_DB_PASSWORD="), "{stdout}");
    // No project given: one is suggested from the database name, not set.
    assert!(toml.contains("# project = \"ruin_test_"), "{toml}");

    let mut files: Vec<String> = std::fs::read_dir(dir.join("schema"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    files.sort();
    assert_eq!(files, ["ignore.hcl", "orders.hcl", "users.hcl", "views.hcl"]);
    assert!(read("schema/orders.hcl").contains("references = [table.users.column.id]"));
    let views = read("schema/views.hcl");
    assert!(views.contains("user_orders") && !views.contains("event_users"), "{views}");
    let ignore = read("schema/ignore.hcl");
    for expected in [
        "# is the migration bookkeeping of Alembic (left to that tool)",
        "\"alembic_version\",",
        "\"legacy_events\",",
        "# reads legacy_events, which is not adopted",
        "\"event_users\",",
    ] {
        assert!(ignore.contains(expected), "missing {expected:?}:\n{ignore}");
    }
    // A fulltext index is adopted like any other.
    assert!(!ignore.contains("users_bio_ft") && read("schema/users.hcl").contains("index \"users_bio_ft\""));
    assert!(stdout.contains("(\"No changes\")"), "{stdout}");
    let meta = db
        .query_scalar(
            "SELECT count(*) FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '_ruin_meta'",
        )
        .unwrap();
    assert_eq!(meta.as_deref(), Some("0"), "read-only");

    let env = [("RUIN_STAGING_DB_PASSWORD", password.as_str())];
    let (code, stdout, stderr) = run_ruin(&dir, &["plan", "-e", "staging", "--detailed-exitcode"], &env);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    assert!(stdout.contains("No changes"), "{stdout}");
}

/// Every fixture's plan, each statement run with the algorithm and lock level it declares
/// (`ALGORITHM=INSTANT`, `ALGORITHM=INPLACE, LOCK=NONE`, ...) required: MySQL refuses a
/// statement that can't be done that way, so the declared one is at least achievable.
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn declared_algorithms_are_accepted() {
    use ruin_core::physical::StepKind;
    let mut checked = 0;
    for name in ruin_testkit::fixture_names() {
        let dir = ruin_testkit::fixtures_dir().join(&name);
        // Plans meant to be refused.
        if dir.join("prechecks.expected").exists() {
            continue;
        }
        let mut db = fresh_db();
        apply_converged(
            &mut *db,
            &ruin_testkit::load(&ruin_testkit::schema_file(&dir, "from", "mysql")),
            &PlanOptions::default(),
        );
        if let Ok(seed) = std::fs::read_to_string(dir.join("seed.sql")) {
            db.execute_script(&seed).unwrap();
        }
        let desired = ruin_testkit::load(&ruin_testkit::schema_file(&dir, "to", "mysql"));
        let current = ruin_core::state::current_state_for(&mut *db, &desired).unwrap();
        let plan = ruin_core::plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
        for step in &plan.physical.steps {
            if matches!(step.kind, StepKind::Data { .. }) {
                continue;
            }
            let algorithm =
                step.locks.iter().find(|l| l.mode.starts_with("ALGORITHM=")).map(|l| l.mode.as_str());
            let sql = match algorithm {
                Some(mode) if step.sql.starts_with("ALTER TABLE") => format!("{}, {mode}", step.sql),
                Some(mode) if step.sql.contains("INDEX") && !step.sql.starts_with("ALTER") => {
                    format!("{} {}", step.sql, mode.replace(',', ""))
                }
                _ => {
                    let alone =
                        PhysicalPlan { dialect: plan.physical.dialect.clone(), steps: vec![step.clone()] };
                    db.execute(&alone).unwrap_or_else(|e| panic!("{name}: {}: {e}", step.sql));
                    continue;
                }
            };
            db.execute_script(&sql).unwrap_or_else(|e| panic!("{name}: {sql}: {e}"));
            checked += 1;
        }
    }
    assert!(checked > 30, "only {checked} statements checked");
}

/// `text` without the block that starts at the line `header` and ends at its closing `  }`.
fn drop_block(text: &str, header: &str) -> String {
    let Some(start) = text.find(header) else { return text.to_string() };
    let end = text[start..].find("\n  }\n").map(|e| start + e + "\n  }\n".len()).unwrap_or(text.len());
    format!("{}{}", &text[..start], &text[end..])
}

/// An expand stopped between the statements making a sync trigger (each MySQL trigger is its own
/// statement, committed on its own) leaves part of it. Introspection reads it as half made and
/// planning again replaces it; before, it read as complete and the update trigger stayed
/// missing, so updates to the old column no longer reached the new one. Found by ruin-sim.
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn half_made_sync_is_made_again() {
    use ruin_core::LogicalOp;
    use ruin_core::lifecycle::Stage;
    use ruin_testkit::{RECIPE_RENAME, apply_stage, plan_stage};
    let mut db = fresh_db();
    let db = &mut *db;
    apply_stage(db, RECIPE_RENAME, "email_rename", Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a')").unwrap();
    let (plan, _) = plan_stage(db, RECIPE_RENAME, "email_rename", Stage::Expand).unwrap();
    let first = plan.physical.steps.iter().position(|s| s.sql.starts_with("CREATE TRIGGER")).unwrap();
    let part = PhysicalPlan {
        dialect: plan.physical.dialect.clone(),
        steps: plan.physical.steps[..=first].to_vec(),
    };
    db.execute(&part).unwrap();
    let current = current_state(db).unwrap();
    assert_eq!(current.syncs.len(), 1);
    assert!(current.syncs.values().all(|s| s.incomplete), "{:?}", current.syncs);

    let (again, _) = apply_stage(db, RECIPE_RENAME, "email_rename", Stage::Expand).unwrap();
    assert!(
        again.logical.ops().any(|op| matches!(op, LogicalOp::DropSync { .. })),
        "{}",
        again.logical.explain()
    );
    db.execute_script("UPDATE users SET email = 'b' WHERE id = 1").unwrap();
    assert_eq!(
        db.query_scalar("SELECT email_address FROM users WHERE id = 1").unwrap().as_deref(),
        Some("b")
    );
}

/// Two applies never interleave: one waits for the other's `GET_LOCK`, then refuses a plan
/// made before the other changed the database.
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn apply_waits_for_the_apply_lock() {
    use std::time::{Duration, Instant};
    let (mut db, url) = fresh_db_and_url();
    let schema = |extra: &str| {
        ruin_hcl::parse_str(&format!(
            "table \"t\" {{\n  column \"id\" {{ type = int }}{extra}\n  primary_key {{ columns = [column.id] }}\n}}\n"
        ))
        .unwrap()
    };
    apply_converged(&mut *db, &schema(""), &PlanOptions::default());
    let desired = schema("\n  column \"n\" { type = int }");
    let p =
        ruin_core::plan(&current_state(&mut *db).unwrap(), &desired, db.dialect(), &PlanOptions::default())
            .unwrap();

    let mut other = MysqlDatabase::connect(&url).unwrap();
    other.lock_apply().unwrap();
    other.lock_apply().unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1000));
        other.unlock_apply().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        other.unlock_apply().unwrap();
    });
    let start = Instant::now();
    ruin_core::state::apply(&mut *db, &p).unwrap();
    assert!(start.elapsed() >= Duration::from_millis(1100), "applied while another apply held the lock");
    release.join().unwrap();
    let held = db.query_scalar("SELECT IS_USED_LOCK(CONCAT('ruin_apply:', MD5(DATABASE())))").unwrap();
    assert_eq!(held, None, "released after the apply");

    let err = ruin_core::state::apply(&mut *db, &p).unwrap_err().to_string();
    assert!(err.contains("stale"), "{err}");
}

/// A view switched by a column replace is replaced in place (`CREATE OR REPLACE VIEW`, atomic),
/// so a reader querying it through expand and rollback, over and over, never finds it missing.
/// A drop and create is two statements each committed on its own: readers between them get
/// `ERROR 1146` (#63, docs/design/view-switching.md).
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn readers_never_miss_a_switched_view() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use ruin_core::lifecycle::Stage;
    use ruin_testkit::{VIEW_SWITCH, apply_stage};

    let (mut db, url) = fresh_db_and_url();
    apply_stage(&mut *db, VIEW_SWITCH, "f", Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a@x')").unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let reader = {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let mut r = MysqlDatabase::connect(&url).unwrap();
            let (mut reads, mut errors) = (0usize, Vec::new());
            while !stop.load(Ordering::SeqCst) {
                match r.query_scalar("SELECT email_address FROM v_new WHERE id = 1") {
                    Ok(v) if v.as_deref() == Some("a@x") => {}
                    Ok(v) => errors.push(format!("read {v:?}")),
                    Err(e) => errors.push(e.to_string()),
                }
                reads += 1;
            }
            (reads, errors)
        })
    };
    let mut replaces = 0;
    for _ in 0..5 {
        for stage in [Stage::Expand, Stage::Off] {
            let (plan, _) = apply_stage(&mut *db, VIEW_SWITCH, "f", stage).unwrap();
            assert!(
                !plan.logical.ops().any(|op| matches!(op, ruin_core::LogicalOp::DropView { .. })),
                "{}",
                plan.logical.explain()
            );
            replaces += plan
                .logical
                .ops()
                .filter(|op| matches!(op, ruin_core::LogicalOp::ReplaceView { .. }))
                .count();
        }
    }
    stop.store(true, Ordering::SeqCst);
    let (reads, errors) = reader.join().unwrap();
    assert_eq!(replaces, 10, "v_new switched at each expand and rollback");
    assert!(reads > 100, "the reader barely ran: {reads} reads");
    assert!(
        errors.is_empty(),
        "{} of {reads} reads failed: {:?}",
        errors.len(),
        &errors[..errors.len().min(5)]
    );
}

/// A view's `ALGORITHM`, `SQL SECURITY` and `DEFINER` survive a change ruin makes to it (#73):
/// `CREATE OR REPLACE VIEW` alone would reset them to `UNDEFINED`, `DEFINER` and ruin's user,
/// turning an `INVOKER` view into one that runs with ruin's privileges.
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn view_changes_keep_algorithm_security_and_definer() {
    let mut db = fresh_db();
    let view = |sql: &str| {
        format!(
            "table \"t\" {{\n  column \"id\" {{ type = int }}\n  column \"a\" {{ type = int }}\n  \
             primary_key {{ columns = [column.id] }}\n}}\nview \"v\" {{\n  sql = \"{sql}\"\n}}\n"
        )
    };
    let apply = |db: &mut dyn Database, src: &str| {
        let desired = ruin_hcl::parse_str(src).unwrap();
        apply_converged(db, &desired, &PlanOptions::default())
    };
    apply(&mut *db, &view("SELECT id, a FROM t"));
    // A definer other than ruin's user (root may set it: SET_USER_ID).
    let user = format!("ruin_definer_{}_{}", std::process::id(), NEXT_DB.fetch_add(1, Ordering::SeqCst));
    db.execute_script(&format!(
        "CREATE USER '{user}'@'%'; \
         CREATE OR REPLACE ALGORITHM = MERGE DEFINER = '{user}'@'%' SQL SECURITY INVOKER VIEW v AS SELECT id, a FROM t"
    ))
    .unwrap();
    let attributes = |db: &mut dyn Database| {
        let row = db
            .query_rows(
                "SELECT SECURITY_TYPE, DEFINER FROM information_schema.VIEWS \
                 WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'v'",
            )
            .unwrap();
        let create = db.query_rows("SHOW CREATE VIEW v").unwrap()[0][1].clone().unwrap_or_default();
        (row[0][0].clone(), row[0][1].clone(), create)
    };
    // Introspected as they are; planning the same view changes nothing.
    let plan = apply(&mut *db, &view("SELECT id, a FROM t"));
    assert!(plan.is_empty(), "{}", plan.logical.explain());

    let plan = apply(&mut *db, &view("SELECT id, a, a + 1 AS b FROM t"));
    let sql = plan.physical.to_sql();
    assert!(
        sql.contains(&format!(
            "CREATE OR REPLACE ALGORITHM = MERGE DEFINER = `{user}`@`%` SQL SECURITY INVOKER VIEW `v`"
        )),
        "{sql}"
    );
    let (security, definer, create) = attributes(&mut *db);
    assert_eq!(security.as_deref(), Some("INVOKER"));
    assert_eq!(definer, Some(format!("{user}@%")));
    assert!(create.starts_with("CREATE ALGORITHM=MERGE "), "{create}");
    assert_eq!(db.query_scalar("SELECT count(*) FROM v").unwrap().as_deref(), Some("0"));
    let _ = db.execute_script(&format!("DROP USER '{user}'@'%'"));
}

/// Every cast `MysqlDialect::view_cast` writes converts each value as assigning it to the column
/// does (#76 review): for every value the column takes in strict mode, from integers, decimals,
/// doubles (large ones losing precision too), strings and temporal values, the view shows what
/// the column stores, and a strict write reading the view (`INSERT ... SELECT`) succeeds and
/// stores the same. Types without such a cast are read bare.
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn mysql_view_casts_match_assignment() {
    use ruin_core::types::LogicalType;
    let mut db = fresh_db();
    db.execute_script(
        "SET SESSION sql_mode = 'ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES,NO_ZERO_IN_DATE,NO_ZERO_DATE,\
         ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION'",
    )
    .unwrap();
    let inputs = [
        "7",
        "-7",
        "9007199254740993",
        "2.5",
        "-2.5",
        "2.555",
        "1234567.895",
        "(7 / 2)",
        "(1 / 3)",
        "2.5e0",
        "-2.5e0",
        "3.5e0",
        "2.555e0",
        "1e20",
        "(0.1e0 + 0.2e0)",
        "9007199254740993e0",
        "123456789.125e0",
        "'1e3'",
        "'2.5'",
        "' 7 '",
        "'7abc'",
        "'0x10'",
        "'2024-01-02'",
        "'2024-01-02 10:30:00.6'",
        "'10:30:00.6'",
        "'{\"b\": 1, \"a\": [1, 2.50]}'",
        "'abc'",
        "'-0'",
        "'12345678901234567890'",
        "'9007199254740993'",
        "'3.5'",
        "'2.555'",
        "DATE '2024-01-02'",
        "TIMESTAMP '2024-01-02 10:30:00.6'",
        "TIME '10:30:00.6'",
        "NULL",
        "CAST(2.5 AS DECIMAL(5,1))",
        "CAST('[1, 2]' AS JSON)",
    ];
    let types = [
        LogicalType::Int { bits: 32 },
        LogicalType::Int { bits: 64 },
        LogicalType::Bool,
        LogicalType::Float { bits: 32 },
        LogicalType::Float { bits: 64 },
        LogicalType::Decimal { precision: Some(10), scale: Some(2) },
        LogicalType::Decimal { precision: Some(12), scale: None },
        LogicalType::Decimal { precision: None, scale: None },
        LogicalType::Varchar { len: Some(20) },
        LogicalType::Text,
        LogicalType::Date,
        LogicalType::Time,
        LogicalType::Timestamp { tz: false },
        LogicalType::Timestamp { tz: true },
        LogicalType::Json,
    ];
    let mut cast = 0;
    for ty in &types {
        let column = db.dialect().render_type(ty);
        for input in inputs {
            let Some(expr) = db.dialect().view_cast(&format!("({input})"), ty, None) else { continue };
            db.execute_script(&format!(
                "DROP VIEW IF EXISTS v; DROP TABLE IF EXISTS a; DROP TABLE IF EXISTS b; \
                 CREATE TABLE a (id INT PRIMARY KEY, c {column}); CREATE TABLE b (id INT PRIMARY KEY, c {column}); \
                 CREATE VIEW v AS SELECT 1 AS id, {expr} AS c"
            ))
            .unwrap();
            // A value the column doesn't take isn't one the view must show the same.
            if db.execute_script(&format!("INSERT INTO a (id, c) SELECT 1, {input}")).is_err() {
                continue;
            }
            cast += 1;
            let stored = db.query_scalar("SELECT c FROM a").unwrap();
            let read = db.query_scalar("SELECT c FROM v").unwrap();
            assert_eq!(read, stored, "{column} from {input}: the view reads {expr}");
            db.execute_script("INSERT INTO b (id, c) SELECT id, c FROM v")
                .unwrap_or_else(|e| panic!("{column} from {input}: a strict write reading {expr}: {e}"));
            assert_eq!(db.query_scalar("SELECT c FROM b").unwrap(), stored, "{column} from {input}");
        }
    }
    assert!(cast > 100, "{cast}");
}

/// `url` with its credentials replaced by `user`'s (password `pw`).
fn as_user(url: &str, user: &str, pw: &str) -> String {
    let scheme = url.find("://").map_or(0, |i| i + 3);
    let at = url[scheme..].find('@').map_or(scheme, |i| scheme + i);
    format!("{}{user}:{pw}{}", &url[..scheme], &url[at..])
}

/// A two-view schema over `t`, each view's SQL given.
fn two_views(definer_v: &str, invoker_v: &str) -> Schema {
    ruin_hcl::parse_str(&format!(
        "table \"t\" {{\n  column \"id\" {{ type = int }}\n  column \"a\" {{ type = int }}\n  \
         primary_key {{ columns = [column.id] }}\n}}\nview \"dv\" {{\n  sql = \"{definer_v}\"\n}}\n\
         view \"iv\" {{\n  sql = \"{invoker_v}\"\n}}\n"
    ))
    .unwrap()
}

/// ruin connecting as a user that may not name another definer (all privileges on its database
/// only) changes views another user defined (#92 review): the replace leaves `DEFINER` out
/// rather than failing with 1227, keeps `ALGORITHM` and `SQL SECURITY`, and the plan says the
/// definer changes, as a privilege change for the `SQL SECURITY DEFINER` view.
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn view_changes_without_definer_privileges_warn() {
    let (mut root, url) = fresh_db_and_url();
    let n = NEXT_DB.fetch_add(1, Ordering::SeqCst);
    let user = format!("ruinu_{}_{n}", std::process::id());
    let database = url.rsplit('/').next().unwrap().split('?').next().unwrap().to_string();
    apply_converged(
        &mut *root,
        &two_views("SELECT id, a FROM t", "SELECT id, a FROM t"),
        &PlanOptions::default(),
    );
    root.execute_script(&format!(
        "CREATE USER '{user}'@'%' IDENTIFIED BY 'pw'; GRANT ALL ON `{database}`.* TO '{user}'@'%'; \
         CREATE OR REPLACE ALGORITHM = MERGE SQL SECURITY DEFINER VIEW dv AS SELECT id, a FROM t; \
         CREATE OR REPLACE ALGORITHM = MERGE SQL SECURITY INVOKER VIEW iv AS SELECT id, a FROM t"
    ))
    .unwrap();
    let root_user = root.query_scalar("SELECT CURRENT_USER()").unwrap().unwrap();
    let mut db = MysqlDatabase::connect(&as_user(&url, &user, "pw")).unwrap();
    let desired = two_views("SELECT id, a, a + 1 AS b FROM t", "SELECT id, a, a + 2 AS c FROM t");
    let plan =
        ruin_core::plan(&current_state(&mut db).unwrap(), &desired, db.dialect(), &PlanOptions::default())
            .unwrap();
    let hazards: Vec<String> = plan.logical.hazards().iter().map(ToString::to_string).collect();
    assert!(
        hazards.iter().any(|h| h.starts_with("revokes access: view dv runs as ruin's user instead of")
            && h.contains(&root_user)),
        "{hazards:?}"
    );
    assert!(hazards.iter().any(|h| h.starts_with("view iv's definer becomes ruin's user")), "{hazards:?}");
    let sql = plan.physical.to_sql();
    assert!(!sql.contains("DEFINER ="), "{sql}");
    assert!(sql.contains("CREATE OR REPLACE ALGORITHM = MERGE SQL SECURITY INVOKER VIEW `iv`"), "{sql}");
    assert!(sql.contains("CREATE OR REPLACE ALGORITHM = MERGE VIEW `dv`"), "{sql}");
    apply_converged(&mut db, &desired, &PlanOptions::default());
    let attrs = root
        .query_rows(
            "SELECT TABLE_NAME, SECURITY_TYPE, DEFINER FROM information_schema.VIEWS \
             WHERE TABLE_SCHEMA = DATABASE() ORDER BY TABLE_NAME",
        )
        .unwrap();
    let me = format!("{user}@%");
    assert_eq!(
        attrs,
        [
            [Some("dv".to_string()), Some("DEFINER".to_string()), Some(me.clone())],
            [Some("iv".to_string()), Some("INVOKER".to_string()), Some(me)]
        ]
    );
    for v in ["dv", "iv"] {
        let create =
            root.query_rows(&format!("SHOW CREATE VIEW {v}")).unwrap()[0][1].clone().unwrap_or_default();
        assert!(create.starts_with("CREATE ALGORITHM=MERGE "), "{create}");
    }
    drop(db);
    let _ = root.execute_script(&format!("DROP USER '{user}'@'%'"));
}

/// A view whose definer account was dropped can't be read (1449). Restating that definer would
/// keep it so; a change instead leaves it out, which makes the view readable again, and says so.
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn view_changes_drop_an_orphaned_definer() {
    let mut db = fresh_db();
    let user = format!("ruin_gone_{}_{}", std::process::id(), NEXT_DB.fetch_add(1, Ordering::SeqCst));
    apply_converged(
        &mut *db,
        &two_views("SELECT id, a FROM t", "SELECT id, a FROM t"),
        &PlanOptions::default(),
    );
    db.execute_script(&format!(
        "CREATE USER '{user}'@'%'; \
         CREATE OR REPLACE ALGORITHM = MERGE DEFINER = '{user}'@'%' SQL SECURITY DEFINER VIEW dv AS SELECT id, a FROM t; \
         DROP USER '{user}'@'%'"
    ))
    .unwrap();
    assert!(db.query_scalar("SELECT count(*) FROM dv").is_err(), "an orphaned definer's view reads");
    let desired = two_views("SELECT id, a, a + 1 AS b FROM t", "SELECT id, a FROM t");
    let plan = apply_converged(&mut *db, &desired, &PlanOptions::default());
    let sql = plan.physical.to_sql();
    assert!(sql.contains("CREATE OR REPLACE ALGORITHM = MERGE VIEW `dv`"), "{sql}");
    let hazards: Vec<String> = plan.logical.hazards().iter().map(ToString::to_string).collect();
    assert!(hazards.iter().any(|h| h.contains(&format!("instead of {user}@%"))), "{hazards:?}");
    assert_eq!(db.query_scalar("SELECT count(*) FROM dv").unwrap().as_deref(), Some("0"));
}

/// ruin's user may name other definers (SET_ANY_DEFINER) but doesn't hold SYSTEM_USER, and the
/// view's definer does: naming it would fail with 1227, so the replace leaves `DEFINER` out and
/// the plan says so (#92 re-review).
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn view_changes_leave_out_a_system_user_definer() {
    let (mut root, url) = fresh_db_and_url();
    let n = NEXT_DB.fetch_add(1, Ordering::SeqCst);
    let user = format!("ruins_{}_{n}", std::process::id());
    let database = url.rsplit('/').next().unwrap().split('?').next().unwrap().to_string();
    apply_converged(
        &mut *root,
        &two_views("SELECT id, a FROM t", "SELECT id, a FROM t"),
        &PlanOptions::default(),
    );
    let root_user = root.query_scalar("SELECT CURRENT_USER()").unwrap().unwrap();
    let (root_name, root_host) = root_user.rsplit_once('@').unwrap();
    let system = root
        .query_scalar(&format!(
            "SELECT count(*) FROM mysql.global_grants WHERE USER = '{root_name}' AND HOST = '{root_host}' \
             AND PRIV = 'SYSTEM_USER'"
        ))
        .unwrap();
    assert_eq!(system.as_deref(), Some("1"), "{root_user} holds SYSTEM_USER");
    let set_definer = if root.dialect().version() >= ruin_core::version::Version::new(8, 2, 0) {
        "SET_ANY_DEFINER"
    } else {
        "SET_USER_ID"
    };
    root.execute_script(&format!(
        "CREATE USER '{user}'@'%' IDENTIFIED BY 'pw'; GRANT ALL ON `{database}`.* TO '{user}'@'%'; \
         GRANT {set_definer} ON *.* TO '{user}'@'%'; \
         CREATE OR REPLACE ALGORITHM = MERGE SQL SECURITY DEFINER VIEW dv AS SELECT id, a FROM t"
    ))
    .unwrap();
    let mut db = MysqlDatabase::connect(&as_user(&url, &user, "pw")).unwrap();
    let desired = two_views("SELECT id, a, a + 1 AS b FROM t", "SELECT id, a FROM t");
    let plan = apply_converged(&mut db, &desired, &PlanOptions::default());
    let sql = plan.physical.to_sql();
    assert!(
        sql.contains("CREATE OR REPLACE ALGORITHM = MERGE VIEW `dv`") && !sql.contains("DEFINER ="),
        "{sql}"
    );
    let hazards: Vec<String> = plan.logical.hazards().iter().map(ToString::to_string).collect();
    assert!(
        hazards.iter().any(|h| h.starts_with("revokes access: view dv") && h.contains("SYSTEM_USER")),
        "{hazards:?}"
    );
    drop(db);
    let _ = root.execute_script(&format!("DROP USER '{user}'@'%'"));
}
