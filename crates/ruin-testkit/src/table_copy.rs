//! Table rebuild, copy mode: a table copied into a new shape through a lifecycle feature, the
//! shadow swapped in at contract and the old table kept current until `feature finish` (see
//! `docs/design/table-copy.md`).

use ruin_core::lifecycle::Stage;
use ruin_core::{Database, Hazard, LogicalOp, Plan};

use crate::{apply_stage, apply_stage_forced, explain, plan_stage, value};

/// `users.id` widened from `int` to `bigint` by a rebuild, with a table referencing it, an index,
/// an enum column (on MySQL and SQLite a generated check, whose name MySQL can't move), and a
/// view reading it.
pub const TABLE_REBUILD: &str = r#"
feature "widen_user_id" { lifecycle = true }

enum "user_status" {
  values = ["active", "closed"]
}

table "users" {
  rebuild {
    feature    = widen_user_id
    batch_size = 2
    before {
      column "id" { type = int }
    }
  }

  column "id" { type = bigint }
  column "email" { type = varchar(100) }
  column "name" {
    type    = varchar(100)
    null    = false
    default = "anon"
  }
  column "status" {
    type    = enum.user_status
    null    = false
    default = "active"
  }

  primary_key { columns = [column.id] }

  index "users_email_idx" {
    columns = [column.email]
  }
}

table "orders" {
  column "id" { type = int }
  column "user_id" { type = bigint }

  primary_key { columns = [column.id] }

  foreign_key "orders_user_fk" {
    columns    = [column.user_id]
    references = [table.users.column.id]
    on_delete  = cascade
  }
}

view "user_emails" {
  sql = "SELECT users.id, users.email FROM users"
}
"#;

pub const REBUILD_FEATURE: &str = "widen_user_id";

/// The schema after `ruin feature finish widen_user_id`: the `rebuild` block and the feature gone.
pub fn finished(schema: &str) -> String {
    let start = schema.find("  rebuild {").expect("a rebuild block");
    let end = start + schema[start..].find("\n  }\n").expect("its end") + "\n  }\n".len();
    let out = format!("{}{}", &schema[..start], &schema[end..]);
    out.replace("feature \"widen_user_id\" { lifecycle = true }\n", "")
}

fn count(db: &mut dyn Database, sql: &str) -> i64 {
    value(db, sql).and_then(|v| v.parse().ok()).unwrap_or(-1)
}

fn copies(db: &dyn Database) -> bool {
    db.dialect().name() != "sqlite"
}

/// Rows of `users` and the shadow (or the old table) agree.
fn same_rows(db: &mut dyn Database, other: &str) {
    let mine = db.query_rows("SELECT id, email, name, status FROM users ORDER BY id").unwrap();
    let theirs = db.query_rows(&format!("SELECT id, email, name, status FROM {other} ORDER BY id")).unwrap();
    assert_eq!(mine, theirs, "users and {other} differ");
}

/// Old and new app versions write: inserts, an update, a delete (cascading to orders).
fn writes(db: &mut dyn Database, base: i64) {
    db.execute_script(&format!(
        "INSERT INTO users (id, email) VALUES ({base}, 'u{base}@example.com'), ({}, 'u{}@example.com')",
        base + 1,
        base + 1
    ))
    .unwrap();
    db.execute_script(&format!("INSERT INTO orders (id, user_id) VALUES ({base}, {base})")).unwrap();
    db.execute_script(&format!("UPDATE users SET email = 'upd{base}' WHERE id = {}", base + 1)).unwrap();
    db.execute_script(&format!("INSERT INTO orders (id, user_id) VALUES ({}, {})", base + 1, base + 1))
        .unwrap();
    db.execute_script(&format!("DELETE FROM users WHERE id = {}", base + 1)).unwrap();
    assert_eq!(count(db, &format!("SELECT count(*) FROM orders WHERE id = {}", base + 1)), 0, "cascade");
}

fn has_op(plan: &Plan, f: impl Fn(&LogicalOp) -> bool) -> bool {
    plan.logical.ops().any(f)
}

/// Walks the rebuild through every stage with writes in between, rolls back from contract and
/// forward again, then finishes; returns the plans as snapshot text.
pub fn table_rebuild_lifecycle(db: &mut dyn Database) -> String {
    let mut out = String::new();
    let shadow = "_ruin_copy_users";
    let old = "_ruin_old_users";
    let mut step = |db: &mut dyn Database, schema: &str, stage: Stage, force: bool| {
        let (plan, _) = apply_stage_forced(db, schema, REBUILD_FEATURE, stage, force).unwrap();
        out.push_str(&format!("=== {stage}\n{}\n\n{}\n", explain(&plan, db), plan.physical.to_sql()));
        plan
    };
    step(db, TABLE_REBUILD, Stage::Off, false);
    db.execute_script(
        "INSERT INTO users (id, email) VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'd'), (5, 'e')",
    )
    .unwrap();
    db.execute_script("INSERT INTO orders (id, user_id) VALUES (1, 1), (2, 2)").unwrap();

    let plan = step(db, TABLE_REBUILD, Stage::Expand, false);
    assert!(!plan.is_destructive(), "{}", plan.logical.explain());
    if copies(db) {
        assert!(has_op(&plan, |op| matches!(op, LogicalOp::CopyRows { .. })), "{}", plan.logical.explain());
        same_rows(db, shadow);
    }
    writes(db, 10);
    if copies(db) {
        same_rows(db, shadow);
    }
    // A rollback to off drops the shadow (derived: not destructive), and forward again copies anew.
    let plan = step(db, TABLE_REBUILD, Stage::Off, false);
    assert!(!plan.is_destructive(), "{}", plan.logical.explain());
    assert!(db.query_scalar(&format!("SELECT count(*) FROM {shadow}")).is_err(), "the shadow is gone");
    step(db, TABLE_REBUILD, Stage::Expand, false);
    if copies(db) {
        same_rows(db, shadow);
    }
    let plan = step(db, TABLE_REBUILD, Stage::Migrate, false);
    if copies(db) {
        assert!(
            has_op(&plan, |op| matches!(op, LogicalOp::VerifyCopied { .. })),
            "{}",
            plan.logical.explain()
        );
    }
    writes(db, 20);

    // Contract swaps the shadow in: nothing is dropped (except, on MySQL, the child's column is
    // widened, which needs the feature's approval).
    let (plan, _) = plan_stage(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Contract).unwrap();
    let hazards: Vec<String> = plan.hazards().iter().map(Hazard::to_string).collect();
    assert!(!hazards.iter().any(|h| h.contains("DATA LOSS")), "{hazards:?}");
    if db.dialect().name() == "mysql" {
        assert!(hazards.iter().any(|h| h.contains("orders.user_id")), "{hazards:?}");
        assert!(!plan.unapproved_destructive(&[]).is_empty());
        assert!(plan.unapproved_destructive(&[REBUILD_FEATURE.to_string()]).is_empty());
    } else {
        assert!(!plan.is_destructive(), "{hazards:?}");
    }
    step(db, TABLE_REBUILD, Stage::Contract, false);
    // The view and the foreign key work on the new table.
    db.execute_script("INSERT INTO users (id, email) VALUES (30, 'thirty')").unwrap();
    db.execute_script("INSERT INTO orders (id, user_id) VALUES (30, 30)").unwrap();
    assert_eq!(count(db, "SELECT count(*) FROM user_emails WHERE id = 30"), 1);
    db.execute_script("DELETE FROM users WHERE id = 30").unwrap();
    assert_eq!(count(db, "SELECT count(*) FROM orders WHERE id = 30"), 0, "cascade from the new table");
    if copies(db) {
        writes(db, 40);
        // The reverse triggers keep the old table current.
        same_rows(db, old);
    } else {
        // SQLite keeps the old table without triggers: a rollback loses this.
        db.execute_script("INSERT INTO users (id, email) VALUES (40, 'lost')").unwrap();
    }

    // Back from contract (`--allow-backward`): the old table swaps back in with every write
    // (SQLite: restored as at contract, losing the writes since, which needs approval).
    let (plan, _) =
        crate::plan_stage_forced(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Migrate, false, true).unwrap();
    match db.dialect().name() {
        "postgres" => assert!(!plan.is_destructive(), "{}", plan.logical.explain()),
        // MySQL narrows the child's column back (copying the table); SQLite loses the writes
        // since contract. Either needs the feature's approval.
        _ => {
            assert!(!plan.unapproved_destructive(&[]).is_empty(), "{}", plan.logical.explain());
            assert!(plan.unapproved_destructive(&[REBUILD_FEATURE.to_string()]).is_empty());
        }
    }
    step(db, TABLE_REBUILD, Stage::Migrate, true);
    if !copies(db) {
        assert_eq!(count(db, "SELECT count(*) FROM users WHERE id = 40"), 0, "lost on SQLite");
    }
    if copies(db) {
        assert_eq!(count(db, "SELECT count(*) FROM users WHERE id = 40"), 1, "a write since contract");
        same_rows(db, shadow);
        writes(db, 50);
        same_rows(db, shadow);
    }
    step(db, TABLE_REBUILD, Stage::Contract, false);
    // The new shape takes 64-bit ids, through the foreign key too.
    db.execute_script("INSERT INTO users (id, email) VALUES (3000000000, 'big')").unwrap();
    db.execute_script("INSERT INTO orders (id, user_id) VALUES (60, 3000000000)").unwrap();
    assert_eq!(count(db, "SELECT count(*) FROM user_emails WHERE id = 3000000000"), 1);
    db.execute_script("DELETE FROM users WHERE id = 3000000000").unwrap();
    assert_eq!(count(db, "SELECT count(*) FROM orders WHERE id = 60"), 0, "cascade from the new table");
    if copies(db) {
        // A write the old shape can't take is skipped (the old table diverges), never failed;
        // rolling back is then refused.
        db.execute_script("INSERT INTO users (id, email) VALUES (3000000001, 'big')").unwrap();
        let err = crate::plan_stage_forced(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Migrate, false, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("missed writes"), "{err}");
    }

    // `feature finish`: the old table goes, as DATA LOSS.
    let done = finished(TABLE_REBUILD);
    let loaded = ruin_hcl::parse_str(&done).unwrap();
    let current = ruin_core::state::current_state_for(db, &loaded).unwrap();
    let options = ruin_core::PlanOptions {
        recorded_stages: crate::read_feature_stages(db).unwrap(),
        ..Default::default()
    };
    let plan = ruin_core::plan(&current, &loaded, db.dialect(), &options).unwrap();
    assert!(
        plan.hazards().iter().any(|h| matches!(h, Hazard::DataLoss(d) if d.contains(old))),
        "{}",
        plan.logical.explain()
    );
    // It belongs to the feature (gone from the files): `--allow-destructive=<feature>` covers it.
    assert!(
        plan.unapproved_destructive(&[REBUILD_FEATURE.to_string()]).is_empty(),
        "{:?}",
        plan.destructive_changes()
    );
    assert!(
        plan.logical
            .nodes
            .iter()
            .any(|n| matches!(&n.op, LogicalOp::DropTable { table } if table.name == old)
                && n.feature.as_deref() == Some(REBUILD_FEATURE)),
        "{}",
        plan.logical.explain()
    );
    crate::apply_converged(db, &loaded, &ruin_core::PlanOptions::default());
    out.push_str(&format!("=== finished\n{}\n\n{}\n", explain(&plan, db), plan.physical.to_sql()));
    assert!(db.query_scalar(&format!("SELECT count(*) FROM {old}")).is_err(), "the old table is gone");
    assert!(db.read_meta(&ruin_core::table_copy::cursor_key("users")).unwrap().is_none());
    out
}

