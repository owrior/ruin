//! Virtual tables (docs/design/virtual-tables.md), on nible's two FTS5 external-content indexes
//! as its database stores them.

use ruin_core::state::current_state;
use ruin_core::{Database, PlanOptions, plan};
use ruin_sqlite::SqliteDatabase;
use ruin_testkit::apply_converged;

const TABLES: &str = r#"
table "foods" {
  column "fdc_id" { type = int }
  column "name" { type = text }
  column "display_name" { type = text }
  column "display_uk" { type = text }
  column "display_us" { type = text }
  primary_key { columns = [column.fdc_id] }
}
table "search_nodes" {
  column "id" { type = int }
  column "text" { type = text }
  primary_key { columns = [column.id] }
}
"#;

const INDEXES: &str = r#"
virtual_table "foods_fts" {
  using = "fts5"
  args  = "name, display_name, display_uk, display_us, content=foods, content_rowid=fdc_id"
}
virtual_table "search_nodes_fts" {
  using = "fts5"
  args  = "text, tokenize = 'trigram', content = search_nodes, content_rowid = id"
}
"#;

const ROWS: &str = "
INSERT INTO foods VALUES (10, 'apple', 'Apple', 'Apple', 'Apple'), (20, 'bean', 'Bean', NULL, NULL),
                         (30, 'courgette', 'Courgette', 'Courgette', 'Zucchini');
INSERT INTO search_nodes VALUES (1, 'apple pie'), (2, 'baked beans');
";

fn schema(text: &str) -> ruin_core::Schema {
    ruin_hcl::parse_str(text).unwrap()
}

fn matches(db: &mut SqliteDatabase, index: &str, query: &str) -> Vec<String> {
    db.query_rows(&format!("SELECT rowid FROM {index} WHERE {index} MATCH '{query}' ORDER BY rowid"))
        .unwrap()
        .into_iter()
        .map(|r| r[0].clone().unwrap())
        .collect()
}

/// A database made by hand, as nible's build makes it: its indexes read back as virtual tables
/// (the comment inside one's stored definition included), shadow tables nowhere, and a dump
/// that plans no changes.
#[test]
fn hand_made_indexes_are_adopted() {
    let mut db = SqliteDatabase::open_in_memory().unwrap();
    apply_converged(&mut db, &schema(TABLES), &PlanOptions::default());
    db.execute_script(
        "CREATE VIRTUAL TABLE foods_fts USING fts5(
            name, display_name, display_uk, display_us,
            content=foods, content_rowid=fdc_id);
         CREATE VIRTUAL TABLE search_nodes_fts USING fts5(
            text,
            tokenize = 'trigram',         -- case-insensitive (default)
            content = search_nodes, content_rowid = id);",
    )
    .unwrap();
    let current = current_state(&mut db).unwrap();
    assert_eq!(current.virtual_tables.keys().collect::<Vec<_>>(), ["foods_fts", "search_nodes_fts"]);
    assert_eq!(current.tables.keys().collect::<Vec<_>>(), ["foods", "search_nodes"], "no shadow tables");
    assert!(current.unmanaged.is_empty(), "{:?}", current.unmanaged);

    let dumped = ruin_hcl::to_hcl(&current);
    assert!(dumped.contains("virtual_table \"search_nodes_fts\""), "{dumped}");
    let p = plan(&current, &schema(&dumped), db.dialect(), &PlanOptions::default()).unwrap();
    assert!(p.is_empty(), "{}", p.logical.explain());
    // And from the hand-written declarations, spaced differently.
    let p = plan(&current, &schema(&format!("{TABLES}{INDEXES}")), db.dialect(), &PlanOptions::default())
        .unwrap();
    assert!(p.is_empty(), "{}", p.logical.explain());
}

