//! The apply lock on SQLite: the database's write lock, held while an apply runs, which first
//! checks the database is still as planned.

use std::time::{Duration, Instant};

use ruin_core::state::current_state;
use ruin_core::{Database, PlanOptions, plan};
use ruin_sqlite::SqliteDatabase;
use ruin_testkit::apply_converged;

fn schema(extra: &str) -> ruin_core::Schema {
    ruin_hcl::parse_str(&format!(
        "table \"t\" {{\n  column \"id\" {{ type = int }}{extra}\n  primary_key {{ columns = [column.id] }}\n}}\n"
    ))
    .unwrap()
}

/// A database file of its own, removed afterwards.
struct TempFile(std::path::PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn temp_file(name: &str) -> TempFile {
    TempFile(std::env::temp_dir().join(format!("ruin_apply_lock_{}_{name}.db", std::process::id())))
}

#[test]
fn apply_waits_for_another_writer() {
    let file = temp_file("waits");
    let mut db = SqliteDatabase::open(&file.0).unwrap();
    apply_converged(&mut db, &schema(""), &PlanOptions::default());
    let desired = schema("\n  column \"n\" { type = text }");
    let p = plan(&current_state(&mut db).unwrap(), &desired, db.dialect(), &PlanOptions::default()).unwrap();

    let other = rusqlite::Connection::open(&file.0).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1000));
        other.execute_batch("COMMIT").unwrap();
    });
    let start = Instant::now();
    ruin_core::state::apply(&mut db, &p).unwrap();
    assert!(start.elapsed() >= Duration::from_millis(900), "applied while another connection was writing");
    release.join().unwrap();
    apply_converged(&mut db, &desired, &PlanOptions::default());
}

/// Two applies planned against the same database: the second, made before the first ran, is
/// refused once it holds the lock, and changes nothing.
#[test]
fn a_plan_made_before_another_apply_is_refused() {
    let file = temp_file("stale");
    let mut first = SqliteDatabase::open(&file.0).unwrap();
    apply_converged(&mut first, &schema(""), &PlanOptions::default());
    let mut second = SqliteDatabase::open(&file.0).unwrap();
    let foreign_keys = second.query_scalar("PRAGMA foreign_keys").unwrap();
    let a = schema("\n  column \"a\" { type = text }");
    let b = schema("\n  column \"b\" { type = text }");
    let plan_a =
        plan(&current_state(&mut first).unwrap(), &a, first.dialect(), &PlanOptions::default()).unwrap();
    let plan_b =
        plan(&current_state(&mut second).unwrap(), &b, second.dialect(), &PlanOptions::default()).unwrap();
    ruin_core::state::apply(&mut first, &plan_a).unwrap();
    let err = ruin_core::state::apply(&mut second, &plan_b).unwrap_err().to_string();
    assert!(err.contains("stale"), "{err}");
    let after = current_state(&mut second).unwrap();
    assert!(after.tables["t"].columns.contains_key("a") && !after.tables["t"].columns.contains_key("b"));
    // The lock is released: other connections write again, and foreign key enforcement is as it was.
    second.execute_script("INSERT INTO t (id) VALUES (1)").unwrap();
    assert_eq!(second.query_scalar("PRAGMA foreign_keys").unwrap(), foreign_keys);
}

/// Taken twice, the lock is held until released twice; the apply's own transactions nest in it.
#[test]
fn the_lock_nests() {
    let file = temp_file("nests");
    let mut db = SqliteDatabase::open(&file.0).unwrap();
    db.execute_script("PRAGMA foreign_keys = ON").unwrap();
    db.lock_apply().unwrap();
    db.lock_apply().unwrap();
    apply_converged(&mut db, &schema(""), &PlanOptions::default());
    let other = rusqlite::Connection::open(&file.0).unwrap();
    other.busy_timeout(Duration::from_millis(50)).unwrap();
    db.unlock_apply().unwrap();
    assert!(other.execute_batch("INSERT INTO t (id) VALUES (1)").is_err(), "still held");
    db.unlock_apply().unwrap();
    other.execute_batch("INSERT INTO t (id) VALUES (1)").unwrap();
    assert_eq!(db.query_scalar("PRAGMA foreign_keys").unwrap().as_deref(), Some("1"));
}