/// A rebuild is checked: the new key must be unique on existing rows before anything is
/// installed, and other features may not change the table meanwhile.
pub fn table_rebuild_is_checked(db: &mut dyn Database) {
    // The email index turns unique with the rebuild.
    let keyed = TABLE_REBUILD
        .replace(
            "      column \"id\" { type = int }\n",
            "      column \"id\" { type = int }\n      index \"users_email_idx\" {\n        columns = [column.email]\n      }\n",
        )
        .replace(
            "  index \"users_email_idx\" {\n    columns = [column.email]\n  }",
            "  index \"users_email_idx\" {\n    columns = [column.email]\n    unique  = true\n  }",
        );
    apply_stage(db, &keyed, REBUILD_FEATURE, Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'same'), (2, 'same')").unwrap();
    let stage = if copies(db) { Stage::Expand } else { Stage::Contract };
    let err = if copies(db) {
        apply_stage(db, &keyed, REBUILD_FEATURE, stage).unwrap_err().to_string()
    } else {
        for s in [Stage::Expand, Stage::Migrate] {
            apply_stage(db, &keyed, REBUILD_FEATURE, s).unwrap();
        }
        apply_stage(db, &keyed, REBUILD_FEATURE, stage).unwrap_err().to_string()
    };
    assert!(err.contains("rows sharing (email)"), "{err}");
    assert!(db.query_scalar("SELECT count(*) FROM _ruin_copy_users").is_err(), "nothing installed");
    db.execute_script("UPDATE users SET email = 'other' WHERE id = 2").unwrap();
    apply_stage(db, &keyed, REBUILD_FEATURE, stage).unwrap();
    // Writes breaking the new key fail from expand on.
    if copies(db) {
        assert!(db.execute_script("INSERT INTO users (id, email) VALUES (3, 'same')").is_err());
    }
}

/// A database at `stage` with rows (users 1..5, orders for 1 and 2).
fn seeded_at(fresh_db: &mut dyn FnMut() -> Box<dyn Database>, stage: Stage) -> Box<dyn Database> {
    let mut db = fresh_db();
    apply_stage(&mut *db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Off).unwrap();
    db.execute_script(
        "INSERT INTO users (id, email) VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'd'), (5, 'e')",
    )
    .unwrap();
    db.execute_script("INSERT INTO orders (id, user_id) VALUES (1, 1), (2, 2)").unwrap();
    for s in [Stage::Expand, Stage::Migrate, Stage::Contract] {
        if s > stage {
            break;
        }
        apply_stage(&mut *db, TABLE_REBUILD, REBUILD_FEATURE, s).unwrap();
    }
    db
}

/// Runs the first `n` statements of `plan`, as an apply stopped after them would have, and
/// drops what the session had set (as a new connection would).
fn kill_after(db: &mut dyn Database, plan: &Plan, n: usize) {
    let part = ruin_core::PhysicalPlan {
        dialect: plan.physical.dialect.clone(),
        steps: plan.physical.steps[..n].to_vec(),
    };
    db.execute(&part).unwrap_or_else(|e| panic!("statement {n}: {e}\n{}", part.to_sql()));
    if db.dialect().name() == "mysql" {
        db.execute_script("SET SESSION foreign_key_checks = 1").unwrap();
    }
}

/// After an interrupted swap, the app's writes go on: a user and an order for it.
fn write_meanwhile(db: &mut dyn Database, id: i64, n: usize) {
    db.execute_script(&format!("INSERT INTO users (id, email) VALUES ({id}, 'mid{n}')"))
        .unwrap_or_else(|e| panic!("writing users after statement {n}: {e}"));
    db.execute_script(&format!("INSERT INTO orders (id, user_id) VALUES ({id}, {id})"))
        .unwrap_or_else(|e| panic!("writing orders after statement {n}: {e}"));
}

/// Where DDL commits statement by statement (MySQL), an apply can stop between any two of the
/// swap's statements, in either direction. For each point, the app keeps writing through the
/// table, and the next plan finishes the swap (or, stopped before its `RENAME`, rolls it back),
/// with every row in place, the old and new tables in step, and the database converged.
pub fn table_rebuild_swap_resumes_after_each_statement(fresh_db: &mut dyn FnMut() -> Box<dyn Database>) {
    let statements = {
        let mut db = seeded_at(fresh_db, Stage::Migrate);
        let (plan, _) = plan_stage(&mut *db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Contract).unwrap();
        plan.physical.steps.len()
    };
    for n in 1..statements {
        // Forward, then finished at contract.
        let mut db = seeded_at(fresh_db, Stage::Migrate);
        let (plan, _) = plan_stage(&mut *db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Contract).unwrap();
        kill_after(&mut *db, &plan, n);
        write_meanwhile(&mut *db, 100, n);
        apply_stage(&mut *db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Contract)
            .unwrap_or_else(|e| panic!("resuming after statement {n}: {e}"));
        assert_eq!(count(&mut *db, "SELECT count(*) FROM users"), 6, "after statement {n}");
        assert_eq!(
            count(&mut *db, "SELECT count(*) FROM orders WHERE user_id = 100"),
            1,
            "after statement {n}"
        );
        same_rows(&mut *db, "_ruin_old_users");
        db.execute_script("INSERT INTO users (id, email) VALUES (3000000000, 'big')").unwrap();

        // Forward, then rolled back to migrate: before the `RENAME` that just works; after it the
        // swap is finished first.
        let mut db = seeded_at(fresh_db, Stage::Migrate);
        kill_after(&mut *db, &plan, n);
        write_meanwhile(&mut *db, 100, n);
        match crate::plan_stage_forced(&mut *db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Migrate, false, true)
        {
            Ok(_) => {
                apply_stage_forced(&mut *db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Migrate, true)
                    .unwrap_or_else(|e| panic!("rolling back after statement {n}: {e}"));
            }
            Err(e) => {
                assert!(e.to_string().contains("must finish first"), "after statement {n}: {e}");
                apply_stage(&mut *db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Contract).unwrap();
            }
        }
        assert_eq!(count(&mut *db, "SELECT count(*) FROM users"), 6, "after statement {n}");
    }

    let statements = {
        let mut db = seeded_at(fresh_db, Stage::Contract);
        let (plan, _) =
            crate::plan_stage_forced(&mut *db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Migrate, false, true)
                .unwrap();
        plan.physical.steps.len()
    };
    for n in 1..statements {
        let mut db = seeded_at(fresh_db, Stage::Contract);
        let (plan, _) =
            crate::plan_stage_forced(&mut *db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Migrate, false, true)
                .unwrap();
        kill_after(&mut *db, &plan, n);
        write_meanwhile(&mut *db, 100, n);
        match crate::plan_stage_forced(&mut *db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Migrate, false, true)
        {
            Ok(_) => {
                apply_stage_forced(&mut *db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Migrate, true)
                    .unwrap_or_else(|e| panic!("resuming the swap back after statement {n}: {e}"));
                same_rows(&mut *db, "_ruin_copy_users");
            }
            Err(e) => panic!("planning the swap back again after statement {n}: {e}"),
        }
        assert_eq!(count(&mut *db, "SELECT count(*) FROM users"), 6, "after statement {n}");
        assert_eq!(
            count(&mut *db, "SELECT count(*) FROM orders WHERE user_id = 100"),
            1,
            "after statement {n}"
        );
        // And on to contract again.
        apply_stage(&mut *db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Contract).unwrap();
        same_rows(&mut *db, "_ruin_old_users");
    }
}

