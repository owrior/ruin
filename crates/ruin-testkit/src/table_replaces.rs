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
    // A rollback and expand again keep them, without granting again what is held.
    let (plan, _) = apply_stage(db, &schema, FEATURE, Stage::Off).unwrap();
    assert!(
        !plan.logical.ops().any(|op| matches!(op, LogicalOp::GrantPrivileges { .. })),
        "{}",
        plan.logical.explain()
    );
    assert!(can(db, &hand, "users", "SELECT"));
    apply_stage(db, &schema, FEATURE, Stage::Expand).unwrap();
    assert!(can(db, &hand, "users", "SELECT"));
    apply_stage(db, &schema, FEATURE, Stage::Migrate).unwrap();
    apply_stage(db, &schema, FEATURE, Stage::Contract).unwrap();
    assert!(can(db, &reader, "accounts", "SELECT"));
    // Forced back from contract: the view comes back with the table's privileges.
    let (plan, _) = apply_stage_forced(db, &schema, FEATURE, Stage::Migrate, true).unwrap();
    assert!(can(db, &reader, "users", "SELECT"), "after going back:\n{}", plan.logical.explain());
    assert!(can(db, &reader, "users", "INSERT"));
    crate::drop_roles(db, &[&reader, &hand]);
}

/// On Postgres the view's owner is the table's, so a table owned by the app's role stays usable
/// through the old name by that role (its rights come with ownership, not a grant to copy).
pub fn table_rename_keeps_the_owner(db: &mut dyn Database) {
    if db.dialect().name() != "postgres" {
        return;
    }
    let owner = format!(
        "ruin_rn_owner_{}_{}",
        std::process::id(),
        crate::NEXT_ROLE_SET.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    );
    crate::drop_roles(db, &[&owner]);
    apply_stage(db, TABLE_RENAME, FEATURE, Stage::Off).unwrap();
    db.execute_script(&format!(
        "CREATE ROLE \"{owner}\"; ALTER TABLE users OWNER TO \"{owner}\"; ALTER TABLE posts OWNER TO \"{owner}\""
    ))
    .unwrap();
    apply_stage(db, TABLE_RENAME, FEATURE, Stage::Expand).unwrap();
    db.execute_script(&format!(
        "SET ROLE \"{owner}\"; INSERT INTO users (id, email) VALUES (1, 'a'); UPDATE users SET email = 'b'; RESET ROLE"
    ))
    .unwrap_or_else(|e| {
        let _ = db.execute_script("RESET ROLE");
        panic!("the owner writes through the view: {e}")
    });
    assert_eq!(value(db, "SELECT email FROM accounts WHERE id = 1").as_deref(), Some("b"));
    // Back to off and forward again (the view made again) and on to contract.
    for stage in [Stage::Off, Stage::Expand, Stage::Migrate, Stage::Contract] {
        apply_stage(db, TABLE_RENAME, FEATURE, stage).unwrap();
    }
    db.execute_script("ALTER TABLE accounts OWNER TO CURRENT_USER; ALTER TABLE posts OWNER TO CURRENT_USER")
        .unwrap();
    crate::drop_roles(db, &[&owner]);
}

