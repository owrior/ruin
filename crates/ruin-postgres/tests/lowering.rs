//! Lowers the shared fixture corpus with the Postgres dialect. No database needed: `from.hcl`
//! stands in for introspected state.

use std::path::Path;

use ruin_core::{PlanOptions, plan};
use ruin_postgres::PostgresDialect;

fn run(name: &str) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures").join(name);
    let mut from = ruin_hcl::parse_path(&ruin_testkit::schema_file(&dir, "from", "postgres")).unwrap();
    let to = ruin_hcl::parse_path(&ruin_testkit::schema_file(&dir, "to", "postgres")).unwrap();
    // `from`'s data blocks stand for the rows already there, as in `ruin diff`.
    ruin_core::data::assume_applied(&mut from, &to).unwrap();
    let dialect = PostgresDialect::default();
    let plan = plan(&from, &to, &dialect, &PlanOptions::default()).unwrap();
    // In full, as `ruin plan -v` shows it: each statement with the locks it takes.
    let explained = plan.explain(ruin_core::Dialect::capabilities(&dialect));
    insta::assert_snapshot!(name, format!("{explained}\n\n{}", plan.physical.to_sql_with_locks()));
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

/// Tables referencing each other: created without the keys closing each cycle, which are added
/// once the tables exist (plainly: the tables are new, so nothing needs `NOT VALID`).
#[test]
fn foreign_key_cycle() {
    run("foreign_key_cycle");
}

