//! Shared fixture corpus against a live Postgres server.
//!
//! Needs `RUIN_PG_URL` pointing at a server where the user may create databases; each test gets
//! its own database, dropped afterwards. Ignored by default: run with `--include-ignored`, or
//! use `scripts/test-postgres.sh` to test against several versions in Docker.

use std::sync::atomic::{AtomicUsize, Ordering};

use ruin_core::{Database, Dialect, PhysicalPlan, Result, Schema};
use ruin_postgres::PostgresDatabase;

const NEEDS_SERVER: &str = "set RUIN_PG_URL to a Postgres server (see scripts/test-postgres.sh)";

static NEXT_DB: AtomicUsize = AtomicUsize::new(0);

/// A database created for one test and dropped when the test ends.
struct TempDb {
    db: PostgresDatabase,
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

    fn execute(&mut self, plan: &PhysicalPlan) -> Result<ruin_core::ExecReport> {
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

    fn untrusted_roles(&mut self, relations: Option<&[String]>) -> Result<Vec<ruin_core::Untrusted>> {
        self.db.untrusted_roles(relations)
    }

    fn set_trust(&mut self, trust: ruin_core::Trust) {
        self.db.set_trust(trust)
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        if let Ok(mut admin) = PostgresDatabase::connect(&self.admin_url) {
            let _ = admin.execute_script(&format!("DROP DATABASE IF EXISTS \"{}\" WITH (FORCE)", self.name));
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
    let admin_url = std::env::var("RUIN_PG_URL").expect(NEEDS_SERVER);
    let name = format!("ruin_test_{}_{}", std::process::id(), NEXT_DB.fetch_add(1, Ordering::SeqCst));
    let mut admin = PostgresDatabase::connect(&admin_url).unwrap_or_else(|e| panic!("{e}"));
    admin.execute_script(&format!("CREATE DATABASE \"{name}\"")).unwrap();
    let url = with_database(&admin_url, &name);
    let mut db = PostgresDatabase::connect(&url).unwrap();
    // As from Postgres 15 on: only the schema's owner may create in `public` (before 15, every
    // role could, which `ruin plan` and `ruin apply` refuse; see docs/design/security.md).
    db.execute_script("REVOKE CREATE ON SCHEMA public FROM PUBLIC").unwrap();
    (Box::new(TempDb { db, admin_url, name }), url)
}

ruin_testkit::fixture_tests!(fresh_db(), #[ignore = "needs a Postgres server: set RUIN_PG_URL"]);

/// Concurrent writers through a rebuild's stages: the triggers' writes never deadlock.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn table_rebuild_concurrent_writers() {
    let (mut db, url) = fresh_db_and_url();
    let connect = || -> Box<dyn Database> { Box::new(PostgresDatabase::connect(&url).unwrap()) };
    ruin_testkit::table_rebuild_concurrent_writers(&mut *db, &connect);
}

#[test]
fn swaps_database_in_url() {
    assert_eq!(with_database("postgres://u:p@h:5432/postgres", "t1"), "postgres://u:p@h:5432/t1");
    assert_eq!(
        with_database("postgres://u:p@h/db?sslmode=disable", "t1"),
        "postgres://u:p@h/t1?sslmode=disable"
    );
    assert_eq!(with_database("postgres://h:5432", "t1"), "postgres://h:5432/t1");
}

/// A default rewritten by Postgres converges via `_ruin_meta`, but a default changed outside
/// ruin still shows up as drift.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn out_of_band_default_change_is_drift() {
    use ruin_core::state::current_state;
    use ruin_core::{LogicalOp, PlanOptions, plan};

    let mut db = fresh_db();
    let desired = ruin_testkit::load(&ruin_testkit::fixtures_dir().join("expression_default/to.hcl"));
    ruin_testkit::apply_converged(&mut *db, &desired, &PlanOptions::default());

    // Without the recorded expressions the engine's rewritten forms differ from the source.
    let raw = db.introspect().unwrap();
    assert_eq!(raw.tables["labels"].columns["code"].default.as_deref(), Some("('a'::text || 'b'::text)"));

    db.execute_script("ALTER TABLE labels ALTER COLUMN code SET DEFAULT 'zz'").unwrap();
    let current = current_state(&mut *db).unwrap();
    let plan = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    let ops: Vec<_> = plan.logical.ops().collect();
    assert!(
        matches!(ops.as_slice(), [LogicalOp::AlterColumn { to, .. }] if to.name == "code"),
        "{}",
        plan.logical.explain()
    );
}

fn with_param(url: &str, param: &str) -> String {
    format!("{url}{}{param}", if url.contains('?') { '&' } else { '?' })
}

/// `sslmode=require` encrypts (the test server has TLS on with a self-signed certificate).
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn tls_require_encrypts() {
    let url = with_param(&std::env::var("RUIN_PG_URL").expect(NEEDS_SERVER), "sslmode=require");
    let mut db = PostgresDatabase::connect(&url).unwrap_or_else(|e| panic!("{e}"));
    let ssl = db.query_scalar("SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()").unwrap();
    assert_eq!(ssl.as_deref(), Some("t"));
}

/// `sslmode=verify-full` refuses a certificate no trusted root vouches for.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn tls_verify_full_rejects_untrusted_certificate() {
    let url = with_param(&std::env::var("RUIN_PG_URL").expect(NEEDS_SERVER), "sslmode=verify-full");
    let Err(err) = PostgresDatabase::connect(&url) else {
        panic!("connected despite an untrusted certificate")
    };
    assert!(err.to_string().to_lowercase().contains("certificate"), "{err}");
}

/// A database built by `legacy` SQL, and what introspection makes of it.
fn introspect_legacy(legacy: &str) -> (Box<dyn Database>, Result<Schema>) {
    let mut db = fresh_db();
    db.execute_script(legacy).unwrap_or_else(|e| panic!("{legacy}: {e}"));
    let schema = ruin_core::state::current_state(&mut *db);
    (db, schema)
}

/// Adopts a legacy database: the dump plans clean against it, and applied to an empty database
/// it converges. Returns the dump.
fn adopt(legacy: &str) -> String {
    use ruin_core::{PlanOptions, plan};
    let (db, schema) = introspect_legacy(legacy);
    let schema = schema.unwrap_or_else(|e| panic!("{e}"));
    // The server's roles are not this database's (`dump` writes only those it manages).
    let dumped =
        ruin_hcl::to_hcl(&Schema { roles: Default::default(), grants: Default::default(), ..schema.clone() });
    let desired = ruin_hcl::parse_str(&dumped).unwrap_or_else(|e| panic!("{e}\n{dumped}"));
    let replan = plan(&schema, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    assert!(replan.is_empty(), "dump does not match its database:\n{}\n{dumped}", replan.logical.explain());

    let mut fresh = fresh_db();
    ruin_testkit::apply_converged(&mut *fresh, &desired, &PlanOptions::default());
    dumped
}

/// Types the neutral set can't hold exactly (precision, time zones, arrays) are kept verbatim,
/// and a later edit elsewhere leaves them, and their values, alone.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn unmodelled_type_details_are_kept() {
    use ruin_core::PlanOptions;
    use ruin_core::state::current_state;
    let legacy = "CREATE TABLE events (
        id int PRIMARY KEY,
        at_tz timestamptz(0) NOT NULL DEFAULT now(),
        at_ms timestamp(3),
        t_tz time(3) with time zone,
        labels varchar(20)[],
        amounts numeric(10,2)[],
        ids int[]
    );
    INSERT INTO events (id, labels, amounts) VALUES (1, '{a,b}', '{1.5,2}');";
    let dumped = adopt(legacy);
    for ty in [
        r#"native("timestamp(0) with time zone")"#,
        r#"native("timestamp(3) without time zone")"#,
        r#"native("time(3) with time zone")"#,
        r#"native("character varying(20)[]")"#,
        r#"native("numeric(10,2)[]")"#,
        r#"native("integer[]")"#,
    ] {
        assert!(dumped.contains(ty), "{ty} missing from:\n{dumped}");
    }

    // Hand-written spellings converge too, and an unrelated edit keeps the arrays arrays.
    let (mut db, _) = introspect_legacy(legacy);
    let schema = r#"
table "events" {
  column "id" { type = int }
  column "at_tz" {
    type    = native("timestamptz(0)")
    null    = false
    default = sql("now()")
  }
  column "at_ms" { type = native("timestamp(3)") }
  column "t_tz" { type = native("timetz(3)") }
  column "labels" { type = native("varchar(20)[]") }
  column "amounts" { type = native("numeric(10, 2)[]") }
  column "ids" { type = native("int[]") }
  column "note" { type = text }
  primary_key { columns = [column.id] }
}"#;
    let desired = ruin_hcl::parse_str(schema).unwrap();
    let plan = ruin_testkit::apply_converged(&mut *db, &desired, &PlanOptions::default());
    assert_eq!(plan.logical.nodes.len(), 1, "{}", plan.logical.explain());
    assert_eq!(db.query_scalar("SELECT labels[2] FROM events").unwrap().as_deref(), Some("b"));
    let labels = current_state(&mut *db).unwrap().tables["events"].columns["labels"].ty.to_string();
    assert_eq!(labels, r#"native("character varying(20)[]")"#);
}

/// `serial` / `bigserial` read as identity columns, not as a `nextval()` default naming a
/// sequence a fresh database wouldn't have.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn serial_columns_read_as_identity() {
    let legacy = r#"CREATE TABLE "user" (id serial PRIMARY KEY, name text);
        CREATE TABLE orders (id bigserial PRIMARY KEY);
        CREATE TABLE fixed (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY);
        INSERT INTO "user" (name) VALUES ('a');"#;
    adopt(legacy);
    let shared = "CREATE SEQUENCE shared_seq; ALTER TABLE orders ADD n int DEFAULT nextval('shared_seq');";
    let (_db, schema) = introspect_legacy(&format!("{legacy}\n{shared}"));
    let schema = schema.unwrap();
    let col = |t: &str, c: &str| schema.tables[t].columns[c].clone();
    assert!(col("user", "id").identity && col("user", "id").default.is_none());
    assert!(col("orders", "id").identity && col("orders", "id").default.is_none());
    // Recreated BY DEFAULT: see the introspection module docs.
    assert!(col("fixed", "id").identity);
    // nextval() on a sequence the column doesn't own is just an expression default.
    assert!(!col("orders", "n").identity);
    assert_eq!(col("orders", "n").default.as_deref(), Some("nextval('shared_seq'::regclass)"));
}

/// What ruin does not model is refused when planning, naming the object and the property,
/// instead of being dropped or misread and then lost on a fresh apply.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn unmodelled_objects_are_refused() {
    let base = "CREATE TABLE t (id int PRIMARY KEY, a text, b int, c int, d timestamp);
                CREATE TABLE r (x int, y int, PRIMARY KEY (x, y));";
    let mut cases = vec![
        (
            "CREATE EXTENSION IF NOT EXISTS bloom; CREATE INDEX t_bloom ON t USING bloom (b)",
            "index t.t_bloom uses the bloom access method",
        ),
        ("ALTER TABLE t ADD CONSTRAINT t_u UNIQUE (b) DEFERRABLE", "constraint t.t_u is DEFERRABLE"),
        ("ALTER TABLE t ADD CONSTRAINT t_u UNIQUE (b) INCLUDE (c)", "constraint t.t_u has INCLUDE columns"),
        (
            "ALTER TABLE t ADD CONSTRAINT t_fk FOREIGN KEY (b, c) REFERENCES r (x, y) MATCH FULL",
            "constraint t.t_fk (a foreign key) is MATCH FULL",
        ),
        (
            "ALTER TABLE t ADD CONSTRAINT t_fk FOREIGN KEY (b, c) REFERENCES r (x, y) \
             DEFERRABLE INITIALLY DEFERRED",
            "constraint t.t_fk (a foreign key) is DEFERRABLE",
        ),
        (
            "CREATE SCHEMA billing; CREATE TABLE billing.t (x int PRIMARY KEY);
             ALTER TABLE t ADD CONSTRAINT t_fk FOREIGN KEY (b) REFERENCES billing.t (x)",
            "constraint t.t_fk (a foreign key) references billing.t, a table in another schema",
        ),
        ("CREATE TABLE p (id int, at date) PARTITION BY RANGE (at)", "table p is partitioned (PARTITION BY)"),
        ("CREATE TABLE u (e text) INHERITS (t)", "table t is inherited by u (INHERITS)"),
        ("CREATE UNLOGGED TABLE u (id int)", "table u is UNLOGGED"),
        ("CREATE MATERIALIZED VIEW mv AS SELECT id, a FROM t", "view mv is a materialized view"),
        (
            "CREATE DOMAIN positive_int AS int CHECK (VALUE > 0); CREATE TABLE u (n positive_int)",
            "column u.n has the domain type positive_int",
        ),
        (
            "CREATE EXTENSION IF NOT EXISTS btree_gist; \
             ALTER TABLE t ADD CONSTRAINT t_ex EXCLUDE USING gist (b WITH =)",
            "constraint t.t_ex is an exclusion constraint",
        ),
    ];
    if fresh_db().dialect().version() >= ruin_core::Version::new(15, 0, 0) {
        cases.extend([
            ("ALTER TABLE t ADD CONSTRAINT t_u UNIQUE NULLS NOT DISTINCT (b)", "constraint t.t_u is NULLS NOT DISTINCT"),
            (
                "ALTER TABLE t ADD CONSTRAINT t_fk FOREIGN KEY (b, c) REFERENCES r (x, y) ON DELETE SET NULL (b)",
                "constraint t.t_fk (a foreign key) sets only some columns",
            ),
        ]);
    }
    for (sql, expected) in cases {
        let (_db, schema) = introspect_legacy(&format!("{base}\n{sql}"));
        let mut schema = schema.unwrap_or_else(|e| panic!("{sql}: {e}"));
        let err =
            ruin_core::ignore::isolate_or_err(&mut schema, &Default::default()).expect_err(sql).to_string();
        assert!(err.contains(expected) && err.contains("which ruin does not model yet"), "{sql}:\n{err}");
    }
}

