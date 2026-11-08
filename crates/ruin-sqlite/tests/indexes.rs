//! Indexes beyond plain columns on SQLite (docs/design/rich-indexes.md): kept through table
//! rebuilds, checked before a unique one is added, and refused where SQLite can't build them.

use ruin_core::state::current_state;
use ruin_core::{Database, PlanOptions, plan};
use ruin_sqlite::SqliteDatabase;
use ruin_testkit::apply_converged;

const BASE: &str = r#"
table "users" {
  column "id" { type = bigint }
  column "email" {
    type = text
    null = false
  }
  column "score" { type = int }
  column "deleted_at" { type = timestamp }

  primary_key { columns = [column.id] }

  index "users_email_lower_uq" {
    unique = true
    key { expr = sql("lower(email)") }
  }
  index "users_live_score" {
    key {
      column = column.score
      desc   = true
    }
    where = sql("deleted_at IS NULL")
  }
  index "users_email_nocase" {
    key {
      column    = column.email
      collation = "NOCASE"
    }
  }
}
"#;

fn parse(src: &str) -> ruin_core::Schema {
    ruin_hcl::parse_str(src).unwrap_or_else(|e| panic!("{e}\n{src}"))
}

#[test]
fn rebuilds_keep_rich_indexes() {
    let mut db = SqliteDatabase::open_in_memory().unwrap();
    apply_converged(&mut db, &parse(BASE), &PlanOptions::default());
    db.execute_script("INSERT INTO users (id, email, score) VALUES (1, 'A@x.io', 3), (2, 'b@x.io', NULL)")
        .unwrap();

    // Narrowing a column's nullability rebuilds the table; the indexes come back as declared.
    let rebuilt = BASE.replace(
        "column \"score\" { type = int }",
        "column \"score\" {\n    type = int\n    null = false\n    default = 0\n  }",
    );
    db.execute_script("UPDATE users SET score = 0 WHERE score IS NULL").unwrap();
    let p = apply_converged(&mut db, &parse(&rebuilt), &PlanOptions::default());
    assert!(p.logical.explain().contains("rebuild table users"), "{}", p.logical.explain());
    let sql = db
        .query_scalar(
            "SELECT group_concat(sql, ' | ') FROM sqlite_master WHERE type = 'index' AND tbl_name = 'users'",
        )
        .unwrap()
        .unwrap();
    for expected in ["(lower(email))", "\"score\" DESC", "WHERE deleted_at IS NULL", "COLLATE \"NOCASE\""] {
        assert!(sql.contains(expected), "missing {expected:?} in {sql}");
    }

    // The unique expression index still holds.
    assert!(db.execute_script("INSERT INTO users (id, email, score) VALUES (3, 'a@X.IO', 1)").is_err());
}

#[test]
fn a_unique_expression_index_is_prechecked() {
    let mut db = SqliteDatabase::open_in_memory().unwrap();
    let without = BASE.replace(
        "  index \"users_email_lower_uq\" {\n    unique = true\n    key { expr = sql(\"lower(email)\") }\n  }\n",
        "",
    );
    assert_ne!(without, BASE);
    apply_converged(&mut db, &parse(&without), &PlanOptions::default());
    db.execute_script(
        "INSERT INTO users (id, email, deleted_at) VALUES (1, 'A@x.io', NULL), (2, 'a@x.io', NULL), (3, 'c@x.io', NULL)",
    )
    .unwrap();

    let current = current_state(&mut db).unwrap();
    let p = plan(&current, &parse(BASE), db.dialect(), &PlanOptions::default()).unwrap();
    let report = ruin_core::prechecks::run(&mut db, &p.logical, &current, 5).unwrap();
    assert!(report.has_violations(), "{report}");
    let text = report.to_string();
    assert!(text.contains("unique users_email_lower_uq ((lower(email)))"), "{text}");
    assert!(text.contains("a@x.io"), "{text}");
}

#[test]
fn what_sqlite_cannot_build_is_refused_before_planning() {
    let db = SqliteDatabase::open_in_memory().unwrap();
    for (index, message) in [
        ("using = gin\n    columns = [column.email]", "SQLite has no `gin` index method"),
        (
            "columns = [column.email]\n    include = [column.score]",
            "SQLite does not support `include` columns",
        ),
        (
            "key {\n      column = column.email\n      nulls = first\n    }",
            "SQLite does not support `nulls` ordering",
        ),
        (
            "key {\n      column = column.email\n      prefix = 4\n    }",
            "SQLite does not support prefix lengths",
        ),
        (
            "key {\n      column = column.email\n      opclass = \"x\"\n    }",
            "SQLite does not support operator classes",
        ),
        ("key { expr = sql(\"lower(nope)\") }", "unknown column nope"),
        ("columns = [column.email]\n    where = sql(\"nope > 0\")", "unknown column nope"),
    ] {
        let src = BASE.replace(
            "  index \"users_email_nocase\" {",
            &format!("  index \"bad\" {{\n    {index}\n  }}\n  index \"users_email_nocase\" {{"),
        );
        let err = plan(&Default::default(), &parse(&src), db.dialect(), &PlanOptions::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("bad") && err.contains(message), "{index}: {err}");
    }
}
