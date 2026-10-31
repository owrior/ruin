//! Lowers the shared fixture corpus with the MySQL dialect. No database needed: `from.hcl`
//! stands in for introspected state.

use std::path::Path;

use ruin_core::{PlanOptions, plan};
use ruin_mysql::MysqlDialect;

fn run(name: &str) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures").join(name);
    let from = ruin_hcl::parse_path(&dir.join("from.hcl")).unwrap();
    let to = ruin_hcl::parse_path(&dir.join("to.hcl")).unwrap();
    let plan = plan(&from, &to, &MysqlDialect::default(), &PlanOptions::default()).unwrap();
    insta::assert_snapshot!(name, format!("{}\n\n{}", plan.logical.explain(), plan.physical.to_sql()));
}

#[test]
fn every_fixture_lowers() {
    for name in ruin_testkit::fixture_names() {
        run(&name);
    }
}

#[test]
fn text_columns_cannot_be_indexed() {
    let src = "table \"t\" {\n  column \"body\" { type = text }\n  index \"t_body_idx\" { columns = [column.body] }\n}\n";
    let to = ruin_hcl::parse_str(src).unwrap();
    let err = plan(&Default::default(), &to, &MysqlDialect::default(), &PlanOptions::default()).unwrap_err();
    assert!(err.to_string().contains("MySQL cannot index a text column"), "{err}");
}