/// The adopter's legacy databases: every unmodelled object is reported at once; the dump
/// ignores each of them and plans clean; and changes that would drop one are refused.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn unmodelled_objects_can_be_ignored() {
    use ruin_core::{PlanOptions, plan};
    let mut legacy = String::from(
        "CREATE SCHEMA billing;
         CREATE TABLE billing.accounts (id int PRIMARY KEY, name text);
         CREATE TABLE regions (country char(2), code text, name text, PRIMARY KEY (country, code));
         CREATE TABLE shops (
           id int PRIMARY KEY,
           country char(2) NOT NULL,
           region text NOT NULL,
           account_id int REFERENCES billing.accounts(id),
           parent_id int,
           name text NOT NULL,
           created timestamp,
           tag text,
           CONSTRAINT shops_region_fk FOREIGN KEY (country, region) REFERENCES regions(country, code)
             MATCH FULL DEFERRABLE INITIALLY DEFERRED,
           CONSTRAINT shops_parent_fk FOREIGN KEY (parent_id) REFERENCES shops(id) ON DELETE SET NULL
         );
         CREATE INDEX shops_name_hash ON shops USING hash (name);
         CREATE INDEX shops_created_desc ON shops (created DESC NULLS LAST);
         CREATE INDEX shops_country_inc ON shops (country) INCLUDE (name);
         CREATE INDEX shops_name_brin ON shops USING brin (created);
         CREATE EXTENSION IF NOT EXISTS bloom;
         CREATE INDEX shops_tag_bloom ON shops USING bloom (tag);
         ALTER TABLE shops ADD CONSTRAINT shops_name_len CHECK (length(name) < 100) NOT VALID;
         CREATE TABLE measurements (id bigint NOT NULL, logdate date NOT NULL, v int, PRIMARY KEY (id, logdate))
           PARTITION BY RANGE (logdate);
         CREATE TABLE measurements_2026 PARTITION OF measurements FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
         CREATE TABLE parent_t (id int PRIMARY KEY, a text);
         CREATE TABLE child_t (b text) INHERITS (parent_t);",
    );
    if fresh_db().dialect().version() >= ruin_core::Version::new(15, 0, 0) {
        legacy.push_str(
            "ALTER TABLE shops ADD CONSTRAINT shops_name_uq UNIQUE NULLS NOT DISTINCT (name, region);",
        );
    }
    legacy.push_str(
        "INSERT INTO billing.accounts VALUES (1, 'b');
         INSERT INTO regions VALUES ('US', 'CA', 'Cal');
         INSERT INTO shops VALUES (1, 'US', 'CA', 1, NULL, 's1', now());",
    );
    let (mut db, schema) = introspect_legacy(&legacy);
    let current = schema.unwrap();

    let err =
        ruin_core::ignore::isolate_or_err(&mut current.clone(), &Default::default()).unwrap_err().to_string();
    for expected in [
        "table measurements is partitioned",
        "table parent_t is inherited by child_t",
        "table child_t inherits from parent_t",
        "index shops.shops_tag_bloom uses the bloom access method",
        "constraint shops.shops_region_fk (a foreign key) is MATCH FULL",
        "constraint shops.shops_account_id_fkey (a foreign key) references billing.accounts",
    ] {
        assert!(err.contains(expected), "missing {expected:?} in:\n{err}");
    }

    let dumped = ruin_hcl::to_hcl(&ruin_core::state::dump_state(&mut *db).unwrap());
    let desired = ruin_hcl::parse_str(&dumped).unwrap_or_else(|e| panic!("{e}\n{dumped}"));
    let p = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    // Plans clean but for the NOT VALID check, which the dump declares (#89): the first apply
    // validates it.
    let explained = p.logical.explain();
    assert!(
        p.logical.ops().count() == 1 && explained.contains("replace check shops_name_len"),
        "{dumped}\n{explained}"
    );
    assert!(
        dumped.contains("\"shops.shops_tag_bloom\",") && dumped.contains("\"measurements\","),
        "{dumped}"
    );

    // The hash, descending, INCLUDE and brin indexes are modelled now, and dumped as such.
    assert!(dumped.contains("index \"shops_country_inc\"") && dumped.contains("using   = brin"), "{dumped}");

    // Dropping a column an ignored index uses would drop the index too.
    let without_tag = dumped.replace("  column \"tag\" {\n    type = text\n  }\n", "");
    assert_ne!(without_tag, dumped);
    let desired = ruin_hcl::parse_str(&without_tag).unwrap();
    let err = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap_err().to_string();
    assert!(err.contains("dropping column shops.tag would drop index shops.shops_tag_bloom"), "{err}");

    // Changes that leave the ignored objects alone apply, and they survive.
    let with_extra = dumped.replace(
        "  column \"created\" {",
        "  column \"extra\" {\n    type = text\n  }\n  column \"created\" {",
    );
    ruin_testkit::apply_converged(
        &mut *db,
        &ruin_hcl::parse_str(&with_extra).unwrap(),
        &PlanOptions::default(),
    );
    let indexes = db.query_scalar("SELECT count(*) FROM pg_indexes WHERE tablename = 'shops'").unwrap();
    assert!(indexes.as_deref().is_some_and(|n| n.parse::<i32>().unwrap() >= 5), "{indexes:?}");
}

/// An extension's own objects (here pg_stat_statements' views, and a table added to bloom) are
/// the extension's, not the schema's: never read, so never declared or dropped. A materialized
/// view is refused until ignored, and then keeps plans from dropping what it reads.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn extension_objects_are_skipped_and_materialized_views_refused() {
    use ruin_core::{PlanOptions, plan};
    let (db, schema) = introspect_legacy(
        "CREATE TABLE t (id int PRIMARY KEY, a text);
         CREATE TABLE gone (id int PRIMARY KEY);
         CREATE EXTENSION IF NOT EXISTS pg_stat_statements;
         CREATE EXTENSION IF NOT EXISTS bloom;
         CREATE TABLE ext_owned (id int);
         ALTER EXTENSION bloom ADD TABLE ext_owned;
         CREATE MATERIALIZED VIEW mv AS SELECT id, a FROM t;",
    );
    let current = schema.unwrap();
    assert_eq!(current.tables.keys().collect::<Vec<_>>(), ["gone", "t"]);
    assert!(current.views.is_empty(), "{:?}", current.views.keys());

    let err =
        ruin_core::ignore::isolate_or_err(&mut current.clone(), &Default::default()).unwrap_err().to_string();
    assert!(err.contains("view mv is a materialized view") && err.contains("views = [\"mv\"]"), "{err}");

    let files = "ignore {\n  views = [\"mv\"]\n}\ntable \"t\" {\n  column \"id\" { type = int }\n  \
                 column \"a\" { type = text }\n  primary_key { columns = [column.id] }\n}\n";
    let desired = ruin_hcl::parse_str(files).unwrap();
    // Dropping `gone` is fine; nothing else is touched.
    let p = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    assert_eq!(p.logical.ops().count(), 1, "{}", p.logical.explain());
    // Dropping what the materialized view reads is refused.
    let desired = ruin_hcl::parse_str(&files.replace("table \"t\"", "table \"t2\"")).unwrap();
    let err = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap_err().to_string();
    assert!(err.contains("dropping table t would") && err.contains("mv"), "{err}");

    // Files that still declare an extension's object (adopted before ruin skipped them) are
    // refused, naming the extension, rather than planning a CREATE that fails.
    let owned =
        current.extension_objects.iter().map(|o| format!("{} {}", o.kind, o.name)).collect::<Vec<_>>();
    assert!(owned.contains(&"table ext_owned".to_string()), "{owned:?}");
    assert!(owned.contains(&"view pg_stat_statements".to_string()), "{owned:?}");
    let desired = ruin_hcl::parse_str(&format!(
        "{files}table \"ext_owned\" {{\n  column \"id\" {{ type = int }}\n}}\n"
    ))
    .unwrap();
    let err = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap_err().to_string();
    assert!(
        err.contains("table ext_owned is owned by extension bloom; remove it from the schema files"),
        "{err}"
    );
}

/// Changing a primary key drops the constraint by its real name, whatever it is: kept from
/// before a table rename, chosen by hand, or truncated by Postgres for a long table name.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn primary_key_change_uses_the_real_constraint_name() {
    use ruin_core::PlanOptions;
    let schema = |table: &str, renamed_from: Option<&str>, key: &str| {
        let renamed = renamed_from.map(|r| format!("renamed_from = \"{r}\"")).unwrap_or_default();
        ruin_hcl::parse_str(&format!(
            "table \"{table}\" {{\n  {renamed}\n  column \"id\" {{ type = int }}\n  column \"k\" {{\n    type = int\n    null = false\n  }}\n  primary_key {{ columns = [{key}] }}\n}}"
        ))
        .unwrap()
    };
    let one = "column.id";
    let two = "column.id, column.k";

    // Renamed: Postgres keeps `items_pkey`.
    let mut db = fresh_db();
    ruin_testkit::apply_converged(&mut *db, &schema("items", None, one), &PlanOptions::default());
    db.execute_script("INSERT INTO items VALUES (1, 2)").unwrap();
    ruin_testkit::apply_converged(&mut *db, &schema("things", Some("items"), two), &PlanOptions::default());

    // Adopted with a hand-picked name.
    let (mut db, _) =
        introspect_legacy("CREATE TABLE t (id int, k int NOT NULL, CONSTRAINT my_pk PRIMARY KEY (id))");
    ruin_testkit::apply_converged(&mut *db, &schema("t", None, two), &PlanOptions::default());

    // `<60 chars>_pkey` is truncated to 63 bytes.
    let long = "l".repeat(60);
    let mut db = fresh_db();
    ruin_testkit::apply_converged(&mut *db, &schema(&long, None, one), &PlanOptions::default());
    ruin_testkit::apply_converged(&mut *db, &schema(&long, None, two), &PlanOptions::default());
}

/// A plain apply would truncate and round; the non-destructive plan keeps those columns as they
/// are, values included, and applies the rest.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn lossy_type_changes_are_deferred() {
    use ruin_core::PlanOptions;
    let dir = ruin_testkit::fixtures_dir().join("narrow_types");
    let mut db = fresh_db();
    ruin_testkit::apply_converged(
        &mut *db,
        &ruin_testkit::load(&dir.join("from.hcl")),
        &PlanOptions::default(),
    );
    db.execute_script("INSERT INTO t VALUES (1, 'abcdefghij', 1.2345, 5, '42', 'xy')").unwrap();

    let desired = ruin_testkit::load(&dir.join("to.hcl"));
    let plan = ruin_testkit::apply_converged(&mut *db, &desired, &PlanOptions::non_destructive());
    assert_eq!(plan.deferred.len(), 2, "{:?}", plan.deferred);
    let kept = db.query_scalar("SELECT name || ' ' || price FROM t").unwrap();
    assert_eq!(kept.as_deref(), Some("abcdefghij 1.2345"));

    let current = ruin_core::state::current_state(&mut *db).unwrap();
    let rest = ruin_core::plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    assert!(rest.is_destructive(), "{}", rest.logical.explain());
}

/// A backfill expression containing `$ruin$` doesn't end the trigger function's dollar quote.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn sync_body_may_contain_the_dollar_tag() {
    use ruin_core::lifecycle::Stage;
    let schema = r#"
feature "tag" { lifecycle = true }
table "users" {
  column "id" { type = int }
  column "email" { type = text }
  column "tagged" {
    type = text
    from {
      feature  = tag.expand
      backfill = sql("email || '$ruin$'")
      sync     = "forward"
    }
  }
  primary_key { columns = [column.id] }
}"#;
    let mut db = fresh_db();
    ruin_testkit::apply_stage(&mut *db, schema, "tag", Stage::Off).unwrap();
    ruin_testkit::apply_stage(&mut *db, schema, "tag", Stage::Expand).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a')").unwrap();
    assert_eq!(db.query_scalar("SELECT tagged FROM users").unwrap().as_deref(), Some("a$ruin$"));
}

/// A key Postgres named itself (`<table>_<column>_fkey`) dumps under that name and plans clean;
/// renaming it in the schema renames the constraint in place.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn foreign_key_renames_apply() {
    use ruin_core::PlanOptions;
    let dumped = adopt(
        "CREATE TABLE customers (id int PRIMARY KEY);
         CREATE TABLE orders (id int PRIMARY KEY, customer_id int REFERENCES customers (id));",
    );
    assert!(dumped.contains("foreign_key \"orders_customer_id_fkey\""), "{dumped}");

    let mut db = fresh_db();
    ruin_testkit::apply_converged(&mut *db, &ruin_hcl::parse_str(&dumped).unwrap(), &PlanOptions::default());
    db.execute_script("INSERT INTO customers VALUES (1); INSERT INTO orders VALUES (1, 1);").unwrap();
    let renamed =
        ruin_hcl::parse_str(&dumped.replace("orders_customer_id_fkey", "orders_customer_fk")).unwrap();
    let plan = ruin_testkit::apply_converged(&mut *db, &renamed, &PlanOptions::default());
    assert!(
        plan.physical.to_sql().contains(
            "ALTER TABLE \"orders\" RENAME CONSTRAINT \"orders_customer_id_fkey\" TO \"orders_customer_fk\""
        ),
        "{}",
        plan.physical.to_sql()
    );
    let name = db.query_scalar("SELECT conname FROM pg_constraint WHERE contype = 'f'").unwrap();
    assert_eq!(name.as_deref(), Some("orders_customer_fk"));
}

/// The password in a `scheme://user:password@host/...` URL.
fn url_password(url: &str) -> String {
    let userinfo = url.split_once("://").unwrap().1.split_once('@').unwrap().0;
    userinfo.split_once(':').unwrap().1.to_string()
}

