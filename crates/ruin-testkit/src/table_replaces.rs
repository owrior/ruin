//! Table-level `replaces`: a table renamed through a lifecycle feature, with a compatibility view
//! under the old name from expand until contract (see `docs/design/table-replaces.md`).

use ruin_core::lifecycle::Stage;
use ruin_core::{Database, Hazard, LogicalOp, Plan};

use crate::{apply_stage, apply_stage_forced, explain, plan_stage, plan_stage_with, value};

/// `users` renamed to `accounts`, with a table referencing it and a view reading it.
pub const TABLE_RENAME: &str = r#"
feature "rename_users" { lifecycle = true }

table "accounts" {
  replaces {
    table   = table.users
    feature = rename_users
  }

  column "id" { type = int }
  column "email" { type = varchar(100) }
  column "name" {
    type    = varchar(100)
    null    = false
    default = "anon"
  }

  primary_key { columns = [column.id] }
}

table "posts" {
  column "id" { type = int }
  column "user_id" { type = int }

  primary_key { columns = [column.id] }

  foreign_key "posts_user_fk" {
    columns    = [column.user_id]
    references = [table.accounts.column.id]
  }
}

view "account_emails" {
  sql = "SELECT accounts.id, accounts.email FROM accounts"
}
"#;

const FEATURE: &str = "rename_users";

fn count(db: &mut dyn Database, sql: &str) -> i64 {
    value(db, sql).and_then(|v| v.parse().ok()).unwrap_or(-1)
}

fn has_view(plan: &Plan, name: &str) -> bool {
    plan.logical.ops().any(|op| matches!(op, LogicalOp::RenameToView { view, .. } if view.name == name))
}

/// The old app writes through the old name, the new one through the new name; both see every row.
fn both_names_write(db: &mut dyn Database, id: i64) {
    db.execute_script(&format!("INSERT INTO users (id, email) VALUES ({id}, 'old{id}@example.com')"))
        .unwrap();
    db.execute_script(&format!(
        "INSERT INTO accounts (id, email, name) VALUES ({}, 'new{id}@example.com', 'n')",
        id + 1
    ))
    .unwrap();
    db.execute_script(&format!("UPDATE users SET email = 'upd{id}@example.com' WHERE id = {}", id + 1))
        .unwrap();
    db.execute_script(&format!("INSERT INTO posts (id, user_id) VALUES ({id}, {id})")).unwrap();
    // An insert through the view gets the table's default.
    assert_eq!(value(db, &format!("SELECT name FROM accounts WHERE id = {id}")).as_deref(), Some("anon"));
    assert_eq!(
        value(db, &format!("SELECT email FROM accounts WHERE id = {}", id + 1)).as_deref(),
        Some(format!("upd{id}@example.com").as_str())
    );
    db.execute_script(&format!("DELETE FROM users WHERE id = {}", id + 1)).unwrap();
    assert_eq!(count(db, &format!("SELECT count(*) FROM accounts WHERE id = {}", id + 1)), 0);
    assert_eq!(count(db, "SELECT count(*) FROM users"), count(db, "SELECT count(*) FROM accounts"));
    assert_eq!(count(db, "SELECT count(*) FROM account_emails"), count(db, "SELECT count(*) FROM accounts"));
}

