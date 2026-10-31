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

/// What planning says about the database's unmodelled objects, with no ignore rules.
fn introspect_err(sql: &str) -> String {
    let mut schema = legacy(sql).introspect().unwrap();
    ruin_core::ignore::isolate_or_err(&mut schema, &Default::default())
        .expect_err("planning should refuse")
        .to_string()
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
        ("CREATE TABLE kv (k TEXT PRIMARY KEY, v BLOB) WITHOUT ROWID", "table kv is a WITHOUT ROWID table"),
        ("CREATE TABLE st (id INTEGER PRIMARY KEY, a INTEGER) STRICT", "table st is a STRICT table"),
        (
            "CREATE TABLE u (id INTEGER PRIMARY KEY, email TEXT COLLATE NOCASE UNIQUE)",
            "column u.email uses COLLATE NOCASE",
        ),
        (
            "CREATE TABLE t (id INTEGER PRIMARY KEY, b TEXT); CREATE INDEX t_live ON t(id) WHERE b IS NOT NULL",
            "index t.t_live has a WHERE clause",
        ),
        (
            "CREATE TABLE t (id INTEGER PRIMARY KEY, e TEXT); CREATE INDEX t_lower ON t(lower(e))",
            "index t.t_lower is on an expression",
        ),
        (
            "CREATE TABLE t (id INTEGER PRIMARY KEY, e TEXT); CREATE INDEX t_e ON t(e DESC)",
            "index t.t_e orders e DESC",
        ),
        (
            "CREATE TABLE t (id INTEGER PRIMARY KEY, e TEXT); CREATE INDEX t_e ON t(e COLLATE NOCASE)",
            "index t.t_e uses COLLATE NOCASE on e",
        ),
        (
            "CREATE TABLE t (id INTEGER PRIMARY KEY); CREATE VIEW v AS SELECT id FROM t;
             CREATE TRIGGER v_ins INSTEAD OF INSERT ON v BEGIN INSERT INTO t (id) VALUES (NEW.id); END",
            "trigger v.v_ins is a trigger on a view",
        ),
    ];
    for (sql, expected) in cases {
        let err = introspect_err(sql);
        assert!(err.contains(expected), "{sql}\n  got: {err}\n  want: {expected}");
        assert!(err.contains("which ruin does not model yet") && err.contains("ignore {"), "{err}");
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
    assert!(err.contains("constraint posts.posts_user_id_fkey (foreign key (user_id) -> users) references users without naming columns"), "{err}");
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

/// A legacy database with several things ruin does not model: all of them are reported at
/// once, and the dump leaves each one unmanaged through an `ignore` block, so it plans clean.
const UNMODELLED: &str = "
    CREATE TABLE kv (k TEXT PRIMARY KEY, v BLOB) WITHOUT ROWID;
    CREATE INDEX kv_v ON kv (v);
    CREATE TABLE loose (id INTEGER PRIMARY KEY, w VARCHAR(10), q NUMERIC(5,2), n TEXT COLLATE NOCASE UNIQUE);
    CREATE INDEX loose_live ON loose (w) WHERE w IS NOT NULL;
    CREATE INDEX loose_lower ON loose (lower(w));
    CREATE VIEW v AS SELECT id FROM loose;
    CREATE TRIGGER v_ins INSTEAD OF INSERT ON v BEGIN SELECT 1; END;
    INSERT INTO loose (id, w, q, n) VALUES (1, 'a', 1.5, 'x');";

#[test]
fn every_unmodelled_object_is_reported_at_once() {
    let err = introspect_err(UNMODELLED);
    for expected in [
        "table kv is a WITHOUT ROWID table",
        "index loose.loose_live has a WHERE clause",
        "index loose.loose_lower is on an expression",
        "column loose.n uses COLLATE NOCASE",
        "trigger v.v_ins is a trigger on a view",
    ] {
        assert!(err.contains(expected), "missing {expected:?} in:\n{err}");
    }
    // The table's own index is covered by ignoring the table; it isn't listed separately.
    assert!(!err.contains("kv.kv_v"), "{err}");
}

/// `dump` writes the ignore block, and the dump plans clean.
fn dump_with_ignores(db: &mut SqliteDatabase) -> String {
    let dumped = ruin_hcl::to_hcl(&ruin_core::state::dump_state(db).unwrap());
    let current = current_state(db).unwrap();
    let desired = ruin_hcl::parse_str(&dumped).unwrap_or_else(|e| panic!("{e}\n{dumped}"));
    let p = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    assert!(p.is_empty(), "{dumped}\n{}", p.logical.explain());
    dumped
}

#[test]
fn dump_ignores_what_it_cannot_model() {
    let mut db = legacy(UNMODELLED);
    let dumped = dump_with_ignores(&mut db);
    for expected in [
        "\"kv\",",
        "\"loose.loose_live\",",
        "\"loose.n\",",
        "\"v.v_ins\",",
        "# has a WHERE clause (a partial index)",
        "constraint loose.loose_n_key uses column loose.n",
    ] {
        assert!(dumped.contains(expected), "missing {expected:?} in:\n{dumped}");
    }
    assert!(!dumped.contains("table \"kv\""), "{dumped}");
}

#[test]
fn changes_that_would_drop_ignored_objects_are_refused() {
    let mut db = legacy(UNMODELLED);
    let dumped = dump_with_ignores(&mut db);
    let current = current_state(&mut db).unwrap();

    // Adding NOT NULL rebuilds the table, which would lose its ignored indexes.
    let retyped = dumped.replace("type = decimal(5, 2)\n", "type = decimal(5, 2)\n    null = false\n");
    assert_ne!(retyped, dumped);
    let desired = ruin_hcl::parse_str(&retyped).unwrap();
    let err = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap_err().to_string();
    assert!(err.contains("rebuilding table loose"), "{err}");
    assert!(err.contains("would drop index loose.loose_live"), "{err}");
    assert!(err.contains("would drop column loose.n"), "{err}");

    // An in-place change is fine, and the ignored objects survive it.
    let added =
        dumped.replace("  column \"q\" {", "  column \"extra\" {\n    type = text\n  }\n  column \"q\" {");
    let desired = ruin_hcl::parse_str(&added).unwrap();
    apply_converged(&mut db, &desired, &PlanOptions::default());
    let indexes = db.query_scalar("SELECT count(*) FROM sqlite_master WHERE name LIKE 'loose_l%'").unwrap();
    assert_eq!(indexes.as_deref(), Some("2"));
}

/// Foreign keys match by name. One SQLite reports without a name (declared without
/// `CONSTRAINT`) matches whatever the schema calls it, so adoption doesn't churn; renaming a named
/// one rebuilds the table under the new name.
#[test]
fn foreign_key_names_count_unless_the_database_has_none() {
    let mut db = legacy(
        "CREATE TABLE users (id INTEGER PRIMARY KEY);
         CREATE TABLE posts (
           id INTEGER PRIMARY KEY,
           a INTEGER REFERENCES users (id),
           b INTEGER CONSTRAINT posts_b_fk REFERENCES users (id)
         );
         INSERT INTO users VALUES (1);
         INSERT INTO posts VALUES (1, 1, 1);",
    );
    let desired = |a: &str, b: &str| {
        ruin_hcl::parse_str(&format!(
            r#"
            table "users" {{
              column "id" {{ type = int }}
              primary_key {{ columns = [column.id] }}
            }}
            table "posts" {{
              column "id" {{ type = int }}
              column "a" {{ type = int }}
              column "b" {{ type = int }}
              primary_key {{ columns = [column.id] }}
              foreign_key "{a}" {{
                columns    = [column.a]
                references = [table.users.column.id]
              }}
              foreign_key "{b}" {{
                columns    = [column.b]
                references = [table.users.column.id]
              }}
            }}"#
        ))
        .unwrap()
    };
    let current = current_state(&mut db).unwrap();
    let p =
        plan(&current, &desired("anything", "posts_b_fk"), db.dialect(), &PlanOptions::default()).unwrap();
    assert!(p.is_empty(), "{}", p.logical.explain());

    let renamed = desired("anything", "posts_b_ref");
    let p = apply_converged(&mut db, &renamed, &PlanOptions::default());
    assert!(
        p.logical.explain().contains("~ foreign key posts_b_fk -> posts_b_ref"),
        "{}",
        p.logical.explain()
    );
    let names: Vec<_> =
        current_state(&mut db).unwrap().tables["posts"].foreign_keys.iter().map(|f| f.name.clone()).collect();
    assert_eq!(names, [Some("anything".into()), Some("posts_b_ref".into())], "the rebuild names both");
}

const IGNORING: &str = r#"
ignore {
  tables  = ["audit_*"]
  indexes = ["*.t_a"]
}
"#;

#[test]
fn ignore_patterns_cover_supported_objects_too() {
    let mut db = legacy(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT, b TEXT);
         CREATE INDEX t_a ON t (a);
         CREATE TABLE audit_2025 (id INTEGER PRIMARY KEY);
         CREATE TABLE audit_2026 (id INTEGER PRIMARY KEY);",
    );
    let current = current_state(&mut db).unwrap();
    let keep_a = ruin_hcl::parse_str(&format!(
        r#"{IGNORING}
        table "t" {{
          column "id" {{ type = int }}
          column "a" {{ type = text }}
          primary_key {{ columns = [column.id] }}
        }}"#
    ))
    .unwrap();
    // Dropping b is in place, and the ignored index doesn't use it; the audit tables stay.
    let p = plan(&current, &keep_a, db.dialect(), &PlanOptions::default()).unwrap();
    assert_eq!(p.logical.summary().destroy, 1, "{}", p.logical.explain());
    assert!(p.logical.explain().contains("drop column t.b"), "{}", p.logical.explain());

    // Dropping a would drop the ignored index on it.
    let keep_b = ruin_hcl::parse_str(&format!(
        r#"{IGNORING}
        table "t" {{
          column "id" {{ type = int }}
          column "b" {{ type = text }}
          primary_key {{ columns = [column.id] }}
        }}"#
    ))
    .unwrap();
    let err = plan(&current, &keep_b, db.dialect(), &PlanOptions::default()).unwrap_err().to_string();
    assert!(err.contains("would drop index t.t_a"), "{err}");
}