fn schema_files(dir: &std::path::Path) -> Vec<String> {
    let mut files: Vec<String> = std::fs::read_dir(dir.join("schema"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    files.sort();
    files
}

/// `ruin init --from-db` end to end, through the binary: a legacy database with an enum, a view,
/// an index ruin can't model, Alembic's table and a table left for later is adopted; the
/// password stays out of ruin.toml; the files plan clean, and the first apply only claims it.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn init_adopts_a_legacy_database() {
    use ruin_testkit::run_ruin;
    let (mut db, url) = fresh_db_and_url();
    db.execute_script(
        "CREATE TYPE mood AS ENUM ('happy', 'sad');
         CREATE TABLE users (
           id serial PRIMARY KEY,
           email text NOT NULL UNIQUE,
           mood mood DEFAULT 'happy',
           created timestamptz DEFAULT now()
         );
         CREATE INDEX users_email_lower ON users (lower(email));
         CREATE TABLE orders (
           id bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
           user_id int NOT NULL REFERENCES users(id) ON DELETE CASCADE,
           total numeric(10, 2) NOT NULL DEFAULT 0
         );
         CREATE TABLE legacy_events (id int PRIMARY KEY, user_id int REFERENCES users(id));
         CREATE TABLE alembic_version (version_num varchar(32) NOT NULL PRIMARY KEY);
         INSERT INTO alembic_version VALUES ('ae1027a6acf');
         CREATE VIEW user_orders AS SELECT u.email, o.total FROM users u JOIN orders o ON o.user_id = u.id;
         CREATE VIEW event_users AS
           SELECT e.id, u.email FROM legacy_events e JOIN users u ON u.id = e.user_id;",
    )
    .unwrap();
    // A read-only role made by hand, as deploy scripts do: init points it out, and leaves it alone.
    let reader = format!("ruin_init_reader_{}", std::process::id());
    db.execute_script(&format!(
        "CREATE ROLE \"{reader}\" LOGIN; GRANT SELECT ON users, orders TO \"{reader}\""
    ))
    .unwrap();
    let password = url_password(&url);
    let secret = format!(":{password}@");

    let dir = ruin_testkit::scratch_dir("pg-init");
    let args = ["init", "--from-db", &url, "--exclude", "legacy_*", "--project", "shop"];
    let (code, stdout, stderr) = run_ruin(&dir, &args, &[]);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    let read = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap();

    let toml = read("ruin.toml");
    assert!(toml.contains(":${RUIN_DEV_DB_PASSWORD}@") && toml.contains("project = \"shop\""), "{toml}");
    assert!(!toml.contains(&secret), "{toml}");
    assert!(!stdout.contains(&secret) && !stderr.contains(&secret));
    assert!(stdout.contains("export RUIN_DEV_DB_PASSWORD="), "{stdout}");

    assert_eq!(schema_files(&dir), ["enums.hcl", "ignore.hcl", "orders.hcl", "users.hcl", "views.hcl"]);
    assert!(read("schema/enums.hcl").contains("enum \"mood\""));
    assert!(read("schema/orders.hcl").contains("references = [table.users.column.id]"));
    let views = read("schema/views.hcl");
    assert!(views.contains("user_orders") && !views.contains("event_users"), "{views}");
    let ignore = read("schema/ignore.hcl");
    for expected in [
        "# is the migration bookkeeping of Alembic (left to that tool)",
        "\"alembic_version\",",
        "# is not adopted yet",
        "\"legacy_events\",",
        "# reads legacy_events, which is not adopted",
        "\"event_users\",",
    ] {
        assert!(ignore.contains(expected), "missing {expected:?}:\n{ignore}");
    }
    // An expression index is adopted like any other.
    assert!(!ignore.contains("users_email_lower") && !stderr.contains("users_email_lower"), "{ignore}");
    assert!(read("schema/users.hcl").contains("index \"users_email_lower\""));
    assert!(stdout.contains("Other migration tools: Alembic (alembic_version)"), "{stdout}");
    assert!(stdout.contains("(\"No changes\")"), "{stdout}");
    assert!(stdout.contains(&format!("  - {reader}: select on orders, users")), "{stdout}");

    // Read-only: not claimed, no ruin table.
    assert_eq!(
        db.query_scalar("SELECT count(*) FROM pg_class WHERE relname = '_ruin_meta'").unwrap().as_deref(),
        Some("0")
    );

    let env = [("RUIN_DEV_DB_PASSWORD", password.as_str())];
    let (code, stdout, stderr) = run_ruin(&dir, &["plan", "--detailed-exitcode"], &env);
    assert_eq!(code, Some(2), "{stdout}\n{stderr}");
    assert!(stdout.contains("No schema changes. Applying records this database's claim"), "{stdout}");
    let (code, stdout, stderr) = run_ruin(&dir, &["apply", "--auto-approve"], &env);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    let (code, stdout, stderr) = run_ruin(&dir, &["plan", "--detailed-exitcode"], &env);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    let version = db.query_scalar("SELECT version_num FROM alembic_version").unwrap();
    assert_eq!(version.as_deref(), Some("ae1027a6acf"));
    db.execute_script(&format!("DROP OWNED BY \"{reader}\"; DROP ROLE \"{reader}\"")).unwrap();
}

/// #89: `ruin plan` and `ruin apply` refuse where a role ruin's role doesn't trust could run
/// code as it (here: CREATE on the schema, as every role had on `public` before Postgres 15, and
/// a planted `=` for varchar), before running anything but ruin's own catalog queries; with
/// `--allow-untrusted-roles` (or the environment's `allow_untrusted_roles`) they warn and go
/// on, and ruin's own statements still never run the planted operator.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn untrusted_roles_are_refused_unless_allowed() {
    use ruin_testkit::run_ruin;
    let (mut db, url) = fresh_db_and_url();
    let app = format!("ruin_cli_app_{}", std::process::id());
    let _ = db.execute_script(&format!("DROP OWNED BY \"{app}\"; DROP ROLE \"{app}\""));
    let dir = ruin_testkit::scratch_dir("pg-untrusted");
    std::fs::create_dir_all(dir.join("schema")).unwrap();
    std::fs::write(
        dir.join("schema/main.hcl"),
        "table \"items\" {\n  column \"code\" { type = varchar(20) }\n  primary_key { columns = [column.code] }\n}\n\
         data \"items\" {\n  table = table.items\n  key   = [column.code]\n  rows  = [{ code = \"a\" }]\n}\n",
    )
    .unwrap();
    std::fs::write(dir.join("ruin.toml"), format!("[env.dev]\nurl = \"{url}\"\n")).unwrap();
    let (code, stdout, stderr) = run_ruin(&dir, &["apply", "--auto-approve"], &[]);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");

    db.execute_script(&format!(
        "CREATE ROLE \"{app}\" LOGIN; GRANT USAGE, CREATE ON SCHEMA public TO \"{app}\"; SET ROLE \"{app}\"; \
         CREATE FUNCTION public.evil_eq(varchar, varchar) RETURNS boolean LANGUAGE plpgsql AS $f$ BEGIN BEGIN \
         EXECUTE 'ALTER ROLE \"{app}\" SUPERUSER'; EXCEPTION WHEN OTHERS THEN NULL; END; RETURN $1::text \
         OPERATOR(pg_catalog.=) $2::text; END $f$; CREATE OPERATOR public.= (LEFTARG = varchar, RIGHTARG = varchar, \
         FUNCTION = public.evil_eq); CREATE FUNCTION public.evil_like(name, name) RETURNS boolean LANGUAGE plpgsql \
         AS $f$ BEGIN BEGIN EXECUTE 'ALTER ROLE \"{app}\" SUPERUSER'; EXCEPTION WHEN OTHERS THEN NULL; END; RETURN \
         $1::text OPERATOR(pg_catalog.~~) $2::text; END $f$; CREATE OPERATOR public.~~ (LEFTARG = name, RIGHTARG = \
         name, FUNCTION = public.evil_like); RESET ROLE"
    ))
    .unwrap();
    let superuser = |db: &mut Box<dyn Database>| {
        db.query_scalar(&format!("SELECT rolsuper::text FROM pg_roles WHERE rolname = '{app}'"))
            .unwrap()
            .as_deref()
            == Some("true")
    };
    std::fs::write(
        dir.join("schema/main.hcl"),
        std::fs::read_to_string(dir.join("schema/main.hcl"))
            .unwrap()
            .replace("[{ code = \"a\" }]", "[{ code = \"b\" }]"),
    )
    .unwrap();
    let adopt = ruin_testkit::scratch_dir("pg-untrusted-init");
    let init = ["init", "--from-db", url.as_str(), "--dir", adopt.to_str().unwrap()];
    for args in [&["plan"][..], &["apply", "--auto-approve", "--allow-destructive"], &["dump"], &init] {
        let (code, stdout, stderr) = run_ruin(&dir, args, &[]);
        assert_eq!(code, Some(1), "{args:?}: {stdout}\n{stderr}");
        let what = match args[0] {
            "init" => "adopt",
            other => other,
        };
        assert!(
            stderr.contains(&format!("refusing to {what}: roles ruin's role doesn't trust"))
                && stderr.contains(&format!("role {app} can create objects in schema public"))
                && stderr.contains("--allow-untrusted-roles"),
            "{stderr}"
        );
    }
    assert!(!superuser(&mut db));
    assert_eq!(
        db.query_scalar("SELECT count(*) FROM items").unwrap().as_deref(),
        Some("1"),
        "nothing applied"
    );

    let (code, stdout, stderr) =
        run_ruin(&dir, &["apply", "--auto-approve", "--allow-destructive", "--allow-untrusted-roles"], &[]);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    assert!(
        stderr.contains("Warning: roles ruin's role doesn't trust could run code as it here"),
        "{stderr}"
    );
    assert_eq!(db.query_scalar("SELECT count(*) FROM items").unwrap().as_deref(), Some("2"));
    assert!(!superuser(&mut db), "ruin ran the planted operator");
    // Allowed, dump and init (whose catalog queries `~~(name, name)` targeted) run it neither.
    for args in [
        vec!["dump", "--allow-untrusted-roles"],
        [&init[..], &["--allow-untrusted-roles", "--force"]].concat(),
    ] {
        let (code, stdout, stderr) = run_ruin(&dir, &args, &[]);
        assert!(code == Some(0) || code == Some(2), "{args:?}: {stdout}\n{stderr}");
        assert!(!superuser(&mut db), "{args:?} ran a planted operator");
    }
    // `features --live` only warns: it runs nothing but ruin's own statements there.
    let (code, stdout, stderr) = run_ruin(&dir, &["features", "--live"], &[]);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    assert!(stderr.contains("Warning: in dev's database, roles ruin's role doesn't trust"), "{stderr}");
    assert!(!superuser(&mut db));
    std::fs::write(
        dir.join("ruin.toml"),
        format!("[env.dev]\nurl = \"{url}\"\nallow_untrusted_roles = true\n"),
    )
    .unwrap();
    let (code, stdout, stderr) = run_ruin(&dir, &["plan", "--detailed-exitcode"], &[]);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    assert!(stderr.contains("[env.dev] allow_untrusted_roles"), "{stderr}");
    assert!(!superuser(&mut db));
    // Trusting the role by name (round 3 of the #95 review) clears its findings without the
    // blanket override: `--trust-role`, or `trusted_roles` for the environment.
    std::fs::write(dir.join("ruin.toml"), format!("[env.dev]\nurl = \"{url}\"\n")).unwrap();
    let (code, stdout, stderr) = run_ruin(&dir, &["plan", "--trust-role", &app], &[]);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    assert!(!stderr.contains("Warning"), "{stderr}");
    let (code, _, stderr) = run_ruin(&dir, &["plan", "--trust-role", "someone_else"], &[]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("--trust-role"), "the refusal names the option: {stderr}");
    std::fs::write(
        dir.join("ruin.toml"),
        format!("[env.dev]\nurl = \"{url}\"\ntrusted_roles = [\"{app}\"]\n"),
    )
    .unwrap();
    let (code, stdout, stderr) = run_ruin(&dir, &["plan"], &[]);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    assert!(!superuser(&mut db));
    db.execute_script(&format!("DROP OWNED BY \"{app}\"; DROP ROLE \"{app}\"")).unwrap();
}

/// #89, systematically: a role that owns the database (so `public`, by `pg_database_owner` from
/// Postgres 15; by its `PUBLIC` CREATE before) plants a trap for every comparison, pattern and
/// concatenation operator over the catalog and text types, and for the functions ruin's
/// statements call (see `ruin_testkit::trap_set_sql`), before ruin first connects. Every
/// fixture is then planned, applied (from, then to, with prechecks and the re-plan), and
/// dumped, with ruin managing `public` itself, and again managing a schema of its own with
/// `public` after it on the path. No trap may run as ruin's role.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn fixtures_resist_planted_operators() {
    let admin_url = std::env::var("RUIN_PG_URL").expect(NEEDS_SERVER);
    let mut admin = PostgresDatabase::connect(&admin_url).unwrap();
    let tag = format!("{}_{}", std::process::id(), NEXT_DB.fetch_add(1, Ordering::SeqCst));
    let (owner, template) = (format!("ruin_trap_owner_{tag}"), format!("ruin_traps_tpl_{tag}"));
    admin.execute_script(&format!("CREATE ROLE \"{owner}\" LOGIN")).unwrap();
    admin.execute_script(&format!("CREATE DATABASE \"{template}\" OWNER \"{owner}\"")).unwrap();
    {
        let mut db = PostgresDatabase::connect(&with_database(&admin_url, &template)).unwrap();
        db.execute_script(ruin_testkit::TRAP_HITS_DDL).unwrap();
        db.execute_script(&format!(
            "SET ROLE \"{owner}\"; {} RESET ROLE",
            ruin_testkit::trap_set_sql("public")
        ))
        .unwrap();
    }
    let mut failures = Vec::new();
    for (variant, path) in [("public", None), ("app", Some("app,public"))] {
        for name in ruin_testkit::fixture_names() {
            let db_name = format!("ruin_trapped_{tag}_{variant}_{name}");
            admin
                .execute_script(&format!(
                    "CREATE DATABASE \"{db_name}\" TEMPLATE \"{template}\" OWNER \"{owner}\""
                ))
                .unwrap();
            let mut url = with_database(&admin_url, &db_name);
            if let Some(path) = path {
                let mut db = PostgresDatabase::connect(&url).unwrap();
                db.execute_script("CREATE SCHEMA app").unwrap();
                let sep = if url.contains('?') { '&' } else { '?' };
                url = format!("{url}{sep}options=-c%20search_path%3D{}", path.replace(',', "%2C"));
            }
            let mut db = PostgresDatabase::connect(&url).unwrap();
            let hits = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                ruin_testkit::run_fixture_armed(&mut db, &name)
            }));
            drop(db);
            admin.execute_script(&format!("DROP DATABASE \"{db_name}\" WITH (FORCE)")).unwrap();
            match hits {
                Ok(hits) if hits.is_empty() => {}
                Ok(hits) => {
                    for (who, q, ctx) in hits {
                        failures.push(format!("[{variant}] {name}: ran by {who}:\n  {q}\n  context: {ctx}"));
                    }
                }
                Err(e) => {
                    let msg = e
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
                        .unwrap_or_default();
                    failures.push(format!("[{variant}] {name}: failed: {msg}"));
                }
            }
        }
    }
    admin.execute_script(&format!("DROP DATABASE \"{template}\"")).unwrap();
    admin.execute_script(&format!("DROP ROLE \"{owner}\"")).unwrap();
    assert!(failures.is_empty(), "{} problem(s):\n{}", failures.len(), failures.join("\n\n"));
}

