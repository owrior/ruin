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
    let admin_url = std::env::var("RUIN_PG_URL").expect(NEEDS_SERVER);
    let name = format!("ruin_test_{}_{}", std::process::id(), NEXT_DB.fetch_add(1, Ordering::SeqCst));
    let mut admin = PostgresDatabase::connect(&admin_url).unwrap_or_else(|e| panic!("{e}"));
    admin.execute_script(&format!("CREATE DATABASE \"{name}\"")).unwrap();
    let db = PostgresDatabase::connect(&with_database(&admin_url, &name)).unwrap();
    Box::new(TempDb { db, admin_url, name })
}

ruin_testkit::fixture_tests!(fresh_db(), #[ignore = "needs a Postgres server: set RUIN_PG_URL"]);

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
