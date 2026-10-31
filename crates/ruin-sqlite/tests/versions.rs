//! The same change planned for different SQLite versions.

use ruin_core::{LogicalOp, PlanOptions, Version, plan};
use ruin_sqlite::SqliteDialect;

const FROM: &str = r#"
table "notes" {
  column "id"     { type = int }
  column "body"   { type = text }
  column "legacy" { type = text }

  primary_key { columns = [column.id] }
}
"#;

const TO: &str = r#"
table "notes" {
  column "id"   { type = int }
  column "body" { type = text }

  primary_key { columns = [column.id] }
}
"#;

fn ops_for(version: Version) -> Vec<LogicalOp> {
    let from = ruin_hcl::parse_str(FROM).unwrap();
    let to = ruin_hcl::parse_str(TO).unwrap();
    let dialect = SqliteDialect::new(version).unwrap();
    let plan = plan(&from, &to, &dialect, &PlanOptions::default()).unwrap();
    plan.logical.nodes.into_iter().map(|n| n.op).collect()
}

#[test]
fn drop_column_is_in_place_from_3_35() {
    assert!(matches!(ops_for(Version::new(3, 45, 0)).as_slice(), [LogicalOp::DropColumn { .. }]));
    assert!(matches!(ops_for(Version::new(3, 34, 1)).as_slice(), [LogicalOp::RebuildTable { .. }]));
}

#[test]
fn indexed_columns_still_need_a_rebuild() {
    let from = FROM
        .replace("primary_key", "index \"notes_legacy_idx\" { columns = [column.legacy] }\n\n  primary_key");
    let from = ruin_hcl::parse_str(&from).unwrap();
    let to = ruin_hcl::parse_str(TO).unwrap();
    let dialect = SqliteDialect::new(Version::new(3, 45, 0)).unwrap();
    let plan = plan(&from, &to, &dialect, &PlanOptions::default()).unwrap();
    assert!(
        plan.logical.ops().any(|op| matches!(op, LogicalOp::RebuildTable { .. })),
        "{}",
        plan.logical.explain()
    );
}

#[test]
fn rejects_versions_below_minimum() {
    let err = SqliteDialect::new(Version::new(3, 22, 0)).unwrap_err();
    assert!(err.to_string().contains("minimum 3.25.0"), "{err}");
}