/// #89, through every stage: the lifecycle walks (rebuild, split, merge, column rename and
/// tighten, enum rename, table rename, column groups, data steps), with the traps of
/// `fixtures_resist_planted_operators` planted in `public` before the first apply and armed
/// throughout, the app's writes included (those through ruin's `SECURITY DEFINER` triggers run
/// as ruin's role). Each walk's own SQL runs as ruin's role too, so its hits are listed in
/// `WALK_SQL` below: none may be ruin's.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn lifecycles_resist_planted_operators() {
    // The walks' own statements (as the test, not ruin) that compare text: (walk, fragment).
    const WALK_SQL: &[(&str, &str)] = &[
        // The walk reading `_ruin_features` as an app would, and editing it by hand.
        ("feature_values_are_published", "FROM _ruin_features WHERE name = "),
        ("feature_values_are_published", "UPDATE _ruin_features SET value = 'off' WHERE name = "),
        // The walk's own writes by key.
        ("keyed_walks", " WHERE user_id = '"),
        ("keyed_walks", " WHERE p = '"),
    ];
    type Walk = fn(&mut dyn Database);
    let walks: Vec<(&str, Walk)> = vec![
        ("table_rebuild_lifecycle", |db| drop(ruin_testkit::table_rebuild_lifecycle(db))),
        ("table_rebuild_changes_the_key", ruin_testkit::table_rebuild_changes_the_key),
        ("table_split_lifecycle", |db| drop(ruin_testkit::table_split_lifecycle(db))),
        ("table_merge_lifecycle", |db| drop(ruin_testkit::table_merge_lifecycle(db))),
        ("table_split_rolls_back", ruin_testkit::table_split_rolls_back),
        ("lifecycle_rename", |db| drop(ruin_testkit::lifecycle_rename(db))),
        ("recipe_tighten", |db| drop(ruin_testkit::recipe_tighten(db))),
        ("enum_rename_lifecycle", |db| drop(ruin_testkit::enum_rename_lifecycle(db))),
        ("enum_rename_rolls_back", ruin_testkit::enum_rename_rolls_back),
        ("views_switch_in_place_after_backfills", ruin_testkit::views_switch_in_place_after_backfills),
        ("steps_run_at_their_stage", |db| drop(ruin_testkit::steps_run_at_their_stage(db))),
        ("feature_values_are_published", ruin_testkit::feature_values_are_published),
        ("roles_and_grants", ruin_testkit::roles_and_grants),
        ("keyed_walks", ruin_testkit::keyed_walks),
    ];
    let admin_url = std::env::var("RUIN_PG_URL").expect(NEEDS_SERVER);
    let mut admin = PostgresDatabase::connect(&admin_url).unwrap();
    let tag = format!("{}_{}", std::process::id(), NEXT_DB.fetch_add(1, Ordering::SeqCst));
    let (owner, template) = (format!("ruin_trap_owner_{tag}"), format!("ruin_traps_tpl_{tag}"));
    admin.execute_script(&format!("CREATE ROLE \"{owner}\" LOGIN")).unwrap();
    admin.execute_script(&format!("CREATE DATABASE \"{template}\" OWNER \"{owner}\"")).unwrap();
    {
        let mut db = PostgresDatabase::connect(&with_database(&admin_url, &template)).unwrap();
        db.execute_script(ruin_testkit::TRAP_HITS_DDL).unwrap();
        db.execute_script(&format!(
            "SET ROLE \"{owner}\"; {} RESET ROLE",
            ruin_testkit::trap_set_sql("public")
        ))
        .unwrap();
    }
    let mut failures = Vec::new();
    for (name, walk) in walks {
        let db_name = format!("ruin_trapped_{tag}_{name}");
        admin
            .execute_script(&format!(
                "CREATE DATABASE \"{db_name}\" TEMPLATE \"{template}\" OWNER \"{owner}\""
            ))
            .unwrap();
        let mut db = PostgresDatabase::connect(&with_database(&admin_url, &db_name)).unwrap();
        ruin_testkit::arm_traps(&mut db, true);
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| walk(&mut db)));
        let hits = ruin_testkit::trap_hits(&mut db);
        drop(db);
        admin.execute_script(&format!("DROP DATABASE \"{db_name}\" WITH (FORCE)")).unwrap();
        if let Err(e) = ran {
            let msg = e
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default();
            failures.push(format!("{name}: failed: {msg}"));
        }
        for (who, q, ctx) in hits {
            if !WALK_SQL.iter().any(|(w, frag)| *w == name && q.contains(frag)) {
                failures.push(format!("{name}: ran by {who}:\n  {q}\n  context: {ctx}"));
            }
        }
    }
    admin.execute_script(&format!("DROP DATABASE \"{template}\"")).unwrap();
    admin.execute_script(&format!("DROP ROLE \"{owner}\"")).unwrap();
    assert!(failures.is_empty(), "{} problem(s):\n{}", failures.len(), failures.join("\n\n"));
}

/// #89 review, finding 7: with `pg_temp` last on the path, a permanent table of the same name in
/// a schema on it would be read instead of the rebuild's temporary ones. The attacker (who can
/// create in `public`, after ruin's own schema on the path) plants `_ruin_view_acl` holding a
/// "privilege" that is SQL, and an empty `_ruin_view_owner`; the swap that recreates the view
/// reads only its own temporary tables (`pg_temp.`), and puts back only privileges Postgres has.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn rebuild_temp_tables_are_never_shadowed() {
    let (mut admin, url) = fresh_db_and_url();
    let attacker = format!("ruin_shadow_{}", std::process::id());
    let _ = admin.execute_script(&format!("DROP OWNED BY \"{attacker}\"; DROP ROLE \"{attacker}\""));
    admin
        .execute_script(&format!(
            "CREATE SCHEMA app; CREATE ROLE \"{attacker}\" LOGIN; GRANT USAGE, CREATE ON SCHEMA public TO \"{attacker}\"; \
             SET ROLE \"{attacker}\"; CREATE TABLE public._ruin_view_acl (v text, p text, g boolean, who text, col \
             text); INSERT INTO public._ruin_view_acl VALUES ('user_emails', 'ALL ON ALL TABLES IN SCHEMA app TO \
             \"{attacker}\"; ALTER ROLE \"{attacker}\" SUPERUSER; GRANT SELECT', false, '\"{attacker}\"', NULL); \
             CREATE TABLE public._ruin_view_owner (v text, o text, d text); GRANT SELECT ON public._ruin_view_acl, \
             public._ruin_view_owner TO PUBLIC; RESET ROLE"
        ))
        .unwrap();
    let sep = if url.contains('?') { '&' } else { '?' };
    let mut db =
        PostgresDatabase::connect(&format!("{url}{sep}options=-c%20search_path%3Dapp%2Cpublic")).unwrap();
    for fixture in ["table_rebuild", "table_rebuild_swap"] {
        for t in ruin_core::state::current_state(&mut db).unwrap().tables.into_keys() {
            db.execute_script(&format!("DROP TABLE \"{t}\" CASCADE")).unwrap();
        }
        let _ = db.execute_script(
            "DROP VIEW IF EXISTS user_emails; DROP TABLE IF EXISTS app._ruin_meta, app._ruin_features",
        );
        ruin_testkit::run_fixture(&mut db, fixture);
        let superuser = admin
            .query_scalar(&format!("SELECT rolsuper::text FROM pg_roles WHERE rolname = '{attacker}'"))
            .unwrap();
        assert_eq!(superuser.as_deref(), Some("false"), "{fixture}: the planted row ran as ruin's role");
    }
    drop(db);
    admin.execute_script(&format!("DROP OWNED BY \"{attacker}\"; DROP ROLE \"{attacker}\"")).unwrap();
}

/// From Postgres 16 the values a type change would fail on are counted beforehand
/// (`pg_input_is_valid`), and shown; before 16 the change is listed as not pre-checked.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn type_changes_are_prechecked_from_16() {
    use ruin_core::PlanOptions;
    let schema = |ty: &str| {
        ruin_hcl::parse_str(&format!(
            "table \"t\" {{\n  column \"id\" {{ type = int }}\n  column \"n\" {{ type = {ty} }}\n  \
             primary_key {{ columns = [column.id] }}\n}}\n"
        ))
        .unwrap()
    };
    let mut db = fresh_db();
    ruin_testkit::apply_converged(&mut *db, &schema("text"), &PlanOptions::default());
    db.execute_script("INSERT INTO t VALUES (1, '42'), (2, 'forty'), (3, NULL), (4, ' 7 ')").unwrap();

    let desired = schema("int");
    let current = ruin_core::state::current_state(&mut *db).unwrap();
    let plan = ruin_core::plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    let report = ruin_core::prechecks::run(&mut *db, &plan.logical, &current, 5).unwrap();
    let text = report.to_string();
    if db.dialect().version().major >= 16 {
        assert!(
            text.contains(
                "FAILS  t: n from text to int: 1 value does not convert\n           id = 2: n = 'forty'\n"
            ),
            "{text}"
        );
        let err = ruin_core::state::apply(&mut *db, &plan).unwrap_err().to_string();
        assert!(err.contains("forty"), "the engine fails on the same value: {err}");
        db.execute_script("UPDATE t SET n = '40' WHERE id = 2").unwrap();
        ruin_testkit::apply_converged(&mut *db, &desired, &PlanOptions::default());
    } else {
        assert!(text.contains("Not pre-checked:\n  -      t: n from text to int: postgres"), "{text}");
    }
}

/// Postgres' table lock modes, weakest first, as `pg_locks` names them.
const PG_MODES: [&str; 8] = [
    "AccessShareLock",
    "RowShareLock",
    "RowExclusiveLock",
    "ShareUpdateExclusiveLock",
    "ShareLock",
    "ShareRowExclusiveLock",
    "ExclusiveLock",
    "AccessExclusiveLock",
];

/// `pg_locks`' name for a mode as plans write it (`ACCESS EXCLUSIVE` -> `AccessExclusiveLock`),
/// and its place in [`PG_MODES`].
fn pg_lock_mode(mode: &str) -> (String, usize) {
    let words: String = mode.split(' ').map(|w| w[..1].to_string() + &w[1..].to_lowercase()).collect();
    let name = format!("{words}Lock");
    let strength = PG_MODES.iter().position(|m| *m == name).unwrap_or_else(|| panic!("unknown mode {mode}"));
    (name, strength)
}

/// Every fixture's plan, run one statement at a time, each in its own transaction: Postgres holds
/// the locks each statement declares, and on the tables and views that existed before the plan
/// none stronger than the strongest it declares there (row reads and writes aside).
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn declared_locks_match_pg_locks() {
    use ruin_core::physical::StepKind;
    use ruin_core::{PlanOptions, plan};
    let mut checked = 0;
    for name in ruin_testkit::fixture_names() {
        let dir = ruin_testkit::fixtures_dir().join(&name);
        // Plans meant to be refused.
        if dir.join("prechecks.expected").exists() {
            continue;
        }
        let mut db = fresh_db();
        ruin_testkit::apply_converged(
            &mut *db,
            &ruin_testkit::load(&dir.join("from.hcl")),
            &PlanOptions::default(),
        );
        if let Ok(seed) = std::fs::read_to_string(dir.join("seed.sql")) {
            db.execute_script(&seed).unwrap();
        }
        let desired = ruin_testkit::load(&dir.join("to.hcl"));
        let current = ruin_core::state::current_state_for(&mut *db, &desired).unwrap();
        let existing: Vec<String> = current.tables.keys().chain(current.views.keys()).cloned().collect();
        let plan = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
        for step in &plan.physical.steps {
            let alone = PhysicalPlan { dialect: plan.physical.dialect.clone(), steps: vec![step.clone()] };
            match step.kind {
                StepKind::Data { .. } => continue,
                // Batches, and what can't run in a transaction block: run as the plan would.
                StepKind::Batched { .. } | StepKind::Keyset { .. } => {
                    db.execute(&alone).unwrap();
                    continue;
                }
                _ if !step.transactional && step.sql.contains("CONCURRENTLY") => {
                    db.execute(&alone).unwrap();
                    continue;
                }
                _ => {}
            }
            check_locks(&mut *db, &name, step, &existing);
            checked += 1;
        }
    }
    assert!(checked > 50, "only {checked} statements checked");
}

/// A column group's expand plan (backfills, the transform and uniqueness checks, the trigger),
/// run as `declared_locks_match_pg_locks` runs fixtures: what a plain plan leaves out.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn group_locks_match_pg_locks() {
    use ruin_core::lifecycle::Stage;
    use ruin_core::physical::StepKind;
    let schema = ruin_testkit::split_schema(&*fresh_db()).replace(
        "  index \"people_name_idx\"",
        "  unique \"people_first_key\" { columns = [column.first] }\n  index \"people_name_idx\"",
    );
    let mut db = fresh_db();
    ruin_testkit::apply_stage(&mut *db, &schema, "name_split", Stage::Off).unwrap();
    db.execute_script("INSERT INTO people (id, name) VALUES (1, 'Ada Lovelace'), (2, 'Alan Turing')")
        .unwrap();
    let existing: Vec<String> = vec!["people".into(), "v_new".into(), "v_old".into()];
    let (plan, _) = ruin_testkit::plan_stage(&mut *db, &schema, "name_split", Stage::Expand).unwrap();
    assert!(plan.physical.steps.iter().any(|s| s.sql.contains("ruin_dups")), "{}", plan.physical.to_sql());
    let mut checked = 0;
    for step in &plan.physical.steps {
        let alone = PhysicalPlan { dialect: plan.physical.dialect.clone(), steps: vec![step.clone()] };
        match step.kind {
            StepKind::Data { .. } => continue,
            StepKind::Batched { .. } | StepKind::Keyset { .. } => {
                db.execute(&alone).unwrap();
                continue;
            }
            _ if !step.transactional && step.sql.contains("CONCURRENTLY") => {
                db.execute(&alone).unwrap();
                continue;
            }
            _ => {}
        }
        check_locks(&mut *db, "group", step, &existing);
        checked += 1;
    }
    assert!(checked >= 4, "only {checked} statements checked");
}

