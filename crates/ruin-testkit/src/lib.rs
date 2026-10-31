//! Shared convergence harness: every dialect runs the same fixture corpus.
//!
//! Each directory in `fixtures/` holds:
//!
//! - `from.hcl`: starting schema, applied to an empty database
//! - `seed.sql` (optional): rows inserted after `from` is applied
//! - `to.hcl`: target schema
//! - `check.sql` + `check.expected` (optional): query run after migrating and its expected
//!   output; `check.<dialect>.sql` overrides `check.sql` where SQL differs
//!
//! For every fixture the plan from `from` to `to` is applied and then re-planned: a converged
//! database must produce an empty plan. Dialect test suites call [`fixture_tests!`].

use std::path::{Path, PathBuf};

use ruin_core::state::{apply, current_state};
use ruin_core::{Database, LogicalOp, Plan, PlanOptions, Schema, plan};

/// Every fixture directory, sorted. [`fixture_tests!`] generates one test per entry and checks
/// this list against the directory, so a new fixture cannot be silently skipped.
pub const FIXTURES: &[&str] = &[
    "add_column_in_place",
    "check_constraints",
    "create_from_empty",
    "drop_tables_in_fk_order",
    "enum_value_removed",
    "enums_add_values",
    "expression_default",
    "index_on_dependent_table",
    "rebuild_preserves_rows",
    "rename_table_and_column",
    "unique_constraints",
    "views",
    "widen_types",
];

pub fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures")
}

pub fn fixture_names() -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(fixtures_dir())
        .expect("fixtures directory")
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