/// And dropped: the keys closing each cycle go first.
#[test]
fn drop_foreign_key_cycle() {
    run("drop_foreign_key_cycle");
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
fn enum_value_renamed() {
    run("enum_value_renamed");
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

#[test]
fn narrow_types() {
    run("narrow_types");
}

#[test]
fn precheck_violations() {
    run("precheck_violations");
}

/// Conversions are pre-checked with `pg_input_is_valid` (16+) only where reparsing the value's
/// text is what the cast does.
#[test]
fn cast_prechecks_need_16_and_a_reparsing_cast() {
    use ruin_core::{Dialect, LogicalType as T, Version};
    let at = |major| PostgresDialect::new(Version::new(major, 0, 0)).unwrap();
    assert_eq!(
        at(16).cast_fails("\"n\"", &T::Text, &T::Int { bits: 32 }).as_deref(),
        Some("NOT pg_input_is_valid(CAST(\"n\" AS text), 'integer')")
    );
    assert_eq!(at(15).cast_fails("\"n\"", &T::Text, &T::Int { bits: 32 }), None);
    assert!(at(16).cast_fails("\"n\"", &T::Int { bits: 64 }, &T::Int { bits: 16 }).is_some());
    assert_eq!(at(16).cast_fails("\"n\"", &T::Bool, &T::Int { bits: 32 }), None);
}

#[test]
fn enum_to_other_enum() {
    run("enum_to_other_enum");
}

#[test]
fn identity_on_existing_rows() {
    run("identity_on_existing_rows");
}

#[test]
fn type_and_default_change() {
    run("type_and_default_change");
}

#[test]
fn long_enum_name_value_removed() {
    run("long_enum_name_value_removed");
}

#[test]
fn rename_foreign_key() {
    run("rename_foreign_key");
}

/// Widened checks are swapped in without a hazard: added NOT VALID under a temporary name,
/// validated outside the transaction (without blocking writes), then renamed over the old one.
#[test]
fn check_widen_in_list() {
    run("check_widen_in_list");
}

/// A changed check is replaced the same way, with a may-fail hazard; one reading a retyped
/// column is dropped first and added (NOT VALID, then validated) after.
#[test]
fn check_replace_expression() {
    run("check_replace_expression");
}

/// Foreign keys re-added to an existing table are validated separately too.
#[test]
fn key_change_with_foreign_keys() {
    run("key_change_with_foreign_keys");
}

#[test]
fn data_upsert() {
    run("data_upsert");
}

#[test]
fn data_link_prune() {
    run("data_link_prune");
}

/// `--apply-non-destructive` keeps rows a `prune = true` data block would delete, and says so.
#[test]
fn non_destructive_defers_pruned_rows() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/data_link_prune");
    let mut from = ruin_hcl::parse_path(&ruin_testkit::schema_file(&dir, "from", "postgres")).unwrap();
    let to = ruin_hcl::parse_path(&ruin_testkit::schema_file(&dir, "to", "postgres")).unwrap();
    ruin_core::data::assume_applied(&mut from, &to).unwrap();
    let plan = plan(&from, &to, &PostgresDialect::default(), &PlanOptions::non_destructive()).unwrap();
    assert!(!plan.is_destructive(), "{}", plan.logical.explain());
    let deferred: Vec<String> = plan.deferred.iter().map(ToString::to_string).collect();
    assert_eq!(deferred, ["delete row plan_capabilities[free, export]"]);
    assert_eq!(plan.logical.nodes.len(), 2, "{}", plan.logical.explain());
}

/// `--apply-non-destructive` holds back a type change that would truncate or round values in
/// place, keeping the old type (and its default), and still makes the safe changes.
#[test]
fn non_destructive_defers_lossy_type_changes() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/narrow_types");
    let from = ruin_hcl::parse_path(&ruin_testkit::schema_file(&dir, "from", "postgres")).unwrap();
    let to = ruin_hcl::parse_path(&ruin_testkit::schema_file(&dir, "to", "postgres")).unwrap();
    let plan = plan(&from, &to, &PostgresDialect::default(), &PlanOptions::non_destructive()).unwrap();
    assert!(!plan.is_destructive(), "{}", plan.logical.explain());
    let deferred: Vec<String> = plan.deferred.iter().map(ToString::to_string).collect();
    assert_eq!(
        deferred,
        [
            "change t.name from varchar(20) to varchar(5)",
            "change t.price from decimal(10, 4) to decimal(10, 2)"
        ]
    );
    let changed: Vec<String> = plan
        .logical
        .ops()
        .filter_map(|op| match op {
            ruin_core::LogicalOp::AlterColumn { to, .. } => Some(to.name.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(changed, ["n", "code", "wide"]);
}

/// Roles and privileges in every state (see `ruin_testkit::roles_lowering_case`).
#[test]
fn roles_and_grants() {
    let (current, desired) = ruin_testkit::roles_lowering_case();
    let dialect = PostgresDialect::default();
    let plan = plan(&current, &desired, &dialect, &PlanOptions::default()).unwrap();
    let explained = plan.explain(ruin_core::Dialect::capabilities(&dialect));
    insta::assert_snapshot!(
        "roles_and_grants",
        format!("{explained}\n\n{}", plan.physical.to_sql_with_locks())
    );
}

/// Virtual tables are SQLite's: refused here before planning.
#[test]
fn virtual_tables_are_refused() {
    let schema = ruin_hcl::parse_str(
        r#"
virtual_table "notes" {
  using = "fts5"
  args  = "body"
}
"#,
    )
    .unwrap();
    let err =
        ruin_core::validate::validate_for(&schema, &ruin_postgres::PostgresDialect::default()).unwrap_err();
    assert!(err.to_string().contains("postgres has no virtual tables"), "{err}");
}

/// A generated column replaced under a unique constraint: the unique is dropped and added back
/// under the same name, so the plan keeps its transaction whole (`KeepTransactionsWhole`). It is
/// an in-transaction `ADD CONSTRAINT`, not a concurrent build that would commit on its own and
/// could leave the column without its unique.
#[test]
fn generated_unique_precheck() {
    run("generated_unique_precheck");
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/generated_unique_precheck");
    let from = ruin_hcl::parse_path(&dir.join("from.hcl")).unwrap();
    let to = ruin_hcl::parse_path(&dir.join("to.hcl")).unwrap();
    let plan = plan(&from, &to, &PostgresDialect::default(), &PlanOptions::default()).unwrap();
    let add: Vec<_> = plan
        .physical
        .steps
        .iter()
        .filter(|st| st.sql.contains("ADD CONSTRAINT \"people_handle_key\" UNIQUE"))
        .collect();
    assert_eq!(add.len(), 1, "{}", plan.physical.to_sql());
    assert!(add[0].transactional, "{}", plan.physical.to_sql());
    assert!(!plan.physical.to_sql().contains("CONCURRENTLY"), "{}", plan.physical.to_sql());
}

/// Index builds and drops run concurrently, outside the plan's transaction, only where they
/// commit nothing the plan takes away for a while (#55): a view and an index dropped around a
/// generated column's replace stay in the transaction with it, as does an index redefined (its
/// drop and its build). Elsewhere a new index is built concurrently after everything is back,
/// and an index dropped for good is dropped concurrently before anything is taken away.
#[test]
fn indexes_stay_in_the_transaction_while_something_is_away() {
    let parse = |expr: &str, u_idx: &str| {
        ruin_hcl::parse_str(&format!(
            "table \"t\" {{\n  column \"id\" {{ type = int }}\n  column \"price\" {{ type = int }}\n  \
             column \"doubled\" {{\n    type      = int\n    generated = sql(\"{expr}\")\n  }}\n  \
             primary_key {{ columns = [column.id] }}\n  index \"t_doubled_idx\" {{\n    columns = [column.doubled]\n  }}\n}}\n\
             view \"v\" {{\n  sql = \"SELECT id, doubled FROM t\"\n}}\n\
             table \"u\" {{\n  column \"id\" {{ type = int }}\n  column \"name\" {{ type = text }}\n  \
             primary_key {{ columns = [column.id] }}{u_idx}\n}}\n"
        ))
        .unwrap()
    };
    let index =
        |name: &str, columns: &str| format!("\n  index \"{name}\" {{\n    columns = [{columns}]\n  }}");
    let dialect = PostgresDialect::default();
    let sql = |from, to| plan(&from, &to, &dialect, &PlanOptions::default()).unwrap().physical.to_sql();

    // The generated column replaced, its index and a view with it: one transaction.
    let s = sql(parse("price * 2", ""), parse("price * 3", ""));
    assert!(!s.contains("CONCURRENTLY") && !s.contains("outside transaction"), "{s}");
    assert!(
        s.contains("DROP INDEX \"t_doubled_idx\"") && s.contains("CREATE INDEX \"t_doubled_idx\""),
        "{s}"
    );

    // As well, on another table, an index dropped for good and a new one: those concurrently,
    // the drop before anything is taken away and the build after everything is back.
    let s = sql(
        parse("price * 2", &index("u_old_idx", "column.id, column.name")),
        parse("price * 3", &index("u_name_idx", "column.name")),
    );
    let at = |needle: &str| s.find(needle).unwrap_or_else(|| panic!("{needle} in\n{s}"));
    assert!(at("DROP INDEX CONCURRENTLY \"u_old_idx\"") < at("DROP VIEW \"v\""), "{s}");
    let build = at("CREATE INDEX CONCURRENTLY \"u_name_idx\"");
    assert!(at("CREATE INDEX \"t_doubled_idx\"") < build && at("CREATE VIEW \"v\"") < build, "{s}");
    assert!(at("DROP INDEX \"t_doubled_idx\"") < build, "{s}");

    // An index redefined on its own: dropped and built again in the transaction.
    let s = sql(
        parse("price * 2", &index("u_name_idx", "column.name")),
        parse("price * 2", &index("u_name_idx", "column.name, column.id")),
    );
    assert!(s.contains("DROP INDEX \"u_name_idx\"") && s.contains("CREATE INDEX \"u_name_idx\""), "{s}");
    assert!(!s.contains("CONCURRENTLY"), "{s}");
}