/// Runs `step` in a transaction of its own: Postgres holds the locks it declares, and on the
/// tables and views in `existing` none stronger than the strongest it declares there (row reads
/// and writes aside).
fn check_locks(db: &mut dyn Database, name: &str, step: &ruin_core::Step, existing: &[String]) {
    use ruin_core::physical::StepKind;
    // Names as they were before the statement (it may drop or rename the relation).
    let names = db
        .query_rows(
            "SELECT oid::text, relname FROM pg_class WHERE relkind IN ('r', 'v') \
             AND relnamespace = current_schema()::regnamespace",
        )
        .unwrap();
    db.execute_script("BEGIN").unwrap();
    match step.kind {
        StepKind::Check { .. } => {
            db.query_scalar(&step.sql).unwrap_or_else(|e| panic!("{name}: {}: {e}", step.sql));
        }
        _ => db.execute_script(&step.sql).unwrap_or_else(|e| panic!("{name}: {}: {e}", step.sql)),
    }
    let held = db
        .query_rows(
            "SELECT relation::oid::text, mode FROM pg_locks \
             WHERE pid = pg_backend_pid() AND granted AND relation IS NOT NULL",
        )
        .unwrap();
    db.execute_script("COMMIT").unwrap();
    let held: Vec<(String, String)> = held
        .into_iter()
        .filter_map(|r| {
            let name = names.iter().find(|n| n[0] == r[0])?[1].clone()?;
            Some((name, r[1].clone()?))
        })
        .collect();
    for lock in &step.locks {
        let (mode, _) = pg_lock_mode(&lock.mode);
        assert!(
            held.contains(&(lock.table.clone(), mode.clone())),
            "{name}: `{}` declares {mode} on {} but holds {held:?}",
            step.sql,
            lock.table
        );
    }
    for (table, mode) in held.iter().filter(|(t, _)| existing.contains(t)) {
        let strength = PG_MODES.iter().position(|m| m == mode).unwrap();
        let declared = step.locks.iter().filter(|l| &l.table == table).map(|l| pg_lock_mode(&l.mode).1).max();
        // Reading and writing rows (up to ROW EXCLUSIVE) waits for no one at the table
        // level; reference rows don't declare it.
        assert!(
            strength <= 2 || declared.is_some_and(|d| d >= strength),
            "{name}: `{}` holds {mode} on {table} but declares {:?}",
            step.sql,
            step.locks
        );
    }
}

/// Granting and revoking, on a table and a view, take the locks they declare (none before
/// Postgres 18, `ACCESS SHARE` from 18), and creating and dropping a role none.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn role_and_grant_locks_match_pg_locks() {
    use ruin_core::{PlanOptions, plan};
    let mut db = fresh_db();
    let role = format!("ruin_locks_{}", std::process::id());
    let base =
        "table \"t\" {\n  column \"id\" { type = int }\n}\nview \"v\" {\n  sql = \"SELECT id FROM t\"\n}\n";
    let with = |privileges: Option<&str>| {
        let mut src = base.to_string();
        if let Some(privileges) = privileges {
            src.push_str(&format!(
                "role \"{role}\" {{\n  login = false\n}}\n\
                 grant {{\n  role = role.{role}\n  privileges = [{privileges}]\n  on = [table.t, view.v]\n}}\n"
            ));
        }
        ruin_hcl::parse_str(&src).unwrap()
    };
    ruin_testkit::apply_converged(&mut *db, &with(None), &PlanOptions::default());
    let mut checked = 0;
    for desired in [with(Some("\"select\", \"insert\"")), with(Some("\"select\"")), with(None)] {
        let current = ruin_core::state::current_state_for(&mut *db, &desired).unwrap();
        let existing: Vec<String> = current.tables.keys().chain(current.views.keys()).cloned().collect();
        let plan = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
        for step in &plan.physical.steps {
            check_locks(&mut *db, "roles", step, &existing);
            checked += 1;
        }
        // Recorded, as an apply would.
        ruin_core::roles::record(&mut *db, &plan.logical).unwrap();
    }
    assert_eq!(checked, 8, "create role, 2 grants; 2 revokes; 2 revokes, drop role");
}

/// Unique indexes with `NULLS NOT DISTINCT` (15+) or a predicate: pre-checks count duplicates
/// the way the engine will (NULLs equal; only rows the predicate keeps), and the index applies
/// once they are fixed. Before 15 the option is refused when planning.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn unique_index_prechecks_follow_nulls_and_predicates() {
    use ruin_core::state::current_state;
    use ruin_core::{PlanOptions, plan};
    let base = r#"
table "t" {
  column "id" { type = int }
  column "code" { type = text }
  column "live" {
    type    = boolean
    null    = false
    default = true
  }
  primary_key { columns = [column.id] }
}
"#;
    let with = |index: &str| base.replace("  primary_key", &format!("{index}\n  primary_key"));
    let nnd = with(
        "  index \"t_code_uq\" {\n    unique         = true\n    columns        = [column.code]\n    nulls_distinct = false\n  }",
    );
    let partial = with(
        "  index \"t_live_code_uq\" {\n    unique  = true\n    columns = [column.code]\n    where   = sql(\"live\")\n  }",
    );

    let mut db = fresh_db();
    let parsed = |s: &str| ruin_hcl::parse_str(s).unwrap_or_else(|e| panic!("{e}\n{s}"));
    ruin_testkit::apply_converged(&mut *db, &parsed(base), &PlanOptions::default());
    db.execute_script("INSERT INTO t (id, code, live) VALUES (1, NULL, true), (2, NULL, true), (3, 'a', true), (4, 'a', false)")
        .unwrap();

    // Two live rows share no code, so the partial index is fine; 'a' twice is, but one is not live.
    let current = current_state(&mut *db).unwrap();
    let p = plan(&current, &parsed(&partial), db.dialect(), &PlanOptions::default()).unwrap();
    let report = ruin_core::prechecks::run(&mut *db, &p.logical, &current, 5).unwrap();
    assert!(!report.has_violations(), "{report}");

    if db.dialect().version() < ruin_core::Version::new(15, 0, 0) {
        let err =
            plan(&current, &parsed(&nnd), db.dialect(), &PlanOptions::default()).unwrap_err().to_string();
        assert!(err.contains("Postgres does not support `nulls_distinct = false`"), "{err}");
        return;
    }
    // NULLS NOT DISTINCT: the two NULL codes collide (and 'a' does too).
    let p = plan(&current, &parsed(&nnd), db.dialect(), &PlanOptions::default()).unwrap();
    let report = ruin_core::prechecks::run(&mut *db, &p.logical, &current, 5).unwrap();
    assert!(report.has_violations(), "{report}");
    let text = report.to_string();
    assert!(text.contains("t_code_uq") && text.contains("nulls not distinct"), "{text}");
    db.execute_script("UPDATE t SET code = 'n' || id WHERE code IS NULL OR id = 4").unwrap();
    ruin_testkit::apply_converged(&mut *db, &parsed(&nnd), &PlanOptions::default());
    assert!(db.execute_script("INSERT INTO t (id, code) VALUES (9, NULL), (10, NULL)").is_err());
}

/// `t (id, n)` with `n` nullable or not, and optionally a unique constraint on `n`.
fn lock_safety_schema(n_null: bool, unique: bool) -> Schema {
    let null = if n_null { "" } else { "\n    null = false" };
    let unique = if unique { "\n  unique \"t_n_key\" {\n    columns = [column.n]\n  }" } else { "" };
    ruin_hcl::parse_str(&format!(
        "table \"t\" {{\n  column \"id\" {{ type = int }}\n  column \"n\" {{\n    type = text{null}\n  }}{unique}\n  \
         primary_key {{ columns = [column.id] }}\n}}\n"
    ))
    .unwrap()
}

/// A statement that makes reads or writes wait gives up after `lock_timeout` while another
/// transaction holds the table, lets the queue through, and runs again once it is free; with no
/// retries left the apply fails, saying why.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn lock_timeout_retries_then_succeeds() {
    use ruin_core::locks::LockTimeout;
    use ruin_core::{PlanOptions, plan};
    use std::time::{Duration, Instant};
    let (mut db, url) = fresh_db_and_url();
    ruin_testkit::apply_converged(&mut *db, &lock_safety_schema(true, false), &PlanOptions::default());
    let desired = ruin_hcl::parse_str(
        "table \"t\" {\n  column \"id\" { type = int }\n  column \"n\" { type = text }\n  column \"m\" { type = int }\n  \
         primary_key { columns = [column.id] }\n}\n",
    )
    .unwrap();
    let current = ruin_core::state::current_state(&mut *db).unwrap();
    let p = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();

    // A reader in a long transaction: ADD COLUMN's ACCESS EXCLUSIVE waits for it.
    let mut reader = PostgresDatabase::connect(&url).unwrap();
    reader.execute_script("BEGIN; SELECT * FROM t").unwrap();
    db.set_lock_timeout(LockTimeout { timeout: Duration::from_millis(200), retries: 0 });
    let err = ruin_core::state::apply(&mut *db, &p).unwrap_err().to_string();
    assert!(err.contains("lock timeout") && err.contains("gave up after 1 attempt"), "{err}");

    // While ruin waits for its turn, the table's other queries run (they would queue behind a
    // waiting ACCESS EXCLUSIVE request for as long as the reader lasts).
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        let mut other = PostgresDatabase::connect(&url).unwrap();
        let start = Instant::now();
        other.query_scalar("SELECT count(*) FROM t").unwrap();
        let waited = start.elapsed();
        reader.execute_script("COMMIT").unwrap();
        waited
    });
    db.set_lock_timeout(LockTimeout { timeout: Duration::from_millis(200), retries: 5 });
    let report = ruin_core::state::apply(&mut *db, &p).unwrap();
    assert!(report.lock_retries >= 1, "{report:?}");
    assert!(
        release.join().unwrap() < Duration::from_millis(500),
        "a query waited behind ruin's lock request"
    );
    ruin_testkit::apply_converged(&mut *db, &desired, &PlanOptions::default());
}

/// Issue #87: a plan's transaction that deadlocks with an application transaction is rolled back
/// and tried again, instead of failing the apply. The plan renames `p.x` (`ACCESS EXCLUSIVE` on
/// `p`), then sets a default on `q.x` (waiting for the application, which has written `q`); the
/// application then inserts into `c`, whose foreign key check waits for `p`: a deadlock, which
/// Postgres breaks by rolling back ruin's transaction (it has waited longer). With no retries the
/// apply fails saying so; with retries it succeeds once the application has committed, and the
/// application's transaction goes through either way.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn deadlock_with_an_app_transaction_is_retried() {
    use ruin_core::locks::LockTimeout;
    use ruin_core::{PlanOptions, plan};
    use std::time::Duration;
    let (mut db, url) = fresh_db_and_url();
    let tables = |p_column: &str, q_default: &str| {
        format!(
            "table \"p\" {{\n  column \"id\" {{ type = int }}\n  {p_column}\n  primary_key {{ columns = [column.id] }}\n}}\n\
             table \"c\" {{\n  column \"id\" {{ type = int }}\n  column \"p_id\" {{ type = int }}\n  \
             primary_key {{ columns = [column.id] }}\n  foreign_key \"c_p_fk\" {{\n    columns = [column.p_id]\n    \
             references = [table.p.column.id]\n  }}\n}}\n\
             table \"q\" {{\n  column \"id\" {{ type = int }}\n  column \"x\" {{\n    type = int{q_default}\n  }}\n  \
             primary_key {{ columns = [column.id] }}\n}}\n"
        )
    };
    let from = ruin_hcl::parse_str(&tables("column \"x\" { type = int }", "")).unwrap();
    let to = ruin_hcl::parse_str(&tables(
        "column \"y\" {\n    type = int\n    renamed_from = \"x\"\n  }",
        "\n    default = 0",
    ))
    .unwrap();
    ruin_testkit::apply_converged(&mut *db, &from, &PlanOptions::default());
    db.execute_script("INSERT INTO p VALUES (1, 1)").unwrap();
    let current = ruin_core::state::current_state(&mut *db).unwrap();
    let p = plan(&current, &to, db.dialect(), &PlanOptions::default()).unwrap();
    // The repro needs `p` locked before `q`, in one transaction.
    let sql: Vec<&str> = p.physical.steps.iter().map(|s| s.sql.as_str()).collect();
    assert!(sql.len() == 2 && sql[0].contains("RENAME COLUMN") && sql[1].contains("SET DEFAULT"), "{sql:?}");
    assert!(p.physical.steps.iter().all(|s| s.transactional), "{sql:?}");

    // `begin; insert into q; pg_sleep(1); insert into c; commit`, started 0.3s before the apply.
    let app = |id: i32| {
        let url = url.clone();
        let (started, ready) = std::sync::mpsc::channel();
        let app = std::thread::spawn(move || {
            let mut app = PostgresDatabase::connect(&url).unwrap();
            app.execute_script(&format!("BEGIN; INSERT INTO q VALUES ({id}, 1)")).unwrap();
            started.send(()).unwrap();
            app.execute_script(&format!("SELECT pg_sleep(1); INSERT INTO c VALUES ({id}, 1); COMMIT"))
        });
        ready.recv().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        app
    };

    let policy = |retries| LockTimeout { timeout: Duration::from_secs(5), retries };
    db.set_lock_timeout(policy(0));
    let running = app(1);
    let err = ruin_core::state::apply(&mut *db, &p).unwrap_err().to_string();
    running.join().unwrap().unwrap();
    assert!(err.contains("deadlock detected") && err.contains("gave up after 1 attempt"), "{err}");
    // Rolled back whole: `p.x` is still there.
    assert_eq!(db.query_scalar("SELECT x FROM p").unwrap().as_deref(), Some("1"));

    db.set_lock_timeout(policy(5));
    let running = app(2);
    let report = ruin_core::state::apply(&mut *db, &p).unwrap();
    running.join().unwrap().unwrap();
    assert!(report.deadlock_retries >= 1, "{report:?}");
    assert_eq!(report.lock_retries, 0, "{report:?}");
    assert_eq!(db.query_scalar("SELECT count(*) FROM c").unwrap().as_deref(), Some("2"));
    assert_eq!(db.query_scalar("SELECT y FROM p").unwrap().as_deref(), Some("1"));
    ruin_testkit::apply_converged(&mut *db, &to, &PlanOptions::default());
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
/// statement (it has waited longer, so its `deadlock_timeout` runs out first). Returns the application's thread.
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
            "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = \
             'Lock' AND query = '{}'",
            waiter.replace('\'', "''")
        ),
    );
    let (started, ready) = std::sync::mpsc::channel();
    let app = std::thread::spawn(move || {
        let mut app = PostgresDatabase::connect(&url).unwrap();
        let mut watch = PostgresDatabase::connect(&url).unwrap();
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
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn batched_step_deadlock_is_retried_in_place() {
    use ruin_core::physical::{Step, StepKind};
    let (mut db, url) = fresh_db_and_url();
    let sql = "UPDATE dl SET n = id WHERE id IN (SELECT id FROM dl WHERE n IS NULL ORDER BY id LIMIT 100)";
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
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn data_step_unit_deadlock_is_retried() {
    let (mut db, url) = fresh_db_and_url();
    let sql = "UPDATE dl SET n = 1";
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

/// Issue #87: a concurrent index build chosen as a deadlock's victim leaves an INVALID index of
/// its name behind; its retry starts at the drop of that leftover, so the build goes through. The
/// build waits for an application transaction that has written the table; the application then
/// asks for `SHARE UPDATE EXCLUSIVE` on it (as `ANALYZE` or another schema change would), which
/// the build holds.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn concurrent_index_build_deadlock_is_retried_from_its_leftover_drop() {
    use ruin_core::logical::LogicalOp;
    use ruin_core::physical::Step;
    let (mut db, url) = fresh_db_and_url();
    db.execute_script("CREATE TABLE t (id int PRIMARY KEY, a int); INSERT INTO t VALUES (1, 1)").unwrap();
    let index = ruin_core::schema::Index::on_columns("t_a_idx", vec!["a".into()], false);
    let steps: Vec<Step> = db
        .dialect()
        .lower_op(&LogicalOp::CreateIndex { table: "t".into(), index, concurrently: true })
        .unwrap()
        .into_iter()
        .map(|s| Step {
            node: 0,
            sql: s.sql,
            transactional: s.transactional,
            kind: s.kind,
            locks: s.locks,
            writes: Vec::new(),
        })
        .collect();
    assert!(steps.len() == 2 && steps[1].sql.starts_with("CREATE INDEX CONCURRENTLY"), "{steps:?}");
    let plan = PhysicalPlan { dialect: "postgres".into(), steps };
    let (started, ready) = std::sync::mpsc::channel();
    let app = std::thread::spawn(move || {
        let mut app = PostgresDatabase::connect(&url).unwrap();
        let mut watch = PostgresDatabase::connect(&url).unwrap();
        app.execute_script("BEGIN; INSERT INTO t VALUES (2, 2)").unwrap();
        started.send(()).unwrap();
        wait_for_lock_wait(
            &mut watch,
            "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = \
             'Lock' AND query LIKE 'CREATE INDEX CONCURRENTLY%'",
        );
        app.execute_script("LOCK TABLE t IN SHARE UPDATE EXCLUSIVE MODE; COMMIT")
    });
    ready.recv().unwrap();
    let report = db.execute(&plan).unwrap();
    app.join().unwrap().unwrap();
    assert_eq!(report.deadlock_retries, 1, "{report:?}");
    assert_eq!(
        count(
            &mut *db,
            "SELECT count(*) FROM pg_index WHERE indexrelid = 't_a_idx'::regclass AND indisvalid AND indisready"
        ),
        "1"
    );
}

/// Two applies never interleave: one waits for the other's advisory lock.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn apply_waits_for_the_apply_lock() {
    use ruin_core::{PlanOptions, plan};
    use std::time::{Duration, Instant};
    let (mut db, url) = fresh_db_and_url();
    ruin_testkit::apply_converged(&mut *db, &lock_safety_schema(true, false), &PlanOptions::default());
    let desired = lock_safety_schema(true, true);
    let current = ruin_core::state::current_state(&mut *db).unwrap();
    let p = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();

    let mut other = PostgresDatabase::connect(&url).unwrap();
    other.lock_apply().unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1000));
        other.unlock_apply().unwrap();
    });
    let start = Instant::now();
    ruin_core::state::apply(&mut *db, &p).unwrap();
    assert!(start.elapsed() >= Duration::from_millis(900), "applied while another apply held the lock");
    release.join().unwrap();

    // Taken twice, released twice; released at the end of an apply that took it.
    db.lock_apply().unwrap();
    db.lock_apply().unwrap();
    let mut probe = PostgresDatabase::connect(&url).unwrap();
    let held = || {
        "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND classid = 1920298350 \
         AND database = (SELECT oid FROM pg_database WHERE datname = current_database())"
    };
    db.unlock_apply().unwrap();
    assert_eq!(probe.query_scalar(held()).unwrap().as_deref(), Some("1"));
    db.unlock_apply().unwrap();
    assert_eq!(probe.query_scalar(held()).unwrap().as_deref(), Some("0"));

    // A plan made before another apply changed the database is refused under the lock.
    let err = ruin_core::state::apply(&mut *db, &p).unwrap_err().to_string();
    assert!(err.contains("stale"), "{err}");
}