pub fn load(path: &Path) -> Schema {
    ruin_hcl::parse_path(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Plans `desired` against the live database, applies it, and asserts convergence.
pub fn apply_converged(db: &mut dyn Database, desired: &Schema, options: &PlanOptions) -> Plan {
    let current = current_state(db).unwrap();
    let plan = plan(&current, desired, db.dialect(), options).unwrap();
    apply(db, &plan).unwrap_or_else(|e| panic!("{e}\n\n{}", plan.physical.to_sql()));

    let after = current_state(db).unwrap();
    let mut replan = ruin_core::plan(&after, desired, db.dialect(), options).unwrap();
    // A deferred-destructive plan legitimately leaves the deferred work behind.
    replan.deferred.clear();
    assert!(
        replan.is_empty(),
        "database did not converge; second plan:\n{}\n\nintrospected:\n{}",
        replan.logical.explain(),
        ruin_hcl::to_hcl(&after)
    );
    plan
}

fn snapshot(plan: &Plan) -> String {
    format!("{}\n\n{}", plan.logical.explain(), plan.physical.to_sql())
}

/// Runs one fixture and returns its plan as snapshot text.
pub fn run_fixture(db: &mut dyn Database, name: &str) -> String {
    let dir = fixtures_dir().join(name);
    apply_converged(db, &load(&dir.join("from.hcl")), &PlanOptions::default());
    if let Ok(seed) = std::fs::read_to_string(dir.join("seed.sql")) {
        db.execute_script(&seed).unwrap();
    }

    let plan = apply_converged(db, &load(&dir.join("to.hcl")), &PlanOptions::default());

    let dialect_check = dir.join(format!("check.{}.sql", db.dialect().name()));
    let check =
        std::fs::read_to_string(&dialect_check).or_else(|_| std::fs::read_to_string(dir.join("check.sql")));
    if let Ok(check) = check {
        let expected = std::fs::read_to_string(dir.join("check.expected")).unwrap();
        let got = db.query_scalar(&check).unwrap().unwrap_or_default();
        assert_eq!(got.trim(), expected.trim(), "check query for {name}");
    }
    snapshot(&plan)
}

/// Deferring destructive changes keeps doomed tables and columns (with their data) and applies
/// everything else.
pub fn non_destructive_defers_drops(db: &mut dyn Database) -> String {
    let dir = fixtures_dir().join("rebuild_preserves_rows");
    apply_converged(db, &load(&dir.join("from.hcl")), &PlanOptions::default());
    db.execute_script(&std::fs::read_to_string(dir.join("seed.sql")).unwrap()).unwrap();
    db.execute_script("CREATE TABLE scratch (x INTEGER)").unwrap();

    let desired = load(&dir.join("to.hcl"));
    let plan = apply_converged(db, &desired, &PlanOptions::non_destructive());
    assert!(!plan.is_destructive(), "{}", plan.logical.explain());
    let deferred: Vec<String> = plan.deferred.iter().map(ToString::to_string).collect();
    assert_eq!(deferred, ["drop column posts.legacy", "drop table scratch"]);

    let legacy = db.query_scalar("SELECT legacy FROM posts WHERE id = 10").unwrap();
    assert_eq!(legacy.as_deref(), Some("x"), "kept column lost its data");

    // Only the deferred drops remain.
    let after = current_state(db).unwrap();
    let rest = ruin_core::plan(&after, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    assert_eq!(rest.logical.nodes.len(), 2, "{}", rest.logical.explain());
    assert!(rest.is_destructive());
    snapshot(&plan)
}

/// A saved plan is refused once the database changes underneath it.
pub fn stale_plan_is_rejected(db: &mut dyn Database) {
    let desired = load(&fixtures_dir().join("create_from_empty/to.hcl"));
    let current = current_state(db).unwrap();
    let plan = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();

    db.execute_script("CREATE TABLE sneaky (x INTEGER)").unwrap();
    let err = plan.verify_against(&current_state(db).unwrap()).unwrap_err();
    assert!(err.to_string().contains("plan is stale"), "{err}");
}

/// Generated columns are not modelled; reading a schema that has one fails clearly instead of
/// misreading it (Postgres reports the expression as a default; SQLite hides the column).
pub fn generated_columns_are_refused(db: &mut dyn Database) {
    db.execute_script("CREATE TABLE gen (a INTEGER, b INTEGER GENERATED ALWAYS AS (a * 2) STORED)").unwrap();
    let err = current_state(db).unwrap_err().to_string();
    assert!(err.contains("gen.b is a generated column"), "{err}");
}

/// Changes made outside ruin show up in the next plan.
pub fn drift_is_detected(db: &mut dyn Database) {
    let desired = load(&fixtures_dir().join("create_from_empty/to.hcl"));
    apply_converged(db, &desired, &PlanOptions::default());
    db.execute_script("ALTER TABLE posts ADD COLUMN extra INTEGER").unwrap();

    let current = current_state(db).unwrap();
    let plan = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    let drops_extra = plan.logical.ops().any(|op| match op {
        LogicalOp::DropColumn { column, .. } => column.name == "extra",
        LogicalOp::RebuildTable { from, to } => {
            from.columns.contains_key("extra") && !to.columns.contains_key("extra")
        }
        _ => false,
    });
    assert!(drops_extra, "{}", plan.logical.explain());
}

/// Generates the shared test suite for a dialect. `$db` must evaluate to a fresh, empty
/// `Box<dyn Database>` each time; any attributes (e.g. `#[ignore = "..."]`) apply to every
/// database-backed test.
///
/// ```ignore
/// ruin_testkit::fixture_tests!(fresh_db());
/// ```
#[macro_export]
macro_rules! fixture_tests {
    ($db:expr $(, #[$attr:meta])* $(,)?) => {
        $crate::fixture_tests!(@each $db, [$(#[$attr])*],
            add_column_in_place,
            check_constraints,
            create_from_empty,
            drop_tables_in_fk_order,
            enum_value_removed,
            enums_add_values,
            expression_default,
            index_on_dependent_table,
            rebuild_preserves_rows,
            rename_table_and_column,
            unique_constraints,
            views,
            widen_types,
        );

        #[test]
        $(#[$attr])*
        fn non_destructive_plan_defers_drops() {
            let mut db = $db;
            ::insta::assert_snapshot!(
                "non_destructive_plan_defers_drops",
                $crate::non_destructive_defers_drops(&mut *db)
            );
        }

        #[test]
        $(#[$attr])*
        fn stale_plan_is_rejected() {
            let mut db = $db;
            $crate::stale_plan_is_rejected(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn generated_columns_are_refused() {
            let mut db = $db;
            $crate::generated_columns_are_refused(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn drift_is_detected() {
            let mut db = $db;
            $crate::drift_is_detected(&mut *db);
        }

        #[test]
        fn every_fixture_has_a_test() {
            assert_eq!($crate::fixture_names(), $crate::FIXTURES, "update FIXTURES and fixture_tests!");
        }
    };
    (@each $db:expr, $attrs:tt, $($name:ident),* $(,)?) => {
        $( $crate::fixture_tests!(@one $db, $attrs, $name); )*
    };
    (@one $db:expr, [$($attr:tt)*], $name:ident) => {
        #[test]
        $($attr)*
        fn $name() {
            let mut db = $db;
            ::insta::assert_snapshot!(stringify!($name), $crate::run_fixture(&mut *db, stringify!($name)));
        }
    };
}
