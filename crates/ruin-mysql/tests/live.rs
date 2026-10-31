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
    fn query_scalar(&mut self, sql: &str) -> Result<Option<String>> {
        self.db.query_scalar(sql)
    }
    fn read_meta(&mut self, key: &str) -> Result<Option<String>> {
        self.db.read_meta(key)
    }
    fn write_meta(&mut self, key: &str, value: &str) -> Result<()> {
        self.db.write_meta(key, value)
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
    let admin_url = std::env::var("RUIN_MYSQL_URL").expect(NEEDS_SERVER);
    let name = format!("ruin_test_{}_{}", std::process::id(), NEXT_DB.fetch_add(1, Ordering::SeqCst));
    let mut admin = MysqlDatabase::connect(&admin_url).unwrap_or_else(|e| panic!("{e}"));
    admin.execute_script(&format!("CREATE DATABASE `{name}`")).unwrap();
    let db = MysqlDatabase::connect(&with_database(&admin_url, &name)).unwrap();
    Box::new(TempDb { db, admin_url, name })
}

ruin_testkit::fixture_tests!(fresh_db(), #[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]);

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

/// What ruin cannot represent is refused at introspection, naming the object, rather than
/// dumped as something else.
#[test]
#[ignore = "needs a MySQL server: set RUIN_MYSQL_URL"]
fn unmodelled_features_are_refused() {
    for (ddl, message) in [
        ("CREATE TABLE t (id INT, body TEXT, FULLTEXT KEY t_ft (body))", "t: index t_ft is a FULLTEXT index"),
        (
            "CREATE TABLE t (email VARCHAR(100), KEY t_pre (email(10)))",
            "t: index t_pre indexes a prefix of email",
        ),
        ("CREATE TABLE t (a INT, KEY t_desc (a DESC))", "t: index t_desc sorts a descending"),
        ("CREATE TABLE t (a VARCHAR(10) CHARACTER SET latin1)", "t.a has collation latin1_swedish_ci"),
        ("CREATE TABLE t (a INT COMMENT 'hello')", "t.a has a column comment"),
        ("CREATE TABLE t (a INT, b INT INVISIBLE)", "t.b is an invisible column"),
    ] {
        let mut db = fresh_db();
        db.execute_script(ddl).unwrap();
        let err = current_state(&mut *db).unwrap_err().to_string();
        assert!(err.contains(message) && err.contains("ruin does not model"), "{ddl}: {err}");
    }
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
