//! Convergence tests. Each fixture directory holds:
//!
//! - `from.hcl`: starting schema, applied to a fresh in-memory database
//! - `seed.sql` (optional): rows inserted after `from` is applied
//! - `to.hcl`: target schema
//! - `check.sql` + `check.expected` (optional): query run after migrating, and its expected output
//!
//! For every fixture the plan from `from` to `to` is snapshotted, applied, and then re-planned:
//! a converged database must produce an empty plan.

use std::path::{Path, PathBuf};

use ruin_core::{Database, Plan, PlanOptions, Schema, plan};
use ruin_sqlite::SqliteDatabase;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures").join(name)
}

fn load(path: &Path) -> Schema {
    ruin_hcl::parse_path(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Plans `desired` against the live database, applies it, and asserts convergence.
fn apply(db: &mut SqliteDatabase, desired: &Schema) -> Plan {
    let current = db.introspect().unwrap();
    let plan = plan(&current, desired, db.dialect(), &PlanOptions::default()).unwrap();
    db.execute(&plan.physical).unwrap_or_else(|e| panic!("{e}\n\n{}", plan.physical.to_sql()));

    let after = db.introspect().unwrap();
    let replan = ruin_core::plan(&after, desired, db.dialect(), &PlanOptions::default()).unwrap();
    assert!(
        replan.is_empty(),
        "database did not converge; second plan:\n{}\n\nintrospected:\n{}",
        replan.logical.explain(),
        ruin_hcl::to_hcl(&after)
    );
    plan
}

fn run(name: &str) {
    let dir = fixture(name);
    let mut db = SqliteDatabase::open_in_memory().unwrap();
    db.connection().execute_batch("PRAGMA foreign_keys = ON").unwrap();

    apply(&mut db, &load(&dir.join("from.hcl")));
    if let Ok(seed) = std::fs::read_to_string(dir.join("seed.sql")) {
        db.connection().execute_batch(&seed).unwrap();
    }

    let plan = apply(&mut db, &load(&dir.join("to.hcl")));
    insta::assert_snapshot!(name, format!("{}\n\n{}", plan.logical.explain(), plan.physical.to_sql()));

    if let Ok(check) = std::fs::read_to_string(dir.join("check.sql")) {
        let expected = std::fs::read_to_string(dir.join("check.expected")).unwrap();
        let got: String = db.connection().query_row(&check, [], |r| r.get(0)).unwrap();
        assert_eq!(got.trim(), expected.trim());
    }
}

#[test]
fn create_from_empty() {
    run("create_from_empty");
}

#[test]
fn add_column_in_place() {
    run("add_column_in_place");
}

#[test]
fn rebuild_preserves_rows() {
    run("rebuild_preserves_rows");
}

#[test]
fn drop_tables_in_fk_order() {
    run("drop_tables_in_fk_order");
}

#[test]
fn widen_types() {
    run("widen_types");
}

/// Regression: an index on a new table must wait for that table, even when the table itself
/// waits on another.
#[test]
fn index_on_dependent_table() {
    run("index_on_dependent_table");
}

#[test]
fn stale_plan_is_rejected() {
    let mut db = SqliteDatabase::open_in_memory().unwrap();
    let desired = load(&fixture("create_from_empty/to.hcl"));
    let current = db.introspect().unwrap();
    let plan = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();

    db.connection().execute_batch("CREATE TABLE sneaky (x INTEGER)").unwrap();
    let err = plan.verify_against(&db.introspect().unwrap()).unwrap_err();
    assert!(err.to_string().contains("plan is stale"), "{err}");
}

/// Deferring destructive changes keeps doomed tables and columns, applies everything else, and
/// carries kept columns through a rebuild with their data intact.
#[test]
fn non_destructive_plan_defers_drops() {
    let dir = fixture("rebuild_preserves_rows");
    let mut db = SqliteDatabase::open_in_memory().unwrap();
    apply(&mut db, &load(&dir.join("from.hcl")));
    db.connection().execute_batch(&std::fs::read_to_string(dir.join("seed.sql")).unwrap()).unwrap();
    db.connection().execute_batch("CREATE TABLE scratch (x INTEGER)").unwrap();

    let desired = load(&dir.join("to.hcl"));
    let current = db.introspect().unwrap();
    let plan = plan(&current, &desired, db.dialect(), &PlanOptions::non_destructive()).unwrap();

    assert!(!plan.is_destructive());
    let deferred: Vec<String> = plan.deferred.iter().map(ToString::to_string).collect();
    assert_eq!(deferred, ["drop column posts.legacy", "drop table scratch"]);
    insta::assert_snapshot!(format!("{}\n\n{}", plan.logical.explain(), plan.physical.to_sql()));

    db.execute(&plan.physical).unwrap();
    let legacy: String = db
        .connection()
        .query_row("SELECT group_concat(legacy, ',') FROM (SELECT legacy FROM posts ORDER BY id)", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(legacy, "x,y", "kept column lost its data");

    // Only the deferred drops remain (on SQLite the column drop is itself a rebuild).
    let after = db.introspect().unwrap();
    let rest = ruin_core::plan(&after, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    assert_eq!(rest.logical.nodes.len(), 2, "{}", rest.logical.explain());
    assert!(rest.logical.ops().all(|op| op.hazards().iter().any(|h| h.is_destructive())));
}
