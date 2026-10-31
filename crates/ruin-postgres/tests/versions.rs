//! The same change planned for different Postgres versions.

use ruin_core::{Hazard, PlanOptions, Version, plan};
use ruin_postgres::PostgresDialect;

const FROM: &str = r#"
table "users" {
  column "id" { type = bigint }
}
"#;

const TO: &str = r#"
table "users" {
  column "id" { type = bigint }
  column "karma" {
    type    = int
    null    = false
    default = 0
  }
}
"#;

fn rewrites(major: u32) -> bool {
    let from = ruin_hcl::parse_str(FROM).unwrap();
    let to = ruin_hcl::parse_str(TO).unwrap();
    let dialect = PostgresDialect::new(Version::new(major, 0, 0)).unwrap();
    let plan = plan(&from, &to, &dialect, &PlanOptions::default()).unwrap();
    assert_eq!(plan.dialect_version, Version::new(major, 0, 0));
    plan.hazards().iter().any(|h| matches!(h, Hazard::TableRewrite(_)))
}

#[test]
fn add_column_default_rewrites_only_before_11() {
    assert!(rewrites(10));
    assert!(!rewrites(11));
    assert!(!rewrites(17));
}