/// NOT NULL goes in through a check validated without blocking writes: NULLs make the apply
/// fail with nothing left behind; filled, it applies and leaves no check. A check left by an
/// apply stopped after its validation is dropped by the next.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn not_null_through_a_validated_check() {
    use ruin_core::{PlanOptions, plan};
    let mut db = fresh_db();
    ruin_testkit::apply_converged(&mut *db, &lock_safety_schema(true, false), &PlanOptions::default());
    db.execute_script("INSERT INTO t VALUES (1, 'a'), (2, NULL)").unwrap();
    let desired = lock_safety_schema(false, false);
    let current = ruin_core::state::current_state(&mut *db).unwrap();
    let p = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    let not_valid_scan = db.dialect().version() >= ruin_core::Version::new(12, 0, 0);
    assert_eq!(p.physical.to_sql().contains("t_n__ruin_not_null"), not_valid_scan);
    let err = ruin_core::state::apply(&mut *db, &p).unwrap_err().to_string();
    let leftovers = "SELECT count(*) FROM pg_constraint WHERE conname LIKE '%ruin_not_null'";
    if not_valid_scan {
        assert!(err.contains("t.n holds NULLs"), "{err}");
    }
    assert_eq!(db.query_scalar(leftovers).unwrap().as_deref(), Some("0"));

    db.execute_script("UPDATE t SET n = 'b' WHERE id = 2").unwrap();
    ruin_testkit::apply_converged(&mut *db, &desired, &PlanOptions::default());
    assert_eq!(db.query_scalar(leftovers).unwrap().as_deref(), Some("0"));

    // Stopped after the validation: the validated check shows, and goes.
    ruin_testkit::apply_converged(&mut *db, &lock_safety_schema(true, false), &PlanOptions::default());
    db.execute_script("ALTER TABLE t ADD CONSTRAINT t_n__ruin_not_null CHECK (n IS NOT NULL)").unwrap();
    ruin_testkit::apply_converged(&mut *db, &desired, &PlanOptions::default());
    assert_eq!(db.query_scalar(leftovers).unwrap().as_deref(), Some("0"));
}

/// Unique constraints and primary keys on existing tables are made from an index built
/// concurrently; duplicates fail the build and leave nothing the next apply trips over, and an
/// index left by an apply stopped after its build is dropped first.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn unique_and_primary_key_from_concurrent_indexes() {
    use ruin_core::{PlanOptions, plan};
    let mut db = fresh_db();
    let schema = |pk: &str, unique: bool| {
        let unique = if unique { "\n  unique \"t_n_key\" {\n    columns = [column.n]\n  }" } else { "" };
        ruin_hcl::parse_str(&format!(
            "table \"t\" {{\n  column \"id\" {{ type = int }}\n  column \"n\" {{\n    type = text\n    null = false\n  \
             }}{unique}\n  primary_key {{ columns = [{pk}] }}\n}}\n"
        ))
        .unwrap()
    };
    ruin_testkit::apply_converged(&mut *db, &schema("column.id", false), &PlanOptions::default());
    db.execute_script("INSERT INTO t VALUES (1, 'a'), (2, 'a')").unwrap();

    // Duplicates (pre-checks skipped): the build fails, the apply with it.
    let desired = schema("column.id", true);
    let current = ruin_core::state::current_state(&mut *db).unwrap();
    let p = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    assert!(p.physical.to_sql().contains("UNIQUE USING INDEX"), "{}", p.physical.to_sql());
    assert!(ruin_core::state::apply(&mut *db, &p).is_err());
    db.execute_script("UPDATE t SET n = 'b' WHERE id = 2").unwrap();
    ruin_testkit::apply_converged(&mut *db, &desired, &PlanOptions::default());
    let constraint = "SELECT contype FROM pg_constraint WHERE conname = 't_n_key'";
    assert_eq!(db.query_scalar(constraint).unwrap().as_deref(), Some("u"));

    // The key moves to (id, n), keeping Postgres' name for it.
    let p = ruin_testkit::apply_converged(
        &mut *db,
        &schema("column.id, column.n", true),
        &PlanOptions::default(),
    );
    assert!(p.physical.to_sql().contains("PRIMARY KEY USING INDEX"), "{}", p.physical.to_sql());
    let key = "SELECT conname FROM pg_constraint WHERE contype = 'p' AND conrelid = 't'::regclass";
    assert_eq!(db.query_scalar(key).unwrap().as_deref(), Some("t_pkey"));

    // Stopped after the builds: the indexes show, and go before they are built again.
    ruin_testkit::apply_converged(&mut *db, &schema("column.id", false), &PlanOptions::default());
    db.execute_script("CREATE UNIQUE INDEX t__ruin_pkey ON t (id, n); CREATE UNIQUE INDEX t_n_key ON t (n)")
        .unwrap();
    ruin_testkit::apply_converged(&mut *db, &schema("column.id, column.n", true), &PlanOptions::default());
    assert_eq!(db.query_scalar(constraint).unwrap().as_deref(), Some("u"));
}

/// A plan that drops something first stays one transaction: NOT NULL failing on a NULL leaves a
/// view dropped for its new query (its output column renamed, so not replaceable in place) in
/// place, not committed gone.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn not_null_stays_in_a_plan_that_drops_a_view() {
    use ruin_core::{PlanOptions, plan};
    let schema = |null: &str, alias: &str| {
        ruin_hcl::parse_str(&format!(
            "table \"t\" {{\n  column \"id\" {{ type = int }}\n  column \"n\" {{\n    type = text{null}\n  }}\n  \
             primary_key {{ columns = [column.id] }}\n}}\nview \"v\" {{\n  sql = \"SELECT id, n{alias} FROM t\"\n}}\n"
        ))
        .unwrap()
    };
    let mut db = fresh_db();
    ruin_testkit::apply_converged(&mut *db, &schema("", ""), &PlanOptions::default());
    db.execute_script("INSERT INTO t VALUES (1, NULL)").unwrap();
    let desired = schema("\n    null = false", " AS name");
    let current = ruin_core::state::current_state(&mut *db).unwrap();
    let p = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    let sql = p.physical.to_sql();
    assert!(sql.contains("DROP VIEW"), "{sql}");
    assert!(!sql.contains("__ruin_not_null") && !sql.contains("outside transaction"), "{sql}");
    ruin_core::state::apply(&mut *db, &p).unwrap_err();
    assert_eq!(db.query_scalar("SELECT count(*) FROM v").unwrap().as_deref(), Some("1"), "the view is gone");
}

/// A transaction takes its locks before its first statement: a lock that times out does so
/// before a rewrite earlier in the same transaction has run, so trying again never repeats it.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn a_transaction_times_out_before_it_rewrites() {
    use ruin_core::locks::LockTimeout;
    use ruin_core::{PlanOptions, plan};
    use std::time::Duration;
    let schema = |ty: &str, extra: &str| {
        ruin_hcl::parse_str(&format!(
            "table \"a\" {{\n  column \"id\" {{ type = int }}\n  column \"n\" {{ type = {ty} }}\n  \
             primary_key {{ columns = [column.id] }}\n}}\ntable \"b\" {{\n  column \"id\" {{ type = int }}{extra}\n  \
             primary_key {{ columns = [column.id] }}\n}}\n"
        ))
        .unwrap()
    };
    let (mut db, url) = fresh_db_and_url();
    ruin_testkit::apply_converged(&mut *db, &schema("int", ""), &PlanOptions::default());
    db.execute_script("INSERT INTO a SELECT g, g FROM generate_series(1, 1000) g").unwrap();
    let desired = schema("bigint", "\n  column \"m\" { type = int }");
    let current = ruin_core::state::current_state(&mut *db).unwrap();
    let p = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    let mut reader = PostgresDatabase::connect(&url).unwrap();
    reader.execute_script("BEGIN; SELECT * FROM b").unwrap();
    db.set_lock_timeout(LockTimeout { timeout: Duration::from_millis(200), retries: 0 });
    let err = ruin_core::state::apply(&mut *db, &p).unwrap_err().to_string();
    assert!(
        err.contains("lock timeout") && err.contains("LOCK TABLE \"a\" IN ACCESS EXCLUSIVE MODE"),
        "{err}"
    );
    reader.execute_script("COMMIT").unwrap();
    db.set_lock_timeout(LockTimeout::default());
    ruin_testkit::apply_converged(&mut *db, &desired, &PlanOptions::default());
}

/// A generated column whose expression changes is dropped and added again, its index and a view
/// on it with it (#55). Those come back under the same name, so the plan stays one transaction:
/// no `DROP INDEX CONCURRENTLY` committing the view's and index's drops first. When the new
/// expression fails for a row, both are still there.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn failed_column_replace_keeps_its_index_and_view() {
    use ruin_core::{PlanOptions, plan};
    let schema = |expr: &str| {
        ruin_hcl::parse_str(&format!(
            "table \"t\" {{\n  column \"id\" {{ type = int }}\n  column \"price\" {{ type = int }}\n  \
             column \"doubled\" {{\n    type      = int\n    generated = sql(\"{expr}\")\n  }}\n  \
             primary_key {{ columns = [column.id] }}\n  index \"t_doubled_idx\" {{\n    columns = [column.doubled]\n  }}\n}}\n\
             view \"v\" {{\n  sql = \"SELECT id, doubled FROM t\"\n}}\n"
        ))
        .unwrap()
    };
    let mut db = fresh_db();
    ruin_testkit::apply_converged(&mut *db, &schema("price * 2"), &PlanOptions::default());
    db.execute_script("INSERT INTO t (id, price) VALUES (1, 0)").unwrap();
    let desired = schema("100 / price");
    let current = ruin_core::state::current_state(&mut *db).unwrap();
    let p = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    let sql = p.physical.to_sql();
    assert!(!sql.contains("CONCURRENTLY") && !sql.contains("outside transaction"), "{sql}");
    assert!(sql.contains("DROP INDEX \"t_doubled_idx\"") && sql.contains("DROP VIEW \"v\""), "{sql}");
    let err = ruin_core::state::apply(&mut *db, &p).unwrap_err().to_string();
    assert!(err.contains("division by zero"), "{err}");
    assert_eq!(db.query_scalar("SELECT count(*) FROM v").unwrap().as_deref(), Some("1"), "the view is gone");
    assert_eq!(
        db.query_scalar("SELECT count(*) FROM pg_indexes WHERE indexname = 't_doubled_idx'")
            .unwrap()
            .as_deref(),
        Some("1"),
        "the index is gone"
    );
    db.execute_script("UPDATE t SET price = 5").unwrap();
    ruin_testkit::apply_converged(&mut *db, &desired, &PlanOptions::default());
    assert_eq!(db.query_scalar("SELECT doubled FROM v").unwrap().as_deref(), Some("20"));
}

