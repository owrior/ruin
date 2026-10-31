//! Adopting databases ruin did not create: legacy DDL is introspected, dumped and then managed.
//! Anything ruin cannot represent is refused with a message naming it, never silently dropped.

use ruin_core::state::current_state;
use ruin_core::{Database, LogicalType, PlanOptions, plan};
use ruin_sqlite::SqliteDatabase;
use ruin_testkit::apply_converged;

fn legacy(sql: &str) -> SqliteDatabase {
    let mut db = SqliteDatabase::open_in_memory().unwrap();
    db.execute_script("PRAGMA foreign_keys = ON").unwrap();
    db.execute_script(sql).unwrap();
    db
}

fn introspect_err(sql: &str) -> String {
    legacy(sql).introspect().expect_err("introspection should refuse").to_string()
}

/// Dumps the database as HCL, parses it back and checks the plan against it is empty.
fn dump_round_trips(db: &mut SqliteDatabase) -> String {
    let current = current_state(db).unwrap();
    let hcl = ruin_hcl::to_hcl(&current);
    let desired = ruin_hcl::parse_str(&hcl).unwrap_or_else(|e| panic!("dump does not parse: {e}\n{hcl}"));
    let p = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    assert!(p.is_empty(), "dump does not round-trip:\n{hcl}\n{}", p.logical.explain());
    hcl
}

#[test]
fn unmodelled_table_features_are_refused() {
    let cases = [
        ("CREATE TABLE kv (k TEXT PRIMARY KEY, v BLOB) WITHOUT ROWID", "kv is a WITHOUT ROWID table"),
        ("CREATE TABLE st (id INTEGER PRIMARY KEY, a INTEGER) STRICT", "st is a STRICT table"),
        (
            "CREATE TABLE u (id INTEGER PRIMARY KEY, email TEXT COLLATE NOCASE UNIQUE)",
            "u.email uses COLLATE NOCASE",
        ),
        (
            "CREATE TABLE t (id INTEGER PRIMARY KEY, b TEXT); CREATE INDEX t_live ON t(id) WHERE b IS NOT NULL",
            "t: index t_live has a WHERE clause",
        ),
        (
            "CREATE TABLE t (id INTEGER PRIMARY KEY, e TEXT); CREATE INDEX t_lower ON t(lower(e))",
            "t: index t_lower is on an expression",
        ),
        (
            "CREATE TABLE t (id INTEGER PRIMARY KEY, e TEXT); CREATE INDEX t_e ON t(e DESC)",
            "t: index t_e orders e DESC",
        ),
        (
            "CREATE TABLE t (id INTEGER PRIMARY KEY, e TEXT); CREATE INDEX t_e ON t(e COLLATE NOCASE)",
            "t: index t_e uses COLLATE NOCASE on e",
        ),
        (
            "CREATE TABLE t (id INTEGER PRIMARY KEY); CREATE VIEW v AS SELECT id FROM t;
             CREATE TRIGGER v_ins INSTEAD OF INSERT ON v BEGIN INSERT INTO t (id) VALUES (NEW.id); END",
            "view v has trigger v_ins",
        ),
    ];
    for (sql, expected) in cases {
        let err = introspect_err(sql);
        assert!(err.contains(expected), "{sql}\n  got: {err}\n  want: {expected}");
        assert!(err.contains("which ruin does not model yet"), "{err}");
    }
}

#[test]
fn binary_collation_is_fine() {
    let mut db = legacy("CREATE TABLE t (id INTEGER PRIMARY KEY, e TEXT COLLATE BINARY)");
    db.introspect().unwrap();
}

#[test]
fn multi_word_type_names_parse() {
    let mut db = legacy(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, n UNSIGNED BIG INT CHECK (n >= 0), s VARYING CHARACTER(20) UNIQUE)",
    );
    let schema = db.introspect().unwrap();
    let t = &schema.tables["t"];
    assert_eq!(t.columns["n"].ty, LogicalType::Int { bits: 64 });
    assert_eq!(t.columns["s"].ty, LogicalType::Varchar { len: Some(20) });
    assert_eq!(t.checks.len(), 1);
    assert_eq!(t.uniques.len(), 1);
}

#[test]
fn implicit_primary_key_references_are_resolved() {
    let mut db = legacy(
        "CREATE TABLE users (id INTEGER PRIMARY KEY AUTOINCREMENT, email TEXT);
         CREATE TABLE posts (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL REFERENCES Users ON DELETE CASCADE);",
    );
    let schema = db.introspect().unwrap();
    let fk = &schema.tables["posts"].foreign_keys[0];
    assert_eq!(fk.ref_table, "users");
    assert_eq!(fk.ref_columns, ["id"]);
    let hcl = dump_round_trips(&mut db);
    assert!(hcl.contains("table.users.column.id"), "{hcl}");
}

#[test]
fn reference_to_a_table_without_primary_key_is_refused() {
    let err = introspect_err(
        "CREATE TABLE users (email TEXT);
         CREATE TABLE posts (id INTEGER PRIMARY KEY, user_id INTEGER REFERENCES users);",
    );
    assert!(err.contains("posts: foreign key (user_id) references users without naming columns"), "{err}");
}