/// Walks the rename through every stage, with a rollback and old and new app versions writing,
/// and returns the plans as snapshot text.
pub fn table_rename_lifecycle(db: &mut dyn Database) -> String {
    let mut out = String::new();
    let mut step = |db: &mut dyn Database, stage: Stage| {
        let (plan, _) = apply_stage(db, TABLE_RENAME, FEATURE, stage).unwrap();
        out.push_str(&format!("=== {stage}\n{}\n\n{}\n", explain(&plan, db), plan.physical.to_sql()));
        plan
    };

    step(db, Stage::Off);
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a@example.com')").unwrap();
    db.execute_script("INSERT INTO posts (id, user_id) VALUES (1, 1)").unwrap();
    assert_eq!(count(db, "SELECT count(*) FROM account_emails"), 1);

    let plan = step(db, Stage::Expand);
    assert!(has_view(&plan, "users"), "{}", plan.logical.explain());
    assert!(!plan.is_destructive());
    both_names_write(db, 10);

    // A rollback to off loses nothing: every write went to the one table.
    let plan = step(db, Stage::Off);
    assert!(plan.logical.ops().any(|op| matches!(op, LogicalOp::RenameFromView { .. })));
    assert_eq!(count(db, "SELECT count(*) FROM users"), 2);
    assert_eq!(count(db, "SELECT count(*) FROM account_emails"), 2);
    assert!(db.execute_script("SELECT 1 FROM accounts").is_err(), "accounts is gone at off");

    step(db, Stage::Expand);
    both_names_write(db, 20);
    let plan = step(db, Stage::Migrate);
    assert!(plan.logical.is_empty(), "migrate changes nothing:\n{}", plan.logical.explain());

    // Contract drops the view: no data is lost, but readers of the old name break, so it needs
    // the feature's approval, and `--apply-non-destructive` holds it back.
    let (plan, _) = plan_stage(db, TABLE_RENAME, FEATURE, Stage::Contract).unwrap();
    let hazards: Vec<String> = plan.hazards().iter().map(Hazard::to_string).collect();
    assert!(hazards.iter().any(|h| h.starts_with("breaks readers of users")), "{hazards:?}");
    assert!(!hazards.iter().any(|h| h.contains("DATA LOSS")), "{hazards:?}");
    assert!(!plan.unapproved_destructive(&[]).is_empty());
    assert!(plan.unapproved_destructive(&[FEATURE.to_string()]).is_empty());
    let (held, _) = plan_stage_with(db, TABLE_RENAME, FEATURE, Stage::Contract, true).unwrap();
    assert!(held.held_back.contains(&FEATURE.to_string()), "{:?}", held.held_back);
    assert!(
        held.deferred.iter().any(|d| d.to_string() == "drop compatibility view users"),
        "{:?}",
        held.deferred
    );

    step(db, Stage::Contract);
    assert!(value_errors(db, "SELECT count(*) FROM users"), "the view is gone");
    assert_eq!(count(db, "SELECT count(*) FROM accounts"), 3);
    out
}

fn value_errors(db: &mut dyn Database, sql: &str) -> bool {
    db.query_scalar(sql).is_err()
}

/// Forced back from contract (`--allow-backward`): the view comes back, written through again.
pub fn table_rename_forced_back_from_contract(db: &mut dyn Database) {
    for stage in [Stage::Off, Stage::Expand, Stage::Migrate, Stage::Contract] {
        apply_stage(db, TABLE_RENAME, FEATURE, stage).unwrap();
    }
    let err = apply_stage(db, TABLE_RENAME, FEATURE, Stage::Migrate).unwrap_err().to_string();
    assert!(err.contains("--allow-backward"), "{err}");
    apply_stage_forced(db, TABLE_RENAME, FEATURE, Stage::Migrate, true).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (5, 'e@example.com')").unwrap();
    assert_eq!(count(db, "SELECT count(*) FROM accounts WHERE id = 5"), 1);
    // And from contract to off: the table gets its old name back.
    apply_stage(db, TABLE_RENAME, FEATURE, Stage::Contract).unwrap();
    apply_stage_forced(db, TABLE_RENAME, FEATURE, Stage::Off, true).unwrap();
    assert_eq!(count(db, "SELECT count(*) FROM users WHERE id = 5"), 1);
}

/// A table-level `replaces` is checked: the old table must exist, and a new table's columns
/// changing under another change replace the view in place.
pub fn table_rename_is_checked(db: &mut dyn Database) {
    apply_stage(db, TABLE_RENAME, FEATURE, Stage::Off).unwrap();
    let typo = TABLE_RENAME.replace("table   = table.users", "table   = table.user");
    let err = plan_stage(db, &typo, FEATURE, Stage::Expand).unwrap_err().to_string();
    assert!(err.contains("has neither"), "{err}");
    apply_stage(db, TABLE_RENAME, FEATURE, Stage::Expand).unwrap();
    // A column added to the table shows up in the view.
    let wider = TABLE_RENAME.replace(
        "  primary_key { columns = [column.id] }\n}\n\ntable \"posts\"",
        "  column \"bio\" { type = text }\n\n  primary_key { columns = [column.id] }\n}\n\ntable \"posts\"",
    );
    let (plan, _) = apply_stage(db, &wider, FEATURE, Stage::Expand).unwrap();
    assert!(
        plan.logical.ops().any(|op| matches!(op, LogicalOp::ReplaceView { to, .. } | LogicalOp::CreateView { view: to } if to.name == "users")),
        "{}",
        plan.logical.explain()
    );
    assert!(!plan.is_destructive(), "{}", plan.logical.explain());
    db.execute_script("INSERT INTO users (id, email, bio) VALUES (7, 'g', 'hi')").unwrap();
    assert_eq!(value(db, "SELECT bio FROM accounts WHERE id = 7").as_deref(), Some("hi"));
}