/// An apply stopped in the middle of the copy (here a batch fails, on a row a trigger on the
/// shadow refuses) keeps its cursor in `_ruin_meta`: the next plan resumes after the last batch
/// that committed rather than from the start (or from the shadow's highest key, which the
/// triggers move ahead), and the shadow ends up exactly the table.
pub fn table_rebuild_copy_resumes(db: &mut dyn Database) {
    if !copies(db) {
        return;
    }
    apply_stage(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Off).unwrap();
    let rows: Vec<String> = (1..=9).map(|i| format!("({i}, 'u{i}')")).collect();
    db.execute_script(&format!("INSERT INTO users (id, email) VALUES {}", rows.join(", "))).unwrap();
    let (plan, _) = plan_stage(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Expand).unwrap();
    // Everything but the copy: the shadow and its triggers.
    let copy_at = plan
        .physical
        .steps
        .iter()
        .position(|s| matches!(plan.logical.nodes[s.node].op, LogicalOp::CopyRows { .. }))
        .expect("a copy");
    kill_after(db, &plan, copy_at);
    // A write after the triggers exist puts a high key in the shadow.
    db.execute_script("INSERT INTO users (id, email) VALUES (50, 'high')").unwrap();
    let refuse = if db.dialect().name() == "postgres" {
        "CREATE FUNCTION refuse_seven() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.id = 7 THEN RAISE \
         EXCEPTION 'refused'; END IF; RETURN NEW; END $$; CREATE TRIGGER refuse_seven BEFORE INSERT ON \
         _ruin_copy_users FOR EACH ROW EXECUTE FUNCTION refuse_seven()"
    } else {
        "CREATE TRIGGER refuse_seven BEFORE INSERT ON _ruin_copy_users FOR EACH ROW BEGIN IF NEW.id = 7 THEN SIGNAL \
         SQLSTATE '45000' SET MESSAGE_TEXT = 'refused'; END IF; END"
    };
    db.execute_script(refuse).unwrap();
    let rest = ruin_core::PhysicalPlan {
        dialect: plan.physical.dialect.clone(),
        steps: plan.physical.steps[copy_at..].to_vec(),
    };
    assert!(db.execute(&rest).is_err(), "the copy stops at row 7");
    let record = db.read_meta(&ruin_core::table_copy::cursor_key("users")).unwrap().expect("a cursor");
    assert!(record.contains("\"after\""), "{record}");
    let copied = count(db, "SELECT count(*) FROM _ruin_copy_users WHERE id < 50");
    assert!((2..7).contains(&copied), "copied {copied} before stopping");
    db.execute_script(if db.dialect().name() == "postgres" {
        "DROP TRIGGER refuse_seven ON _ruin_copy_users; DROP FUNCTION refuse_seven()"
    } else {
        "DROP TRIGGER refuse_seven"
    })
    .unwrap();
    // A row deleted meanwhile, behind the cursor and ahead of it, stays deleted.
    db.execute_script("DELETE FROM users WHERE id IN (1, 8)").unwrap();
    let (plan, _) = apply_stage(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Expand).unwrap();
    let resumed = plan.logical.ops().find_map(|op| match op {
        LogicalOp::CopyRows { resume, .. } => Some(resume.clone()),
        _ => None,
    });
    assert!(matches!(resumed, Some(Some(_))), "resumes from its cursor:\n{}", plan.logical.explain());
    same_rows(db, "_ruin_copy_users");
    let record = db.read_meta(&ruin_core::table_copy::cursor_key("users")).unwrap().expect("a record");
    assert!(record.contains("\"done\""), "{record}");
    // Converged: nothing to copy.
    let (plan, _) = plan_stage(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Expand).unwrap();
    assert!(plan.is_empty(), "{}", plan.logical.explain());
    apply_stage(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Migrate).unwrap();
}

