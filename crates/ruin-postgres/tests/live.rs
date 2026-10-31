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

    fn execute(&mut self, plan: &PhysicalPlan) -> Result<()> {
        self.db.execute(plan)
    }

    fn execute_script(&mut self, sql: &str) -> Result<()> {
        self.db.execute_script(sql)
    }

    fn query_scalar(&mut self, sql: &str) -> Result<Option<String>> {
        self.db.query_scalar(sql)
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
