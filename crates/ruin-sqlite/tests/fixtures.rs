//! Shared fixture corpus against an in-memory SQLite database.

use ruin_core::Database;
use ruin_sqlite::SqliteDatabase;

fn fresh_db() -> Box<dyn Database> {
    let mut db = SqliteDatabase::open_in_memory().unwrap();
    db.execute_script("PRAGMA foreign_keys = ON").unwrap();
    Box::new(db)
}

ruin_testkit::fixture_tests!(fresh_db());