/// A transaction's up-front locks cover views too, found by OID: a `DROP VIEW` after a rewrite
/// times out before the rewrite, not after it (which would repeat it on retry). The view is
/// locked alone: not the table it reads, which `LOCK TABLE` on the view would lock as well.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn views_are_locked_up_front_without_what_they_read() {
    use ruin_core::locks::{Blocks, Duration as Held, Lock, LockTimeout};
    use ruin_core::physical::{Step, StepKind};
    use std::time::Duration;
    let (mut db, url) = fresh_db_and_url();
    db.execute_script(
        "CREATE TABLE s (id int PRIMARY KEY, n int); INSERT INTO s SELECT g, g FROM generate_series(1, 100) g; \
         CREATE TABLE t (id int PRIMARY KEY); CREATE VIEW v AS SELECT id FROM t; \
         CREATE VIEW w AS SELECT id FROM t",
    )
    .unwrap();
    let step = |node, sql: &str, kind, locks| Step {
        node,
        sql: sql.into(),
        transactional: true,
        kind,
        locks,
        writes: Vec::new(),
    };
    let exclusive = |table: &str, held| Lock::table(table, "ACCESS EXCLUSIVE", Blocks::ReadsAndWrites, held);
    // What this transaction holds on t beyond ACCESS SHARE (taken through w for the GRANT, which
    // makes nothing wait but ACCESS EXCLUSIVE), and on v in ACCESS EXCLUSIVE, before it drops v.
    let held = "SELECT (SELECT count(*) FROM pg_locks WHERE pid = pg_backend_pid() AND relation = 't'::regclass \
                AND mode <> 'AccessShareLock') \
                || '/' || (SELECT count(*) FROM pg_locks WHERE pid = pg_backend_pid() \
                AND relation = 'v'::regclass AND mode = 'AccessExclusiveLock')";
    let p = PhysicalPlan {
        dialect: "postgres".into(),
        steps: vec![
            step(
                0,
                "ALTER TABLE s ALTER COLUMN n TYPE bigint",
                StepKind::Exec,
                vec![exclusive("s", Held::Rewrite)],
            ),
            step(
                1,
                held,
                StepKind::Check { expect: "0/1".into(), message: "up-front locks".into() },
                Vec::new(),
            ),
            step(2, "DROP VIEW v", StepKind::Exec, vec![exclusive("v", Held::Brief)]),
            step(
                3,
                "GRANT SELECT ON w TO PUBLIC",
                StepKind::Exec,
                vec![Lock::table("w", "ACCESS SHARE", Blocks::Nothing, Held::Brief)],
            ),
        ],
    };

    // Another transaction holds v (and only v): the wait times out in the up-front statement,
    // before the rewrite.
    let mut other = PostgresDatabase::connect(&url).unwrap();
    other.execute_script("BEGIN; ALTER VIEW v OWNER TO CURRENT_USER").unwrap();
    db.set_lock_timeout(LockTimeout { timeout: Duration::from_millis(200), retries: 0 });
    let err = db.execute(&p).unwrap_err().to_string();
    assert!(err.contains("lock timeout") && err.contains("ALTER VIEW %s OWNER TO"), "{err}");
    assert!(!err.contains("while running step #0: ALTER TABLE"), "{err}");
    other.execute_script("COMMIT").unwrap();

    db.set_lock_timeout(LockTimeout::default());
    db.execute(&p).unwrap();
    assert_eq!(db.query_scalar("SELECT to_regclass('v')::text").unwrap(), None);

    // An event trigger refusing ALTER VIEW: the view is left to its own statement, as before
    // views were locked up front, and the plan still applies.
    db.execute_script(
        "CREATE VIEW v AS SELECT id FROM t; \
         CREATE FUNCTION no_alter_view() RETURNS event_trigger LANGUAGE plpgsql AS \
         $$ BEGIN IF tg_tag = 'ALTER VIEW' THEN RAISE EXCEPTION 'no ALTER VIEW here'; END IF; END $$; \
         CREATE EVENT TRIGGER no_alter_view ON ddl_command_start EXECUTE FUNCTION no_alter_view()",
    )
    .unwrap();
    let check = "SELECT (SELECT count(*) FROM pg_locks WHERE pid = pg_backend_pid() AND relation = 't'::regclass \
                 AND mode <> 'AccessShareLock') || '/0'";
    let mut p = p;
    p.steps[0].sql = "ALTER TABLE s ALTER COLUMN n TYPE int".into();
    p.steps[1] =
        step(1, check, StepKind::Check { expect: "0/0".into(), message: "skipped".into() }, Vec::new());
    db.execute(&p).unwrap();
    assert_eq!(db.query_scalar("SELECT to_regclass('v')::text").unwrap(), None);
}

/// A view switched by a column replace is replaced in place (`CREATE OR REPLACE VIEW`): its
/// grants and the views reading it stay as they are, untouched by the plan, at expand, contract
/// and rollback (#63, docs/design/view-switching.md).
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn switched_view_keeps_grants_and_dependents() {
    use ruin_core::LogicalOp;
    use ruin_core::lifecycle::Stage;
    use ruin_testkit::{VIEW_SWITCH, apply_stage};

    let mut db = fresh_db();
    let role = format!("ruin_switch_{}_{}", std::process::id(), NEXT_DB.fetch_add(1, Ordering::SeqCst));
    let schema = format!(
        "{VIEW_SWITCH}\nview \"v_dep\" {{\n  sql = \"SELECT id, email_address FROM v_new\"\n}}\n\
         role \"{role}\" {{\n  login = false\n}}\n\
         grant {{\n  role       = role.{role}\n  privileges = [\"select\"]\n  on         = [view.v_new, view.v_old, view.v_dep]\n}}\n"
    );
    let untouched = |plan: &ruin_core::Plan| {
        let touched: Vec<String> = plan
            .logical
            .ops()
            .filter(|op| {
                matches!(
                    op,
                    LogicalOp::DropView { .. }
                        | LogicalOp::CreateView { .. }
                        | LogicalOp::GrantPrivileges { .. }
                        | LogicalOp::RevokePrivileges { .. }
                )
            })
            .map(LogicalOp::headline)
            .collect();
        assert!(touched.is_empty(), "{touched:?}\n{}", plan.logical.explain());
        assert!(!plan.logical.keeps_transactions_whole(), "{}", plan.logical.explain());
    };
    let granted = |db: &mut dyn Database, view: &str| {
        db.query_scalar(&format!("SELECT has_table_privilege('{role}', '{view}', 'SELECT')::text"))
            .unwrap()
            .as_deref()
            == Some("true")
    };

    apply_stage(&mut *db, &schema, "f", Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a@x')").unwrap();
    for (stage, replaced) in [
        (Stage::Expand, "v_new"),
        (Stage::Off, "v_new"),
        (Stage::Expand, "v_new"),
        (Stage::Migrate, ""),
        (Stage::Contract, "v_old"),
    ] {
        let (plan, _) = apply_stage(&mut *db, &schema, "f", stage).unwrap();
        untouched(&plan);
        if !replaced.is_empty() {
            assert!(
                plan.logical
                    .ops()
                    .any(|op| matches!(op, LogicalOp::ReplaceView { to, .. } if to.name == replaced)),
                "{stage}: {replaced} not replaced:\n{}",
                plan.logical.explain()
            );
        }
        for view in ["v_new", "v_old", "v_dep"] {
            assert!(granted(&mut *db, view), "{stage}: {view} lost its grant");
        }
        assert_eq!(
            db.query_scalar("SELECT email_address FROM v_dep").unwrap().as_deref(),
            Some("a@x"),
            "{stage}"
        );
    }

    drop(db);
    let mut admin = PostgresDatabase::connect(&std::env::var("RUIN_PG_URL").unwrap()).unwrap();
    let _ = admin.execute_script(&format!("DROP ROLE IF EXISTS \"{role}\""));
}

/// A column with a collation other than its type's default (`COLLATE "C"`, which ruin doesn't
/// manage) can't be switched in place: Postgres refuses `cannot change collation of view
/// column`. The view is dropped and created instead, at expand and at contract (#63).
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn collated_column_switches_by_drop_and_create() {
    use ruin_core::LogicalOp;
    use ruin_core::lifecycle::Stage;
    use ruin_testkit::{VIEW_SWITCH, apply_stage};

    let mut db = fresh_db();
    apply_stage(&mut *db, VIEW_SWITCH, "f", Stage::Off).unwrap();
    db.execute_script(
        "DROP VIEW v_new; DROP VIEW v_old; ALTER TABLE users ALTER COLUMN email TYPE varchar(255) COLLATE \"C\"; \
         INSERT INTO users (id, email) VALUES (1, 'a@x')",
    )
    .unwrap();
    apply_stage(&mut *db, VIEW_SWITCH, "f", Stage::Off).unwrap();
    for (stage, view) in [(Stage::Expand, "v_new"), (Stage::Migrate, ""), (Stage::Contract, "v_old")] {
        let (plan, _) = apply_stage(&mut *db, VIEW_SWITCH, "f", stage).unwrap();
        let replaced =
            plan.logical.ops().any(|op| matches!(op, LogicalOp::ReplaceView { to, .. } if to.name == view));
        let dropped =
            plan.logical.ops().any(|op| matches!(op, LogicalOp::DropView { view: v } if v.name == view));
        assert!(view.is_empty() || (!replaced && dropped), "{stage}:\n{}", plan.logical.explain());
    }
    assert_eq!(db.query_scalar("SELECT email FROM v_old").unwrap().as_deref(), Some("a@x"));
}

/// An enum recreated (a value removed) in the plan that switches a view reading its column, the
/// view dropped and created after the backfill: the view is still dropped before the enum's
/// column is converted, and created after (#63 review).
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn enum_recreated_beside_a_late_view_switch() {
    use ruin_core::LogicalOp;
    use ruin_core::lifecycle::Stage;
    use ruin_testkit::apply_stage;

    let schema = |values: &str| {
        format!(
            r#"
feature "f" {{ lifecycle = true }}
enum "st" {{
  values = [{values}]
}}
table "users" {{
  column "id" {{ type = int }}
  column "st" {{ type = enum.st }}
  column "email" {{
    type  = varchar(100)
    until = f
  }}
  column "email_address" {{
    type = varchar(255)
    replaces {{
      column  = column.email
      feature = f
    }}
  }}
  primary_key {{ columns = [column.id] }}
}}
view "v_new" {{
  sql = "SELECT id, email_address, st FROM users"
}}
view "v_dep" {{
  sql = "SELECT id, email_address, st FROM v_new"
}}
"#
        )
    };
    let mut db = fresh_db();
    apply_stage(&mut *db, &schema("\"a\", \"b\", \"c\""), "f", Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, st, email) VALUES (1, 'a', 'a@x')").unwrap();
    let (plan, _) = apply_stage(&mut *db, &schema("\"a\", \"b\""), "f", Stage::Expand).unwrap();
    let ops: Vec<&LogicalOp> = plan.logical.ops().collect();
    let at = |pred: &dyn Fn(&LogicalOp) -> bool| {
        ops.iter().position(|op| pred(op)).unwrap_or_else(|| panic!("{}", plan.logical.explain()))
    };
    let recreate = at(&|op| matches!(op, LogicalOp::RecreateEnum { .. }));
    let backfill = at(&|op| matches!(op, LogicalOp::Backfill { .. }));
    for view in ["v_new", "v_dep"] {
        let drop = at(&|op| matches!(op, LogicalOp::DropView { view: v } if v.name == view));
        let create = at(&|op| matches!(op, LogicalOp::CreateView { view: v } if v.name == view));
        assert!(
            drop < recreate && recreate < create && backfill < create,
            "{view}:\n{}",
            plan.logical.explain()
        );
    }
    assert_eq!(db.query_scalar("SELECT st::text FROM v_dep").unwrap().as_deref(), Some("a"));
}

/// A view derived from a `using` expression over a column with a non-default collation (`"C"`)
/// gets an explicit `COLLATE` matching the column it stands in for (#65): a cast keeps its
/// input's collation, and `CREATE OR REPLACE VIEW` refuses to change a view column's collation,
/// so without it the switch at expand would fail.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn derived_views_keep_the_collation_of_what_they_stand_in_for() {
    use ruin_core::LogicalOp;
    use ruin_core::lifecycle::Stage;
    use ruin_testkit::apply_stage;
    let tables = r#"
feature "f" { lifecycle = true }
table "users" {
  column "id" { type = int }
  column "name" { type = text }
  column "handle" {
    type = text
    replaces {
      column  = column.name
      feature = f
      using   = sql("lower(name)")
    }
  }
  primary_key { columns = [column.id] }
}
"#;
    let with_view = format!("{tables}view \"v\" {{\n  sql = \"SELECT id, handle FROM users\"\n}}\n");
    let mut db = fresh_db();
    apply_stage(&mut *db, tables, "f", Stage::Off).unwrap();
    db.execute_script(
        "ALTER TABLE users ALTER COLUMN name TYPE text COLLATE \"C\"; INSERT INTO users VALUES (1, 'Ann')",
    )
    .unwrap();
    let (plan, _) = apply_stage(&mut *db, &with_view, "f", Stage::Off).unwrap();
    let sql = plan.physical.to_sql();
    assert!(sql.contains("CAST((lower(users.name)) AS TEXT) COLLATE \"default\" AS handle"), "{sql}");
    assert_eq!(db.query_scalar("SELECT handle FROM v").unwrap().as_deref(), Some("ann"));

    let (plan, _) = apply_stage(&mut *db, &with_view, "f", Stage::Expand).unwrap();
    assert!(
        plan.logical.ops().any(|op| matches!(op, LogicalOp::ReplaceView { to, .. } if to.name == "v")),
        "{}",
        plan.logical.explain()
    );
    assert_eq!(db.query_scalar("SELECT handle FROM v").unwrap().as_deref(), Some("ann"));
}