/// Where DDL commits statement by statement (MySQL), an apply can stop between any two of the
/// rename's statements. For each point, in each direction (expand, a rollback to off, and an
/// expand stopped then set back to off), the next plan finishes or undoes what was left, rows
/// are all there, both names work at expand, and the database converges.
pub fn table_rename_resumes_after_each_statement(fresh_db: &mut dyn FnMut() -> Box<dyn Database>) {
    let statements = |db: &mut dyn Database, stage: Stage| {
        let (plan, _) = plan_stage(db, TABLE_RENAME, FEATURE, stage).unwrap();
        plan
    };
    let kill_after = |db: &mut dyn Database, plan: &Plan, n: usize| {
        let part = ruin_core::PhysicalPlan {
            dialect: plan.physical.dialect.clone(),
            steps: plan.physical.steps[..n].to_vec(),
        };
        db.execute(&part).unwrap_or_else(|e| panic!("statement {n}: {e}\n{}", part.to_sql()));
    };
    let seeded = |fresh_db: &mut dyn FnMut() -> Box<dyn Database>| {
        let mut db = fresh_db();
        apply_stage(&mut *db, TABLE_RENAME, FEATURE, Stage::Off).unwrap();
        db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a@example.com')").unwrap();
        db
    };
    let expanded_ok = |db: &mut dyn Database, what: &str| {
        db.execute_script("INSERT INTO users (id, email) VALUES (100, 'x')")
            .unwrap_or_else(|e| panic!("{what}: {e}"));
        assert_eq!(count(db, "SELECT count(*) FROM accounts"), 2, "{what}");
        db.execute_script("DELETE FROM accounts WHERE id = 100").unwrap();
    };

    let mut db = seeded(fresh_db);
    let total = statements(&mut *db, Stage::Expand).physical.steps.len();
    let mut checked = 0;
    for n in 1..total {
        // Expand stopped after statement n, then planned again at expand.
        let mut db = seeded(fresh_db);
        let plan = statements(&mut *db, Stage::Expand);
        kill_after(&mut *db, &plan, n);
        let what = format!("expand stopped after statement {n} ({})", plan.physical.steps[n - 1].sql);
        let (resumed, _) = apply_stage(&mut *db, TABLE_RENAME, FEATURE, Stage::Expand)
            .unwrap_or_else(|e| panic!("{what}: {e}"));
        expanded_ok(&mut *db, &what);
        assert_eq!(
            count(&mut *db, "SELECT count(*) FROM _ruin_meta WHERE `key` LIKE 'table_replace:%'"),
            0,
            "{what}"
        );

        // The same, then set back to off: what was done is undone.
        let mut db = seeded(fresh_db);
        let plan = statements(&mut *db, Stage::Expand);
        kill_after(&mut *db, &plan, n);
        apply_stage(&mut *db, TABLE_RENAME, FEATURE, Stage::Off)
            .unwrap_or_else(|e| panic!("{what}, then off: {e}\n{}", resumed.logical.explain()));
        assert_eq!(count(&mut *db, "SELECT count(*) FROM users"), 1, "{what}, then off");
        assert!(db.query_scalar("SELECT 1 FROM accounts").is_err(), "{what}, then off");
        checked += 1;
    }

    // A rollback stopped after each of its statements.
    let mut db = seeded(fresh_db);
    apply_stage(&mut *db, TABLE_RENAME, FEATURE, Stage::Expand).unwrap();
    let total = statements(&mut *db, Stage::Off).physical.steps.len();
    for n in 1..total {
        let mut db = seeded(fresh_db);
        apply_stage(&mut *db, TABLE_RENAME, FEATURE, Stage::Expand).unwrap();
        let plan = statements(&mut *db, Stage::Off);
        kill_after(&mut *db, &plan, n);
        let what = format!("rollback stopped after statement {n} ({})", plan.physical.steps[n - 1].sql);
        apply_stage(&mut *db, TABLE_RENAME, FEATURE, Stage::Off).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert_eq!(count(&mut *db, "SELECT count(*) FROM users"), 1, "{what}");
        assert!(db.query_scalar("SELECT 1 FROM accounts").is_err(), "{what}");

        // Or set forward again instead: expand stays as it was.
        let mut db = seeded(fresh_db);
        apply_stage(&mut *db, TABLE_RENAME, FEATURE, Stage::Expand).unwrap();
        let plan = statements(&mut *db, Stage::Off);
        kill_after(&mut *db, &plan, n);
        apply_stage(&mut *db, TABLE_RENAME, FEATURE, Stage::Expand)
            .unwrap_or_else(|e| panic!("{what}, then expand: {e}"));
        expanded_ok(&mut *db, &format!("{what}, then expand"));
        checked += 1;
    }
    assert!(checked >= 10, "only {checked} stopping points");
}

