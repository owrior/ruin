//! Table rebuilds keep each row's rowid. An FTS5 external-content index, or the application,
//! may hold rowids; a rebuild that renumbered them would silently point those at other rows
//! (reported from real use: nible).

use ruin_core::{Database, PlanOptions};
use ruin_sqlite::SqliteDatabase;
use ruin_testkit::apply_converged;

type Rows = Vec<Vec<Option<String>>>;

fn rowids(db: &mut SqliteDatabase, table: &str) -> Rows {
    db.query_rows(&format!("SELECT rowid, * FROM {table} ORDER BY rowid")).unwrap()
}

/// Applies `before`, writes rows leaving gaps in the rowids, then applies `after` (which needs a
/// rebuild) and returns the rows before and after, with their rowids, and the rebuild's copy.
fn rebuild(before: &str, after: &str, rows: &str, table: &str) -> (Rows, Rows, String) {
    let mut db = SqliteDatabase::open_in_memory().unwrap();
    apply_converged(&mut db, &ruin_hcl::parse_str(before).unwrap(), &PlanOptions::default());
    db.execute_script(rows).unwrap();
    let was = rowids(&mut db, table);
    let plan = apply_converged(&mut db, &ruin_hcl::parse_str(after).unwrap(), &PlanOptions::default());
    let copy = plan
        .physical
        .steps
        .iter()
        .find(|s| s.sql.starts_with("INSERT INTO"))
        .map(|s| s.sql.clone())
        .expect("the change rebuilds the table");
    (was, rowids(&mut db, table), copy)
}

#[test]
fn rebuilds_keep_rowids_of_tables_keyed_otherwise() {
    let before = r#"
table "foods" {
  column "code" { type = text }
  column "name" { type = text }
  primary_key { columns = [column.code] }
}
"#;
    // A check on an existing table: SQLite rebuilds it.
    let after = before
        .replace("  primary_key", "  check \"name_set\" { expr = sql(\"name IS NOT NULL\") }\n  primary_key");
    let rows = "INSERT INTO foods VALUES ('a', 'apple'), ('b', 'bean'), ('c', 'corn'), ('d', 'date');
                DELETE FROM foods WHERE code IN ('a', 'c');";
    let (was, now, copy) = rebuild(before, &after, rows, "foods");
    assert!(copy.contains("(rowid, "), "{copy}");
    // Rowids 2 and 4, not renumbered to 1 and 2.
    assert_eq!(was[0][0].as_deref(), Some("2"));
    assert_eq!(now, was);
}

#[test]
fn a_key_that_is_the_rowid_carries_it() {
    let before = r#"
table "foods" {
  column "fdc_id" { type = int }
  column "name" { type = text }
  primary_key { columns = [column.fdc_id] }
}
"#;
    let after = before
        .replace("  primary_key", "  check \"name_set\" { expr = sql(\"name IS NOT NULL\") }\n  primary_key");
    let rows = "INSERT INTO foods VALUES (10, 'apple'), (20, 'bean'), (30, 'corn');
                DELETE FROM foods WHERE fdc_id = 20;";
    let (was, now, copy) = rebuild(before, &after, rows, "foods");
    // `int` is declared INTEGER: the key is the rowid, so it isn't copied twice.
    assert!(!copy.contains("rowid"), "{copy}");
    assert_eq!(now, was);
}
