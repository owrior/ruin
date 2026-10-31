//! Lowers the shared fixture corpus with the Postgres dialect. No database needed: `from.hcl`
//! stands in for introspected state.

use std::path::Path;

use ruin_core::{PlanOptions, plan};
use ruin_postgres::PostgresDialect;

fn run(name: &str) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures").join(name);
    let from = ruin_hcl::parse_path(&dir.join("from.hcl")).unwrap();
    let to = ruin_hcl::parse_path(&dir.join("to.hcl")).unwrap();
    let plan = plan(&from, &to, &PostgresDialect::default(), &PlanOptions::default()).unwrap();
    insta::assert_snapshot!(name, format!("{}\n\n{}", plan.logical.explain(), plan.physical.to_sql()));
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
fn expression_default() {
    run("expression_default");
}

#[test]
fn rename_table_and_column() {
    run("rename_table_and_column");
}

#[test]
fn check_constraints() {
    run("check_constraints");
}

#[test]
fn views() {
    run("views");
}

#[test]
fn enums_add_values() {
    run("enums_add_values");
}

#[test]
fn enum_value_removed() {
    run("enum_value_removed");
}

#[test]
fn unique_constraints() {
    run("unique_constraints");
}

#[test]
fn rename_table_with_rebuild() {
    run("rename_table_with_rebuild");
}

#[test]
fn rename_column_with_rebuild() {
    run("rename_column_with_rebuild");
}
