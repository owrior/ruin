//! Lowers the shared fixture corpus with the MySQL dialect. No database needed: `from.hcl`
//! stands in for introspected state.

use std::path::Path;

use ruin_core::{PlanOptions, plan};
use ruin_mysql::MysqlDialect;

fn run(name: &str) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures").join(name);
    let mut from = ruin_hcl::parse_path(&ruin_testkit::schema_file(&dir, "from", "mysql")).unwrap();
    let to = ruin_hcl::parse_path(&ruin_testkit::schema_file(&dir, "to", "mysql")).unwrap();
    // `from`'s data blocks stand for the rows already there, as in `ruin diff`.
    ruin_core::data::assume_applied(&mut from, &to).unwrap();
    let dialect = MysqlDialect::default();
    ruin_core::table_copy::assume_applied(&mut from, &dialect);
    let plan = plan(&from, &to, &dialect, &PlanOptions::default()).unwrap();
    // In full, as `ruin plan -v` shows it: each statement with the locks it takes.
    let explained = plan.explain(ruin_core::Dialect::capabilities(&dialect));
    insta::assert_snapshot!(name, format!("{explained}\n\n{}", plan.physical.to_sql_with_locks()));
}

#[test]
fn every_fixture_lowers() {
    for name in ruin_testkit::fixture_names() {
        run(&name);
    }
}

/// MySQL needs an index whose leading columns are the referenced columns in the same order;
/// Postgres would accept (k2, k1) against unique (k1, k2), MySQL fails at apply.
#[test]
fn foreign_keys_need_a_key_in_their_column_order() {
    let src = r#"
table "b" {
  column "k1" {
    type = int
    null = false
  }
  column "k2" {
    type = varchar(5)
    null = false
  }
  unique "b_k_key" { columns = [column.k1, column.k2] }
}
table "c" {
  column "k1" { type = int }
  column "k2" { type = varchar(5) }
  foreign_key "c_k_fk" {
    columns    = [column.k2, column.k1]
    references = [table.b.column.k2, table.b.column.k1]
  }
}
"#;
    let to = ruin_hcl::parse_str(src).unwrap();
    let err = plan(&Default::default(), &to, &MysqlDialect::default(), &PlanOptions::default()).unwrap_err();
    assert!(err.to_string().contains("foreign key c_k_fk references b(k2, k1)"), "{err}");

    let fixed =
        ruin_hcl::parse_str(&src.replace("[column.k1, column.k2]", "[column.k2, column.k1]")).unwrap();
    plan(&Default::default(), &fixed, &MysqlDialect::default(), &PlanOptions::default()).unwrap();
}

/// MySQL does not fail on a new NOT NULL column without a default: it fills existing rows.
#[test]
fn not_null_columns_without_default_say_what_mysql_fills() {
    let from = ruin_hcl::parse_str("table \"t\" {\n  column \"id\" { type = int }\n}\n").unwrap();
    let to = ruin_hcl::parse_str(
        "table \"t\" {\n  column \"id\" { type = int }\n  column \"n\" {\n    type = int\n    null = false\n  }\n  \
         column \"d\" {\n    type = date\n    null = false\n  }\n}\n",
    )
    .unwrap();
    let plan = plan(&from, &to, &MysqlDialect::default(), &PlanOptions::default()).unwrap();
    let hazards: Vec<String> = plan.hazards().iter().map(ToString::to_string).collect();
    assert_eq!(
        hazards,
        [
            "fills existing rows: t.n is NOT NULL without a default; MySQL sets it to 0 in existing rows",
            "may fail: t.d is NOT NULL without a default; MySQL fills existing rows with the type's zero \
             value (date), which fails for dates and enum values",
        ]
    );
}

/// MySQL refuses to rename a column a check mentions, so a check replaced in the same plan is
/// split back into a drop before the rename and an add after it.
#[test]
fn checks_replaced_around_a_rename_are_dropped_first() {
    let schema = |column: &str, renamed: &str, values: &str| {
        ruin_hcl::parse_str(&format!(
            "table \"t\" {{\n  column \"{column}\" {{\n    type = varchar(10)\n{renamed}  }}\n  \
             check \"t_known\" {{\n    expr = sql(\"{column} IN ({values})\")\n  }}\n}}\n"
        ))
        .unwrap()
    };
    let from = schema("kind", "", "'a'");
    let to = schema("sort", "    renamed_from = \"kind\"\n", "'a', 'b'");
    let plan = plan(&from, &to, &MysqlDialect::default(), &PlanOptions::default()).unwrap();
    let explained = plan.logical.explain();
    assert!(
        explained.starts_with("#0 - drop check t_known on t\n#1 ~ rename column t.kind -> sort"),
        "{explained}"
    );
    assert!(explained.contains("+ add check t_known on t"), "{explained}");
    assert!(!explained.contains("widen check"), "{explained}");
}

#[test]
fn text_columns_cannot_be_indexed() {
    let src = "table \"t\" {\n  column \"body\" { type = text }\n  index \"t_body_idx\" { columns = [column.body] }\n}\n";
    let to = ruin_hcl::parse_str(src).unwrap();
    let err = plan(&Default::default(), &to, &MysqlDialect::default(), &PlanOptions::default()).unwrap_err();
    assert!(err.to_string().contains("MySQL cannot index a text column"), "{err}");
}

/// Roles and privileges in every state (see `ruin_testkit::roles_lowering_case`).
#[test]
fn roles_and_grants() {
    let (current, desired) = ruin_testkit::roles_lowering_case();
    let dialect = MysqlDialect::default();
    let plan = plan(&current, &desired, &dialect, &PlanOptions::default()).unwrap();
    let explained = plan.explain(ruin_core::Dialect::capabilities(&dialect));
    insta::assert_snapshot!(
        "roles_and_grants",
        format!("{explained}\n\n{}", plan.physical.to_sql_with_locks())
    );
}