/// Views written against the old name keep working at every stage: from expand they read the
/// table under its new name (the old one as alias), so contract's drop of the compatibility view
/// leaves them intact.
pub fn table_rename_keeps_old_form_views(db: &mut dyn Database) {
    let schema = format!(
        "{TABLE_RENAME}\nview \"old_form\" {{\n  sql = \"SELECT u.id, v.email FROM users u JOIN users AS v ON v.id = u.id\"\n}}\n"
    );
    apply_stage(db, &schema, FEATURE, Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a')").unwrap();
    for stage in [Stage::Expand, Stage::Off, Stage::Expand, Stage::Migrate, Stage::Contract] {
        let (plan, _) = apply_stage(db, &schema, FEATURE, stage).unwrap_or_else(|e| panic!("{stage}: {e}"));
        assert_eq!(count(db, "SELECT count(*) FROM old_form"), 1, "{stage}:\n{}", plan.logical.explain());
    }
}

/// A generated enum check keeps its name across a rename, but gives way when a new table under
/// the old name wants it (check names are database-wide on MySQL).
pub fn renamed_enum_checks_make_way(db: &mut dyn Database) {
    let users = |name: &str, extra: &str| {
        format!(
            "table \"{name}\" {{\n{extra}  column \"id\" {{ type = int }}\n  column \"status\" {{ type = enum.st }}\n  primary_key {{ columns = [column.id] }}\n}}\n"
        )
    };
    let e = "enum \"st\" {\n  values = [\"a\", \"b\"]\n}\n";
    let apply = |db: &mut dyn Database, src: &str| {
        let schema = ruin_hcl::parse_str(src).unwrap();
        crate::apply_converged(db, &schema, &ruin_core::PlanOptions::default());
    };
    apply(db, &format!("{e}{}", users("users", "")));
    db.execute_script("INSERT INTO users (id, status) VALUES (1, 'a')").unwrap();
    apply(db, &format!("{e}{}", users("accounts", "  renamed_from = \"users\"\n")));
    apply(db, &format!("{e}{}{}", users("accounts", ""), users("users", "")));
    db.execute_script("INSERT INTO users (id, status) VALUES (1, 'b')").unwrap();
    assert!(
        db.execute_script("INSERT INTO accounts (id, status) VALUES (2, 'z')").is_err(),
        "still enforced"
    );
    assert!(db.execute_script("INSERT INTO users (id, status) VALUES (2, 'z')").is_err(), "enforced");

    // The same through a table-level `replaces`, finished, then the old name reused.
    let src = format!(
        "feature \"r\" {{ lifecycle = true }}\n{e}{}",
        users("people", "  replaces {\n    table   = table.users\n    feature = r\n  }\n")
    );
    for stage in [Stage::Off, Stage::Expand, Stage::Migrate, Stage::Contract] {
        apply_stage(db, &src, "r", stage).unwrap_or_else(|e| panic!("{stage}: {e}"));
    }
    apply(db, &format!("{e}{}{}{}", users("people", ""), users("accounts", ""), users("users", "")));
    assert!(db.execute_script("INSERT INTO people (id, status) VALUES (9, 'z')").is_err(), "enforced");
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

/// A column moved out of a table (a split) before the table is renamed (the rename requires the
/// move's contract): while the rename is at off the move works on the table's old name.
pub fn table_rename_after_a_move(db: &mut dyn Database) {
    let schema = r#"
feature "move_bio" { lifecycle = true }
feature "rename_users" {
  lifecycle = true
  requires  = [feature.move_bio.contract]
}

table "accounts" {
  replaces {
    table   = table.users
    feature = rename_users
  }
  column "id" { type = bigint }
  column "email" { type = varchar(100) }
  primary_key { columns = [column.id] }
}

table "profiles" {
  from { feature = move_bio }
  column "id" { type = bigint }
  column "bio" {
    type = varchar(100)
    replaces {
      column  = table.accounts.column.bio
      feature = move_bio
      sync    = "forward"
    }
  }
  primary_key { columns = [column.id] }
  foreign_key "profiles_id_fkey" {
    columns    = [column.id]
    references = [table.accounts.column.id]
    on_delete  = cascade
  }
}
"#;
    apply_stage(db, schema, "move_bio", Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email, bio) VALUES (1, 'a', 'hello')").unwrap();
    for stage in [Stage::Expand, Stage::Migrate, Stage::Contract] {
        apply_stage(db, schema, "move_bio", stage).unwrap_or_else(|e| panic!("move_bio {stage}: {e}"));
    }
    assert_eq!(value(db, "SELECT bio FROM profiles WHERE id = 1").as_deref(), Some("hello"));
    let at = |db: &mut dyn Database, stage: Stage| {
        let overrides = [("move_bio", "contract"), ("rename_users", stage.as_str())];
        crate::plan_features(db, schema, &overrides)
    };
    for stage in [Stage::Expand, Stage::Migrate] {
        let plan = at(db, stage);
        ruin_core::state::apply(db, &plan).unwrap_or_else(|e| panic!("rename_users {stage}: {e}"));
    }
    db.execute_script("INSERT INTO users (id, email) VALUES (2, 'b')").unwrap();
    assert_eq!(count(db, "SELECT count(*) FROM accounts"), 2);
}

/// A data block's `ref()` naming the renamed table follows it to the old name before expand.
pub fn table_rename_keeps_data_refs(db: &mut dyn Database) {
    let schema = r#"
feature "rename_levels" { lifecycle = true }

table "tiers" {
  replaces {
    table   = table.levels
    feature = rename_levels
  }
  column "id" { type = int }
  column "code" { type = varchar(20) }
  primary_key { columns = [column.id] }
  unique "tiers_code_key" { columns = [column.code] }
}

table "subs" {
  column "id" { type = int }
  column "tier_id" { type = int }
  primary_key { columns = [column.id] }
  foreign_key "subs_tier_fk" {
    columns    = [column.tier_id]
    references = [table.tiers.column.id]
  }
}

data "tiers" {
  table = table.tiers
  key   = [column.code]
  rows  = [
    { id = 1, code = "free" },
    { id = 2, code = "pro" },
  ]
}

data "subs" {
  table = table.subs
  key   = [column.id]
  rows  = [
    { id = 10, tier_id = ref(table.tiers, "pro") },
  ]
}
"#;
    for stage in [Stage::Off, Stage::Expand, Stage::Off, Stage::Expand, Stage::Migrate, Stage::Contract] {
        apply_stage(db, schema, "rename_levels", stage).unwrap_or_else(|e| panic!("{stage}: {e}"));
        assert_eq!(value(db, "SELECT tier_id FROM subs WHERE id = 10").as_deref(), Some("2"), "{stage}");
    }
}

/// A CTE named like the old table shadows it: the view keeps reading the CTE at every stage.
pub fn table_rename_leaves_ctes_alone(db: &mut dyn Database) {
    let schema = format!(
        "{TABLE_RENAME}\nview \"shadowed\" {{\n  sql = \"WITH users AS (SELECT id FROM accounts WHERE id > 1) SELECT users.id FROM users\"\n}}\n"
    );
    // (Before expand the table has the CTE's name: the view is added once it doesn't.)
    apply_stage(db, TABLE_RENAME, FEATURE, Stage::Off).unwrap();
    db.execute_script(
        "INSERT INTO users (id, email) VALUES (1, 'a'); INSERT INTO users (id, email) VALUES (2, 'b')",
    )
    .unwrap();
    for stage in [Stage::Expand, Stage::Migrate, Stage::Contract] {
        apply_stage(db, &schema, FEATURE, stage).unwrap_or_else(|e| panic!("{stage}: {e}"));
        assert_eq!(count(db, "SELECT count(*) FROM shadowed"), 1, "{stage}");
    }
}

/// An old-form view reading a column a `replaces` retires, in the same feature as the rename or
/// in a later one: the view is mapped to the new table name first, then switched to the new
/// column (keeping its output name).
pub fn table_rename_old_form_views_follow_column_replaces(db: &mut dyn Database) {
    let with_column = |extra_feature: &str, column_feature: &str| {
        TABLE_RENAME
            .replace(
                "feature \"rename_users\" { lifecycle = true }",
                &format!("feature \"rename_users\" {{ lifecycle = true }}\n{extra_feature}"),
            )
            .replace(
                "  column \"name\" {\n    type    = varchar(100)\n    null    = false\n    default = \"anon\"\n  }\n",
                &format!(
                    "  column \"full_name\" {{\n    type    = varchar(100)\n    null    = false\n    default = \"anon\"\n    replaces {{\n      column  = column.name\n      feature = {column_feature}\n    }}\n  }}\n"
                ),
            )
            + "\nview \"old_v\" {\n  sql = \"SELECT users.id, users.name FROM users\"\n}\n"
    };
    let check = |db: &mut dyn Database, what: &str| {
        assert_eq!(value(db, "SELECT name FROM old_v WHERE id = 1").as_deref(), Some("ann"), "{what}");
    };

    // One feature renames the table and replaces the column.
    let one = with_column("", FEATURE);
    assert!(one.contains("full_name"), "{one}");
    apply_stage(db, &one, FEATURE, Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email, name) VALUES (1, 'a', 'ann')").unwrap();
    for stage in [Stage::Expand, Stage::Off, Stage::Expand, Stage::Migrate, Stage::Contract] {
        apply_stage(db, &one, FEATURE, stage).unwrap_or_else(|e| panic!("one feature, {stage}: {e}"));
        check(db, &format!("one feature, {stage}"));
    }
}

/// [`table_rename_old_form_views_follow_column_replaces`] with the column replaced by a feature
/// that runs once the rename has reached contract.
pub fn table_rename_then_column_replace_old_form_views(db: &mut dyn Database) {
    let src = TABLE_RENAME
        .replace(
            "feature \"rename_users\" { lifecycle = true }",
            "feature \"rename_users\" { lifecycle = true }\nfeature \"full_names\" {\n  lifecycle = true\n  requires  = [feature.rename_users.contract]\n}",
        )
        .replace(
            "  column \"name\" {\n    type    = varchar(100)\n    null    = false\n    default = \"anon\"\n  }\n",
            "  column \"full_name\" {\n    type    = varchar(100)\n    null    = false\n    default = \"anon\"\n    replaces {\n      column  = column.name\n      feature = full_names\n    }\n  }\n",
        )
        + "\nview \"old_v\" {\n  sql = \"SELECT users.id, users.name FROM users\"\n}\n";
    assert!(src.contains("full_names\n    }"), "{src}");
    let at = |db: &mut dyn Database, rename: Stage, column: Stage| {
        let (plan, _) =
            crate::plan_stages(db, &src, &[("rename_users", rename), ("full_names", column)], false, false)
                .unwrap();
        ruin_core::state::apply(db, &plan)
            .unwrap_or_else(|e| panic!("{rename}/{column}: {e}\n{}", plan.logical.explain()));
        assert_eq!(
            value(db, "SELECT name FROM old_v WHERE id = 1").as_deref(),
            Some("ann"),
            "{rename}/{column}"
        );
    };
    at_off(db, &src);
    db.execute_script("INSERT INTO users (id, email, name) VALUES (1, 'a', 'ann')").unwrap();
    for stage in [Stage::Expand, Stage::Migrate, Stage::Contract] {
        at(db, stage, Stage::Off);
    }
    for stage in [Stage::Expand, Stage::Migrate] {
        at(db, Stage::Contract, stage);
    }
    // The column's contract fills full_name first: the catch-up has copied it by migrate.
    at(db, Stage::Contract, Stage::Contract);
}

fn at_off(db: &mut dyn Database, src: &str) {
    let (plan, _) = crate::plan_stages(
        db,
        src,
        &[("rename_users", Stage::Off), ("full_names", Stage::Off)],
        false,
        false,
    )
    .unwrap();
    ruin_core::state::apply(db, &plan).unwrap();
}

/// MySQL's own syntax in an old-form view is parsed and rewritten too.
pub fn table_rename_rewrites_mysql_syntax(db: &mut dyn Database) {
    if db.dialect().name() != "mysql" {
        return;
    }
    let schema = format!(
        "{TABLE_RENAME}\nview \"forced\" {{\n  sql = \"SELECT id FROM users FORCE INDEX (PRIMARY)\"\n}}\n\
         view \"straight\" {{\n  sql = \"SELECT STRAIGHT_JOIN a.id FROM users a JOIN users b ON a.id = b.id\"\n}}\n"
    );
    apply_stage(db, &schema, FEATURE, Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a')").unwrap();
    for stage in [Stage::Expand, Stage::Migrate, Stage::Contract] {
        apply_stage(db, &schema, FEATURE, stage).unwrap_or_else(|e| panic!("{stage}: {e}"));
        assert_eq!(count(db, "SELECT count(*) FROM forced"), 1, "{stage}");
        assert_eq!(count(db, "SELECT count(*) FROM straight"), 1, "{stage}");
    }
}

/// The plan refuses to take a name away while a view still reads it, whatever left the view
/// that way (here the files' rewrite is bypassed: the view is put back in its old form after
/// loading).
pub fn stranded_views_are_refused(db: &mut dyn Database) {
    for stage in [Stage::Off, Stage::Expand, Stage::Migrate] {
        apply_stage(db, TABLE_RENAME, FEATURE, stage).unwrap();
    }
    // A reference no rewrite can take (qualified with a catalog too), and SQL that doesn't parse.
    let ns = ruin_core::state::current_state(db).unwrap().namespace.unwrap_or_default();
    let refused = |db: &mut dyn Database, stage: &str, sql: String, name: &str| {
        let overrides = [(FEATURE.to_string(), stage.to_string())].into_iter().collect();
        let mut loaded = ruin_hcl::parse_str_with(TABLE_RENAME, &overrides).unwrap();
        loaded
            .schema
            .views
            .insert("stranded".into(), ruin_core::View::new("stranded", sql.clone(), Vec::new()));
        let current = ruin_core::state::current_state_for(db, &loaded.schema).unwrap();
        let options = ruin_core::PlanOptions {
            bindings: loaded.bindings.clone(),
            feature_stages: loaded.stages.clone(),
            recorded_stages: ruin_core::state::read_feature_stages(db).unwrap(),
            ..ruin_core::PlanOptions::default()
        };
        let err = ruin_core::plan(&current, &loaded.schema, db.dialect(), &options).unwrap_err().to_string();
        assert!(err.contains(&format!("view stranded: still reads {name}")), "{sql}: {err}");
    };
    refused(db, "contract", format!("SELECT u.id FROM cat.{ns}.users u"), "users");
    refused(db, "contract", "SELECT id FROM users WHERE id = ??? 1".into(), "users");
    // A rollback renaming the table back while a view reads the new name.
    refused(db, "off", format!("SELECT a.id FROM cat.{ns}.accounts a"), "accounts");
    // And a forced one from contract, which renames the table straight back.
    apply_stage(db, TABLE_RENAME, FEATURE, Stage::Contract).unwrap();
    refused(db, "off", format!("SELECT a.id FROM cat.{ns}.accounts a"), "accounts");
}

/// Old-form views naming the table with its schema (`public.users`, `<db>.users`, `main.users`)
/// are rewritten too.
pub fn table_rename_rewrites_qualified_names(db: &mut dyn Database) {
    let schema_name = match db.dialect().name() {
        "postgres" => value(db, "SELECT current_schema()").unwrap(),
        "mysql" => value(db, "SELECT DATABASE()").unwrap(),
        _ => "main".to_string(),
    };
    let schema = format!(
        "{TABLE_RENAME}\nview \"qualified\" {{\n  sql = \"SELECT u.id FROM {schema_name}.users u\"\n}}\n"
    );
    apply_stage(db, &schema, FEATURE, Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a')").unwrap();
    for stage in [Stage::Expand, Stage::Off, Stage::Expand, Stage::Migrate, Stage::Contract] {
        apply_stage(db, &schema, FEATURE, stage).unwrap_or_else(|e| panic!("{stage}: {e}"));
        assert_eq!(count(db, "SELECT count(*) FROM qualified"), 1, "{stage}");
    }
}

/// A non-recursive CTE named like the table reads the real table in its own body: that body is
/// rewritten, the main query (reading the CTE) is not.
pub fn table_rename_self_named_ctes(db: &mut dyn Database) {
    let schema = format!(
        "{TABLE_RENAME}\nview \"own\" {{\n  sql = \"WITH users AS (SELECT id FROM users WHERE id > 1) SELECT users.id FROM users\"\n}}\n"
    );
    // SQLite resolves a CTE's own name inside its body to the CTE ("circular reference").
    if db.dialect().name() == "sqlite" {
        return;
    }
    apply_stage(db, &schema, FEATURE, Stage::Off).unwrap();
    db.execute_script(
        "INSERT INTO users (id, email) VALUES (1, 'a'); INSERT INTO users (id, email) VALUES (2, 'b')",
    )
    .unwrap();
    for stage in [Stage::Expand, Stage::Off, Stage::Expand, Stage::Migrate, Stage::Contract] {
        apply_stage(db, &schema, FEATURE, stage).unwrap_or_else(|e| panic!("{stage}: {e}"));
        assert_eq!(count(db, "SELECT count(*) FROM own"), 1, "{stage}");
    }
}

/// A view reading a table of the same name in another schema (Postgres) or database (MySQL) is
/// not the renamed table's: it is left as written at every stage, and through a forced
/// rollback from contract.
pub fn table_rename_leaves_other_schemas_alone(db: &mut dyn Database) {
    let other = format!(
        "ruin_archive_{}_{}",
        std::process::id(),
        crate::NEXT_ROLE_SET.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    );
    let (create, drop) = match db.dialect().name() {
        "postgres" => (
            format!(
                "CREATE SCHEMA {other}; CREATE TABLE {other}.users (id int); INSERT INTO {other}.users VALUES (7), (8)"
            ),
            format!("DROP SCHEMA {other} CASCADE"),
        ),
        "mysql" => (
            format!(
                "CREATE DATABASE {other}; CREATE TABLE {other}.users (id int); INSERT INTO {other}.users VALUES (7), (8)"
            ),
            format!("DROP DATABASE {other}"),
        ),
        _ => return,
    };
    db.execute_script(&create).unwrap();
    let schema = format!(
        "{TABLE_RENAME}\nview \"archived\" {{\n  sql = \"SELECT a.id FROM {other}.users a\"\n}}\n\
         view \"current_ids\" {{\n  sql = \"SELECT u.id FROM users u\"\n}}\n"
    );
    apply_stage(db, &schema, FEATURE, Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a')").unwrap();
    let check = |db: &mut dyn Database, what: &str| {
        assert_eq!(count(db, "SELECT count(*) FROM archived"), 2, "{what}");
        assert_eq!(count(db, "SELECT count(*) FROM current_ids"), 1, "{what}");
    };
    for stage in [Stage::Expand, Stage::Off, Stage::Expand, Stage::Migrate, Stage::Contract] {
        apply_stage(db, &schema, FEATURE, stage).unwrap_or_else(|e| panic!("{stage}: {e}"));
        check(db, stage.as_str());
    }
    apply_stage_forced(db, &schema, FEATURE, Stage::Off, true).unwrap_or_else(|e| panic!("forced off: {e}"));
    check(db, "forced back to off");
    // The views go first: the other schema's table is held by one.
    apply_stage(db, TABLE_RENAME, FEATURE, Stage::Off).unwrap();
    db.execute_script(&drop).unwrap();
}

/// A view with a `before` block over the renamed table: its own SQL for the stages before its
/// feature's stage, the final shape from then on, both mapped to the name the table has.
pub fn table_rename_with_before_views(db: &mut dyn Database) {
    let schema = format!(
        "{TABLE_RENAME}\nview \"ids\" {{\n  sql = \"SELECT a.id, a.email FROM accounts a\"\n  before {{\n    feature = rename_users\n    sql     = \"SELECT u.id, u.email FROM users u\"\n  }}\n}}\n"
    );
    apply_stage(db, &schema, FEATURE, Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a')").unwrap();
    for stage in [Stage::Expand, Stage::Off, Stage::Expand, Stage::Migrate, Stage::Contract] {
        apply_stage(db, &schema, FEATURE, stage).unwrap_or_else(|e| panic!("{stage}: {e}"));
        assert_eq!(count(db, "SELECT count(*) FROM ids"), 1, "{stage}");
    }
    apply_stage_forced(db, &schema, FEATURE, Stage::Migrate, true).unwrap();
    assert_eq!(count(db, "SELECT count(*) FROM ids"), 1, "forced back to migrate");
}

/// `feature finish` rewrites a view naming the table with the databases' schema (`main.users`,
/// `public.users`, `<db>.users`), so the files plan clean afterwards; not knowing the schema, it
/// refuses, naming the view.
pub fn finish_rewrites_qualified_views(db: &mut dyn Database) {
    let ns = ruin_core::state::current_state(db).unwrap().namespace.expect("introspection names the schema");
    let src = format!(
        "{TABLE_RENAME}\nview \"qualified\" {{\n  sql = \"SELECT u.id, u.email FROM {ns}.users u\"\n}}\n"
    );
    apply_stage(db, &src, FEATURE, Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a')").unwrap();
    for stage in [Stage::Expand, Stage::Migrate, Stage::Contract] {
        apply_stage(db, &src, FEATURE, stage).unwrap();
    }
    let overrides = [(FEATURE.to_string(), "contract".to_string())].into_iter().collect();
    let at_contract = ruin_hcl::parse_str_with(&src, &overrides).unwrap();
    let base = ruin_hcl::finish_inputs(&at_contract, FEATURE, &|_, _, _| None).unwrap();

    let mut unknown = base.clone();
    let err = ruin_hcl::finish_qualified_views(
        &at_contract,
        FEATURE,
        &mut unknown,
        ruin_core::views::InSchema::Unknown,
    )
    .unwrap_err();
    assert!(err.contains("view qualified"), "{err}");

    let mut inputs = base;
    let fold = ruin_core::views::Fold::of(db.dialect().name());
    ruin_hcl::finish_qualified_views(
        &at_contract,
        FEATURE,
        &mut inputs,
        ruin_core::views::InSchema::Named(&ns, fold),
    )
    .unwrap();
    let (out, _) = ruin_hcl::finish_feature(&src, FEATURE, &inputs).unwrap();
    assert!(!out.contains(&format!("{ns}.users")), "{out}");
    let finished = ruin_hcl::parse_str(&out).unwrap();
    let current = ruin_core::state::current_state_for(db, &finished).unwrap();
    let plan =
        ruin_core::plan(&current, &finished, db.dialect(), &ruin_core::PlanOptions::default()).unwrap();
    assert!(plan.is_empty(), "after finish:\n{}\n{out}", plan.logical.explain());
    assert_eq!(count(db, "SELECT count(*) FROM qualified"), 1);
}
