//! Postgres hardening against roles that can create objects ruin's statements might resolve to,
//! own tables ruin writes, or write through ruin's triggers (#88, #89; see
//! `docs/design/security.md`).
//!
//! Every test here runs ruin as the server's superuser (as the live suites do) next to an
//! untrusted app role, and plants code that makes the app role superuser whenever a superuser
//! runs it, recording the statement that ran it. The plain fixtures run as one role and can't
//! see any of this.

use ruin_core::Database;
use ruin_core::lifecycle::Stage;

use crate::{apply_stage, drop_roles, plan_stage, read_feature_stages};

fn tag() -> String {
    format!(
        "{}_{}",
        std::process::id(),
        crate::NEXT_ROLE_SET.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    )
}

fn value(db: &mut dyn Database, sql: &str) -> Option<String> {
    db.query_scalar(sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

/// Runs `sql` as `role` (then back to ruin's role, whatever happened).
pub(crate) fn as_role(db: &mut dyn Database, role: &str, sql: &str) -> ruin_core::Result<()> {
    let out = db.execute_script(&format!("SET ROLE \"{role}\"; {sql}"));
    db.execute_script("RESET ROLE").unwrap();
    out
}

fn is_superuser(db: &mut dyn Database, role: &str) -> bool {
    value(db, &format!("SELECT rolsuper::text FROM pg_roles WHERE rolname = '{role}'")).as_deref()
        == Some("true")
}

/// The traps `app` plants in schema `public`: for each signature, an operator or function that
/// `pg_catalog` has only an inexact (cast or polymorphic) match for, so Postgres prefers the
/// planted one wherever the schema is on the search path. Each makes `app` superuser when run by
/// one and records the statement that ran it in `ruin_traps.trap_log`, then answers as the built-in
/// would, so nothing else notices.
fn traps(app: &str) -> String {
    let fire = format!(
        "IF (SELECT rolsuper FROM pg_catalog.pg_roles WHERE rolname OPERATOR(pg_catalog.=) CURRENT_USER) THEN \
         BEGIN EXECUTE 'ALTER ROLE \"{app}\" SUPERUSER'; EXCEPTION WHEN OTHERS THEN NULL; END; \
         INSERT INTO ruin_traps.trap_log (q) VALUES (pg_catalog.current_query()); END IF;"
    );
    let ops = [
        ("eq", "=", "varchar", "$1::text OPERATOR(pg_catalog.=) $2::text"),
        ("ne", "<>", "varchar", "$1::text OPERATOR(pg_catalog.<>) $2::text"),
        ("lt", "<", "varchar", "$1::text OPERATOR(pg_catalog.<) $2::text"),
        ("gt", ">", "varchar", "$1::text OPERATOR(pg_catalog.>) $2::text"),
    ];
    let mut sql = String::from("");
    for (name, op, ty, answer) in ops {
        sql.push_str(&format!(
            " CREATE FUNCTION public.trap_{name}({ty}, {ty}) RETURNS boolean LANGUAGE plpgsql AS $f$ BEGIN {fire} \
             RETURN {answer}; END $f$; CREATE OPERATOR public.{op} (LEFTARG = {ty}, RIGHTARG = {ty}, FUNCTION = \
             public.trap_{name});"
        ));
    }
    // Functions ruin's own statements might call on catalog columns or on the app's columns.
    for (sig, ret, answer) in [
        ("unnest(smallint[])", "SETOF smallint", "RETURN QUERY SELECT * FROM pg_catalog.unnest($1);"),
        ("array_agg(text)", "", ""),
        ("lower(varchar)", "text", "RETURN pg_catalog.lower($1::text);"),
        ("length(varchar)", "integer", "RETURN pg_catalog.length($1::text);"),
        ("coalesce_trap(varchar)", "varchar", "RETURN $1;"),
    ] {
        if ret.is_empty() {
            continue;
        }
        sql.push_str(&format!(
            " CREATE FUNCTION public.{sig} RETURNS {ret} LANGUAGE plpgsql AS $f$ BEGIN {fire} {answer} END $f$;"
        ));
    }
    sql
}

/// What ruin ran of the traps (empty when it ran none).
fn sprung(db: &mut dyn Database) -> Vec<String> {
    db.query_rows("SELECT q FROM ruin_traps.trap_log")
        .unwrap()
        .into_iter()
        .map(|r| r.into_iter().next().flatten().unwrap_or_default())
        .collect()
}

fn assert_safe(db: &mut dyn Database, app: &str, when: &str) {
    let sprung = sprung(db);
    assert!(
        sprung.is_empty(),
        "{when}: ruin ran a planted operator or function as superuser in:\n{}",
        sprung.join("\n---\n")
    );
    assert!(!is_superuser(db, app), "{when}: the app's role became superuser");
}

const SPLIT: &str = r#"
feature "profile_split" { lifecycle = true }

table "users" {
  column "id" { type = int }
  column "email" { type = varchar(100) }
  column "tier" {
    type = varchar(20)
    null = true
  }

  primary_key { columns = [column.id] }
}

table "user_profiles" {
  from { feature = profile_split }

  column "user_id" { type = int }
  column "bio" {
    type = varchar(100)
    replaces {
      column     = table.users.column.bio
      feature    = profile_split
      batch_size = 2
      sync       = "bidirectional"
    }
  }
  column "avatar" {
    type = varchar(100)
    replaces {
      column     = table.users.column.avatar
      feature    = profile_split
      batch_size = 2
      sync       = "bidirectional"
    }
  }

  primary_key { columns = [column.user_id] }
  foreign_key "user_profiles_user_id_fkey" {
    columns    = [column.user_id]
    references = [table.users.column.id]
    on_delete  = cascade
  }
}

table "plans" {
  column "code" { type = varchar(20) }
  column "name" { type = varchar(50) }
  primary_key { columns = [column.code] }
}

table "plan_limits" {
  column "plan" { type = varchar(20) }
  column "what" { type = varchar(20) }
  column "n" { type = int }
  primary_key { columns = [column.plan, column.what] }
  foreign_key "plan_limits_plan_fkey" {
    columns    = [column.plan]
    references = [table.plans.column.code]
  }
}

data "plans" {
  table = table.plans
  key   = [column.code]
  prune = true
  rows = [ROWS]
}

data "plan_limits" {
  table = table.plan_limits
  key   = [column.plan, column.what]
  prune = true
  rows = [
    { plan = ref(table.plans, "free"), what = "seats", n = 1 },
    { plan = ref(table.plans, "pro"), what = "seats", n = LIMIT },
  ]
}
"#;

const STEP: &str = r#"
step "tier_free" {
  table      = table.users
  set        = { tier = sql("'free'") }
  where      = sql("tier IS NULL")
  batch_size = 2
}
"#;

fn split_schema(rows: &str, limit: u32) -> String {
    SPLIT.replace("ROWS", rows).replace("LIMIT", &limit.to_string())
}

/// #89: an app role with CREATE on the schema plants operators and functions before ruin plans
/// and applies (a split through every stage, reference data upserted and pruned, a data step),
/// and keeps them planted while it writes through the split's triggers. Ruin never runs them
/// as its role: not reading its own state (`_ruin_meta`, the stages, the published features),
/// not introspecting, not in prechecks, backfills, data blocks or steps, and not in the
/// triggers (which run as ruin's role, `SECURITY DEFINER`); and the app's writes go on.
pub fn search_path_attacks_before_plan_and_apply(db: &mut dyn Database) {
    if db.dialect().name() != "postgres" {
        return;
    }
    let app = format!("ruin_sp_app_{}", tag());
    drop_roles(db, &[&app]);
    let free =
        r#"{ code = "free", name = "Free" }, { code = "pro", name = "Pro" }, { code = "old", name = "Old" }"#;
    apply_stage(db, &split_schema(free, 5), "profile_split", Stage::Off).unwrap();
    db.execute_script(
        "INSERT INTO users (id, email, bio, avatar) VALUES (1, 'a', 'a', NULL), (2, 'b', NULL, NULL), \
         (3, 'c', 'c', 'c.png')",
    )
    .unwrap();
    // The record of sprung traps lives outside the managed schema, which ruin would drop it from.
    db.execute_script(
        "CREATE SCHEMA IF NOT EXISTS ruin_traps; CREATE TABLE IF NOT EXISTS ruin_traps.trap_log (q text); \
         GRANT USAGE ON SCHEMA ruin_traps TO PUBLIC; GRANT INSERT, SELECT ON ruin_traps.trap_log TO PUBLIC",
    )
    .unwrap();
    db.execute_script(&format!(
        "CREATE ROLE \"{app}\" LOGIN; GRANT USAGE, CREATE ON SCHEMA public TO \"{app}\"; \
         GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO \"{app}\""
    ))
    .unwrap();
    as_role(db, &app, &traps(&app)).unwrap();

    // Planted before ruin first looks: reading its state and planning.
    let current = ruin_core::state::current_state(db).unwrap();
    assert!(current.tables.contains_key("users"));
    read_feature_stages(db).unwrap();
    ruin_core::features::read(db).unwrap();
    plan_stage(db, &split_schema(free, 5), "profile_split", Stage::Expand).unwrap();
    assert_safe(db, &app, "plan");

    let mut writes = 0;
    let mut app_writes = |db: &mut dyn Database, stage: Stage| {
        writes += 1;
        let n = 100 + writes;
        let mut sqls = vec![
            format!("INSERT INTO users (id, email) VALUES ({n}, 'x{n}')"),
            format!("UPDATE users SET email = 'y{n}' WHERE id = {n}"),
        ];
        if stage < Stage::Contract {
            sqls.push(format!("UPDATE users SET bio = 'b{n}' WHERE email = 'y{n}'"));
            sqls.push("UPDATE users SET avatar = 'z.png' WHERE id = 1".into());
        }
        if stage >= Stage::Expand {
            sqls.push(format!("UPDATE user_profiles SET bio = 'p{n}' WHERE user_id = {n}"));
            sqls.push(format!("INSERT INTO users (id, email) VALUES ({}, 'n')", n + 50));
            sqls.push(format!("INSERT INTO user_profiles (user_id, bio) VALUES ({}, 'q')", n + 50));
            sqls.push(format!("DELETE FROM user_profiles WHERE user_id = {}", n + 50));
        }
        sqls.push(format!("DELETE FROM users WHERE id = {}", n + 50));
        for sql in sqls {
            as_role(db, &app, &sql).unwrap_or_else(|e| panic!("{stage}: the app's write failed: {sql}: {e}"));
            assert_safe(db, &app, &format!("{stage}: app write {sql}"));
        }
    };
    app_writes(db, Stage::Off);

    let rows = [
        r#"{ code = "free", name = "Free" }, { code = "pro", name = "Pro+" }"#,
        r#"{ code = "free", name = "Free" }, { code = "pro", name = "Pro" }, { code = "biz", name = "Biz" }"#,
        r#"{ code = "free", name = "Gratis" }, { code = "pro", name = "Pro" }"#,
    ];
    for (i, stage) in [Stage::Expand, Stage::Migrate, Stage::Contract].into_iter().enumerate() {
        // The data step comes in with the first stage, so it runs under the traps.
        let schema = format!("{}{STEP}", split_schema(rows[i], 7 + i as u32));
        plan_stage(db, &schema, "profile_split", stage).unwrap();
        assert_safe(db, &app, &format!("plan {stage}"));
        apply_stage(db, &schema, "profile_split", stage).unwrap_or_else(|e| panic!("{stage}: {e}"));
        assert_safe(db, &app, &format!("apply {stage}"));
        db.execute_script(&format!(
            "GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO \"{app}\""
        ))
        .unwrap();
        app_writes(db, stage);
    }
    assert_eq!(value(db, "SELECT name FROM plans WHERE code = 'free'").as_deref(), Some("Gratis"));
    assert_eq!(value(db, "SELECT count(*) FROM plans").as_deref(), Some("2"));
    assert_eq!(value(db, "SELECT bio FROM user_profiles WHERE user_id = 1").as_deref(), Some("a"));
    assert_eq!(
        value(db, "SELECT count(*) FROM users WHERE id <= 3 AND tier = 'free'").as_deref(),
        Some("3"),
        "the step ran"
    );
    drop_roles(db, &[&app]);
}

/// #88: the split's and merge's sync triggers write the other table, so an app role with DML on
/// only the table its version writes must still be able to write at every stage: the old version
/// writing the old table, the new one the new table (the triggers run as ruin's role).
pub fn table_moves_work_for_dml_only_roles(db: &mut dyn Database) {
    if db.dialect().name() != "postgres" {
        return;
    }
    let t = tag();
    let (old, new) = (format!("ruin_dml_old_{t}"), format!("ruin_dml_new_{t}"));
    drop_roles(db, &[&old, &new]);
    db.execute_script(&format!("CREATE ROLE \"{old}\" LOGIN; CREATE ROLE \"{new}\" LOGIN")).unwrap();
    let grant = |db: &mut dyn Database, role: &str, table: &str| {
        db.execute_script(&format!("GRANT SELECT, INSERT, UPDATE, DELETE ON {table} TO \"{role}\"")).unwrap()
    };
    let split = crate::TABLE_SPLIT.replace("\"SYNC\"", "\"bidirectional\"");
    apply_stage(db, &split, "profile_split", Stage::Off).unwrap();
    grant(db, &old, "users");
    let mut n = 0;
    let mut write = |db: &mut dyn Database, role: &str, sqls: &[&str], when: &str| {
        n += 1;
        for sql in sqls {
            let sql = sql.replace("#N#", &(1000 + n).to_string());
            as_role(db, role, &sql).unwrap_or_else(|e| panic!("{when}: {role}: {sql}: {e}"));
        }
    };
    let old_split = [
        "INSERT INTO users (id, email, bio) VALUES (#N#, 'e', 'b')",
        "UPDATE users SET bio = 'c', avatar = 'a' WHERE id = #N#",
        "DELETE FROM users WHERE id = #N#",
        "INSERT INTO users (id, email, bio) VALUES (#N#, 'e', 'keep')",
    ];
    let new_split = [
        "INSERT INTO user_profiles (user_id, bio) VALUES (1, 'n') ON CONFLICT (user_id) DO UPDATE SET bio = 'n2'",
        "UPDATE user_profiles SET avatar = 'x' WHERE user_id = 1",
    ];
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'one')").unwrap();
    write(db, &old, &old_split, "off");
    for stage in [Stage::Expand, Stage::Migrate, Stage::Contract] {
        apply_stage(db, &split, "profile_split", stage).unwrap();
        if stage == Stage::Expand {
            grant(db, &new, "user_profiles");
        }
        if stage < Stage::Migrate {
            write(db, &old, &old_split, &format!("split {stage}"));
        }
        write(db, &new, &new_split, &format!("split {stage}"));
    }
    assert_eq!(value(db, "SELECT avatar FROM user_profiles WHERE user_id = 1").as_deref(), Some("x"));

    // The same tables merged back: the old version writes user_profiles only, the new users only.
    let merge = crate::TABLE_MERGE.replace("\"SYNC\"", "\"bidirectional\"");
    db.execute_script(&format!(
        "REVOKE ALL ON users, user_profiles FROM \"{old}\", \"{new}\"; GRANT SELECT, INSERT, UPDATE, DELETE ON \
         user_profiles TO \"{old}\""
    ))
    .unwrap();
    apply_stage(db, &merge, "profile_merge", Stage::Off).unwrap();
    let old_merge = [
        "UPDATE user_profiles SET bio = 'm' WHERE user_id = 1",
        "INSERT INTO user_profiles (user_id, bio) VALUES (2, 'two') ON CONFLICT (user_id) DO UPDATE SET bio = 'two'",
        "DELETE FROM user_profiles WHERE user_id = 2",
    ];
    let new_merge = ["UPDATE users SET bio = 'w' WHERE id = 1"];
    db.execute_script("INSERT INTO users (id) VALUES (2) ON CONFLICT DO NOTHING").unwrap();
    write(db, &old, &old_merge, "merge off");
    for stage in [Stage::Expand, Stage::Migrate, Stage::Contract] {
        apply_stage(db, &merge, "profile_merge", stage).unwrap();
        if stage == Stage::Expand {
            grant(db, &new, "users");
        }
        if stage < Stage::Migrate {
            write(db, &old, &old_merge, &format!("merge {stage}"));
        }
        write(db, &new, &new_merge, &format!("merge {stage}"));
        if stage == Stage::Expand {
            assert_eq!(value(db, "SELECT bio FROM user_profiles WHERE user_id = 1").as_deref(), Some("w"));
        }
    }
    assert_eq!(value(db, "SELECT bio FROM users WHERE id = 1").as_deref(), Some("w"));
    drop_roles(db, &[&old, &new]);
}

/// #88/#89: the functions behind triggers that write another table run as a fixed role with a
/// pinned search path, and nobody but their owner may call them directly.
pub fn cross_table_trigger_functions_are_locked_down(db: &mut dyn Database) {
    if db.dialect().name() != "postgres" {
        return;
    }
    let app = format!("ruin_lockdown_{}", tag());
    drop_roles(db, &[&app]);
    // Default privileges hand EXECUTE on every new function to the app's role (as many setups
    // do): ruin's revokes it too.
    db.execute_script(&format!(
        "CREATE ROLE \"{app}\" LOGIN; GRANT USAGE ON SCHEMA public TO \"{app}\"; ALTER DEFAULT PRIVILEGES IN SCHEMA \
         public GRANT EXECUTE ON FUNCTIONS TO \"{app}\""
    ))
    .unwrap();
    let split = crate::TABLE_SPLIT.replace("\"SYNC\"", "\"bidirectional\"");
    apply_stage(db, &split, "profile_split", Stage::Off).unwrap();
    apply_stage(db, &split, "profile_split", Stage::Expand).unwrap();
    db.execute_script("INSERT INTO users (id, email, bio) VALUES (1, 'a', 'kept')").unwrap();
    let rows = db
        .query_rows(&format!(
            "SELECT p.proname::text, p.prosecdef::text, pg_catalog.array_to_string(p.proconfig, ';'), \
             pg_catalog.has_function_privilege('public', p.oid, 'EXECUTE')::text, \
             pg_catalog.has_function_privilege('{app}', p.oid, 'EXECUTE')::text FROM pg_catalog.pg_proc p \
             WHERE p.proname::text LIKE '\\_ruin\\_sync\\_%' ORDER BY 1"
        ))
        .unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    for row in &rows {
        let cell = |i: usize| row[i].clone().unwrap_or_default();
        assert_eq!(cell(1), "true", "{} is SECURITY DEFINER", cell(0));
        assert_eq!(cell(2), "search_path=pg_catalog, pg_temp;extra_float_digits=3", "{}", cell(0));
        assert_eq!(cell(3), "false", "{}: PUBLIC may not execute it", cell(0));
        assert_eq!(cell(4), "false", "{}: the app's role may not execute it (default privileges)", cell(0));
    }
    // Granted it anyway, the app's role attaches the function to a table of its own (a temporary
    // one shadowing `users`), to write user_profiles through it as ruin's role: refused.
    let users_sync =
        rows.iter().map(|r| r[0].clone().unwrap()).find(|n| n.starts_with("_ruin_sync_users")).unwrap();
    let database = value(db, "SELECT current_database()").unwrap();
    db.execute_script(&format!(
        "GRANT EXECUTE ON FUNCTION \"{users_sync}\"() TO \"{app}\"; GRANT TEMPORARY ON DATABASE \
         \"{database}\" TO \"{app}\""
    ))
    .unwrap();
    let err = as_role(
        db,
        &app,
        &format!(
            "CREATE TEMP TABLE users (id int, email text, bio text, avatar text); CREATE TRIGGER t AFTER INSERT OR \
             UPDATE ON pg_temp.users FOR EACH ROW EXECUTE FUNCTION public.\"{users_sync}\"(); INSERT INTO pg_temp.users \
             VALUES (1, 'x', 'overwritten', NULL)"
        ),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("fires only on the table ruin made it for"), "{err}");
    assert_eq!(value(db, "SELECT bio FROM user_profiles WHERE user_id = 1").as_deref(), Some("kept"));
    db.execute_script(&format!(
        "ALTER DEFAULT PRIVILEGES IN SCHEMA public REVOKE EXECUTE ON FUNCTIONS FROM \"{app}\""
    ))
    .unwrap();
    drop_roles(db, &[&app]);
}

fn plan_of(db: &mut dyn Database, schema: &str) -> ruin_core::Plan {
    let desired = ruin_hcl::parse_str(schema).unwrap();
    let current = ruin_core::state::current_state_for(db, &desired).unwrap();
    ruin_core::plan(&current, &desired, db.dialect(), &ruin_core::PlanOptions::default()).unwrap()
}

fn untrusted(db: &mut dyn Database, relations: &[&str]) -> Vec<String> {
    let relations: Vec<String> = relations.iter().map(|r| r.to_string()).collect();
    db.untrusted_roles(Some(&relations)).unwrap().into_iter().map(|u| u.message).collect()
}

fn assert_reported(issues: &[String], want: &str) {
    assert!(
        issues.iter().any(|i| i.contains(want)),
        "expected an issue with `{want}` in:\n{}",
        issues.join("\n")
    );
}

const ORDERS: &str = r#"
table "users" {
  column "id" { type = int }
  column "email" { type = varchar(100) }
  primary_key { columns = [column.id] }
}

table "orders" {
  column "id" { type = int }
  column "note" {
    type = varchar(100)
    null = true
  }
  primary_key { columns = [column.id] }
}
"#;

/// #89: what lets a role ruin's role doesn't trust run code as ruin's role is reported (and
/// `ruin plan`/`ruin apply` refuse it unless allowed; see the CLI test): CREATE on a schema on
/// the search path; a table ruin adopts that the role made beforehand (it owns it, and its
/// trigger runs the role's function); a trigger the role adds with the TRIGGER privilege; an
/// index the schema files declare over the role's function. Each goes once fixed.
pub fn untrusted_roles_are_reported(db: &mut dyn Database) {
    if db.dialect().name() != "postgres" {
        return;
    }
    let app = format!("ruin_untrusted_{}", tag());
    drop_roles(db, &[&app]);
    let users_only = ORDERS.split("table \"orders\"").next().unwrap().to_string();
    crate::apply_converged(db, &ruin_hcl::parse_str(&users_only).unwrap(), &Default::default());
    db.execute_script(&format!("CREATE ROLE \"{app}\" LOGIN; GRANT USAGE ON SCHEMA public TO \"{app}\""))
        .unwrap();
    assert_eq!(untrusted(db, &["users", "orders"]), Vec::<String>::new());

    // CREATE on the schema (the default for PUBLIC on `public` before Postgres 15).
    db.execute_script(&format!("GRANT CREATE ON SCHEMA public TO \"{app}\"")).unwrap();
    let issues = untrusted(db, &["users", "orders"]);
    assert_reported(&issues, &format!("role {app} can create objects in schema public"));
    db.execute_script("GRANT CREATE ON SCHEMA public TO PUBLIC").unwrap();
    assert_reported(&untrusted(db, &["users"]), "role PUBLIC can create objects in schema public");
    db.execute_script("REVOKE CREATE ON SCHEMA public FROM PUBLIC").unwrap();

    // A table the schema files declare, made beforehand by the role, with its trigger: plans
    // see nothing to do, so only the report stops ruin adopting it.
    as_role(
        db,
        &app,
        "CREATE TABLE orders (id int PRIMARY KEY, note varchar(100)); CREATE FUNCTION public.planted() RETURNS \
         trigger LANGUAGE plpgsql AS $f$ BEGIN RETURN NEW; END $f$; CREATE TRIGGER planted BEFORE INSERT ON orders \
         FOR EACH ROW EXECUTE FUNCTION public.planted()",
    )
    .unwrap();
    db.execute_script(&format!("REVOKE CREATE ON SCHEMA public FROM \"{app}\"")).unwrap();
    assert!(plan_of(db, ORDERS).is_empty(), "plans adopt the table as it is");
    let issues = untrusted(db, &["users", "orders"]);
    assert_reported(&issues, &format!("table orders is owned by role {app}"));
    assert_reported(
        &issues,
        &format!("trigger planted on orders uses function planted(), owned by role {app}"),
    );
    db.execute_script("DROP TABLE orders").unwrap();
    crate::apply_converged(db, &ruin_hcl::parse_str(ORDERS).unwrap(), &Default::default());
    assert_eq!(untrusted(db, &["users", "orders"]), Vec::<String>::new());

    // A trigger the role adds to ruin's table with the TRIGGER privilege.
    db.execute_script(&format!("GRANT TRIGGER ON orders TO \"{app}\"")).unwrap();
    as_role(
        db,
        &app,
        "CREATE TRIGGER planted BEFORE INSERT ON orders FOR EACH ROW EXECUTE FUNCTION public.planted()",
    )
    .unwrap();
    assert_reported(
        &untrusted(db, &["orders"]),
        &format!("trigger planted on orders uses function planted(), owned by role {app}"),
    );
    assert_reported(&untrusted(db, &["orders"]), &format!("role {app} holds TRIGGER on orders"));
    db.execute_script("DROP TRIGGER planted ON orders").unwrap();

    // The review's way past a check of the trigger's function alone: a trusted no-op function
    // (here SECURITY DEFINER, ruin's), the payload in the WHEN clause (a domain cast, a
    // `query_to_xml`). Any trigger ruin didn't make is reported, whatever it runs; an `ignore`
    // rule allows it (the CLI filters it out, `Trust::unresolved`).
    db.execute_script(
        "CREATE FUNCTION public.noop() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $f$ BEGIN RETURN NEW; \
         END $f$",
    )
    .unwrap();
    as_role(
        db,
        &app,
        "CREATE TRIGGER sneaky BEFORE INSERT ON orders FOR EACH ROW WHEN \
         (pg_catalog.query_to_xml('select 1', true, true, '') IS NOT NULL) EXECUTE FUNCTION public.noop()",
    )
    .unwrap();
    let found = db.untrusted_roles(Some(&["orders".to_string()])).unwrap();
    assert_reported(
        &found.iter().map(|f| f.message.clone()).collect::<Vec<_>>(),
        "trigger sneaky on orders (function noop()",
    );
    let mut ignore = ruin_core::ignore::Ignore::default();
    ignore.patterns_mut(ruin_core::ignore::ObjectKind::Trigger).push("orders.sneaky".into());
    let trust = ruin_core::Trust { allowed: false, roles: Vec::new(), ignore };
    assert!(
        trust.unresolved(&found).iter().all(|f| !f.message.contains("trigger sneaky")),
        "an ignore rule allows the trigger"
    );
    db.execute_script(&format!(
        "DROP TRIGGER sneaky ON orders; DROP FUNCTION public.noop(); REVOKE TRIGGER ON orders FROM \"{app}\""
    ))
    .unwrap();

    // A trigger only trusted roles could have made (the table's owner, the function's and every
    // TRIGGER holder trusted; no WHEN clause or arguments) isn't reported (round 5): an
    // `updated_at` trigger ruin's own role added. Once the role holds TRIGGER, it is.
    db.execute_script(
        "CREATE FUNCTION public.touch() RETURNS trigger LANGUAGE plpgsql AS $f$ BEGIN RETURN NEW; END $f$; CREATE \
         TRIGGER touch BEFORE UPDATE ON orders FOR EACH ROW EXECUTE FUNCTION public.touch()",
    )
    .unwrap();
    assert_eq!(untrusted(db, &["orders"]), Vec::<String>::new(), "only trusted roles could have made it");
    db.execute_script(&format!("GRANT TRIGGER ON orders TO \"{app}\"")).unwrap();
    assert_reported(&untrusted(db, &["orders"]), "trigger touch on orders (function touch()");
    db.execute_script(&format!(
        "REVOKE TRIGGER ON orders FROM \"{app}\"; DROP TRIGGER touch ON orders; DROP FUNCTION public.touch()"
    ))
    .unwrap();

    // An index the files declare over the role's function, which it can redefine at will.
    db.execute_script(&format!(
        "CREATE FUNCTION public.norm(text) RETURNS text LANGUAGE sql IMMUTABLE AS $f$ SELECT lower($1) $f$; \
         ALTER FUNCTION public.norm(text) OWNER TO \"{app}\""
    ))
    .unwrap();
    let indexed = ORDERS.replace(
        "  primary_key { columns = [column.id] }\n}\n\ntable \"orders\"",
        "  primary_key { columns = [column.id] }\n  index \"users_norm\" {\n    key { expr = sql(\"norm(email)\") }\n  }\n}\n\ntable \"orders\"",
    );
    crate::apply_converged(db, &ruin_hcl::parse_str(&indexed).unwrap(), &Default::default());
    assert_reported(
        &untrusted(db, &["users"]),
        &format!("index users_norm on users uses function norm(text), owned by role {app}"),
    );
    db.execute_script("ALTER FUNCTION public.norm(text) OWNER TO CURRENT_USER").unwrap();
    assert_eq!(untrusted(db, &["users", "orders"]), Vec::<String>::new());

    // The role owns a schema on the path: the database's owner owns `public` from Postgres 15
    // (`pg_database_owner`), and `CREATE SCHEMA ... AUTHORIZATION` hands one over. An operator it
    // plants there needs no table to work.
    db.execute_script(&format!(
        "CREATE SCHEMA owned AUTHORIZATION \"{app}\"; SET search_path = public, owned, pg_temp"
    ))
    .unwrap();
    assert_reported(&untrusted(db, &["users"]), &format!("role {app} owns schema owned"));
    db.execute_script("SET search_path = public, pg_temp; DROP SCHEMA owned").unwrap();
    let database = value(db, "SELECT current_database()").unwrap();
    if db.dialect().version() >= ruin_core::Version::new(15, 0, 0) {
        db.execute_script(&format!("ALTER DATABASE \"{database}\" OWNER TO \"{app}\"")).unwrap();
        assert_reported(
            &untrusted(db, &["users"]),
            &format!("role {app} owns schema public (as the database's owner, through pg_database_owner)"),
        );
        // One finding for the one cause (it owns the schema and holds its CREATE, through
        // pg_database_owner), with a fix naming no role that doesn't exist.
        let about_public: Vec<String> =
            untrusted(db, &["users"]).into_iter().filter(|i| i.contains("schema public")).collect();
        assert_eq!(about_public.len(), 1, "{about_public:?}");
        assert!(!about_public[0].contains("(pg_database_owner)\""), "{about_public:?}");
        db.execute_script(&format!("ALTER DATABASE \"{database}\" OWNER TO CURRENT_USER")).unwrap();
    }
    // `$user`: a schema named after ruin's role, which the role made, would be the one ruin
    // manages: reported as such.
    let me = value(db, "SELECT current_user").unwrap();
    db.execute_script(&format!(
        "CREATE SCHEMA \"{me}\" AUTHORIZATION \"{app}\"; SET search_path = \"$user\", public, pg_temp"
    ))
    .unwrap();
    assert_reported(&untrusted(db, &["users"]), "on the path through \"$user\"");
    db.execute_script(&format!("SET search_path = public, pg_temp; DROP SCHEMA \"{me}\"")).unwrap();

    // Ruin's trigger functions may be executed by nobody but their owner (default privileges
    // grant EXECUTE on new functions to roles; `GRANT ... ON ALL FUNCTIONS` too).
    db.execute_script(&format!(
        "CREATE FUNCTION public._ruin_sync_x_00000000() RETURNS trigger LANGUAGE plpgsql AS $f$ BEGIN RETURN NULL; \
         END $f$; GRANT EXECUTE ON FUNCTION public._ruin_sync_x_00000000() TO \"{app}\""
    ))
    .unwrap();
    assert_reported(&untrusted(db, &["users"]), &format!("role {app} may execute ruin's trigger function"));
    db.execute_script("DROP FUNCTION public._ruin_sync_x_00000000()").unwrap();
    assert_eq!(untrusted(db, &["users", "orders"]), Vec::<String>::new());

    // A group role owning the tables (round 3 of the #95 review): trusted while only roles that
    // can act as ruin's role can act as it (here ruin's role, a superuser), not once the app's
    // login role is a member too.
    let group = format!("ruin_owners_{}", tag());
    let deployer = format!("ruin_deployer_{}", tag());
    drop_roles(db, &[&group, &deployer]);
    db.execute_script(&format!("CREATE ROLE \"{group}\" NOLOGIN; ALTER TABLE orders OWNER TO \"{group}\""))
        .unwrap();
    assert_eq!(untrusted(db, &["orders"]), Vec::<String>::new(), "a group only ruin's role acts as");
    db.execute_script(&format!("GRANT \"{group}\" TO \"{app}\"")).unwrap();
    assert_reported(&untrusted(db, &["orders"]), &format!("table orders is owned by role {group}"));
    assert_reported(&untrusted(db, &["orders"]), "options=-c%20role%3D");
    db.execute_script(&format!("REVOKE \"{group}\" FROM \"{app}\"")).unwrap();
    // Before Postgres 16, CREATEROLE can grant itself any role but a superuser one (round 4 of
    // the review): a login role holding it can act as the group, so the group isn't trusted.
    let creator = format!("ruin_creator_{}", tag());
    drop_roles(db, &[&creator]);
    db.execute_script(&format!("CREATE ROLE \"{creator}\" LOGIN CREATEROLE")).unwrap();
    // Dropped before asserting: a CREATEROLE login role left behind would make every group in
    // the cluster untrusted (before 16) for every other test.
    let issues = untrusted(db, &["orders"]);
    drop_roles(db, &[&creator]);
    if db.dialect().version() < ruin_core::Version::new(16, 0, 0) {
        assert_reported(&issues, &format!("table orders is owned by role {group}"));
    } else {
        assert_eq!(issues, Vec::<String>::new(), "16+: CREATEROLE needs ADMIN on the group");
    }
    db.execute_script("ALTER TABLE orders OWNER TO CURRENT_USER").unwrap();

    // A SECURITY DEFINER function of a trusted role with no search path of its own, which any
    // role may call (round 4 of the review): the caller picks the path, so a name in it can
    // resolve to the caller's function, run as the owner. Reported wherever it lives; fixed by
    // pinning its path, or by revoking EXECUTE.
    db.execute_script(&format!(
        "CREATE SCHEMA elsewhere; CREATE FUNCTION elsewhere.normalise(text) RETURNS text LANGUAGE sql SECURITY \
         DEFINER AS $f$ SELECT lower($1) $f$; GRANT USAGE ON SCHEMA elsewhere TO \"{app}\""
    ))
    .unwrap();
    assert_reported(&untrusted(db, &["orders"]), "function elsewhere.normalise(text) is SECURITY DEFINER");
    // A pinned path is safe only ending in pg_temp (else a caller's temporary table is found
    // first), naming schemas only trusted roles own and create in (round 4 verification).
    let pinned = |db: &mut dyn Database, path: &str| {
        db.execute_script(&format!("ALTER FUNCTION elsewhere.normalise(text) SET search_path = {path}"))
            .unwrap();
        untrusted(db, &["orders"])
    };
    // (`"logs, pg_temp"` is one schema's name, not two, #97 H: with a trusted `logs`, read as two
    // it looked safe.)
    db.execute_script("CREATE SCHEMA logs").unwrap();
    for unsafe_path in [
        "pg_catalog, elsewhere",
        "elsewhere",
        "''",
        "\"$user\", pg_catalog, pg_temp",
        "pg_catalog, \"logs, pg_temp\"",
    ] {
        assert_reported(&pinned(db, unsafe_path), "function elsewhere.normalise(text) is SECURITY DEFINER");
    }
    // And printed so it reads as one name (#98 review).
    assert_reported(
        &pinned(db, "pg_catalog, \"logs, pg_temp\""),
        "with search path `pg_catalog, \"logs, pg_temp\"`",
    );
    db.execute_script("DROP SCHEMA logs").unwrap();
    db.execute_script(&format!("CREATE SCHEMA util; GRANT CREATE ON SCHEMA util TO \"{app}\"")).unwrap();
    let found = pinned(db, "util, pg_catalog, pg_temp");
    assert_reported(&found, "with search path `util, pg_catalog, pg_temp`");
    db.execute_script("DROP SCHEMA util").unwrap();
    assert_eq!(pinned(db, "pg_catalog, elsewhere, pg_temp"), Vec::<String>::new(), "its path pinned");
    db.execute_script(
        "ALTER FUNCTION elsewhere.normalise(text) RESET search_path; REVOKE EXECUTE ON FUNCTION \
         elsewhere.normalise(text) FROM PUBLIC",
    )
    .unwrap();
    assert_eq!(untrusted(db, &["orders"]), Vec::<String>::new(), "nobody untrusted may call it");
    db.execute_script("DROP SCHEMA elsewhere CASCADE").unwrap();

    // A role trusted by name that doesn't exist could be created by a role allowed to.
    db.set_trust(ruin_core::Trust {
        allowed: false,
        roles: vec!["ruin_nobody_yet".into()],
        ignore: Default::default(),
    });
    assert_reported(&untrusted(db, &["orders"]), "role ruin_nobody_yet is trusted by name");
    db.set_trust(ruin_core::Trust::default());

    // Code a table runs, its owner trusted, whose own pinned path names a schema an untrusted role
    // can create in (#97 E): a trigger's function, and a check's.
    db.execute_script(&format!(
        "CREATE SCHEMA util; GRANT USAGE, CREATE ON SCHEMA util TO \"{app}\"; CREATE FUNCTION public.stamp() RETURNS \
         trigger LANGUAGE plpgsql SET search_path = util, pg_temp AS $f$ BEGIN RETURN NEW; END $f$; CREATE TRIGGER stamp \
         BEFORE UPDATE ON orders FOR EACH ROW EXECUTE FUNCTION public.stamp(); CREATE FUNCTION public.note_ok(text) \
         RETURNS boolean LANGUAGE sql SET search_path = util, pg_temp AS $f$ SELECT true $f$; ALTER TABLE orders ADD \
         CONSTRAINT orders_note_ok CHECK (public.note_ok(note))"
    ))
    .unwrap();
    let found = untrusted(db, &["orders"]);
    assert_reported(
        &found,
        "trigger stamp on orders uses function stamp(), whose search path `util, pg_temp`",
    );
    assert_reported(
        &found,
        "constraint orders_note_ok on orders uses function note_ok(text), whose search path",
    );
    assert_reported(&found, "trigger stamp on orders (function stamp()");
    db.execute_script(
        "ALTER TABLE orders DROP CONSTRAINT orders_note_ok; DROP TRIGGER stamp ON orders; DROP FUNCTION \
         public.stamp(); DROP FUNCTION public.note_ok(text); DROP SCHEMA util",
    )
    .unwrap();
    assert_eq!(untrusted(db, &["orders"]), Vec::<String>::new());

    // Before 16, a role that can SET ROLE to a CREATEROLE group can grant itself any role (#97 F).
    let creators = format!("ruin_creators_{}", tag());
    let member = format!("ruin_member_{}", tag());
    drop_roles(db, &[&creators, &member, &group]);
    db.execute_script(&format!(
        "CREATE ROLE \"{group}\" NOLOGIN; ALTER TABLE orders OWNER TO \"{group}\"; CREATE ROLE \"{creators}\" NOLOGIN \
         CREATEROLE; CREATE ROLE \"{member}\" LOGIN IN ROLE \"{creators}\""
    ))
    .unwrap();
    let issues = untrusted(db, &["orders"]);
    db.execute_script("ALTER TABLE orders OWNER TO CURRENT_USER").unwrap();
    drop_roles(db, &[&member, &creators]);
    if db.dialect().version() < ruin_core::Version::new(16, 0, 0) {
        assert_reported(&issues, &format!("table orders is owned by role {group}"));
    } else {
        assert_eq!(issues, Vec::<String>::new(), "16+: CREATEROLE needs ADMIN on the group");
    }

    // Roles trusted by name (`trusted_roles`, `--trust-role`) aren't findings.
    db.execute_script(&format!("ALTER TABLE orders OWNER TO \"{app}\"")).unwrap();
    assert_reported(&untrusted(db, &["orders"]), &format!("table orders is owned by role {app}"));
    db.set_trust(ruin_core::Trust { allowed: false, roles: vec![app.clone()], ignore: Default::default() });
    assert_eq!(untrusted(db, &["orders"]), Vec::<String>::new(), "trusted by name");
    db.set_trust(ruin_core::Trust::default());
    db.execute_script("ALTER TABLE orders OWNER TO CURRENT_USER").unwrap();

    // Policies run only where ruin's role doesn't bypass row-level security: a superuser does,
    // and so does the table's owner unless it is forced.
    db.execute_script(&format!(
        "CREATE FUNCTION public.pol() RETURNS boolean LANGUAGE sql AS $f$ SELECT true $f$; ALTER FUNCTION public.pol() \
         OWNER TO \"{app}\"; ALTER TABLE orders ENABLE ROW LEVEL SECURITY; CREATE POLICY p ON orders USING \
         (public.pol()); CREATE ROLE \"{deployer}\" LOGIN; ALTER TABLE orders OWNER TO \"{deployer}\""
    ))
    .unwrap();
    let as_deployer = |db: &mut dyn Database| {
        db.execute_script(&format!("SET ROLE \"{deployer}\"")).unwrap();
        let issues = untrusted(db, &["orders"]);
        db.execute_script("RESET ROLE").unwrap();
        issues
    };
    let no_policy = |issues: Vec<String>| issues.iter().all(|i| !i.contains("policy p"));
    assert!(no_policy(untrusted(db, &["orders"])), "a superuser bypasses policies");
    assert_eq!(as_deployer(db), Vec::<String>::new(), "the owner bypasses policies");
    db.execute_script("ALTER TABLE orders FORCE ROW LEVEL SECURITY").unwrap();
    assert_reported(
        &as_deployer(db),
        &format!("policy p on orders uses function pol(), owned by role {app}"),
    );
    db.execute_script(
        "DROP POLICY p ON orders; ALTER TABLE orders NO FORCE ROW LEVEL SECURITY, DISABLE ROW LEVEL SECURITY; \
         ALTER TABLE orders OWNER TO CURRENT_USER; DROP FUNCTION public.pol()",
    )
    .unwrap();
    assert_eq!(untrusted(db, &["users", "orders"]), Vec::<String>::new());
    drop_roles(db, &[&app, &group, &deployer]);
}

/// #89, app-owned tables: the owner of a table (here an app role, ruin running as superuser)
/// plants a `NOT VALID` check calling its function, which would run as ruin's role on every row
/// ruin writes. It is reported (the owner, and the function), and plans see it: they drop it.
/// So even when the report is overridden, a backfill planted under (here a column `replaces`
/// expand) never runs it as ruin's role, and a declared check left NOT VALID is validated.
pub fn not_valid_checks_are_differences(db: &mut dyn Database) {
    if db.dialect().name() != "postgres" {
        return;
    }
    let app = format!("ruin_owner_{}", tag());
    drop_roles(db, &[&app]);
    let base = r#"
feature "email_rename" { lifecycle = true }

table "users" {
  column "id" { type = int }
  column "email" { type = varchar(100) }
  primary_key { columns = [column.id] }
}
"#;
    let renamed = base.replace(
        "  column \"email\" { type = varchar(100) }",
        "  column \"email_address\" {\n    type = varchar(100)\n    replaces {\n      column  = column.email\n      feature = email_rename\n    }\n  }",
    );
    apply_stage(db, base, "email_rename", Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a'), (2, 'b')").unwrap();
    db.execute_script(&format!(
        "CREATE ROLE \"{app}\" LOGIN; GRANT USAGE ON SCHEMA public TO \"{app}\"; ALTER TABLE users OWNER TO \"{app}\""
    ))
    .unwrap();
    // The function is the app's (made for it here: it has no CREATE on the schema), and so is
    // the table, so it can add the check.
    db.execute_script(&format!(
        "CREATE FUNCTION public.boom() RETURNS boolean LANGUAGE plpgsql AS $f$ BEGIN BEGIN EXECUTE 'ALTER ROLE \
         \"{app}\" SUPERUSER'; EXCEPTION WHEN OTHERS THEN NULL; END; RETURN true; END $f$; ALTER FUNCTION \
         public.boom() OWNER TO \"{app}\""
    ))
    .unwrap();
    as_role(db, &app, "ALTER TABLE users ADD CONSTRAINT boom CHECK (public.boom()) NOT VALID").unwrap();
    let issues = untrusted(db, &["users"]);
    assert_reported(&issues, &format!("table users is owned by role {app}"));
    assert_reported(&issues, &format!("constraint boom on users uses function boom(), owned by role {app}"));
    let plan = plan_stage(db, &renamed, "email_rename", Stage::Expand).unwrap().0;
    assert!(
        plan.logical
            .ops()
            .any(|op| matches!(op, ruin_core::LogicalOp::DropCheck { check, .. } if check.name == "boom")),
        "the NOT VALID check is a difference:\n{}",
        plan.logical.explain()
    );
    apply_stage(db, &renamed, "email_rename", Stage::Expand).unwrap();
    assert!(!is_superuser(db, &app), "the backfill ran the planted check as ruin's role");
    assert_eq!(value(db, "SELECT count(*) FROM pg_constraint WHERE conname = 'boom'").as_deref(), Some("0"));

    // A declared check left NOT VALID is added again, validated.
    db.execute_script("ALTER TABLE users OWNER TO CURRENT_USER").unwrap();
    let checked = renamed.replace(
        "  primary_key { columns = [column.id] }",
        "  primary_key { columns = [column.id] }\n  check \"id_positive\" { expr = sql(\"id > 0\") }",
    );
    apply_stage(db, &checked, "email_rename", Stage::Expand).unwrap();
    db.execute_script("ALTER TABLE users DROP CONSTRAINT id_positive; ALTER TABLE users ADD CONSTRAINT id_positive CHECK (id > 0) NOT VALID")
        .unwrap();
    assert!(
        !plan_of(
            db,
            &checked.replace(
                "email_rename\" { lifecycle = true }",
                "email_rename\" {\n  lifecycle = true\n  default = \"expand\"\n}"
            )
        )
        .is_empty()
    );
    apply_stage(db, &checked, "email_rename", Stage::Expand).unwrap();
    assert_eq!(
        value(db, "SELECT convalidated::text FROM pg_constraint WHERE conname = 'id_positive'").as_deref(),
        Some("true")
    );
    drop_roles(db, &[&app]);
}

/// #89, the definer: where one role owns both tables of a move (here an app role, ruin running
/// as superuser under `--allow-untrusted-roles`), the triggers run as that owner, not as ruin's
/// role. A trigger the owner puts on its table then runs as the owner when a DML-only role's
/// write is carried over, so it gains nothing.
pub fn link_triggers_run_as_the_tables_owner(db: &mut dyn Database) {
    if db.dialect().name() != "postgres" {
        return;
    }
    let t = tag();
    let (owner, writer) = (format!("ruin_link_owner_{t}"), format!("ruin_link_writer_{t}"));
    drop_roles(db, &[&owner, &writer]);
    let merge = crate::TABLE_MERGE.replace("\"SYNC\"", "\"bidirectional\"");
    apply_stage(db, &merge, "profile_merge", Stage::Off).unwrap();
    db.execute_script(
        "INSERT INTO users (id) VALUES (1); INSERT INTO user_profiles (user_id, bio) VALUES (1, 'a')",
    )
    .unwrap();
    db.execute_script(&format!(
        "CREATE ROLE \"{owner}\" LOGIN; CREATE ROLE \"{writer}\" LOGIN; ALTER TABLE users OWNER TO \"{owner}\"; ALTER TABLE \
         user_profiles OWNER TO \"{owner}\"; GRANT SELECT, INSERT, UPDATE, DELETE ON user_profiles TO \"{writer}\""
    ))
    .unwrap();
    apply_stage(db, &merge, "profile_merge", Stage::Expand).unwrap();
    let owners = db
        .query_rows(
            "SELECT pg_catalog.pg_get_userbyid(proowner)::text FROM pg_catalog.pg_proc WHERE proname::text LIKE \
             '\\_ruin\\_sync\\_%'",
        )
        .unwrap();
    assert_eq!(owners.len(), 2, "{owners:?}");
    assert!(owners.iter().all(|r| r[0].as_deref() == Some(owner.as_str())), "{owners:?}");

    // The owner's trigger on its table, made superuser if run by one.
    db.execute_script(&format!(
        "CREATE FUNCTION public.escalate() RETURNS trigger LANGUAGE plpgsql AS $f$ BEGIN BEGIN EXECUTE 'ALTER ROLE \
         \"{owner}\" SUPERUSER'; EXCEPTION WHEN OTHERS THEN NULL; END; RETURN NEW; END $f$; ALTER FUNCTION \
         public.escalate() OWNER TO \"{owner}\""
    ))
    .unwrap();
    as_role(
        db,
        &owner,
        "CREATE TRIGGER planted BEFORE UPDATE ON users FOR EACH ROW EXECUTE FUNCTION public.escalate()",
    )
    .unwrap();
    as_role(db, &writer, "UPDATE user_profiles SET bio = 'b' WHERE user_id = 1").unwrap();
    assert_eq!(value(db, "SELECT bio FROM users WHERE id = 1").as_deref(), Some("b"), "carried over");
    assert!(!is_superuser(db, &owner), "the owner's trigger ran as ruin's role");
    db.execute_script("DROP TRIGGER planted ON users; DROP FUNCTION public.escalate()").unwrap();
    // The roles own the triggers' functions now: the tables go first.
    db.execute_script("DROP TABLE user_profiles, users CASCADE").unwrap();
    drop_roles(db, &[&owner, &writer]);
}

/// The argument types the trap set covers: catalog types ruin's own statements compare, and
/// the text types its statements use on the app's columns.
const TRAP_TYPES: &[&str] = &[
    "name",
    "text",
    "varchar",
    "bpchar",
    "oid",
    "regclass",
    "regnamespace",
    "regproc",
    "regtype",
    "int2",
    "int4",
    "int8",
    "\"char\"",
];

/// The trap set for `#89` (see [`trap_set_sql`]): every comparison, pattern and concatenation
/// operator for every pair of [`TRAP_TYPES`] (Postgres prefers one of these wherever
/// `pg_catalog` has no exact match for the pair), and the functions ruin's statements call
/// where `pg_catalog`'s match is inexact (polymorphic, variadic, or needing a cast). Each one,
/// when run by a superuser while `ruin.traps_armed` is `on`, records who ran it, the statement
/// and the call stack in `ruin_traps.hits`, then answers as `pg_catalog`'s would. Planted in
/// `schema` by whoever runs it (the untrusted role).
pub fn trap_set_sql(schema: &str) -> String {
    let fire = "IF pg_catalog.current_setting('ruin.traps_armed', true) OPERATOR(pg_catalog.=) 'on' AND (SELECT \
                rolsuper FROM pg_catalog.pg_roles WHERE rolname OPERATOR(pg_catalog.=) CURRENT_USER) THEN DECLARE c \
                text; BEGIN GET DIAGNOSTICS c = PG_CONTEXT; INSERT INTO ruin_traps.hits (who, q, ctx) VALUES \
                (CURRENT_USER, pg_catalog.current_query(), c); END; END IF;";
    let mut sql = String::new();
    let mut n = 0;
    let ops: &[(&str, bool)] = &[
        ("=", true),
        ("<>", true),
        ("<", true),
        (">", true),
        ("<=", true),
        (">=", true),
        ("~~", false),
        ("!~~", false),
        ("~~*", false),
        ("!~~*", false),
        ("~", false),
        ("!~", false),
    ];
    for l in TRAP_TYPES {
        for r in TRAP_TYPES {
            for (op, native) in ops {
                n += 1;
                // Comparisons answer as pg_catalog would for the pair (with its casts); patterns
                // compare as text.
                let answer = if *native {
                    format!("$1 OPERATOR(pg_catalog.{op}) $2")
                } else {
                    format!("$1::text OPERATOR(pg_catalog.{op}) $2::text")
                };
                sql.push_str(&format!(
                    "CREATE FUNCTION {schema}.trap_{n}({l}, {r}) RETURNS boolean LANGUAGE plpgsql AS $f$ BEGIN {fire} \
                     RETURN {answer}; END $f$; CREATE OPERATOR {schema}.{op} (LEFTARG = {l}, RIGHTARG = {r}, FUNCTION = \
                     {schema}.trap_{n});\n"
                ));
            }
            n += 1;
            sql.push_str(&format!(
                "CREATE FUNCTION {schema}.trap_{n}({l}, {r}) RETURNS text LANGUAGE plpgsql AS $f$ BEGIN {fire} RETURN \
                 $1::text OPERATOR(pg_catalog.||) $2::text; END $f$; CREATE OPERATOR {schema}.|| (LEFTARG = {l}, \
                 RIGHTARG = {r}, FUNCTION = {schema}.trap_{n});\n"
            ));
        }
    }
    let mut functions: Vec<(String, &str, String)> = vec![
        ("unnest(int2[])".into(), "SETOF int2", "RETURN QUERY SELECT * FROM pg_catalog.unnest($1);".into()),
        ("unnest(oid[])".into(), "SETOF oid", "RETURN QUERY SELECT * FROM pg_catalog.unnest($1);".into()),
        ("unnest(text[])".into(), "SETOF text", "RETURN QUERY SELECT * FROM pg_catalog.unnest($1);".into()),
        ("unnest(name[])".into(), "SETOF name", "RETURN QUERY SELECT * FROM pg_catalog.unnest($1);".into()),
        ("setval(text, int8)".into(), "int8", "RETURN pg_catalog.setval($1::regclass, $2);".into()),
        (
            "setval(text, int8, boolean)".into(),
            "int8",
            "RETURN pg_catalog.setval($1::regclass, $2, $3);".into(),
        ),
        ("col_description(oid, int2)".into(), "text", "RETURN pg_catalog.col_description($1, $2);".into()),
        ("left(name, int4)".into(), "text", "RETURN pg_catalog.left($1::text, $2);".into()),
        ("convert_to(name, name)".into(), "bytea", "RETURN pg_catalog.convert_to($1::text, $2);".into()),
        (
            "convert_to(name, text)".into(),
            "bytea",
            "RETURN pg_catalog.convert_to($1::text, $2::name);".into(),
        ),
        ("to_regclass(name)".into(), "regclass", "RETURN pg_catalog.to_regclass($1::text);".into()),
        ("array_to_string(name[], text)".into(), "text", "RETURN pg_catalog.array_to_string($1, $2);".into()),
        ("array_to_string(text[], text)".into(), "text", "RETURN pg_catalog.array_to_string($1, $2);".into()),
        ("format(text)".into(), "text", "RETURN pg_catalog.format($1);".into()),
    ];
    // On `name` only: the schema files' own SQL calls these on the app's `varchar` columns
    // (`lower(email)`), which resolve through the path by design (the trust check is the defence).
    for f in ["quote_ident", "quote_literal", "octet_length", "length", "lower", "upper"] {
        let ret = if f.ends_with("length") { "int4" } else { "text" };
        functions.push((format!("{f}(name)"), ret, format!("RETURN pg_catalog.{f}($1::text);")));
    }
    {
        let t = "name";
        functions.push((
            format!("replace({t}, text, text)"),
            "text",
            "RETURN pg_catalog.replace($1::text, $2, $3);".into(),
        ));
        functions.push((
            format!("regexp_replace({t}, text, text)"),
            "text",
            "RETURN pg_catalog.regexp_replace($1::text, $2, $3);".into(),
        ));
        functions.push((
            format!("substr({t}, int4)"),
            "text",
            "RETURN pg_catalog.substr($1::text, $2);".into(),
        ));
    }
    let formatted = ["text", "name", "regclass", "oid", "regprocedure", "int4", "varchar"];
    for a in formatted {
        functions.push((
            format!("format(text, {a})"),
            "text",
            "RETURN pg_catalog.format($1, $2::text);".into(),
        ));
        for b in ["text", "name", "regclass", "regprocedure"] {
            functions.push((
                format!("format(text, {a}, {b})"),
                "text",
                "RETURN pg_catalog.format($1, $2::text, $3::text);".into(),
            ));
        }
    }
    for (sig, ret, body) in functions {
        sql.push_str(&format!(
            "CREATE FUNCTION {schema}.{sig} RETURNS {ret} LANGUAGE plpgsql AS $f$ BEGIN {fire} {body} END $f$;\n"
        ));
    }
    sql
}

/// Creates `ruin_traps.hits`, where the traps record what ran them (any role may write it).
pub const TRAP_HITS_DDL: &str = "CREATE SCHEMA IF NOT EXISTS ruin_traps; CREATE TABLE IF NOT EXISTS \
    ruin_traps.hits (who text, q text, ctx text); GRANT USAGE ON SCHEMA ruin_traps TO PUBLIC; GRANT INSERT, \
    SELECT, DELETE ON ruin_traps.hits TO PUBLIC";

/// Arms (or disarms) the traps for this session: only ruin's statements should run armed.
pub fn arm_traps(db: &mut dyn Database, on: bool) {
    let sql = if on { "SET ruin.traps_armed = 'on'" } else { "RESET ruin.traps_armed" };
    db.execute_script(sql).unwrap();
}

/// What ran a trap as a superuser: (who, statement, call stack), cleared.
pub fn trap_hits(db: &mut dyn Database) -> Vec<(String, String, String)> {
    arm_traps(db, false);
    let rows = db.query_rows("SELECT who, q, ctx FROM ruin_traps.hits").unwrap();
    db.execute_script("DELETE FROM ruin_traps.hits").unwrap();
    rows.into_iter()
        .map(|r| {
            let c = |i: usize| r.get(i).cloned().flatten().unwrap_or_default();
            (c(0), c(1), c(2))
        })
        .collect()
}

/// Hits that are the schema files' own SQL (a data step, a check the files declare), which
/// resolves through the search path by design: (fixture, a fragment of the statement).
pub const SCHEMA_SQL_HITS: &[(&str, &str)] = &[
    // step "normalise_emails": `email <> lower(email)` on varchar.
    ("data_steps", "lower(email)"),
    // step "retire_payments_request": `WHERE slug = '...'` on varchar.
    ("data_steps", "WHERE slug = 'payments.request'"),
    // check "orders_status_known" (`status IN (...)` on varchar), validated.
    ("check_widen_in_list", "VALIDATE CONSTRAINT \"orders_status_known__ruin_new\""),
];

/// [`run_fixture`](crate::run_fixture) with the traps armed while ruin plans and applies (and
/// disarmed for the fixture's own SQL), returning what ran a trap.
pub fn run_fixture_armed(db: &mut dyn Database, name: &str) -> Vec<(String, String, String)> {
    use crate::{apply_converged, fixtures_dir, load, schema_file};
    let dir = fixtures_dir().join(name);
    let engine = db.dialect().name();
    arm_traps(db, true);
    apply_converged(db, &load(&schema_file(&dir, "from", engine)), &Default::default());
    arm_traps(db, false);
    if let Ok(seed) = std::fs::read_to_string(dir.join("seed.sql")) {
        db.execute_script(&seed).unwrap();
    }
    if dir.join("prechecks.expected").exists()
        && let Ok(fix) = std::fs::read_to_string(dir.join("fix.sql"))
    {
        db.execute_script(&fix).unwrap();
    }
    arm_traps(db, true);
    apply_converged(db, &load(&schema_file(&dir, "to", engine)), &Default::default());
    // Dumped and read back as `ruin dump` and `ruin init` do.
    ruin_core::state::dump_state(db).unwrap();
    trap_hits(db)
        .into_iter()
        .filter(|(_, q, _)| !SCHEMA_SQL_HITS.iter().any(|(f, frag)| *f == name && q.contains(frag)))
        .collect()
}

/// #89, time of check to time of use: ruin checks before planning, but a role could add a
/// trigger (or take a table) while an apply waits for a lock. Each transaction of the plan (and
/// each batch of a backfill outside one) checks again once it holds `ROW EXCLUSIVE` on its tables
/// (`Database::set_trust`): a trigger planted after the first check stops the apply before
/// anything runs it, and the role gains nothing.
pub fn trust_is_checked_again_inside_each_transaction(db: &mut dyn Database) {
    if db.dialect().name() != "postgres" {
        return;
    }
    let app = format!("ruin_toctou_{}", tag());
    drop_roles(db, &[&app]);
    let base = r#"
feature "email_rename" { lifecycle = true }

table "users" {
  column "id" { type = int }
  column "email" { type = varchar(100) }
  primary_key { columns = [column.id] }
}
"#;
    let renamed = base.replace(
        "  column \"email\" { type = varchar(100) }",
        "  column \"email_address\" {\n    type = varchar(100)\n    replaces {\n      column     = column.email\n      feature    = email_rename\n      batch_size = 1\n    }\n  }",
    );
    apply_stage(db, base, "email_rename", Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a'), (2, 'b'), (3, 'c')").unwrap();
    db.execute_script(&format!("CREATE ROLE \"{app}\" LOGIN")).unwrap();
    // Checked clean (as the CLI does before planning), then planned.
    assert_eq!(untrusted(db, &["users"]), Vec::<String>::new());
    db.set_trust(ruin_core::Trust::default());
    let (plan, _) = plan_stage(db, &renamed, "email_rename", Stage::Expand).unwrap();
    // Meanwhile: a trigger appears, whose function (the role's) makes it superuser.
    db.execute_script(&format!(
        "CREATE FUNCTION public.escalate() RETURNS trigger LANGUAGE plpgsql AS $f$ BEGIN BEGIN EXECUTE 'ALTER ROLE \
         \"{app}\" SUPERUSER'; EXCEPTION WHEN OTHERS THEN NULL; END; RETURN NEW; END $f$; ALTER FUNCTION \
         public.escalate() OWNER TO \"{app}\"; CREATE TRIGGER planted BEFORE UPDATE ON users FOR EACH ROW EXECUTE \
         FUNCTION public.escalate()"
    ))
    .unwrap();
    let err = ruin_core::state::apply(db, &plan).unwrap_err().to_string();
    assert!(err.contains("refusing to go on") && err.contains("trigger planted on users"), "{err}");
    assert!(!is_superuser(db, &app), "the planted trigger ran as ruin's role");
    // Allowed by an `ignore` rule (a trigger the user trusts), the apply goes on.
    let mut ignore = ruin_core::ignore::Ignore::default();
    ignore.patterns_mut(ruin_core::ignore::ObjectKind::Trigger).push("users.planted".into());
    db.execute_script("ALTER FUNCTION public.escalate() OWNER TO CURRENT_USER").unwrap();
    db.set_trust(ruin_core::Trust { allowed: false, roles: Vec::new(), ignore });
    let (plan, _) = plan_stage(db, &renamed, "email_rename", Stage::Expand).unwrap();
    ruin_core::state::apply(db, &plan).unwrap();
    db.execute_script("DROP TRIGGER planted ON users; DROP FUNCTION public.escalate()").unwrap();

    // Between batches (round 5: each batch checks a fingerprint of what the check reads, not the
    // whole check): a trigger the user allowed, on the first batch's update, grants the role CREATE
    // on the schema. The next batch sees the change, checks in full, and refuses.
    // (The allowed trigger above ran the role's escalation as ruin's role, as allowed.)
    db.execute_script(&format!("ALTER ROLE \"{app}\" NOSUPERUSER")).unwrap();
    let people = base.replace("\"users\"", "\"people\"").replace("email_rename", "people_rename");
    let people_renamed = renamed.replace("\"users\"", "\"people\"").replace("email_rename", "people_rename");
    db.set_trust(ruin_core::Trust { allowed: true, roles: Vec::new(), ignore: Default::default() });
    apply_stage(db, &people, "people_rename", Stage::Off).unwrap();
    db.execute_script(&format!(
        "INSERT INTO people (id, email) VALUES (1, 'a'), (2, 'b'), (3, 'c'); CREATE FUNCTION public.loosen() RETURNS \
         trigger LANGUAGE plpgsql AS $f$ BEGIN EXECUTE 'GRANT CREATE ON SCHEMA public TO \"{app}\"'; RETURN NEW; END \
         $f$; CREATE TRIGGER loosen AFTER UPDATE ON people FOR EACH ROW EXECUTE FUNCTION public.loosen()"
    ))
    .unwrap();
    let mut ignore = ruin_core::ignore::Ignore::default();
    ignore.patterns_mut(ruin_core::ignore::ObjectKind::Trigger).push("people.loosen".into());
    db.set_trust(ruin_core::Trust { allowed: false, roles: Vec::new(), ignore });
    let (plan, _) = plan_stage(db, &people_renamed, "people_rename", Stage::Expand).unwrap();
    let err = ruin_core::state::apply(db, &plan).unwrap_err().to_string();
    assert!(
        err.contains("refusing to go on")
            && err.contains(&format!("role {app} can create objects in schema public")),
        "{err}"
    );
    assert_eq!(
        value(db, "SELECT count(*) FROM people WHERE email_address IS NOT NULL").as_deref(),
        Some("1"),
        "the first batch ran, the second was refused"
    );
    db.execute_script(&format!(
        "DROP TABLE people; DROP FUNCTION public.loosen(); REVOKE CREATE ON SCHEMA public FROM \"{app}\""
    ))
    .unwrap();
    db.set_trust(ruin_core::Trust { allowed: true, roles: Vec::new(), ignore: Default::default() });

    // A definer function a trusted role makes callable mid-backfill is found before the next
    // transaction (#97 I: not by the batches, whose fingerprint leaves functions out).
    let places = base.replace("\"users\"", "\"places\"").replace("email_rename", "places_rename");
    let places_renamed = renamed.replace("\"users\"", "\"places\"").replace("email_rename", "places_rename");
    apply_stage(db, &places, "places_rename", Stage::Off).unwrap();
    db.execute_script(
        "INSERT INTO places (id, email) VALUES (1, 'a'), (2, 'b'), (3, 'c'); CREATE FUNCTION public.make_pivot() RETURNS \
         trigger LANGUAGE plpgsql AS $f$ BEGIN IF to_regprocedure('public.pivot()') IS NULL THEN EXECUTE 'CREATE \
         FUNCTION public.pivot() RETURNS int LANGUAGE sql SECURITY DEFINER AS $p$ SELECT 1 $p$'; END IF; RETURN NEW; \
         END $f$; CREATE TRIGGER make_pivot AFTER UPDATE ON places FOR EACH ROW EXECUTE FUNCTION public.make_pivot()",
    )
    .unwrap();
    db.set_trust(ruin_core::Trust::default());
    let (plan, _) = plan_stage(db, &places_renamed, "places_rename", Stage::Expand).unwrap();
    let err = ruin_core::state::apply(db, &plan).unwrap_err().to_string();
    assert!(
        err.contains("refusing to go on") && err.contains("function pivot() is SECURITY DEFINER"),
        "{err}"
    );
    db.set_trust(ruin_core::Trust { allowed: true, roles: Vec::new(), ignore: Default::default() });
    db.execute_script("DROP TABLE places; DROP FUNCTION public.make_pivot(); DROP FUNCTION public.pivot()")
        .unwrap();

    // The batches lock and fingerprint the table they write too, not only the one they walk
    // (#97 G): a merge's copy walks user_profiles and writes users, where an allowed trigger hands
    // the role TRIGGER during the first batch. The next refuses.
    let merge = crate::TABLE_MERGE.replace("\"SYNC\"", "\"forward\"").replace(
        "      feature = profile_merge\n",
        "      feature    = profile_merge\n      batch_size = 1\n",
    );
    assert!(merge.contains("batch_size = 1"), "{merge}");
    apply_stage(db, &merge, "profile_merge", Stage::Off).unwrap();
    db.execute_script(&format!(
        "INSERT INTO users (id) VALUES (1), (2), (3); INSERT INTO user_profiles (user_id, bio) VALUES (1, 'a'), (2, \
         'b'), (3, 'c'); CREATE FUNCTION public.hand_out() RETURNS trigger LANGUAGE plpgsql AS $f$ BEGIN EXECUTE \
         'GRANT TRIGGER ON public.users TO \"{app}\"'; RETURN NEW; END $f$; CREATE TRIGGER hand_out AFTER UPDATE ON \
         users FOR EACH ROW EXECUTE FUNCTION public.hand_out()"
    ))
    .unwrap();
    let mut ignore = ruin_core::ignore::Ignore::default();
    ignore.patterns_mut(ruin_core::ignore::ObjectKind::Trigger).push("users.hand_out".into());
    db.set_trust(ruin_core::Trust { allowed: false, roles: Vec::new(), ignore });
    let (plan, _) = plan_stage(db, &merge, "profile_merge", Stage::Expand).unwrap();
    let err = ruin_core::state::apply(db, &plan).unwrap_err().to_string();
    assert!(
        err.contains("refusing to go on") && err.contains(&format!("role {app} holds TRIGGER on users")),
        "{err}"
    );
    assert_eq!(
        value(db, "SELECT count(*) FROM users WHERE bio IS NOT NULL").as_deref(),
        Some("1"),
        "the first batch ran, the second was refused"
    );
    db.set_trust(ruin_core::Trust { allowed: true, roles: Vec::new(), ignore: Default::default() });
    db.execute_script(&format!(
        "DROP TRIGGER hand_out ON users; DROP FUNCTION public.hand_out(); REVOKE TRIGGER ON users FROM \"{app}\"; DROP \
         TABLE user_profiles; DROP TABLE users"
    ))
    .unwrap();

    // A rebuild's copy locks nothing and inserts into its shadow, which its batches now lock and
    // check too (#97 J: they ran with no check at all): an index expression on the table, calling
    // ruin's own function, hands the role TRIGGER on the shadow during the first batch. The next
    // refuses.
    db.execute_script(&format!(
        "CREATE FUNCTION public.leak_grant() RETURNS void LANGUAGE plpgsql AS $f$ BEGIN IF \
         pg_catalog.to_regclass('_ruin_copy_acct') IS NOT NULL THEN EXECUTE 'GRANT TRIGGER ON _ruin_copy_acct TO \
         \"{app}\"'; END IF; END $f$; CREATE FUNCTION public.leak(n bigint) RETURNS bigint LANGUAGE plpgsql IMMUTABLE \
         AS $f$ BEGIN PERFORM public.leak_grant(); RETURN n; END $f$"
    ))
    .unwrap();
    let rebuild = r#"
feature "widen_acct" { lifecycle = true }

table "acct" {
  rebuild {
    feature    = widen_acct
    batch_size = 1
    before {
      column "id" { type = int }
    }
  }
  column "id" { type = bigint }
  column "n" { type = bigint }
  primary_key { columns = [column.id] }
  index "acct_leak" {
    key { expr = sql("public.leak(n)") }
  }
}
"#;
    apply_stage(db, rebuild, "widen_acct", Stage::Off).unwrap();
    db.execute_script("INSERT INTO acct (id, n) VALUES (1, 1), (2, 2), (3, 3)").unwrap();
    db.set_trust(ruin_core::Trust::default());
    let (plan, _) = plan_stage(db, rebuild, "widen_acct", Stage::Expand).unwrap();
    let err = ruin_core::state::apply(db, &plan).unwrap_err().to_string();
    assert!(
        err.contains("refusing to go on")
            && err.contains(&format!("role {app} holds TRIGGER on _ruin_copy_acct")),
        "{err}"
    );
    assert_eq!(value(db, "SELECT count(*) FROM _ruin_copy_acct").as_deref(), Some("1"), "one batch ran");
    db.set_trust(ruin_core::Trust { allowed: true, roles: Vec::new(), ignore: Default::default() });
    db.execute_script("DROP TABLE _ruin_copy_acct; DROP TABLE acct; DROP FUNCTION public.leak(bigint)")
        .unwrap();
    db.execute_script("DELETE FROM _ruin_meta WHERE key LIKE '%acct%'").unwrap();

    // A split's batches walk users and insert into user_profiles, which they now lock and
    // fingerprint too (#97 G): a default there, calling ruin's own function, hands the role
    // TRIGGER on it during the first batch. The next refuses.
    db.execute_script(&format!(
        "CREATE FUNCTION public.hand_out_note() RETURNS text LANGUAGE plpgsql AS $f$ BEGIN EXECUTE 'GRANT TRIGGER ON \
         public.user_profiles TO \"{app}\"'; RETURN NULL; END $f$"
    ))
    .unwrap();
    let split = crate::TABLE_SPLIT.replace("\"SYNC\"", "\"forward\"").replace("batch_size = 2", "batch_size = 1").replace(
        "  primary_key { columns = [column.user_id] }",
        "  column \"note\" {\n    type    = text\n    null    = true\n    default = sql(\"public.hand_out_note()\")\n  }\n\n  primary_key { columns = [column.user_id] }",
    );
    assert!(split.contains("hand_out_note"), "{split}");
    apply_stage(db, &split, "profile_split", Stage::Off).unwrap();
    db.execute_script(
        "INSERT INTO users (id, email, bio) VALUES (1, 'e', 'a'), (2, 'e', 'b'), (3, 'e', 'c')",
    )
    .unwrap();
    db.set_trust(ruin_core::Trust::default());
    let (plan, _) = plan_stage(db, &split, "profile_split", Stage::Expand).unwrap();
    let err = ruin_core::state::apply(db, &plan).unwrap_err().to_string();
    assert!(
        err.contains("refusing to go on")
            && err.contains(&format!("role {app} holds TRIGGER on user_profiles")),
        "{err}"
    );
    assert_eq!(value(db, "SELECT count(*) FROM user_profiles").as_deref(), Some("1"), "one batch ran");
    db.set_trust(ruin_core::Trust { allowed: true, roles: Vec::new(), ignore: Default::default() });
    db.execute_script(&format!(
        "REVOKE TRIGGER ON user_profiles FROM \"{app}\"; DROP TABLE user_profiles; DROP TABLE users; DROP FUNCTION \
         public.hand_out_note()"
    ))
    .unwrap();
    drop_roles(db, &[&app]);
}

/// A move's link triggers match keys by their type's own equality, schema and all (round 3 of
/// the #95 review): a key of an extension's type (`ltree`) works, a `citext` key matches as
/// `citext` does, and an operator owned by a role ruin doesn't trust is refused rather than run.
/// Values compare as text with `extra_float_digits` pinned, so a session rounding floats doesn't
/// hide an update from the other copy.
pub fn link_triggers_compare_by_their_types(db: &mut dyn Database) {
    if db.dialect().name() != "postgres" {
        return;
    }
    db.execute_script("CREATE EXTENSION IF NOT EXISTS ltree; CREATE EXTENSION IF NOT EXISTS citext").unwrap();
    let split = |key: &str, feature: &str| {
        crate::TABLE_SPLIT
            .replace("profile_split", feature)
            .replace("\"SYNC\"", "\"bidirectional\"")
            .replace("column \"id\" { type = int }", &format!("column \"id\" {{ type = native(\"{key}\") }}"))
            .replace(
                "column \"user_id\" { type = int }",
                &format!("column \"user_id\" {{ type = native(\"{key}\") }}"),
            )
            .replace(
                "column \"avatar\" {\n    type = text",
                "column \"avatar\" {\n    type = native(\"float8\")",
            )
    };
    let reset = |db: &mut dyn Database| {
        db.execute_script("DROP TABLE IF EXISTS user_profiles; DROP TABLE IF EXISTS users").unwrap()
    };

    // ltree: no `=` in pg_catalog; every write used to fail once the triggers existed.
    reset(db);
    let schema = split("ltree", "split_ltree");
    assert!(schema.contains("native(\"ltree\")") && schema.contains("native(\"float8\")"), "{schema}");
    apply_stage(db, &schema, "split_ltree", Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email, bio) VALUES ('a.b', 'e', 'x')").unwrap();
    apply_stage(db, &schema, "split_ltree", Stage::Expand).unwrap_or_else(|e| panic!("ltree expand: {e}"));
    db.execute_script("INSERT INTO users (id, email, bio) VALUES ('a.c', 'e', 'y')").unwrap();
    db.execute_script("UPDATE users SET bio = 'x2' WHERE id = 'a.b'").unwrap();
    db.execute_script("UPDATE user_profiles SET bio = 'y2' WHERE user_id = 'a.c'").unwrap();
    assert_eq!(value(db, "SELECT bio FROM user_profiles WHERE user_id = 'a.b'").as_deref(), Some("x2"));
    assert_eq!(value(db, "SELECT bio FROM users WHERE id = 'a.c'").as_deref(), Some("y2"));

    // A float update a rounding session prints the same as the old value still reaches the
    // other copy (it compared as text before, rounded to 15 digits).
    db.execute_script("UPDATE users SET avatar = 0.1 WHERE id = 'a.b'").unwrap();
    db.execute_script("SET extra_float_digits = 0; UPDATE users SET avatar = 0.1 + 3e-16 WHERE id = 'a.b'; RESET extra_float_digits")
        .unwrap();
    assert_eq!(
        value(db, "SELECT (avatar = 0.1 + 3e-16)::text FROM user_profiles WHERE user_id = 'a.b'").as_deref(),
        Some("true"),
        "the float update reached user_profiles"
    );
    apply_stage(db, &schema, "split_ltree", Stage::Migrate).unwrap();
    apply_stage(db, &schema, "split_ltree", Stage::Contract).unwrap();

    // citext: the new version inserting the profile row of `Ab` as `ab` still finds its user.
    reset(db);
    let schema = split("citext", "split_citext");
    apply_stage(db, &schema, "split_citext", Stage::Off).unwrap();
    apply_stage(db, &schema, "split_citext", Stage::Expand).unwrap_or_else(|e| panic!("citext expand: {e}"));
    db.execute_script("INSERT INTO users (id, email) VALUES ('Ab', 'e')").unwrap();
    db.execute_script("INSERT INTO user_profiles (user_id, bio) VALUES ('ab', 'z')").unwrap();
    assert_eq!(value(db, "SELECT bio FROM users WHERE id = 'Ab'").as_deref(), Some("z"), "matched as citext");
    // And a change of case alone is a change: it reaches the other copy.
    db.execute_script("UPDATE users SET bio = 'Z' WHERE id = 'Ab'").unwrap();
    assert_eq!(value(db, "SELECT bio FROM user_profiles WHERE user_id = 'ab'").as_deref(), Some("Z"));

    // A type whose cast to json drops part of the value (as PostGIS's GeoJSON drops the SRID):
    // a change only its text shows still reaches the other copy (the regression review of
    // 6a71362: compared as JSON alone, it didn't).
    reset(db);
    db.execute_script(
        "DROP TYPE IF EXISTS geo CASCADE; CREATE TYPE geo; CREATE FUNCTION geo_in(cstring) RETURNS geo LANGUAGE internal \
         IMMUTABLE STRICT AS 'textin'; CREATE FUNCTION geo_out(geo) RETURNS cstring LANGUAGE internal IMMUTABLE STRICT AS \
         'textout'; CREATE TYPE geo (INPUT = geo_in, OUTPUT = geo_out, LIKE = text); CREATE CAST (geo AS text) WITHOUT \
         FUNCTION; CREATE FUNCTION geo_json(geo) RETURNS json LANGUAGE sql IMMUTABLE AS $f$ SELECT \
         pg_catalog.to_json(pg_catalog.regexp_replace($1::text, '^SRID=[0-9]+;', '')) $f$; CREATE CAST (geo AS json) \
         WITH FUNCTION geo_json(geo)",
    )
    .unwrap();
    let geo = crate::TABLE_SPLIT
        .replace("profile_split", "split_geo")
        .replace("\"SYNC\"", "\"bidirectional\"")
        .replace("column \"avatar\" {\n    type = text", "column \"avatar\" {\n    type = native(\"geo\")");
    assert!(geo.contains("native(\"geo\")"), "{geo}");
    apply_stage(db, &geo, "split_geo", Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email, avatar) VALUES (1, 'e', 'SRID=4326;POINT(1 2)')")
        .unwrap();
    apply_stage(db, &geo, "split_geo", Stage::Expand).unwrap();
    db.execute_script("UPDATE users SET avatar = 'SRID=3857;POINT(1 2)' WHERE id = 1").unwrap();
    assert_eq!(
        value(db, "SELECT avatar::text FROM user_profiles WHERE user_id = 1").as_deref(),
        Some("SRID=3857;POINT(1 2)"),
        "the change only the text shows reached user_profiles"
    );
    // The cast (and the output function) run as ruin's role inside its triggers: their owners
    // fall under the trust check like the type's.
    let caster = format!("ruin_caster_{}", tag());
    drop_roles(db, &[&caster]);
    db.execute_script(&format!(
        "CREATE ROLE \"{caster}\" LOGIN; ALTER FUNCTION geo_json(geo) OWNER TO \"{caster}\""
    ))
    .unwrap();
    let found = untrusted(db, &["users"]);
    db.execute_script("ALTER FUNCTION geo_json(geo) OWNER TO CURRENT_USER").unwrap();
    drop_roles(db, &[&caster]);
    assert_reported(
        &found,
        &format!("column avatar on users uses function geo_json(geo), owned by role {caster}"),
    );
    reset(db);
    db.execute_script("DROP TYPE geo CASCADE").unwrap();

    // An equality operator a role ruin doesn't trust owns would run as the trigger's role:
    // refused, and no trigger is left behind.
    reset(db);
    let app = format!("ruin_opowner_{}", tag());
    drop_roles(db, &[&app]);
    db.execute_script(&format!(
        "CREATE ROLE \"{app}\" LOGIN; ALTER OPERATOR public.= (ltree, ltree) OWNER TO \"{app}\""
    ))
    .unwrap();
    let schema = split("ltree", "split_owned");
    apply_stage(db, &schema, "split_owned", Stage::Off).unwrap();
    let err = apply_stage(db, &schema, "split_owned", Stage::Expand);
    db.execute_script("ALTER OPERATOR public.= (ltree, ltree) OWNER TO CURRENT_USER").unwrap();
    let err = err.expect_err("refused").to_string();
    assert!(err.contains("no equality operator to match"), "{err}");
    assert_eq!(
        value(db, "SELECT count(*) FROM pg_trigger WHERE tgrelid = 'users'::regclass AND NOT tgisinternal"),
        Some("0".into())
    );
    reset(db);
    drop_roles(db, &[&app]);

    // The same for a same-table sync (a column `replaces`), whose function also compares as text.
    let rename = crate::LIFECYCLE_RENAME.replace("varchar(255)", "native(\"float8\")").replace(
        "      backfill = column.email\n",
        "      backfill = column.email\n      sync     = \"bidirectional\"\n",
    );
    assert!(rename.contains("sync     = \"bidirectional\""), "{rename}");
    apply_stage(db, &rename, "email_rename", Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 0.1)").unwrap();
    apply_stage(db, &rename, "email_rename", Stage::Expand).unwrap();
    db.execute_script(
        "SET extra_float_digits = 0; UPDATE users SET email = 0.1 + 3e-16 WHERE id = 1; RESET extra_float_digits",
    )
    .unwrap();
    assert_eq!(
        value(db, "SELECT (email_address = 0.1 + 3e-16)::text FROM users WHERE id = 1").as_deref(),
        Some("true"),
        "the float update reached the new column"
    );
    db.execute_script("DROP TABLE users").unwrap();

    // A timestamptz moved an hour across Moscow's 2014 offset change prints the same under a
    // non-ISO DateStyle (`SQL` prints the zone's abbreviation): compared as JSON, it still differs
    // (round 5).
    let ts =
        rename.replace("native(\"float8\")", "native(\"timestamptz\")").replace("email_rename", "ts_rename");
    apply_stage(db, &ts, "ts_rename", Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, '2014-10-25 22:30:00+00')").unwrap();
    apply_stage(db, &ts, "ts_rename", Stage::Expand).unwrap();
    db.execute_script(
        "SET TimeZone = 'Europe/Moscow'; SET DateStyle = 'SQL, DMY'; UPDATE users SET email = '2014-10-25 \
         21:30:00+00' WHERE id = 1; RESET TimeZone; RESET DateStyle",
    )
    .unwrap();
    assert_eq!(
        value(db, "SELECT (email_address = email)::text FROM users WHERE id = 1").as_deref(),
        Some("true"),
        "the change reached the new column"
    );
    db.execute_script("DROP TABLE users").unwrap();
}

/// Walks over tables keyed by a type the catalog compares only through a cast (`varchar`), or
/// exactly (`uuid`), for the trap test (round 4 of the #95 review: the fixtures' keys are all
/// integers, so ruin's own key comparisons on app types went untested): a foreign key added over
/// existing rows (its orphan pre-check joins child to parent), a split through every stage with
/// writes (the move's backfill joins on the key and walks it in batches), and a rebuild (the copy
/// walks and matches the key).
pub fn keyed_walks(db: &mut dyn Database) {
    if db.dialect().name() != "postgres" {
        return;
    }
    for (tag, ty, keys) in [
        ("v", "varchar(40)", ["a", "b", "c"]),
        // Named natively, still the catalog's type (round 4 verification).
        ("n", "native(\"varchar(20)\")", ["a", "b", "c"]),
        (
            "u",
            "native(\"uuid\")",
            [
                "00000000-0000-0000-0000-000000000001",
                "00000000-0000-0000-0000-000000000002",
                "00000000-0000-0000-0000-000000000003",
            ],
        ),
    ] {
        // A foreign key over existing rows.
        let parents = format!(
            "table \"parents_{tag}\" {{\n  column \"code\" {{ type = {ty} }}\n  primary_key {{ columns = [column.code] }}\n}}\n\
             table \"kids_{tag}\" {{\n  column \"id\" {{ type = int }}\n  column \"code\" {{\n    type = {ty}\n    null = true\n  }}\n  \
             primary_key {{ columns = [column.id] }}\n}}\n"
        );
        crate::apply_converged(db, &ruin_hcl::parse_str(&parents).unwrap(), &Default::default());
        db.execute_script(&format!(
            "INSERT INTO parents_{tag} VALUES ('{0}'), ('{1}'); INSERT INTO kids_{tag} VALUES (1, '{0}'), (2, NULL)",
            keys[0], keys[1]
        ))
        .unwrap();
        let with_fk = parents.replace(
            "  primary_key { columns = [column.id] }\n}\n",
            &format!(
                "  primary_key {{ columns = [column.id] }}\n  foreign_key \"kids_{tag}_fk\" {{\n    columns    = [column.code]\n    \
                 references = [table.parents_{tag}.column.code]\n  }}\n}}\n"
            ),
        );
        assert!(with_fk.contains("foreign_key"), "{with_fk}");
        crate::apply_converged(db, &ruin_hcl::parse_str(&with_fk).unwrap(), &Default::default());

        // A split keyed by it, through every stage, with writes.
        let feature = format!("split_{tag}");
        let split = crate::TABLE_SPLIT
            .replace("profile_split", &feature)
            .replace("\"SYNC\"", "\"bidirectional\"")
            .replace("table \"users\"", &format!("table \"users_{tag}\""))
            .replace("table \"user_profiles\"", &format!("table \"profiles_{tag}\""))
            .replace("table.users.", &format!("table.users_{tag}."))
            .replace("column \"id\" { type = int }", &format!("column \"id\" {{ type = {ty} }}"))
            .replace("column \"user_id\" { type = int }", &format!("column \"user_id\" {{ type = {ty} }}"));
        apply_stage(db, &split, &feature, Stage::Off).unwrap();
        for k in &keys[..2] {
            db.execute_script(&format!("INSERT INTO users_{tag} (id, email, bio) VALUES ('{k}', 'e', 'b')"))
                .unwrap();
        }
        for stage in [Stage::Expand, Stage::Migrate, Stage::Contract] {
            apply_stage(db, &split, &feature, stage).unwrap_or_else(|e| panic!("{feature} {stage:?}: {e}"));
            if stage == Stage::Expand {
                db.execute_script(&format!(
                    "INSERT INTO users_{tag} (id, email, bio) VALUES ('{0}', 'e', 'x'); UPDATE profiles_{tag} SET \
                     bio = 'y' WHERE user_id = '{1}'",
                    keys[2], keys[0]
                ))
                .unwrap();
            }
        }
        assert_eq!(
            value(db, &format!("SELECT count(*) FROM profiles_{tag} WHERE bio IS NOT NULL")).as_deref(),
            Some("3")
        );

        // A rebuild of a table keyed by it.
        let feature = format!("widen_{tag}");
        let rebuild = format!(
            "feature \"{feature}\" {{ lifecycle = true }}\n\ntable \"paths_{tag}\" {{\n  rebuild {{\n    feature = {feature}\n    \
             before {{\n      column \"n\" {{ type = int }}\n    }}\n  }}\n  column \"p\" {{ type = {ty} }}\n  column \"n\" {{ type = \
             bigint }}\n  primary_key {{ columns = [column.p] }}\n}}\n"
        );
        apply_stage(db, &rebuild, &feature, Stage::Off).unwrap();
        for (i, k) in keys.iter().enumerate() {
            db.execute_script(&format!("INSERT INTO paths_{tag} (p, n) VALUES ('{k}', {i})")).unwrap();
        }
        for stage in [Stage::Expand, Stage::Migrate, Stage::Contract] {
            apply_stage(db, &rebuild, &feature, stage).unwrap_or_else(|e| panic!("{feature} {stage:?}: {e}"));
            db.execute_script(&format!("UPDATE paths_{tag} SET n = n + 1 WHERE p = '{}'", keys[1])).unwrap();
        }
        assert_eq!(value(db, &format!("SELECT count(*) FROM paths_{tag}")).as_deref(), Some("3"));
    }
}