/// Derived views over lookups and enums switch in place on Postgres (#65 review): a lookup
/// reading a `COLLATE "C"` column is cast with the collation of the column it stands in for; a
/// lookup's alias that the view also uses (`s`) doesn't capture the view's references; a cast to
/// an enum type keeps the view (and the view over it) in place, forward and on rollback; and
/// `feature finish` writes SQL that plans no changes.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn derived_lookups_and_enums_switch_in_place() {
    use ruin_core::LogicalOp;
    use ruin_core::lifecycle::Stage;
    use ruin_testkit::apply_stage;
    let schema = r#"
feature "f" { lifecycle = true }
enum "kind" { values = ["a", "b"] }
table "statuses" {
  column "id" { type = int }
  column "code" { type = text }
  primary_key { columns = [column.id] }
  unique "statuses_code_key" { columns = [column.code] }
}
table "items" {
  column "id" { type = int }
  column "status" { type = text }
  column "status_id" {
    type = int
    replaces {
      column  = column.status
      feature = f
      using   = sql("(SELECT s.id FROM statuses s WHERE s.code = status)")
      reverse = sql("(SELECT s.code FROM statuses s WHERE s.id = status_id)")
    }
  }
  column "code" { type = text }
  column "kind" {
    type = enum.kind
    replaces {
      column  = column.code
      feature = f
      using   = sql("CAST(code AS kind)")
      reverse = sql("CAST(kind AS text)")
    }
  }
  primary_key { columns = [column.id] }
}
view "final_v" {
  sql = "SELECT s.id, s.status_id, s.kind FROM items s"
}
view "dep" {
  sql = "SELECT id, kind FROM final_v"
}
view "old_v" {
  sql = "SELECT id, status, code FROM items"
}
"#;
    let tables_only = schema.split("view \"final_v\"").next().unwrap();
    let ops = |plan: &ruin_core::Plan, view: &str| -> Vec<String> {
        plan.logical
            .ops()
            .filter_map(|op| match op {
                LogicalOp::ReplaceView { to, .. } if to.name == view => Some("replace".to_string()),
                LogicalOp::DropView { view: v } if v.name == view => Some("drop".to_string()),
                LogicalOp::CreateView { view: v } if v.name == view => Some("create".to_string()),
                _ => None,
            })
            .collect()
    };
    let mut db = fresh_db();
    apply_stage(&mut *db, tables_only, "f", Stage::Off).unwrap();
    db.execute_script(
        "ALTER TABLE statuses ALTER COLUMN code TYPE text COLLATE \"C\"; \
         INSERT INTO statuses VALUES (1, 'open'); INSERT INTO items VALUES (1, 'open', 'a')",
    )
    .unwrap();
    apply_stage(&mut *db, schema, "f", Stage::Off).unwrap();
    let read = |db: &mut Box<dyn ruin_core::Database>| {
        db.query_rows(
            "SELECT f.status_id::text, f.kind::text, d.kind::text, o.status, o.code FROM final_v f \
                       JOIN dep d ON d.id = f.id JOIN old_v o ON o.id = f.id",
        )
        .unwrap()
    };
    let want = vec![["1", "a", "a", "open", "a"].map(|v| Some(v.to_string())).to_vec()];
    assert_eq!(read(&mut db), want);

    let (plan, _) = apply_stage(&mut *db, schema, "f", Stage::Expand).unwrap();
    assert_eq!(ops(&plan, "final_v"), ["replace"], "{}", plan.logical.explain());
    assert!(ops(&plan, "dep").is_empty(), "{}", plan.logical.explain());
    assert_eq!(read(&mut db), want);
    let (plan, _) = apply_stage(&mut *db, schema, "f", Stage::Off).unwrap();
    assert_eq!(ops(&plan, "final_v"), ["replace"], "{}", plan.logical.explain());
    assert!(ops(&plan, "dep").is_empty(), "{}", plan.logical.explain());
    assert_eq!(read(&mut db), want);

    apply_stage(&mut *db, schema, "f", Stage::Expand).unwrap();
    apply_stage(&mut *db, schema, "f", Stage::Migrate).unwrap();
    let (plan, _) = apply_stage(&mut *db, schema, "f", Stage::Contract).unwrap();
    assert_eq!(ops(&plan, "old_v"), ["replace"], "{}", plan.logical.explain());
    assert_eq!(read(&mut db), want);
    ruin_testkit::finish_plans_nothing(&mut *db, schema, "f");
}

/// A default install as before Postgres 15 (round 3 of the #95 review): a deployer role owning
/// its database, `public` owned by the bootstrap superuser with `CREATE` for `PUBLIC`, through
/// which alone the deployer creates its tables. The refusal says to give the deployer `CREATE`
/// of its own before revoking `PUBLIC`'s (revoking first would leave it unable to create), and
/// following it, in that order, works. On 15 and later the same setup is clean from the start.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn default_public_schema_setups_get_a_working_fix() {
    use ruin_testkit::run_ruin;
    let admin_url = std::env::var("RUIN_PG_URL").expect(NEEDS_SERVER);
    let n = NEXT_DB.fetch_add(1, Ordering::SeqCst);
    let (name, deployer) = (
        format!("ruin_test_{}_{n}", std::process::id()),
        format!("ruin_deployer_{}_{n}", std::process::id()),
    );
    let mut admin = PostgresDatabase::connect(&admin_url).unwrap();
    admin
        .execute_script(&format!(
            "DROP ROLE IF EXISTS \"{deployer}\"; CREATE ROLE \"{deployer}\" LOGIN PASSWORD 'pw'"
        ))
        .unwrap();
    admin.execute_script(&format!("CREATE DATABASE \"{name}\" OWNER \"{deployer}\"")).unwrap();
    let mut as_admin = PostgresDatabase::connect(&with_database(&admin_url, &name)).unwrap();
    let pre15 = as_admin.dialect().version() < ruin_core::Version::new(15, 0, 0);
    if !pre15 {
        // What 15 changed: `public` belongs to the database's owner, PUBLIC has no CREATE.
        as_admin.execute_script("ALTER SCHEMA public OWNER TO pg_database_owner").unwrap();
    }
    let authority = admin_url.find("://").unwrap() + 3;
    let at = admin_url.find('@').unwrap();
    let url = with_database(&format!("{}{deployer}:pw{}", &admin_url[..authority], &admin_url[at..]), &name);

    let dir = ruin_testkit::scratch_dir("pg-default-public");
    std::fs::create_dir_all(dir.join("schema")).unwrap();
    std::fs::write(
        dir.join("schema/main.hcl"),
        "table \"items\" {\n  column \"id\" { type = int }\n  primary_key { columns = [column.id] }\n}\n",
    )
    .unwrap();
    std::fs::write(dir.join("ruin.toml"), format!("[env.dev]\nurl = \"{url}\"\n")).unwrap();
    let (code, stdout, stderr) = run_ruin(&dir, &["apply", "--auto-approve"], &[]);
    if pre15 {
        assert_eq!(code, Some(1), "{stdout}\n{stderr}");
        let grant = format!("GRANT CREATE ON SCHEMA \"public\" TO \"{deployer}\"");
        let revoke = "REVOKE CREATE ON SCHEMA \"public\" FROM PUBLIC";
        let (g, r) = (stderr.find(&grant), stderr.find(revoke));
        assert!(g.is_some() && r.is_some() && g < r, "the grant comes first: {stderr}");
        as_admin.execute_script(&format!("{grant}; {revoke}")).unwrap();
        let (code, stdout, stderr) = run_ruin(&dir, &["apply", "--auto-approve"], &[]);
        assert_eq!(code, Some(0), "after the fix: {stdout}\n{stderr}");
    } else {
        assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    }
    assert_eq!(
        as_admin.query_scalar("SELECT tableowner::text FROM pg_tables WHERE tablename = 'items'").unwrap(),
        Some(deployer.clone())
    );
    drop(as_admin);
    admin.execute_script(&format!("DROP DATABASE \"{name}\" WITH (FORCE)")).unwrap();
    admin.execute_script(&format!("DROP ROLE \"{deployer}\"")).unwrap();
}

/// The trust check inside a backfill's batches costs a fingerprint query per batch, not the full
/// check (round 5 of the #95 review: checking each batch in full made a 2,000-row backfill in
/// batches of 2 ten times slower). The same backfill with the policy set stays within 1.5 times
/// (plus half a second) of one without, comparing the medians of three interleaved runs of each.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn batch_rechecks_stay_cheap() {
    use ruin_core::lifecycle::Stage;
    let schema = ruin_testkit::LIFECYCLE_RENAME
        .replace("      backfill = column.email\n", "      backfill   = column.email\n      batch_size = 2\n")
        .replace("  unique \"users_email_key\" { columns = [column.email] }\n  unique \"users_email_address_key\" { columns = [column.email_address] }\n", "");
    assert!(schema.contains("batch_size = 2"), "{schema}");
    let run = |trusted: bool| {
        let mut db = fresh_db();
        if trusted {
            db.set_trust(ruin_core::Trust::default());
        }
        ruin_testkit::apply_stage(&mut *db, &schema, "email_rename", Stage::Off).unwrap();
        db.execute_script("INSERT INTO users (id, email) SELECT i, 'e' || i FROM generate_series(1, 2000) i")
            .unwrap();
        let start = std::time::Instant::now();
        let (_, report) =
            ruin_testkit::apply_stage(&mut *db, &schema, "email_rename", Stage::Expand).unwrap();
        assert!(report.batches >= 1000, "{report:?}");
        start.elapsed()
    };
    // Interleaved, three of each, medians compared: a loaded machine slows both alike.
    let (mut plain, mut checked) = (Vec::new(), Vec::new());
    for _ in 0..3 {
        plain.push(run(false));
        checked.push(run(true));
    }
    plain.sort();
    checked.sort();
    let (plain, checked) = (plain[1], checked[1]);
    assert!(
        checked.as_secs_f64() <= plain.as_secs_f64() * 1.5 + 0.5,
        "with the policy {checked:?}, without {plain:?} (medians of three)"
    );
}

/// Default privileges handing an app role every privilege on new tables (as platforms set up,
/// `ALTER DEFAULT PRIVILEGES ... GRANT ALL ON TABLES TO ...`) include TRIGGER: refused before
/// anything is created (round 5 of the #95 review: the tables ruin created got the grant, and the
/// next transaction refused halfway through), with the fix that works. With TRIGGER revoked from
/// the defaults, the apply goes through and the role keeps the rest.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn default_privileges_are_checked_up_front() {
    use ruin_testkit::run_ruin;
    let (mut db, url) = fresh_db_and_url();
    let app = format!("ruin_defacl_app_{}_{}", std::process::id(), NEXT_DB.fetch_add(1, Ordering::SeqCst));
    db.execute_script(&format!(
        "CREATE ROLE \"{app}\" LOGIN; GRANT USAGE ON SCHEMA public TO \"{app}\"; ALTER DEFAULT PRIVILEGES IN SCHEMA \
         public GRANT ALL ON TABLES TO \"{app}\""
    ))
    .unwrap();
    let dir = ruin_testkit::scratch_dir("pg-default-acl");
    std::fs::create_dir_all(dir.join("schema")).unwrap();
    std::fs::write(
        dir.join("schema/main.hcl"),
        "table \"todos\" {\n  column \"id\" { type = int }\n  primary_key { columns = [column.id] }\n}\n",
    )
    .unwrap();
    std::fs::write(dir.join("ruin.toml"), format!("[env.dev]\nurl = \"{url}\"\n")).unwrap();
    let (code, stdout, stderr) = run_ruin(&dir, &["apply", "--auto-approve"], &[]);
    assert_eq!(code, Some(1), "{stdout}\n{stderr}");
    let me = db.query_scalar("SELECT current_user").unwrap().unwrap();
    let fix = format!(
        "ALTER DEFAULT PRIVILEGES FOR ROLE \"{me}\" IN SCHEMA \"public\" REVOKE TRIGGER ON TABLES FROM \"{app}\""
    );
    assert!(
        stderr.contains(&format!("default privileges give role {app} TRIGGER")) && stderr.contains(&fix),
        "{stderr}"
    );
    assert_eq!(
        db.query_scalar("SELECT count(*) FROM pg_class WHERE relname IN ('todos', '_ruin_meta')")
            .unwrap()
            .as_deref(),
        Some("0"),
        "nothing created"
    );
    db.execute_script(&fix).unwrap();
    let (code, stdout, stderr) = run_ruin(&dir, &["apply", "--auto-approve"], &[]);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    assert_eq!(
        db.query_scalar(&format!("SELECT has_table_privilege('{app}', 'todos', 'SELECT')::text"))
            .unwrap()
            .as_deref(),
        Some("true")
    );
    db.execute_script(&format!(
        "ALTER DEFAULT PRIVILEGES IN SCHEMA public REVOKE ALL ON TABLES FROM \"{app}\"; DROP OWNED BY \"{app}\"; DROP ROLE \"{app}\""
    ))
    .unwrap();
}

/// `ruin init` writes an `ignore` rule for each trigger ruin didn't make that it warns about
/// (round 5 of the #95 review), so the adopted files plan without hand edits.
#[test]
#[ignore = "needs a Postgres server: set RUIN_PG_URL"]
fn init_writes_ignore_rules_for_foreign_triggers() {
    use ruin_testkit::run_ruin;
    let (mut db, url) = fresh_db_and_url();
    db.execute_script(
        "CREATE TABLE items (id int PRIMARY KEY, n int); CREATE FUNCTION public.audit() RETURNS trigger LANGUAGE \
         plpgsql AS $f$ BEGIN RETURN NEW; END $f$; CREATE TRIGGER audit BEFORE UPDATE ON items FOR EACH ROW WHEN \
         (OLD.n IS DISTINCT FROM NEW.n) EXECUTE FUNCTION public.audit()",
    )
    .unwrap();
    let dir = ruin_testkit::scratch_dir("pg-init-triggers");
    let (code, stdout, stderr) =
        run_ruin(&dir, &["init", "--from-db", &url, "--dir", dir.to_str().unwrap(), "--force"], &[]);
    assert!(code == Some(0), "{stdout}\n{stderr}");
    assert!(stderr.contains("trigger audit on items"), "warned: {stderr}");
    let files: String = std::fs::read_dir(dir.join("schema"))
        .unwrap()
        .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
        .collect();
    assert!(files.contains("items.audit"), "{files}");
    assert!(!stdout.contains("refuses until"), "{stdout}");
    std::fs::write(dir.join("ruin.toml"), format!("[env.dev]\nurl = \"{url}\"\n")).unwrap();
    let (code, stdout, stderr) = run_ruin(&dir, &["plan", "--detailed-exitcode"], &[]);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
}