/// The write lock (and `foreign_keys = OFF`, which table rebuilds need) covers the schema
/// changes only: data steps run after it, with foreign keys enforced and their actions firing.
#[test]
fn data_steps_run_with_foreign_keys() {
    let file = temp_file("fk");
    let mut db = SqliteDatabase::open(&file.0).unwrap();
    db.execute_script("PRAGMA foreign_keys = ON").unwrap();
    let tables = "table \"p\" {\n  column \"id\" { type = int }\n  primary_key { columns = [column.id] }\n}\n\
                  table \"c\" {\n  column \"id\" { type = int }\n  column \"p_id\" { type = int }\n  \
                  foreign_key \"c_p_fk\" {\n    columns    = [column.p_id]\n    references = [table.p.column.id]\n    \
                  on_delete  = cascade\n  }\n  primary_key { columns = [column.id] }\n}\n";
    apply_converged(&mut db, &ruin_hcl::parse_str(tables).unwrap(), &PlanOptions::default());
    db.execute_script("INSERT INTO p VALUES (1), (2); INSERT INTO c VALUES (1, 1), (2, 2)").unwrap();
    let with_step = |name: &str, sql: &str| {
        ruin_hcl::parse_str(&format!("{tables}step \"{name}\" {{\n  sql = \"{sql}\"\n}}\n")).unwrap()
    };
    let apply = |db: &mut SqliteDatabase, desired: &ruin_core::Schema| {
        let p = plan(&current_state(db).unwrap(), desired, db.dialect(), &PlanOptions::default()).unwrap();
        ruin_core::state::apply(db, &p)
    };
    let err = apply(&mut db, &with_step("orphan", "INSERT INTO c (id, p_id) VALUES (3, 42)")).unwrap_err();
    assert!(err.to_string().contains("FOREIGN KEY"), "{err}");
    assert_eq!(db.query_scalar("SELECT count(*) FROM c").unwrap().as_deref(), Some("2"));
    // ON DELETE CASCADE fires.
    apply(&mut db, &with_step("retire", "DELETE FROM p WHERE id = 1")).unwrap();
    assert_eq!(db.query_scalar("SELECT group_concat(id) FROM c").unwrap().as_deref(), Some("2"));
}

/// A data step that runs ahead of a constraint (`before`) runs outside the write lock too:
/// deleting the duplicates a new unique constraint needs cascades to their children.
#[test]
fn before_steps_run_with_foreign_keys() {
    let file = temp_file("before");
    let mut db = SqliteDatabase::open(&file.0).unwrap();
    db.execute_script("PRAGMA foreign_keys = ON").unwrap();
    let tables = |unique: &str| {
        format!(
            "table \"p\" {{\n  column \"id\" {{ type = int }}\n  column \"code\" {{ type = text }}\n  \
             primary_key {{ columns = [column.id] }}{unique}\n}}\n\
             table \"c\" {{\n  column \"id\" {{ type = int }}\n  column \"p_id\" {{ type = int }}\n  \
             foreign_key \"c_p_fk\" {{\n    columns    = [column.p_id]\n    references = [table.p.column.id]\n    \
             on_delete  = cascade\n  }}\n  primary_key {{ columns = [column.id] }}\n}}\n"
        )
    };
    apply_converged(&mut db, &ruin_hcl::parse_str(&tables("")).unwrap(), &PlanOptions::default());
    db.execute_script("INSERT INTO p VALUES (1, 'a'), (2, 'a'); INSERT INTO c VALUES (1, 1), (2, 2)")
        .unwrap();
    let desired = ruin_hcl::parse_str(&format!(
        "{}step \"dedupe\" {{\n  sql    = \"DELETE FROM p WHERE id = 1\"\n  before = [unique.p_code_key]\n}}\n",
        tables("\n  unique \"p_code_key\" {\n    columns = [column.code]\n  }")
    ))
    .unwrap();
    let p = plan(&current_state(&mut db).unwrap(), &desired, db.dialect(), &PlanOptions::default()).unwrap();
    ruin_core::state::apply(&mut db, &p).unwrap();
    assert_eq!(db.query_scalar("SELECT group_concat(id) FROM c").unwrap().as_deref(), Some("2"));
    assert_eq!(db.query_scalar("PRAGMA foreign_keys").unwrap().as_deref(), Some("1"));
}