/// Created from the schema files, an external-content index is filled from its table; a rebuild
/// of that table keeps it pointing at the right rows.
#[test]
fn created_indexes_are_filled_and_survive_rebuilds() {
    let mut db = SqliteDatabase::open_in_memory().unwrap();
    apply_converged(&mut db, &schema(TABLES), &PlanOptions::default());
    db.execute_script(ROWS).unwrap();
    let p = apply_converged(&mut db, &schema(&format!("{TABLES}{INDEXES}")), &PlanOptions::default());
    assert!(p.physical.to_sql().contains("INSERT INTO \"foods_fts\"(\"foods_fts\") VALUES('rebuild')"));
    assert_eq!(matches(&mut db, "foods_fts", "zucchini"), ["30"]);
    assert_eq!(matches(&mut db, "search_nodes_fts", "bean"), ["2"]);

    // A check on foods: SQLite rebuilds it.
    let checked = TABLES.replace(
        "  primary_key { columns = [column.fdc_id] }",
        "  primary_key { columns = [column.fdc_id] }\n  check \"named\" { expr = sql(\"name IS NOT NULL\") }",
    );
    let p = apply_converged(&mut db, &schema(&format!("{checked}{INDEXES}")), &PlanOptions::default());
    assert!(p.logical.explain().contains("rebuild table foods"), "{}", p.logical.explain());
    assert_eq!(matches(&mut db, "foods_fts", "zucchini"), ["30"]);
    let row = db.query_rows("SELECT name FROM foods WHERE fdc_id = 30").unwrap();
    assert_eq!(row[0][0].as_deref(), Some("courgette"));
}

/// Changing a definition drops and creates the table: no data loss for an external-content
/// index (rebuilt from its table), data loss for one that holds its own rows.
#[test]
fn replacing_loses_data_only_where_the_table_holds_it() {
    let mut db = SqliteDatabase::open_in_memory().unwrap();
    apply_converged(&mut db, &schema(&format!("{TABLES}{INDEXES}")), &PlanOptions::default());
    db.execute_script(ROWS).unwrap();
    db.execute_script("INSERT INTO search_nodes_fts(search_nodes_fts) VALUES('rebuild')").unwrap();

    let porter = INDEXES.replace("tokenize = 'trigram'", "tokenize = 'porter'");
    let p = apply_converged(&mut db, &schema(&format!("{TABLES}{porter}")), &PlanOptions::default());
    assert!(!p.is_destructive(), "{}", p.logical.explain());
    assert!(p.logical.explain().contains("1 to replace"), "{}", p.logical.explain());
    assert_eq!(matches(&mut db, "search_nodes_fts", "beans"), ["2"]);

    let own = r#"
virtual_table "notes" {
  using = "fts5"
  args  = "body"
}
"#;
    apply_converged(&mut db, &schema(&format!("{TABLES}{porter}{own}")), &PlanOptions::default());
    let current = current_state(&mut db).unwrap();
    let changed = own.replace("\"body\"", "\"body, title\"");
    let p =
        plan(&current, &schema(&format!("{TABLES}{porter}{changed}")), db.dialect(), &PlanOptions::default())
            .unwrap();
    assert!(p.is_destructive(), "{}", p.logical.explain());
    assert!(p.logical.explain().contains("DATA LOSS: drops virtual table notes"), "{}", p.logical.explain());
}

/// An index's columns must be its content table's, and the table must exist.
#[test]
fn content_tables_are_checked() {
    let bad = INDEXES.replace("display_us, content", "display_fr, content");
    let err = schema(&format!("{TABLES}{bad}")).validate().unwrap_err();
    assert!(
        err.contains("virtual table foods_fts: reads column display_fr of its content table foods"),
        "{err}"
    );
    let err = schema(INDEXES).validate().unwrap_err();
    assert!(err.contains("its content table foods does not exist"), "{err}");
}

/// Indexes ignored by name (as nible's schema had them) stay unmanaged, not dropped.
#[test]
fn ignored_virtual_tables_stay() {
    let mut db = SqliteDatabase::open_in_memory().unwrap();
    apply_converged(&mut db, &schema(&format!("{TABLES}{INDEXES}")), &PlanOptions::default());
    let ignoring = format!("{TABLES}\nignore {{\n  tables = [\"foods_fts\", \"search_nodes_fts\"]\n}}\n");
    let mut current = current_state(&mut db).unwrap();
    let desired = schema(&ignoring);
    ruin_core::ignore::isolate_or_err(&mut current, &desired.ignore).unwrap();
    let p = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    assert!(p.is_empty(), "{}", p.logical.explain());
}
