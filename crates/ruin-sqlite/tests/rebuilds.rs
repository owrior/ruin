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

/// A type change SQLite makes by rebuilding is pre-checked like one made in place: SQLite itself
/// never refuses a value (a text value copied into an INTEGER column stays text), so values that
/// don't convert must be found before the copy (found by ruin-sim).
#[test]
fn conversions_in_a_rebuild_are_prechecked() {
    use ruin_core::state::current_state;
    let before = r#"
table "codes" {
  column "id" { type = int }
  column "code" { type = text }
  primary_key { columns = [column.id] }
}
"#;
    let after = before.replace("column \"code\" { type = text }", "column \"code\" { type = bigint }");
    let mut db = SqliteDatabase::open_in_memory().unwrap();
    apply_converged(&mut db, &ruin_hcl::parse_str(before).unwrap(), &PlanOptions::default());
    // Integers, as SQLite reads them (spaces, zeros, a sign, an exponent), and what isn't one.
    db.execute_script("INSERT INTO codes VALUES (1, '007'), (2, ' 12 '), (3, '-3'), (4, '1e3'), (5, NULL);")
        .unwrap();
    let desired = ruin_hcl::parse_str(&after).unwrap();
    let current = current_state(&mut db).unwrap();
    let p = ruin_core::plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    assert!(p.logical.explain().contains("rebuild table codes"), "{}", p.logical.explain());
    let report = ruin_core::prechecks::run(&mut db, &p.logical, &current, 5).unwrap();
    assert!(!report.has_violations(), "{report}");

    db.execute_script("INSERT INTO codes VALUES (6, 'v1'), (7, '3.5'), (8, '12abc');").unwrap();
    let report = ruin_core::prechecks::run(&mut db, &p.logical, &current, 5).unwrap();
    let text = report.to_string();
    assert!(text.contains("FAILS  codes: code from text to bigint: 3 values do not convert"), "{text}");
}