#[test]
fn foreign_key_constraint_names_are_read() {
    let mut db = legacy(
        "CREATE TABLE users (id INTEGER PRIMARY KEY);
         CREATE TABLE tags (id INTEGER PRIMARY KEY);
         CREATE TABLE user_tags (
           user_id INTEGER CONSTRAINT ut_user_col REFERENCES users (id),
           tag_id INTEGER,
           other INTEGER,
           CONSTRAINT \"ut_tag_fk\" FOREIGN KEY (tag_id) REFERENCES tags (id),
           FOREIGN KEY (other) REFERENCES tags (id)
         );",
    );
    let schema = db.introspect().unwrap();
    let names: Vec<_> = schema.tables["user_tags"].foreign_keys.iter().map(|fk| fk.name.clone()).collect();
    assert_eq!(names, [Some("ut_user_col".into()), Some("ut_tag_fk".into()), None]);
    let hcl = dump_round_trips(&mut db);
    assert!(hcl.contains("foreign_key \"ut_tag_fk\""), "{hcl}");
}

#[test]
fn user_triggers_survive_a_rebuild() {
    let mut db = legacy(
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT);
         CREATE TABLE audit (id INTEGER PRIMARY KEY, msg TEXT);
         CREATE TRIGGER users_audit AFTER UPDATE ON users BEGIN INSERT INTO audit (msg) VALUES ('updated ' || NEW.id); END;
         INSERT INTO users VALUES (1, 'a');",
    );
    let desired = ruin_hcl::parse_str(
        r#"
        table "users" {
          column "id" { type = int }
          column "name" {
            type = text
            null = false
          }
          primary_key { columns = [column.id] }
        }
        table "audit" {
          column "id" { type = int }
          column "msg" { type = text }
          primary_key { columns = [column.id] }
        }
        "#,
    )
    .unwrap();
    let p = apply_converged(&mut db, &desired, &PlanOptions::default());
    assert!(p.logical.ops().any(|op| matches!(op, ruin_core::LogicalOp::RebuildTable { .. })));
    db.execute_script("UPDATE users SET name = 'b' WHERE id = 1").unwrap();
    assert_eq!(db.query_scalar("SELECT msg FROM audit").unwrap().as_deref(), Some("updated 1"));
}

fn trigger_plan_error(desired: &str) -> String {
    let mut db = legacy(
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, nick TEXT);
         CREATE TABLE audit (id INTEGER PRIMARY KEY, msg TEXT);
         CREATE TRIGGER users_audit AFTER UPDATE ON users BEGIN INSERT INTO audit (msg) VALUES (NEW.nick); END;",
    );
    let current = current_state(&mut db).unwrap();
    let desired = ruin_hcl::parse_str(desired).unwrap();
    plan(&current, &desired, db.dialect(), &PlanOptions::default())
        .expect_err("plan should refuse")
        .to_string()
}

const AUDIT: &str = r#"
table "audit" {
  column "id" { type = int }
  column "msg" { type = text }
  primary_key { columns = [column.id] }
}
"#;

#[test]
fn rebuild_refuses_to_restore_triggers_that_no_longer_fit() {
    let rename = trigger_plan_error(&format!(
        r#"{AUDIT}
        table "users" {{
          column "id" {{ type = int }}
          column "full_name" {{
            type         = text
            null         = false
            renamed_from = "name"
          }}
          column "nick" {{ type = text }}
          primary_key {{ columns = [column.id] }}
        }}"#
    ));
    assert!(
        rename.contains("users: this change rebuilds the table, which drops its trigger users_audit"),
        "{rename}"
    );
    assert!(rename.contains("renamed in the same plan"), "{rename}");

    let dropped = trigger_plan_error(&format!(
        r#"{AUDIT}
        table "users" {{
          column "id" {{ type = int }}
          column "name" {{
            type = text
            null = false
          }}
          primary_key {{ columns = [column.id] }}
        }}"#
    ));
    assert!(dropped.contains("it uses a column the rebuild removes"), "{dropped}");
}

#[test]
fn missing_database_file_is_an_error() {
    let path = std::env::temp_dir().join(format!("ruin-missing-{}.db", std::process::id()));
    let url = format!("sqlite://{}", path.display());
    let err = SqliteDatabase::from_url_existing(&url).err().expect("missing file refused").to_string();
    assert!(err.contains("database file not found"), "{err}");
    assert!(!path.exists(), "a read-only open created the file");
    SqliteDatabase::from_url(&url).unwrap();
    assert!(path.exists());
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn bigint_identity_does_not_churn() {
    let mut db = SqliteDatabase::open_in_memory().unwrap();
    let desired = ruin_hcl::parse_str(
        r#"
        table "t" {
          column "id" {
            type     = bigint
            identity = true
          }
          primary_key { columns = [column.id] }
        }
        "#,
    )
    .unwrap();
    apply_converged(&mut db, &desired, &PlanOptions::default());
}