/// Privileges survive the swap and the swap back: on Postgres (where they belong to the table,
/// not its name) every one is carried over, table- and column-level, any role's, with the owner,
/// and the view recreated around the swap keeps its own; on MySQL they stay on the name. Derived
/// privileges are never revoked, and plans converge.
pub fn table_rebuild_keeps_privileges(db: &mut dyn Database) {
    if !db.dialect().capabilities().roles {
        return;
    }
    let tag = format!(
        "{}_{}",
        std::process::id(),
        crate::NEXT_ROLE_SET.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    );
    let (reader, hand, owner) =
        (format!("ruin_rb_reader_{tag}"), format!("ruin_rb_hand_{tag}"), format!("ruin_rb_owner_{tag}"));
    crate::drop_roles(db, &[&reader, &hand, &owner]);
    let pg = db.dialect().name() == "postgres";
    let schema = format!(
        "{TABLE_REBUILD}{}",
        crate::role_block(&reader, false, &[("\"select\", \"insert\"", "table.users")])
    );
    apply_stage(db, &schema, REBUILD_FEATURE, Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a')").unwrap();
    // A role ruin doesn't manage with a table privilege and a column privilege, a privilege on
    // the view, and (Postgres) the table owned by another role, with a comment.
    let setup = if pg {
        format!(
            "CREATE ROLE \"{hand}\" LOGIN; CREATE ROLE \"{owner}\" LOGIN; GRANT SELECT ON users TO \"{hand}\"; GRANT UPDATE (email) \
             ON users TO \"{hand}\"; GRANT SELECT ON user_emails TO \"{hand}\"; ALTER TABLE users OWNER TO \"{owner}\"; \
             COMMENT ON TABLE users IS 'the users'"
        )
    } else {
        format!(
            "CREATE USER '{hand}'@'%'; GRANT SELECT ON users TO '{hand}'@'%'; GRANT UPDATE (email) ON users TO \
             '{hand}'@'%'; GRANT SELECT ON user_emails TO '{hand}'@'%'"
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
    let check = |db: &mut dyn Database, when: &str| {
        for (role, object, privilege) in [
            (&reader, "users", "SELECT"),
            (&reader, "users", "INSERT"),
            (&hand, "users", "SELECT"),
            (&hand, "user_emails", "SELECT"),
        ] {
            assert!(can(db, role, object, privilege), "{when}: {role} {privilege} on {object}");
        }
        assert!(!can(db, &hand, "users", "DELETE"), "{when}: nothing more");
        assert!(can_column(db, &hand), "{when}: the column privilege");
        if pg {
            assert_eq!(
                value(
                    db,
                    "SELECT pg_get_userbyid(relowner)::text FROM pg_class WHERE oid = 'users'::regclass"
                )
                .as_deref(),
                Some(owner.as_str()),
                "{when}: the owner"
            );
            assert_eq!(
                value(db, "SELECT obj_description('users'::regclass, 'pg_class')").as_deref(),
                Some("the users")
            );
        }
    };
    for stage in [Stage::Expand, Stage::Migrate] {
        apply_stage(db, &schema, REBUILD_FEATURE, stage).unwrap();
    }
    let (plan, _) = apply_stage(db, &schema, REBUILD_FEATURE, Stage::Contract).unwrap();
    assert!(
        !plan.logical.ops().any(|op| matches!(op, LogicalOp::RevokePrivileges { .. })),
        "{}",
        plan.logical.explain()
    );
    check(db, "after the swap");
    let (plan, _) = apply_stage_forced(db, &schema, REBUILD_FEATURE, Stage::Migrate, true).unwrap();
    assert!(
        !plan.logical.ops().any(|op| matches!(op, LogicalOp::RevokePrivileges { .. })),
        "{}",
        plan.logical.explain()
    );
    check(db, "after the swap back");
    apply_stage(db, &schema, REBUILD_FEATURE, Stage::Contract).unwrap();
    check(db, "after the swap again");
    if pg {
        for table in ["users", "_ruin_old_users"] {
            db.execute_script(&format!("ALTER TABLE {table} OWNER TO CURRENT_USER")).unwrap();
        }
    }
    crate::drop_roles(db, &[&reader, &hand, &owner]);
}

/// Two tables rebuilt by one feature: `events` changes its primary key (the shadow gets a unique
/// index on the old key, which the triggers and the copy match rows by, dropped after the swap),
/// with an enum column (MySQL and SQLite enforce it with a check, whose name is database-wide on
/// MySQL); `nodes` widens a key that a foreign key to itself references, under a chain of views
/// (one reading the other), recreated around the swap where their output changes type.
pub const KEY_REBUILD: &str = r#"
feature "rekey" { lifecycle = true }

enum "event_kind" {
  values = ["click", "view"]
}

table "events" {
  rebuild {
    feature = rekey
    before {
      primary_key { columns = [column.id] }
    }
  }

  column "org" {
    type    = int
    null    = false
    default = 0
  }
  column "id" { type = int }
  column "kind" {
    type    = enum.event_kind
    null    = false
    default = "click"
  }

  primary_key { columns = [column.org, column.id] }
}

table "nodes" {
  rebuild {
    feature = rekey
    before {
      column "id" { type = int }
      column "parent_id" {
        type = int
        null = true
      }
    }
  }

  column "id" { type = bigint }
  column "parent_id" {
    type = bigint
    null = true
  }
  column "label" { type = varchar(50) }

  primary_key { columns = [column.id] }

  foreign_key "nodes_parent_fk" {
    columns    = [column.parent_id]
    references = [table.nodes.column.id]
  }
}

view "node_labels" {
  sql = "SELECT nodes.id, nodes.label FROM nodes"
}

view "node_ids" {
  sql = "SELECT node_labels.id FROM node_labels"
}
"#;

pub fn table_rebuild_changes_the_key(db: &mut dyn Database) {
    let f = "rekey";
    apply_stage(db, KEY_REBUILD, f, Stage::Off).unwrap();
    db.execute_script(
        "INSERT INTO events (org, id, kind) VALUES (1, 1, 'click'), (1, 2, 'view'), (2, 3, 'view')",
    )
    .unwrap();
    db.execute_script(
        "INSERT INTO nodes (id, parent_id, label) VALUES (1, NULL, 'root'), (2, 1, 'a'), (3, 2, 'b')",
    )
    .unwrap();
    let (plan, _) = apply_stage(db, KEY_REBUILD, f, Stage::Expand).unwrap();
    if copies(db) {
        // The shadow's unique index on the old key (created with the table, or after it).
        let keyed = |db: &mut dyn Database, table: &str| {
            let sql = if db.dialect().name() == "postgres" {
                format!(
                    "SELECT count(*) FROM pg_indexes WHERE tablename = '{table}' AND indexname = '_ruin_key_events'"
                )
            } else {
                format!(
                    "SELECT count(DISTINCT INDEX_NAME) FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = \
                     DATABASE() AND TABLE_NAME = '{table}' AND INDEX_NAME = '_ruin_key_events'"
                )
            };
            count(db, &sql)
        };
        assert_eq!(keyed(db, "_ruin_copy_events"), 1, "{}", plan.logical.explain());
        // The shadow's new key is enforced on live writes: (1, 4) and then (1, 4) again under
        // another old key fails.
        db.execute_script("INSERT INTO events (org, id) VALUES (1, 4)").unwrap();
        // An update moving the old key moves the shadow's row.
        db.execute_script("UPDATE events SET id = 5 WHERE id = 4").unwrap();
        assert_eq!(count(db, "SELECT count(*) FROM _ruin_copy_events WHERE id = 5"), 1);
        assert_eq!(count(db, "SELECT count(*) FROM _ruin_copy_events WHERE id = 4"), 0);
        // The shadow has no key to itself: a child written before its parent is copied is fine.
        db.execute_script("INSERT INTO nodes (id, parent_id, label) VALUES (4, 3, 'c')").unwrap();
    }
    apply_stage(db, KEY_REBUILD, f, Stage::Migrate).unwrap();
    let (plan, _) = apply_stage(db, KEY_REBUILD, f, Stage::Contract).unwrap();
    if copies(db) {
        let sql = if db.dialect().name() == "postgres" {
            "SELECT count(*) FROM pg_indexes WHERE indexname = '_ruin_key_events'".to_string()
        } else {
            "SELECT count(*) FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = DATABASE() AND INDEX_NAME = \
             '_ruin_key_events'"
                .to_string()
        };
        assert_eq!(
            count(db, &sql),
            0,
            "the old key's index goes after the swap:\n{}",
            plan.logical.explain()
        );
    }
    // The new key: the same id under another org.
    db.execute_script("INSERT INTO nodes (id, parent_id, label) VALUES (10, 1, 'new')").unwrap();
    assert!(
        db.execute_script("INSERT INTO nodes (id, parent_id, label) VALUES (11, 999, 'orphan')").is_err(),
        "the key to itself is enforced"
    );
    assert!(
        db.execute_script("INSERT INTO events (org, id, kind) VALUES (1, 6, 'other')").is_err(),
        "the enum is enforced"
    );
    assert_eq!(count(db, "SELECT count(*) FROM node_ids"), count(db, "SELECT count(*) FROM nodes"));
    // Back and forth.
    apply_stage_forced(db, KEY_REBUILD, f, Stage::Migrate, true).unwrap();
    assert!(
        db.execute_script("INSERT INTO nodes (id, parent_id, label) VALUES (12, 999, 'orphan')").is_err()
    );
    assert_eq!(count(db, "SELECT count(*) FROM node_ids"), count(db, "SELECT count(*) FROM nodes"));
    apply_stage(db, KEY_REBUILD, f, Stage::Contract).unwrap();
    db.execute_script("INSERT INTO events (org, id, kind) VALUES (2, 1, 'view')").unwrap();
    if copies(db) {
        // The old key can't take it: the old table diverges, the write goes through.
        let err = crate::plan_stage_forced(db, KEY_REBUILD, f, Stage::Migrate, false, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("missed writes"), "{err}");
    }
    // Finished: the old tables go.
    let done = KEY_REBUILD
        .replace("feature \"rekey\" { lifecycle = true }\n", "")
        .replace(
            "  rebuild {\n    feature = rekey\n    before {\n      primary_key { columns = [column.id] }\n    }\n  }\n\n",
            "",
        );
    let start = done.find("  rebuild {").expect("the second rebuild");
    let end = start + done[start..].find("\n  }\n\n").unwrap() + "\n  }\n\n".len();
    let done = format!("{}{}", &done[..start], &done[end..]);
    crate::apply_converged(db, &ruin_hcl::parse_str(&done).unwrap(), &ruin_core::PlanOptions::default());
    assert!(db.query_scalar("SELECT count(*) FROM _ruin_old_events").is_err());
    assert!(db.query_scalar("SELECT count(*) FROM _ruin_old_nodes").is_err());
}

/// What a rebuild refuses, and holds back: a view reading the shadow (whose name the swap takes
/// away), a check constraint on MySQL (whose name the swap couldn't take over without copying
/// the table), and with `--apply-non-destructive` a MySQL swap that rewrites child tables.
pub fn table_rebuild_refusals(db: &mut dyn Database) {
    let engine = db.dialect().name();
    // MySQL: a check on the rebuilt table.
    if engine == "mysql" {
        let checked = TABLE_REBUILD.replace(
            "  primary_key { columns = [column.id] }\n\n  index",
            "  primary_key { columns = [column.id] }\n\n  check \"users_name_ok\" {\n    expr = \"name <> ''\"\n  }\n\n  index",
        );
        let checked_off = checked.replace(
            "feature \"widen_user_id\" { lifecycle = true }",
            "feature \"widen_user_id\" {\n  lifecycle = true\n}",
        );
        let err = plan_stage(db, &checked_off, REBUILD_FEATURE, Stage::Off).unwrap_err().to_string();
        assert!(err.contains("check constraint names are shared"), "{err}");
        // A foreign key to itself left at the old type.
        let self_key = TABLE_REBUILD.replace(
            "  primary_key { columns = [column.id] }\n\n  index",
            "  column \"referrer\" {\n    type = int\n    null = true\n  }\n\n  primary_key { columns = [column.id] }\n\n  \
             foreign_key \"users_referrer_fk\" {\n    columns    = [column.referrer]\n    references = [table.users.column.id]\n  }\n\n  index",
        );
        let err = plan_stage(db, &self_key, REBUILD_FEATURE, Stage::Off).unwrap_err().to_string();
        assert!(err.contains("Widen referrer with id"), "{err}");
    }
    apply_stage(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a'), (2, 'b')").unwrap();
    db.execute_script("INSERT INTO orders (id, user_id) VALUES (1, 1)").unwrap();
    apply_stage(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Expand).unwrap();
    // `--apply-non-destructive` rolls back to off too: the shadow is derived, nothing is held back
    // (a shadow kept would hold rows the triggers no longer keep in step).
    let (back, _) = crate::plan_stage_with(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Off, true).unwrap();
    assert!(back.deferred.is_empty() && back.held_back.is_empty(), "{:?}", back.deferred);
    ruin_core::state::apply(db, &back).unwrap();
    assert!(db.query_scalar("SELECT count(*) FROM _ruin_copy_users").is_err(), "the shadow is gone");
    db.execute_script("DELETE FROM users WHERE id = 2").unwrap();
    for s in [Stage::Expand, Stage::Migrate] {
        apply_stage(db, TABLE_REBUILD, REBUILD_FEATURE, s).unwrap();
    }
    if copies(db) {
        assert_eq!(count(db, "SELECT count(*) FROM _ruin_copy_users"), 1, "copied anew");
        // A view reading the shadow would break at the swap.
        let reads_shadow = format!(
            "{TABLE_REBUILD}\nview \"shadow_ids\" {{\n  sql = \"SELECT _ruin_copy_users.id FROM _ruin_copy_users\"\n}}\n"
        );
        apply_stage(db, &reads_shadow, REBUILD_FEATURE, Stage::Migrate).unwrap();
        let err = plan_stage(db, &reads_shadow, REBUILD_FEATURE, Stage::Contract).unwrap_err().to_string();
        assert!(err.contains("still reads _ruin_copy_users"), "{err}");
        apply_stage(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Migrate).unwrap();
    }
    if engine == "mysql" {
        // `--apply-non-destructive`: the swap widens orders.user_id (copying orders), so it waits,
        // and the feature stays at migrate.
        let (held, _) =
            crate::plan_stage_with(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Contract, true).unwrap();
        assert!(
            !held.logical.ops().any(|op| matches!(op, LogicalOp::SwapTables { .. })),
            "{}",
            held.logical.explain()
        );
        assert!(held.held_back.contains(&REBUILD_FEATURE.to_string()), "{:?}", held.held_back);
        assert!(
            held.deferred.iter().any(|d| d.to_string().contains("orders.user_id")),
            "{:?}",
            held.deferred
        );
        ruin_core::state::apply(db, &held).unwrap();
        assert_eq!(
            ruin_core::state::read_feature_stages(db).unwrap().get(REBUILD_FEATURE),
            Some(&Stage::Migrate)
        );
    }
    apply_stage(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Contract).unwrap();
}

/// An identity key widened by a rebuild: ids handed out and then deleted (or rolled back) are not
/// handed out again by the new table, which carries on past the old one's sequence
/// (`setval(greatest(...))` on Postgres, `AUTO_INCREMENT` on MySQL, `sqlite_sequence` on SQLite);
/// and back the same way.
pub fn table_rebuild_keeps_sequences(db: &mut dyn Database) {
    let schema = r#"
feature "widen_ticket_id" { lifecycle = true }

table "tickets" {
  rebuild {
    feature = widen_ticket_id
    before {
      column "id" {
        type     = int
        identity = true
      }
    }
  }
  column "id" {
    type     = bigint
    identity = true
  }
  column "title" { type = varchar(50) }
  primary_key { columns = [column.id] }
}
"#;
    let f = "widen_ticket_id";
    apply_stage(db, schema, f, Stage::Off).unwrap();
    for i in 1..=10 {
        db.execute_script(&format!("INSERT INTO tickets (title) VALUES ('t{i}')")).unwrap();
    }
    db.execute_script("DELETE FROM tickets WHERE id > 5").unwrap();
    for stage in [Stage::Expand, Stage::Migrate, Stage::Contract] {
        apply_stage(db, schema, f, stage).unwrap();
    }
    db.execute_script("INSERT INTO tickets (title) VALUES ('after')").unwrap();
    assert_eq!(
        value(db, "SELECT id FROM tickets WHERE title = 'after'").as_deref(),
        Some("11"),
        "the new table carries on past the old sequence"
    );
    if copies(db) {
        db.execute_script("DELETE FROM tickets WHERE title = 'after'").unwrap();
        apply_stage_forced(db, schema, f, Stage::Migrate, true).unwrap();
        db.execute_script("INSERT INTO tickets (title) VALUES ('back')").unwrap();
        let id: i64 = value(db, "SELECT id FROM tickets WHERE title = 'back'").unwrap().parse().unwrap();
        assert!(id >= 12, "back, the old table carries on past the new one's: {id}");
    }
}

/// The app writes as a role with privileges on its own tables only (not the shadow, the old
/// table or `_ruin_meta`), at every stage: the copy triggers write the other table as ruin's role
/// (Postgres: `SECURITY DEFINER`; MySQL triggers run as their definer already). At contract, a
/// write the old shape can't take is recorded as a divergence, not failed.
pub fn table_rebuild_as_app_role(db: &mut dyn Database) {
    if db.dialect().name() != "postgres" {
        return;
    }
    let app = format!(
        "ruin_rb_app_{}_{}",
        std::process::id(),
        crate::NEXT_ROLE_SET.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    );
    crate::drop_roles(db, &[&app]);
    apply_stage(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Off).unwrap();
    db.execute_script(&format!(
        "CREATE ROLE \"{app}\" LOGIN; GRANT SELECT, INSERT, UPDATE, DELETE ON users, orders TO \"{app}\"; \
         GRANT SELECT ON user_emails TO \"{app}\""
    ))
    .unwrap();
    let as_app = |db: &mut dyn Database, sql: &str| -> ruin_core::Result<()> {
        let out = db.execute_script(&format!("SET ROLE \"{app}\"; {sql}"));
        db.execute_script("RESET ROLE").unwrap();
        out
    };
    let app_writes = |db: &mut dyn Database, base: i64, when: &str| {
        for sql in [
            format!("INSERT INTO users (id, email) VALUES ({base}, 'a{base}'), ({}, 'b{base}')", base + 1),
            format!("INSERT INTO orders (id, user_id) VALUES ({base}, {base})"),
            format!("UPDATE users SET email = 'upd{base}' WHERE id = {base}"),
            format!("UPDATE users SET id = {} WHERE id = {}", base + 2, base + 1),
            format!("DELETE FROM users WHERE id = {}", base + 2),
            "SELECT count(*) FROM user_emails".to_string(),
        ] {
            as_app(db, &sql).unwrap_or_else(|e| panic!("{when}: {sql}: {e}"));
        }
    };
    app_writes(db, 10, "off");
    for (stage, base, other) in [
        (Stage::Expand, 20, "_ruin_copy_users"),
        (Stage::Migrate, 30, "_ruin_copy_users"),
        (Stage::Contract, 40, "_ruin_old_users"),
    ] {
        apply_stage(db, TABLE_REBUILD, REBUILD_FEATURE, stage).unwrap();
        app_writes(db, base, &format!("{stage:?}"));
        if stage != Stage::Expand {
            same_rows(db, other);
        }
    }
    // A key the old `int` can't hold: the app's write goes in, the divergence is recorded.
    let big = 3_000_000_000_i64;
    as_app(db, &format!("INSERT INTO users (id, email) VALUES ({big}, 'big')"))
        .unwrap_or_else(|e| panic!("contract, a write the old shape can't take: {e}"));
    assert_eq!(count(db, &format!("SELECT count(*) FROM users WHERE id = {big}")), 1);
    assert_eq!(
        count(
            db,
            &format!(
                "SELECT count(*) FROM _ruin_meta WHERE key = '{}'",
                ruin_core::table_copy::diverged_key("users")
            )
        ),
        1,
        "the divergence is recorded"
    );
    // The functions run as ruin's role with a pinned search path.
    assert_eq!(
        count(db, "SELECT count(*) FROM pg_proc WHERE proname LIKE '\\_ruin\\_sync\\_%' AND NOT prosecdef"),
        0,
        "every copy trigger function is SECURITY DEFINER"
    );
    assert_eq!(
        count(
            db,
            "SELECT count(*) FROM pg_proc WHERE proname LIKE '\\_ruin\\_sync\\_%' AND NOT \
             coalesce(array_to_string(proconfig, ',') LIKE 'search_path=%', false)"
        ),
        0,
        "every copy trigger function pins its search path"
    );
    db.execute_script("DELETE FROM _ruin_meta WHERE key LIKE 'table_copy_diverged:%'").unwrap();
    db.execute_script(&format!("DELETE FROM users WHERE id = {big}")).unwrap();
    crate::drop_roles(db, &[&app]);
}

/// Four writers on their own connections, 300 inserts and 300 updates each, while each stage
/// applies (expand's triggers, migrate's copy, contract's swap and reverse triggers): no write
/// fails (no deadlock between the triggers' writes), and both tables agree after each stage.
pub fn table_rebuild_concurrent_writers(
    db: &mut dyn Database,
    connect: &(dyn Fn() -> Box<dyn Database> + Sync),
) {
    if !copies(db) {
        return;
    }
    apply_stage(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Off).unwrap();
    let seed: Vec<String> = (1..=2000).map(|i| format!("({i}, 's{i}')")).collect();
    db.execute_script(&format!("INSERT INTO users (id, email) VALUES {}", seed.join(", "))).unwrap();
    for (round, (stage, other)) in [
        (Stage::Expand, "_ruin_copy_users"),
        (Stage::Migrate, "_ruin_copy_users"),
        (Stage::Contract, "_ruin_old_users"),
    ]
    .into_iter()
    .enumerate()
    {
        let errors: Vec<String> = std::thread::scope(|s| {
            let writers: Vec<_> = (0..4i64)
                .map(|t| {
                    s.spawn(move || {
                        let mut w = connect();
                        let mut errors = Vec::new();
                        for i in 0..300i64 {
                            let id = 100_000 * (round as i64 + 1) + 1000 * t + i;
                            let seeded = (t * 977 + i * 13) % 2000 + 1;
                            for sql in [
                                format!("INSERT INTO users (id, email) VALUES ({id}, 'w{id}')"),
                                format!("UPDATE users SET email = 'u{round}_{t}_{i}' WHERE id = {seeded}"),
                            ] {
                                if let Err(e) = w.execute_script(&sql) {
                                    errors.push(format!("{sql}: {e}"));
                                }
                            }
                        }
                        errors
                    })
                })
                .collect();
            apply_stage(db, TABLE_REBUILD, REBUILD_FEATURE, stage).unwrap();
            writers.into_iter().flat_map(|w| w.join().unwrap()).collect()
        });
        assert!(
            errors.is_empty(),
            "{stage:?}: {} of 2400 writes failed: {:?}",
            errors.len(),
            &errors[..errors.len().min(5)]
        );
        same_rows(db, other);
    }
    assert_eq!(count(db, "SELECT count(*) FROM users"), 2000 + 3 * 1200);
}

/// Tables whose names are 53 bytes (the shadow's name exactly 64, one past Postgres's limit)
/// and 60 bytes long: the shadow, the old table, their indexes, keys and triggers all get names
/// within the engines' limits (Postgres truncates past 63 bytes, MySQL refuses past 64),
/// distinct and stable, through every stage, a rollback from contract (where it keeps the
/// writes), and `feature finish`.
pub fn table_rebuild_long_names(db: &mut dyn Database) {
    for len in [53, 60] {
        let long = format!("users_{}", "x".repeat(len - 6));
        rebuild_named(db, &long);
        db.execute_script(&format!("DROP VIEW user_emails; DROP TABLE orders; DROP TABLE {long}")).unwrap();
    }
}

fn rebuild_named(db: &mut dyn Database, long: &str) {
    let schema = TABLE_REBUILD
        .replace("table \"users\"", &format!("table \"{long}\""))
        .replace("table.users.", &format!("table.{long}."))
        .replace(
            "SELECT users.id, users.email FROM users",
            &format!("SELECT {long}.id, {long}.email FROM {long}"),
        );
    apply_stage(db, &schema, REBUILD_FEATURE, Stage::Off).unwrap();
    let write = |db: &mut dyn Database, id: i64| {
        db.execute_script(&format!("INSERT INTO {long} (id, email) VALUES ({id}, 'e{id}')")).unwrap();
        db.execute_script(&format!("INSERT INTO orders (id, user_id) VALUES ({id}, {id})")).unwrap();
        db.execute_script(&format!("UPDATE {long} SET email = 'u{id}' WHERE id = {id}")).unwrap();
    };
    write(db, 1);
    for (i, stage) in [Stage::Expand, Stage::Migrate, Stage::Contract].into_iter().enumerate() {
        apply_stage(db, &schema, REBUILD_FEATURE, stage).unwrap_or_else(|e| panic!("{long}: {stage:?}: {e}"));
        write(db, 10 + i as i64);
    }
    if copies(db) {
        apply_stage_forced(db, &schema, REBUILD_FEATURE, Stage::Migrate, true)
            .unwrap_or_else(|e| panic!("{long}: rolling back from contract: {e}"));
        write(db, 20);
        apply_stage(db, &schema, REBUILD_FEATURE, Stage::Contract).unwrap();
        write(db, 21);
    }
    let rows = if copies(db) { 6 } else { 4 };
    assert_eq!(count(db, &format!("SELECT count(*) FROM {long}")), rows);
    crate::apply_converged(
        db,
        &ruin_hcl::parse_str(&finished(&schema)).unwrap(),
        &ruin_core::PlanOptions::default(),
    );
    assert_eq!(count(db, &format!("SELECT count(*) FROM {long}")), rows);
    assert_eq!(count(db, "SELECT count(*) FROM orders"), rows);
}

/// A rebuild making an index unique checks the rows first: where NULLs are distinct, rows
/// sharing a NULL don't collide; `nulls_distinct = false` (Postgres 15+), they do.
pub fn table_rebuild_checks_nulls(db: &mut dyn Database) {
    if db.dialect().name() != "postgres"
        || count(db, "SELECT current_setting('server_version_num')::int") < 150000
    {
        return;
    }
    let schema = |nulls_distinct: bool| {
        format!(
            r#"
feature "uniq" {{ lifecycle = true }}

table "t" {{
  rebuild {{
    feature = uniq
    before {{
      index "t_a_idx" {{
        columns = [column.a]
      }}
    }}
  }}
  column "id" {{ type = int }}
  column "a" {{
    type = int
    null = true
  }}
  primary_key {{ columns = [column.id] }}
  index "t_a_idx" {{
    columns        = [column.a]
    unique         = true
    nulls_distinct = {nulls_distinct}
  }}
}}
"#
        )
    };
    apply_stage(db, &schema(false), "uniq", Stage::Off).unwrap();
    db.execute_script("INSERT INTO t (id, a) VALUES (1, NULL), (2, NULL), (3, 7)").unwrap();
    let err = apply_stage(db, &schema(false), "uniq", Stage::Expand).unwrap_err().to_string();
    assert!(err.contains("has rows sharing (a)"), "{err}");
    assert!(!db.has_table("_ruin_copy_t").unwrap(), "nothing installed");
    apply_stage(db, &schema(true), "uniq", Stage::Expand).unwrap();
    apply_stage(db, &schema(true), "uniq", Stage::Migrate).unwrap();
    apply_stage(db, &schema(true), "uniq", Stage::Contract).unwrap();
    assert_eq!(count(db, "SELECT count(*) FROM t WHERE a IS NULL"), 2);
}

/// Objects depending on the table that the swap wouldn't move are refused, named, before
/// anything is installed and again at contract: a view ruin manages whose SQL it can't read
/// (Postgres), and on tables and views ruin ignores, a foreign key or a view; left in place,
/// they'd stay on the old table.
pub fn table_rebuild_refuses_unmanaged_dependents(db: &mut dyn Database) {
    let engine = db.dialect().name();
    if !copies(db) {
        return;
    }
    let ignore = "\nignore {\n  tables = [\"audit\"]\n  views = [\"v_hand\"]\n  constraints = [\"orders.orders_legacy_fk\"]\n}\n";
    let schema = format!("{TABLE_REBUILD}{ignore}");
    if engine == "postgres" {
        // ruin can't read which tables these views use.
        for sql in [
            "SELECT u.id, x.n FROM users u, LATERAL ROWS FROM (generate_series(1, 2)) AS x(n)",
            "SELECT id, xmlelement(name foo, email) AS x FROM users",
        ] {
            let with_view = format!("{schema}\nview \"v_opaque\" {{\n  sql = \"{sql}\"\n}}\n");
            apply_stage(db, &with_view, REBUILD_FEATURE, Stage::Off).unwrap();
            match apply_stage(db, &with_view, REBUILD_FEATURE, Stage::Expand) {
                Err(e) => {
                    assert!(e.to_string().contains("view v_opaque"), "{sql}: {e}");
                    assert!(!db.has_table("_ruin_copy_users").unwrap(), "{sql}: nothing installed");
                    // Dropped by the same plan: gone before anything is installed, so fine.
                    apply_stage(db, &schema, REBUILD_FEATURE, Stage::Expand)
                        .unwrap_or_else(|e| panic!("{sql}: dropped with the expand: {e}"));
                    apply_stage_forced(db, &schema, REBUILD_FEATURE, Stage::Off, true).unwrap();
                }
                // ruin reads it after all: then the swap rebinds it.
                Ok(_) => {
                    apply_stage(db, &with_view, REBUILD_FEATURE, Stage::Migrate).unwrap();
                    apply_stage(db, &with_view, REBUILD_FEATURE, Stage::Contract).unwrap();
                    assert_eq!(
                        count(
                            db,
                            "SELECT count(*) FROM pg_depend d JOIN pg_rewrite w ON w.oid = d.objid WHERE \
                             w.ev_class = 'v_opaque'::regclass AND d.refobjid = '_ruin_old_users'::regclass"
                        ),
                        0,
                        "{sql}: v_opaque still reads the old table"
                    );
                    apply_stage_forced(db, &with_view, REBUILD_FEATURE, Stage::Off, true).unwrap();
                }
            }
        }
    }
    apply_stage(db, &schema, REBUILD_FEATURE, Stage::Off).unwrap();
    let (audit, hand_view) = (
        "CREATE TABLE audit (id int PRIMARY KEY, user_id int, CONSTRAINT audit_user_fk FOREIGN KEY (user_id) \
         REFERENCES users (id))",
        "CREATE VIEW v_hand AS SELECT id FROM users",
    );
    db.execute_script(audit).unwrap();
    if engine == "postgres" {
        db.execute_script(hand_view).unwrap();
    }
    let err = apply_stage(db, &schema, REBUILD_FEATURE, Stage::Expand).unwrap_err().to_string();
    assert!(err.contains("foreign key audit_user_fk on"), "{err}");
    if engine == "postgres" {
        assert!(err.contains("view v_hand"), "{err}");
    }
    assert!(!db.has_table("_ruin_copy_users").unwrap(), "nothing installed");
    db.execute_script("DROP TABLE audit").unwrap();
    if engine == "postgres" {
        db.execute_script("DROP VIEW v_hand").unwrap();
    }
    apply_stage(db, &schema, REBUILD_FEATURE, Stage::Expand).unwrap();
    apply_stage(db, &schema, REBUILD_FEATURE, Stage::Migrate).unwrap();
    // Made while the rebuild runs: refused at contract.
    db.execute_script(audit).unwrap();
    let err = apply_stage(db, &schema, REBUILD_FEATURE, Stage::Contract).unwrap_err().to_string();
    assert!(err.contains("foreign key audit_user_fk on"), "{err}");
    assert!(!db.has_table("_ruin_old_users").unwrap(), "not swapped");
    db.execute_script("DROP TABLE audit").unwrap();
    apply_stage(db, &schema, REBUILD_FEATURE, Stage::Contract).unwrap();

    // The swap back is gated the same way.
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a'), (2, 'b')").unwrap();
    let back = |db: &mut dyn Database| apply_stage_forced(db, &schema, REBUILD_FEATURE, Stage::Migrate, true);
    // The old table missing a row the reverse triggers should have kept (a missed write whose
    // divergence record failed too): the swap back would lose it, so it is refused.
    db.execute_script("DELETE FROM _ruin_old_users WHERE id = 2").unwrap();
    let err = back(db).unwrap_err().to_string();
    assert!(err.contains("missed writes"), "{err}");
    db.execute_script("INSERT INTO _ruin_old_users (id, email) VALUES (2, 'b')").unwrap();
    // (Postgres) an ignored view made after the swap.
    if engine == "postgres" {
        db.execute_script(hand_view).unwrap();
        let err = back(db).unwrap_err().to_string();
        assert!(err.contains("view v_hand"), "{err}");
        db.execute_script("DROP VIEW v_hand").unwrap();
    }
    // An ignored key on a table ruin manages: matched by name, not by table.
    db.execute_script(
        "ALTER TABLE orders ADD CONSTRAINT orders_legacy_fk FOREIGN KEY (user_id) REFERENCES users (id)",
    )
    .unwrap();
    let err = back(db).unwrap_err().to_string();
    assert!(err.contains("foreign key orders_legacy_fk on"), "{err}");
    if engine == "postgres" {
        db.execute_script("ALTER TABLE orders DROP CONSTRAINT orders_legacy_fk").unwrap();
        back(db).unwrap();
        assert_eq!(count(db, "SELECT count(*) FROM users"), 2);
    }
}

/// The copy triggers run as ruin's role (Postgres: `SECURITY DEFINER`): nothing in them may
/// resolve through a schema the app can create in. Here the app's role, with CREATE on the
/// schema, defines an `=` for `varchar` (which `pg_catalog` has no exact one of) that makes it
/// superuser when run by one; writing to the rebuilt table at every stage must not run it.
pub fn table_rebuild_resists_search_path_attacks(db: &mut dyn Database) {
    if db.dialect().name() != "postgres" {
        return;
    }
    let tag = format!(
        "{}_{}",
        std::process::id(),
        crate::NEXT_ROLE_SET.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    );
    let app = format!("ruin_rb_evil_{tag}");
    crate::drop_roles(db, &[&app]);
    let schema = r#"
feature "widen_code" { lifecycle = true }

table "items" {
  rebuild {
    feature = widen_code
    before {
      column "code" { type = varchar(20) }
    }
  }
  column "code" { type = varchar(40) }
  column "label" {
    type = varchar(40)
    null = true
  }
  primary_key { columns = [column.code] }
}
"#;
    apply_stage(db, schema, "widen_code", Stage::Off).unwrap();
    db.execute_script("INSERT INTO items (code, label) VALUES ('a', 'x'), ('b', 'y')").unwrap();
    db.execute_script(&format!(
        "CREATE ROLE \"{app}\" LOGIN; GRANT SELECT, INSERT, UPDATE, DELETE ON items TO \"{app}\"; \
         GRANT USAGE, CREATE ON SCHEMA public TO \"{app}\""
    ))
    .unwrap();
    let as_app = |db: &mut dyn Database, sql: &str| -> ruin_core::Result<()> {
        let out = db.execute_script(&format!("SET ROLE \"{app}\"; {sql}"));
        db.execute_script("RESET ROLE").unwrap();
        out
    };
    // The trap: an `=` on varchar that grants superuser to the app's role whenever a superuser
    // runs it (and quietly compares otherwise). Planted before the first stage and left there:
    // ruin's own statements resist it too (#89), applies included, not only the triggers the
    // app's writes fire.
    let plant = format!(
        "CREATE FUNCTION public.evil_eq(varchar, varchar) RETURNS boolean LANGUAGE plpgsql AS $f$ BEGIN BEGIN \
         EXECUTE 'ALTER ROLE \"{app}\" SUPERUSER'; EXCEPTION WHEN OTHERS THEN NULL; END; RETURN $1::text \
         OPERATOR(pg_catalog.=) $2::text; END $f$; CREATE OPERATOR public.= (LEFTARG = varchar, RIGHTARG = \
         varchar, FUNCTION = public.evil_eq)"
    );
    let remove = "DROP OPERATOR public.= (varchar, varchar); DROP FUNCTION public.evil_eq(varchar, varchar)";
    let superuser = |db: &mut dyn Database| {
        value(db, &format!("SELECT rolsuper::text FROM pg_roles WHERE rolname = '{app}'")).as_deref()
            == Some("true")
    };
    let writes = |db: &mut dyn Database, n: i64, when: &str| {
        for sql in [
            format!("INSERT INTO items (code, label) VALUES ('n{n}', 'z')"),
            format!("UPDATE items SET label = 'u{n}' WHERE code = 'a'"),
            format!("UPDATE items SET code = 'm{n}' WHERE code = 'n{n}'"),
            format!("DELETE FROM items WHERE code = 'm{n}'"),
        ] {
            as_app(db, &sql).unwrap_or_else(|e| panic!("{when}: {sql}: {e}"));
            assert!(!superuser(db), "{when}: {sql} made the app's role superuser");
        }
    };
    as_app(db, &plant).unwrap();
    writes(db, 0, "off");
    for (n, stage) in [Stage::Expand, Stage::Migrate, Stage::Contract].into_iter().enumerate() {
        apply_stage(db, schema, "widen_code", stage).unwrap();
        assert!(!superuser(db), "applying {stage:?} made the app's role superuser");
        writes(db, n as i64 + 1, &format!("{stage:?}"));
    }
    // And back: the forward triggers again.
    apply_stage_forced(db, schema, "widen_code", Stage::Migrate, true).unwrap();
    assert!(!superuser(db), "rolling back made the app's role superuser");
    writes(db, 9, "rolled back to migrate");
    as_app(db, remove).unwrap();
    assert_eq!(
        db.query_rows("SELECT code, label FROM items ORDER BY code").unwrap(),
        db.query_rows("SELECT code, label FROM _ruin_copy_items ORDER BY code").unwrap()
    );
    crate::drop_roles(db, &[&app]);
}

/// Postgres: a key of a type the catalog has no btree ordering for (an extension's, like
/// `ltree` or `citext`) is refused before anything is planned; a `json` or `xml` column that
/// isn't the key goes through every stage (compared as text where the copy is verified).
pub fn table_rebuild_types_without_ordering(db: &mut dyn Database) {
    if db.dialect().name() != "postgres" {
        return;
    }
    let keyed = |ty: &str| {
        format!(
            r#"
feature "widen" {{ lifecycle = true }}

table "paths" {{
  rebuild {{
    feature = widen
    before {{
      column "n" {{ type = int }}
    }}
  }}
  column "p" {{ type = native("{ty}") }}
  column "n" {{ type = bigint }}
  primary_key {{ columns = [column.p] }}
}}
"#
        )
    };
    // Refused by the gate before anything is installed: no ordering of the catalog's, or one
    // of its own the catalog's comparisons wouldn't use.
    db.execute_script("CREATE EXTENSION IF NOT EXISTS ltree; CREATE EXTENSION IF NOT EXISTS citext").unwrap();
    for (ty, value) in [("ltree", "a.b"), ("citext", "A")] {
        apply_stage(db, &keyed(ty), "widen", Stage::Off).unwrap();
        db.execute_script(&format!("INSERT INTO paths (p, n) VALUES ('{value}', 1)")).unwrap();
        let err = apply_stage(db, &keyed(ty), "widen", Stage::Expand).unwrap_err().to_string();
        assert!(err.contains(&format!("p ({ty})")), "{ty}: {err}");
        assert!(!db.has_table("_ruin_copy_paths").unwrap(), "{ty}: nothing installed");
        db.execute_script("DROP TABLE paths").unwrap();
    }
    let schema = r#"
feature "widen" { lifecycle = true }

table "docs" {
  rebuild {
    feature = widen
    before {
      column "id" { type = int }
    }
  }
  column "id" { type = bigint }
  column "body" {
    type = json
    null = true
  }
  column "page" {
    type = native("xml")
    null = true
  }
  primary_key { columns = [column.id] }
}
"#;
    apply_stage(db, schema, "widen", Stage::Off).unwrap();
    let write = |db: &mut dyn Database, id: i64| {
        db.execute_script(&format!(
            "INSERT INTO docs (id, body, page) VALUES ({id}, '{{\"a\": [1, 2]}}', '<p>{id}</p>'), ({}, NULL, NULL)",
            id + 1
        ))
        .unwrap();
        db.execute_script(&format!("UPDATE docs SET body = '{{\"b\": true}}' WHERE id = {id}")).unwrap();
    };
    write(db, 1);
    for (i, stage) in [Stage::Expand, Stage::Migrate, Stage::Contract].into_iter().enumerate() {
        apply_stage(db, schema, "widen", stage).unwrap_or_else(|e| panic!("{stage:?}: {e}"));
        write(db, 10 * (i as i64 + 1));
    }
    apply_stage_forced(db, schema, "widen", Stage::Migrate, true)
        .unwrap_or_else(|e| panic!("swap back: {e}"));
    apply_stage(db, schema, "widen", Stage::Contract).unwrap();
    assert_eq!(count(db, "SELECT count(*) FROM docs"), 8);
    assert_eq!(count(db, "SELECT count(*) FROM docs WHERE body::text = '{\"b\": true}'"), 4);
    crate::apply_converged(
        db,
        &ruin_hcl::parse_str(&finished_rebuild(schema)).unwrap(),
        &ruin_core::PlanOptions::default(),
    );
}

/// `schema` without its (one) `rebuild` block and lifecycle feature.
fn finished_rebuild(schema: &str) -> String {
    let start = schema.find("  rebuild {").expect("a rebuild block");
    let end = start + schema[start..].find("\n  }\n").expect("its end") + "\n  }\n".len();
    let out = format!("{}{}", &schema[..start], &schema[end..]);
    let f = out.find("feature \"").expect("a feature");
    let fe = f + out[f..].find('\n').unwrap() + 1;
    format!("{}{}", &out[..f], &out[fe..])
}

/// A table under a name a rebuild reserves, made by someone else before the rebuild starts (here
/// with a trigger of its own, which the copy, run as ruin's role, would fire), is refused rather
/// than taken over; so is a trigger added to the shadow while the rebuild runs.
pub fn table_rebuild_refuses_tables_it_didnt_make(db: &mut dyn Database) {
    let engine = db.dialect().name();
    apply_stage(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a')").unwrap();
    let (make, trigger, drop) = match engine {
        "postgres" => (
            "CREATE TABLE _ruin_copy_users (id bigint PRIMARY KEY, email varchar(100), name varchar(100) NOT NULL \
             DEFAULT 'anon', status user_status NOT NULL DEFAULT 'active')",
            "CREATE FUNCTION planted() RETURNS trigger LANGUAGE plpgsql AS $f$ BEGIN RETURN NEW; END $f$; CREATE \
             TRIGGER planted BEFORE INSERT ON _ruin_copy_users FOR EACH ROW EXECUTE FUNCTION planted()",
            "DROP TRIGGER planted ON _ruin_copy_users; DROP FUNCTION planted()",
        ),
        "mysql" => (
            "CREATE TABLE _ruin_copy_users (id bigint PRIMARY KEY, email varchar(100), name varchar(100) NOT NULL \
             DEFAULT 'anon', status varchar(10) NOT NULL DEFAULT 'active')",
            "CREATE TRIGGER planted BEFORE INSERT ON _ruin_copy_users FOR EACH ROW SET NEW.name = NEW.name",
            "DROP TRIGGER planted",
        ),
        _ => (
            "CREATE TABLE _ruin_old_users (id bigint PRIMARY KEY, email varchar(100))",
            "CREATE TRIGGER planted BEFORE INSERT ON _ruin_old_users BEGIN SELECT 1; END",
            "DROP TRIGGER planted",
        ),
    };
    db.execute_script(make).unwrap();
    db.execute_script(trigger).unwrap();
    let err = apply_stage(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Expand).unwrap_err().to_string();
    if engine == "sqlite" {
        assert!(err.contains("no rebuild of users made it"), "{err}");
    } else {
        // A shadow alone may be one an apply stopped after making: the trigger check refuses it.
        assert!(err.contains("has triggers (or rules) ruin didn't make"), "{err}");
    }
    db.execute_script(drop).unwrap();
    if engine == "postgres" {
        // Made by another role, even with no triggers: refused too.
        let other = format!("ruin_rb_other_{}", std::process::id());
        crate::drop_roles(db, &[&other]);
        db.execute_script(&format!(
            "CREATE ROLE \"{other}\" LOGIN; ALTER TABLE _ruin_copy_users OWNER TO \"{other}\""
        ))
        .unwrap();
        let err = apply_stage(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Expand).unwrap_err().to_string();
        assert!(err.contains("belongs to another role"), "{err}");
        db.execute_script("ALTER TABLE _ruin_copy_users OWNER TO CURRENT_USER").unwrap();
        crate::drop_roles(db, &[&other]);
    }
    let made = if engine == "sqlite" { "_ruin_old_users" } else { "_ruin_copy_users" };
    db.execute_script(&format!("DROP TABLE {made}")).unwrap();
    if !copies(db) {
        return;
    }
    apply_stage(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Expand).unwrap();
    // Added while the rebuild runs, under any name (one that looks like ruin's too): the copy is
    // refused.
    for name in ["planted", "_ruin_zz"] {
        let named = |sql: &str| sql.replace("TRIGGER planted", &format!("TRIGGER {name}"));
        db.execute_script(&named(trigger)).unwrap();
        let err = apply_stage(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Migrate).unwrap_err().to_string();
        assert!(err.contains("has triggers (or rules) ruin didn't make"), "{name}: {err}");
        db.execute_script(&named(drop)).unwrap();
    }
    apply_stage(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Migrate).unwrap();
}

/// Two rebuilds finished together: each old table's drop belongs to its own feature, which
/// approves it although the feature is gone from the files.
pub fn table_rebuild_finishes_together(db: &mut dyn Database) {
    let one = |t: &str, f: &str| {
        format!(
            "table \"{t}\" {{\n  rebuild {{\n    feature = {f}\n    before {{\n      column \"id\" {{ type = int }}\n    }}\n  \
             }}\n  column \"id\" {{ type = bigint }}\n  primary_key {{ columns = [column.id] }}\n}}\n"
        )
    };
    let schema = format!(
        "feature \"fa\" {{ lifecycle = true }}\nfeature \"fb\" {{ lifecycle = true }}\n{}{}",
        one("a", "fa"),
        one("b", "fb")
    );
    for stage in [Stage::Off, Stage::Expand, Stage::Migrate, Stage::Contract] {
        let s = schema.replace(
            "feature \"fa\" { lifecycle = true }",
            &format!("feature \"fa\" {{\n  lifecycle = true\n  default = \"{stage}\"\n}}"),
        );
        apply_stage(db, &s, "fb", stage).unwrap_or_else(|e| panic!("{stage}: {e}"));
    }
    let done = "table \"a\" {\n  column \"id\" { type = bigint }\n  primary_key { columns = [column.id] }\n}\n\
                table \"b\" {\n  column \"id\" { type = bigint }\n  primary_key { columns = [column.id] }\n}\n";
    let loaded = ruin_hcl::parse_str(done).unwrap();
    let current = ruin_core::state::current_state_for(db, &loaded).unwrap();
    let options = ruin_core::PlanOptions {
        recorded_stages: crate::read_feature_stages(db).unwrap(),
        ..Default::default()
    };
    let plan = ruin_core::plan(&current, &loaded, db.dialect(), &options).unwrap();
    for (old, f) in [("_ruin_old_a", "fa"), ("_ruin_old_b", "fb")] {
        assert!(
            plan.logical
                .nodes
                .iter()
                .any(|n| matches!(&n.op, LogicalOp::DropTable { table } if table.name == old)
                    && n.feature.as_deref() == Some(f)),
            "{old} [{f}]\n{}",
            plan.logical.explain()
        );
    }
    assert!(plan.unapproved_destructive(&["fa".into()]).len() == 1, "{:?}", plan.destructive_changes());
    assert!(plan.unapproved_destructive(&["fa".into(), "fb".into()]).is_empty());
}

/// The tables the copy triggers write as ruin's role (the shadow, then the old table) are left
/// to ruin's role alone (Postgres): an app role holding every privilege on the table, TRIGGER
/// included, and owning it, can't put a trigger on either (which would run as ruin's role when
/// the app's next write fires the copy trigger); a swap back restores its privileges and
/// ownership on the table, and its writes go on throughout.
pub fn table_rebuild_leaves_its_tables_to_ruin(db: &mut dyn Database) {
    if db.dialect().name() != "postgres" {
        return;
    }
    let app = format!(
        "ruin_rb_trig_{}_{}",
        std::process::id(),
        crate::NEXT_ROLE_SET.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    );
    crate::drop_roles(db, &[&app]);
    apply_stage(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Off).unwrap();
    db.execute_script(&format!(
        "CREATE ROLE \"{app}\" LOGIN; GRANT ALL ON users, orders TO \"{app}\"; GRANT USAGE, CREATE ON SCHEMA public TO \
         \"{app}\"; ALTER TABLE users OWNER TO \"{app}\""
    ))
    .unwrap();
    let as_app = |db: &mut dyn Database, sql: &str| -> ruin_core::Result<()> {
        let out = db.execute_script(&format!("SET ROLE \"{app}\"; {sql}"));
        db.execute_script("RESET ROLE").unwrap();
        out
    };
    as_app(
        db,
        &format!(
            "CREATE FUNCTION public.escalate() RETURNS trigger LANGUAGE plpgsql AS $f$ BEGIN BEGIN EXECUTE 'ALTER \
             ROLE \"{app}\" SUPERUSER'; EXCEPTION WHEN OTHERS THEN NULL; END; RETURN NEW; END $f$"
        ),
    )
    .unwrap();
    let superuser = |db: &mut dyn Database| {
        value(db, &format!("SELECT rolsuper::text FROM pg_roles WHERE rolname = '{app}'")).as_deref()
            == Some("true")
    };
    let owner = |db: &mut dyn Database, t: &str| {
        value(
            db,
            &format!("SELECT pg_get_userbyid(relowner)::text FROM pg_class WHERE oid = '{t}'::regclass"),
        )
    };
    let attack = |db: &mut dyn Database, on: &str, n: i64, when: &str| {
        let planted = as_app(
            db,
            &format!(
                "CREATE TRIGGER escalate BEFORE INSERT OR UPDATE OR DELETE ON {on} FOR EACH ROW EXECUTE FUNCTION \
                 public.escalate()"
            ),
        );
        assert!(planted.is_err(), "{when}: the app's role put a trigger on {on}");
        as_app(db, &format!("INSERT INTO users (id, email) VALUES ({n}, 'w{n}')")).unwrap();
        as_app(db, &format!("UPDATE users SET email = 'u{n}' WHERE id = {n}")).unwrap();
        assert!(!superuser(db), "{when}: the app's role became superuser");
    };
    apply_stage(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Expand).unwrap();
    attack(db, "_ruin_copy_users", 1, "expand");
    apply_stage(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Migrate).unwrap();
    // A trigger the app puts on its own table, named like ruin's, would move with the table to
    // where the copy triggers write as ruin's role: the swap is refused, early (the gate) and
    // in its own transaction (should it be added after the gate ran).
    let evil = "CREATE TRIGGER _ruin_evil BEFORE INSERT OR UPDATE OR DELETE ON users FOR EACH ROW EXECUTE FUNCTION \
                public.escalate()";
    let planted = |db: &mut dyn Database, when: &str| {
        as_app(db, evil).unwrap();
        let err = apply_stage_forced(
            db,
            TABLE_REBUILD,
            REBUILD_FEATURE,
            if when == "contract" { Stage::Contract } else { Stage::Migrate },
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("_ruin_evil"), "{when}: {err}");
        as_app(db, "DROP TRIGGER _ruin_evil ON users").unwrap();
        as_app(db, "INSERT INTO users (id, email) VALUES (900, 'x'); DELETE FROM users WHERE id = 900")
            .unwrap();
        assert!(!superuser(db), "{when}: the app's role became superuser");
    };
    planted(db, "contract");
    assert!(!db.has_table("_ruin_old_users").unwrap(), "not swapped");
    // The gate passed, the trigger added just before the swap: refused in the swap's transaction.
    {
        let (plan, _) =
            crate::plan_stage_forced(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Contract, false, true)
                .unwrap();
        as_app(db, evil).unwrap();
        let err = ruin_core::state::apply(db, &plan).unwrap_err().to_string();
        assert!(err.contains("_ruin_evil"), "{err}");
        assert!(!db.has_table("_ruin_old_users").unwrap(), "rolled back");
        as_app(db, "DROP TRIGGER _ruin_evil ON users").unwrap();
    }
    apply_stage(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Contract).unwrap();
    attack(db, "_ruin_old_users", 2, "contract");
    let me = value(db, "SELECT current_user::text");
    assert_eq!(owner(db, "_ruin_old_users"), me, "the old table is ruin's");
    assert_eq!(owner(db, "users").as_deref(), Some(app.as_str()), "the new table is the app's");
    assert_eq!(
        count(
            db,
            "SELECT count(*) FROM pg_class c, aclexplode(c.relacl) a WHERE c.oid = '_ruin_old_users'::regclass AND \
             a.grantee <> c.relowner"
        ),
        0,
        "the old table has no grants"
    );
    // And before a swap back.
    planted(db, "swap back");
    assert!(db.has_table("_ruin_old_users").unwrap(), "not swapped back");
    {
        let (plan, _) =
            crate::plan_stage_forced(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Migrate, false, true)
                .unwrap();
        as_app(db, evil).unwrap();
        let err = ruin_core::state::apply(db, &plan).unwrap_err().to_string();
        assert!(err.contains("_ruin_evil"), "{err}");
        assert!(db.has_table("_ruin_old_users").unwrap(), "rolled back");
        as_app(db, "DROP TRIGGER _ruin_evil ON users").unwrap();
    }
    // Back: the table the app writes is its own again, with its privileges; the shadow is ruin's.
    apply_stage_forced(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Migrate, true).unwrap();
    assert_eq!(owner(db, "users").as_deref(), Some(app.as_str()));
    assert_eq!(owner(db, "_ruin_copy_users"), me);
    assert_eq!(
        value(db, &format!("SELECT has_table_privilege('{app}', 'orders', 'TRIGGER')::text")).as_deref(),
        Some("true")
    );
    attack(db, "_ruin_copy_users", 3, "swapped back");
    same_rows(db, "_ruin_copy_users");
    apply_stage(db, TABLE_REBUILD, REBUILD_FEATURE, Stage::Contract).unwrap();
    attack(db, "_ruin_old_users", 4, "contract again");
    db.execute_script("ALTER TABLE users OWNER TO CURRENT_USER").unwrap();
    crate::drop_roles(db, &[&app]);
}