/// A progress record next to a database in none of the states it describes is reported, not
/// acted on.
pub fn table_rename_progress_record_is_checked(db: &mut dyn Database) {
    apply_stage(db, TABLE_RENAME, FEATURE, Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a')").unwrap();
    db.execute_script("CREATE TABLE accounts (other INT)").unwrap();
    db.write_meta(
        &ruin_core::table_replaces::meta_key("users"),
        r#"{"feature":"rename_users","old":"users","new":"accounts"}"#,
    )
    .unwrap();
    let err = plan_stage(db, TABLE_RENAME, FEATURE, Stage::Expand).unwrap_err().to_string();
    assert!(err.contains("not the placeholder"), "{err}");
}

/// The old app's privileges keep working through the compatibility view: on Postgres they are
/// copied onto it (table- and column-level, managed roles or not), on MySQL they stay on the name.
/// The new name gets the declared ones; the derived ones are never revoked; plans converge.
pub fn table_rename_keeps_privileges(db: &mut dyn Database) {
    if !db.dialect().capabilities().roles {
        return;
    }
    let tag = format!(
        "{}_{}",
        std::process::id(),
        crate::NEXT_ROLE_SET.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    );
    let (reader, hand) = (format!("ruin_rn_reader_{tag}"), format!("ruin_rn_hand_{tag}"));
    crate::drop_roles(db, &[&reader, &hand]);
    let pg = db.dialect().name() == "postgres";
    let schema = format!(
        "{TABLE_RENAME}{}",
        crate::role_block(&reader, false, &[("\"select\", \"insert\"", "table.accounts")])
    );
    apply_stage(db, &schema, FEATURE, Stage::Off).unwrap();
    // A role ruin doesn't manage, with a table privilege and a column privilege on the old name.
    let setup = if pg {
        format!(
            "CREATE ROLE \"{hand}\"; GRANT SELECT ON users TO \"{hand}\"; GRANT UPDATE (email) ON users TO \"{hand}\""
        )
    } else {
        format!(
            "CREATE USER '{hand}'@'%'; GRANT SELECT ON users TO '{hand}'@'%'; GRANT UPDATE (email) ON users TO '{hand}'@'%'"
        )
    };
    db.execute_script(&setup).unwrap();
    let can = |db: &mut dyn Database, role: &str, object: &str, privilege: &str| -> bool {
        let sql = if pg {
            format!("SELECT has_table_privilege('{role}', '{object}', '{privilege}')::text")
        } else {
            format!(
                "SELECT COUNT(*) FROM information_schema.TABLE_PRIVILEGES WHERE GRANTEE = '''{role}''@''%''' \
                 AND TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{object}' AND PRIVILEGE_TYPE = '{privilege}'"
            )
        };
        matches!(value(db, &sql).as_deref(), Some("true" | "1"))
    };
    let can_column = |db: &mut dyn Database, role: &str| -> bool {
        let sql = if pg {
            format!("SELECT has_column_privilege('{role}', 'users', 'email', 'UPDATE')::text")
        } else {
            format!(
                "SELECT COUNT(*) FROM information_schema.COLUMN_PRIVILEGES WHERE GRANTEE = '''{role}''@''%''' \
                 AND TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'users' AND COLUMN_NAME = 'email'"
            )
        };
        matches!(value(db, &sql).as_deref(), Some("true" | "1"))
    };

    let (plan, _) = apply_stage(db, &schema, FEATURE, Stage::Expand).unwrap();
    for (role, privilege) in [(&reader, "SELECT"), (&reader, "INSERT"), (&hand, "SELECT")] {
        assert!(
            can(db, role, "users", privilege),
            "{role} {privilege} on users:\n{}",
            plan.logical.explain()
        );
    }
    assert!(can_column(db, &hand), "column privilege on the view");
    assert!(can(db, &reader, "accounts", "INSERT"), "the declared privileges on the new name");
    if !pg {
        assert!(plan.notes.iter().any(|n| n.contains(&hand)), "{:?}", plan.notes);
    }
    assert!(!plan.logical.ops().any(|op| matches!(op, LogicalOp::RevokePrivileges { .. })));
    // A rollback and expand again keep them.
    apply_stage(db, &schema, FEATURE, Stage::Off).unwrap();
    assert!(can(db, &hand, "users", "SELECT"));
    apply_stage(db, &schema, FEATURE, Stage::Expand).unwrap();
    assert!(can(db, &hand, "users", "SELECT"));
    apply_stage(db, &schema, FEATURE, Stage::Migrate).unwrap();
    apply_stage(db, &schema, FEATURE, Stage::Contract).unwrap();
    assert!(can(db, &reader, "accounts", "SELECT"));
    crate::drop_roles(db, &[&reader, &hand]);
}

/// A column `replaces` in the same feature as the rename: the triggers keeping the columns in
/// step follow the table through the rename, and the compatibility view lists both columns while
/// both exist, so the old app's writes through the old name reach the new column.
pub fn table_rename_with_a_column_replace(db: &mut dyn Database) {
    let schema = TABLE_RENAME.replace(
        "  column \"email\" { type = varchar(100) }\n",
        "  column \"email_address\" {\n    type = varchar(100)\n    replaces {\n      column  = column.email\n      feature = rename_users\n    }\n  }\n",
    )
    .replace("SELECT accounts.id, accounts.email FROM accounts", "SELECT accounts.id, accounts.email_address FROM accounts");
    apply_stage(db, &schema, FEATURE, Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a@example.com')").unwrap();
    let (plan, _) = apply_stage(db, &schema, FEATURE, Stage::Expand).unwrap();
    assert!(has_view(&plan, "users"), "{}", plan.logical.explain());
    assert_eq!(
        value(db, "SELECT email_address FROM accounts WHERE id = 1").as_deref(),
        Some("a@example.com")
    );
    // The old app writes the old column through the old name; the new app the new one.
    db.execute_script("INSERT INTO users (id, email) VALUES (2, 'b@example.com')").unwrap();
    assert_eq!(
        value(db, "SELECT email_address FROM accounts WHERE id = 2").as_deref(),
        Some("b@example.com")
    );
    db.execute_script("UPDATE users SET email = 'b2@example.com' WHERE id = 2").unwrap();
    assert_eq!(
        value(db, "SELECT email_address FROM accounts WHERE id = 2").as_deref(),
        Some("b2@example.com")
    );
    db.execute_script("INSERT INTO accounts (id, email_address) VALUES (3, 'c@example.com')").unwrap();
    assert_eq!(value(db, "SELECT email FROM users WHERE id = 3").as_deref(), Some("c@example.com"));
    // Back to off and forward again: the rows and both names are kept.
    apply_stage(db, &schema, FEATURE, Stage::Off).unwrap();
    assert_eq!(value(db, "SELECT email FROM users WHERE id = 3").as_deref(), Some("c@example.com"));
    apply_stage(db, &schema, FEATURE, Stage::Expand).unwrap();
    apply_stage(db, &schema, FEATURE, Stage::Migrate).unwrap();
    let (plan, _) = apply_stage(db, &schema, FEATURE, Stage::Contract).unwrap();
    assert!(plan.logical.ops().any(|op| matches!(op, LogicalOp::DropView { view } if view.name == "users")));
    assert_eq!(count(db, "SELECT count(*) FROM accounts WHERE email_address IS NOT NULL"), 3);
}

/// The view runs as its owner, so on Postgres a table with row-level security is refused (at
/// apply, before anything changes); an `ignore` rule matching the old name is refused while the
/// feature is in flight.
pub fn table_rename_refusals(db: &mut dyn Database) {
    apply_stage(db, TABLE_RENAME, FEATURE, Stage::Off).unwrap();
    let ignoring = format!("{TABLE_RENAME}\nignore {{\n  views = [\"users\"]\n}}\n");
    let err = plan_stage(db, &ignoring, FEATURE, Stage::Expand).unwrap_err().to_string();
    assert!(err.contains("ignore rule matches users"), "{err}");
    if db.dialect().name() != "postgres" {
        return;
    }
    db.execute_script("ALTER TABLE users ENABLE ROW LEVEL SECURITY").unwrap();
    let err = apply_stage(db, TABLE_RENAME, FEATURE, Stage::Expand).unwrap_err().to_string();
    assert!(err.contains("row-level security"), "{err}");
    assert!(db.query_scalar("SELECT count(*) FROM users").is_ok(), "nothing changed");
}
