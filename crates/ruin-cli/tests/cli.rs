//! End-to-end tests of the `ruin` binary against SQLite projects in temporary directories.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A fresh project directory with `ruin.toml` and `schema/s.hcl`.
fn project(name: &str, toml: &str, schema: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ruin-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("schema")).unwrap();
    std::fs::write(dir.join("ruin.toml"), toml).unwrap();
    std::fs::write(dir.join("schema/s.hcl"), schema).unwrap();
    dir
}

fn ruin(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ruin")).args(args).current_dir(dir).output().unwrap()
}

/// Runs `ruin`, requires success, and returns stdout.
fn ok(dir: &Path, args: &[&str]) -> String {
    let out = ruin(dir, args);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "ruin {args:?} failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

fn sqlite_toml(stage: &str) -> String {
    format!(
        "[env.dev]\nurl = \"sqlite://dev.db\"\nschema = \"schema\"\n[env.dev.features]\nf = \"{stage}\"\n"
    )
}

#[test]
fn finish_deletes_views_until_the_feature() {
    let dir = project(
        "finish-view",
        &sqlite_toml("contract"),
        r#"feature "f" { lifecycle = true }
table "t" {
  column "id" { type = int }
  primary_key { columns = [column.id] }
}
view "old_v" {
  sql   = "SELECT id FROM t"
  until = f
}
"#,
    );
    let out = ok(&dir, &["feature", "finish", "f", "--yes"]);
    assert!(out.contains("removes 1 old element(s)"), "{out}");
    let schema = std::fs::read_to_string(dir.join("schema/s.hcl")).unwrap();
    assert!(!schema.contains("old_v") && !schema.contains("feature"), "{schema}");
}

const CARRIED: &str = r#"feature "f" { lifecycle = true }
table "users" {
  column "id" { type = int }
  column "email_address" {
    type = varchar(255)
    replaces {
      column  = column.email
      feature = f
    }
  }
  primary_key { columns = [column.id] }
  # Uniqueness of addresses.
  unique "users_email_key" { columns = [column.email] }
  check "email_has_at" { expr = sql("email LIKE '%@%'") }
}
table "invites" {
  column "id" { type = int }
  column "user_email" { type = varchar(255) }
  primary_key { columns = [column.id] }
  foreign_key "invites_user_fk" {
    columns    = [column.user_email]
    references = [table.users.column.email]
    on_delete  = cascade
  }
}
"#;

#[test]
fn finish_writes_out_carried_constraints_and_moved_foreign_keys() {
    let dir = project("finish-carried", &sqlite_toml("off"), CARRIED);
    ok(&dir, &["apply", "--auto-approve"]);
    // The carried names are shown when they are created, at expand.
    let out = ok(&dir, &["-F", "f=expand", "plan"]);
    assert!(out.contains("users (f): unique users_email_key -> users_email_address_key"), "{out}");
    assert!(out.contains("users (f): check email_has_at -> "), "{out}");
    for _ in 0..3 {
        ok(&dir, &["feature", "advance", "f", "--auto-approve", "--allow-destructive=f"]);
    }
    let out = ok(&dir, &["validate"]);
    assert!(!out.contains("Warning"), "constraints are carried, not lost: {out}");

    let out = ok(&dir, &["feature", "finish", "f", "--yes"]);
    assert!(out.contains("writes out 2 carried constraint(s), moves 1 foreign key(s)"), "{out}");
    let schema = std::fs::read_to_string(dir.join("schema/s.hcl")).unwrap();
    assert!(!schema.contains("users_email_key") && !schema.contains("\"email_has_at\""), "{schema}");
    assert!(!schema.contains("replaces") && !schema.contains("feature"), "{schema}");
    assert!(
        schema
            .contains("  unique \"users_email_address_key\" {\n    columns = [column.email_address]\n  }\n"),
        "{schema}"
    );
    assert!(schema.contains("expr = sql(\"email_address LIKE '%@%'\")"), "{schema}");
    assert!(
        schema.contains("references = [table.users.column.email_address]\n    on_delete  = cascade"),
        "{schema}"
    );
    // The file is in its final form: nothing left to change in the database.
    let out = ok(&dir, &["plan"]);
    assert!(out.contains("No changes"), "{out}\n{schema}");
}

/// A table renamed through a lifecycle feature, with a view naming it `main.users` (SQLite's
/// schema): `feature finish` rewrites it to the new name, so the files plan clean afterwards.
#[test]
fn finish_rewrites_schema_qualified_views_of_a_renamed_table() {
    let schema = r#"feature "f" { lifecycle = true }
table "accounts" {
  replaces {
    table   = table.users
    feature = f
  }
  column "id" { type = int }
  column "email" { type = text }
  primary_key { columns = [column.id] }
}
view "emails" {
  sql = "SELECT u.id, u.email FROM main.users u"
}
"#;
    let dir = project("finish-qualified", &sqlite_toml("off"), schema);
    ok(&dir, &["apply", "--auto-approve"]);
    for _ in 0..3 {
        ok(&dir, &["feature", "advance", "f", "--auto-approve", "--allow-destructive=f"]);
    }
    ok(&dir, &["feature", "finish", "f", "--yes"]);
    let schema = std::fs::read_to_string(dir.join("schema/s.hcl")).unwrap();
    assert!(!schema.contains("main.users") && !schema.contains("replaces"), "{schema}");
    assert!(schema.contains("main.accounts"), "{schema}");
    let out = ok(&dir, &["plan"]);
    assert!(out.contains("No changes"), "{out}\n{schema}");
}

#[test]
fn carry_constraints_false_warns_and_finish_removes_them() {
    let schema = CARRIED.replace("feature = f\n", "feature = f\n      carry_constraints = false\n");
    let dir = project("finish-uncarried", &sqlite_toml("contract"), &schema);
    // Constraints on the old column with no counterpart on the new one vanish at contract.
    let out = ok(&dir, &["validate"]);
    assert!(out.contains("Warning: table users: unique users_email_key on column email"), "{out}");
    assert!(out.contains("foreign_key invites_user_fk references users.email"), "{out}");
    ok(&dir, &["feature", "finish", "f", "--yes"]);
    let schema = std::fs::read_to_string(dir.join("schema/s.hcl")).unwrap();
    assert!(!schema.contains("users_email_key") && !schema.contains("email_has_at"), "{schema}");
    assert!(!schema.contains("invites_user_fk"), "dropped at contract, so gone from the file: {schema}");
    ok(&dir, &["validate"]);
}

#[test]
fn stage_moves_without_ddl_are_recorded() {
    let dir = project(
        "record-stage",
        &sqlite_toml("off"),
        r#"feature "f" { lifecycle = true }
table "t" {
  column "id" { type = int }
  column "nick" {
    type = text
    null = false
    tighten {
      feature = f
      fill    = "x"
    }
  }
  primary_key { columns = [column.id] }
}
"#,
    );
    ok(&dir, &["apply", "--auto-approve"]);
    ok(&dir, &["-F", "f=expand", "apply", "--auto-approve"]);
    // Rolling back needs no DDL (the column stays nullable until contract), but must be recorded.
    let out = ok(&dir, &["-F", "f=off", "apply", "--auto-approve"]);
    assert!(out.contains("Recorded f = off"), "{out}");
    assert!(out.contains("rolled back from expand"), "{out}");
    let out = ok(&dir, &["features", "--live"]);
    assert!(out.contains("f        lifecycle  off"), "{out}");
    assert!(!out.contains("db:"), "{out}");

    // A tighten has no pair whose writes a rollback could lose: back from migrate too.
    ok(&dir, &["-F", "f=expand", "apply", "--auto-approve"]);
    ok(&dir, &["-F", "f=migrate", "apply", "--auto-approve"]);
    let out = ok(&dir, &["-F", "f=expand", "apply", "--auto-approve"]);
    assert!(out.contains("Recorded f = expand"), "{out}");
    assert!(out.contains("rolled back from migrate"), "{out}");
    // Never back from contract.
    ok(&dir, &["-F", "f=migrate", "apply", "--auto-approve"]);
    ok(&dir, &["-F", "f=contract", "apply", "--auto-approve"]);
    let out = ruin(&dir, &["-F", "f=migrate", "plan"]);
    assert!(stderr(&out).contains("cannot move backwards from contract to migrate"), "{}", stderr(&out));
    assert!(stderr(&out).contains("pass --allow-backward to force it"), "{}", stderr(&out));
    // --allow-backward permits it; --allow-skip still does, with a deprecation warning.
    let deprecated = "--allow-skip permitting a backward stage move is deprecated";
    let out = ok(&dir, &["-F", "f=migrate", "plan", "--allow-backward"]);
    assert!(!out.contains(deprecated), "{out}");
    let out = ok(&dir, &["-F", "f=migrate", "plan", "--allow-skip"]);
    assert!(out.contains(deprecated), "{out}");
    // Once per apply.
    let out = ok(&dir, &["-F", "f=migrate", "apply", "--auto-approve", "--allow-skip"]);
    assert_eq!(out.matches(deprecated).count(), 1, "{out}");
    // --allow-backward is not a forward skip.
    ok(&dir, &["-F", "f=off", "apply", "--auto-approve"]);
    let out = ruin(&dir, &["-F", "f=contract", "plan", "--allow-backward"]);
    assert!(stderr(&out).contains("cannot move from off to contract"), "{}", stderr(&out));
}

/// A split into a table that already exists is refused on leaving off, with no flag to lift it
/// (#54), and `features --live` says why the database stays behind.
#[test]
fn splits_into_existing_tables_are_refused() {
    let dir = project(
        "split-existing",
        &sqlite_toml("off"),
        r#"feature "f" { lifecycle = true }
table "users" {
  column "id" { type = int }
  column "bio" { type = text }
  primary_key { columns = [column.id] }
}
table "profiles" {
  column "user_id" { type = int }
  column "avatar" { type = text }
  primary_key { columns = [column.user_id] }
  foreign_key "profiles_user_fk" {
    columns    = [column.user_id]
    references = [table.users.column.id]
    on_delete  = cascade
  }
}
"#,
    );
    ok(&dir, &["apply", "--auto-approve"]);
    let schema = std::fs::read_to_string(dir.join("schema/s.hcl"))
        .unwrap()
        .replace("  column \"bio\" { type = text }\n", "");
    let schema = schema.replace(
        "  column \"avatar\" { type = text }\n",
        "  column \"avatar\" { type = text }\n  column \"bio\" {\n    type = text\n    replaces {\n      column  = table.users.column.bio\n      feature = f\n      sync    = \"forward\"\n    }\n  }\n",
    );
    std::fs::write(dir.join("schema/s.hcl"), schema).unwrap();
    // Declared at off, it plans nothing.
    ok(&dir, &["apply", "--auto-approve"]);
    for extra in [&[][..], &["--allow-skip", "--allow-backward"][..]] {
        let args = [&["-F", "f=expand", "apply", "--auto-approve"][..], extra].concat();
        let out = ruin(&dir, &args);
        assert!(!out.status.success());
        let err = stderr(&out);
        assert!(err.contains("into profiles, which already exists"), "{err}");
        assert!(err.contains("Move the columns into a new table instead"), "{err}");
    }
    std::fs::write(dir.join("ruin.toml"), sqlite_toml("expand")).unwrap();
    let out = ok(&dir, &["features", "--live"]);
    assert!(out.contains("(db at off: apply refused: it splits columns into an existing table)"), "{out}");
}

#[test]
fn features_that_cannot_reach_contract_are_not_expanded() {
    let dir = project(
        "unreachable-contract",
        &sqlite_toml("off"),
        r#"feature "f" { lifecycle = true }
table "t" {
  column "id" { type = int }
  column "old" {
    type  = text
    until = f
  }
  primary_key { columns = [column.id] }
}
view "v" { sql = "SELECT id, old FROM t" }
"#,
    );
    ok(&dir, &["apply", "--auto-approve"]);
    for args in [&["-F", "f=expand", "plan"][..], &["-F", "f=expand", "apply", "--auto-approve"]] {
        let out = ruin(&dir, args);
        assert!(!out.status.success(), "{args:?}");
        let err = stderr(&out);
        assert!(err.contains("feature f cannot reach contract: "), "{err}");
        assert!(err.contains("Expanding it would start a migration that can't finish"), "{err}");
    }
}

#[test]
fn features_past_off_that_cannot_reach_contract_get_a_warning() {
    let schema = r#"feature "f" { lifecycle = true }
table "t" {
  column "id" { type = int }
  column "old" {
    type  = text
    until = f
  }
  primary_key { columns = [column.id] }
}
"#;
    let dir = project("unreachable-contract-warn", &sqlite_toml("expand"), schema);
    ok(&dir, &["apply", "--auto-approve"]);
    // A view reading the column is added while f is at expand.
    let broken = format!("{schema}view \"v\" {{ sql = \"SELECT id, old FROM t\" }}\n");
    std::fs::write(dir.join("schema/s.hcl"), broken).unwrap();
    let out = ok(&dir, &["plan"]);
    assert!(
        out.contains("Warning: feature f cannot reach contract until the schema is fixed: view v"),
        "{out}"
    );
}

#[test]
fn features_that_reach_contract_only_in_order_are_not_refused() {
    let toml = "[env.dev]\nurl = \"sqlite://dev.db\"\nschema = \"schema\"\n[env.dev.features]\na = \"off\"\nb = \"off\"\n";
    let dir = project(
        "contract-in-order",
        toml,
        r#"feature "a" { lifecycle = true }
feature "b" { lifecycle = true }
table "t" {
  column "id" { type = int }
  column "old" {
    type  = text
    until = a
  }
  primary_key { columns = [column.id] }
}
view "v" {
  sql   = "SELECT id, old FROM t"
  until = b
}
"#,
    );
    ok(&dir, &["apply", "--auto-approve"]);
    let out = ok(&dir, &["-F", "a=expand", "-F", "b=expand", "plan"]);
    assert!(out.contains("Warning: feature a reaches contract only once b reach(es) contract too"), "{out}");
    let out = ok(&dir, &["-F", "a=expand", "-F", "b=expand", "validate"]);
    assert!(out.contains("Note: feature a reaches contract only once b"), "{out}");
}

#[test]
fn features_live_waits_for_databases_and_lists_undeclared_ones() {
    let dir = project(
        "features-live",
        &sqlite_toml("migrate"),
        r#"feature "f" { lifecycle = true }
feature "old" { lifecycle = true }
table "t" {
  column "id" { type = int }
  column "b" {
    type = int
    replaces {
      column  = column.a
      feature = f
    }
  }
  primary_key { columns = [column.id] }
}
"#,
    );
    ok(&dir, &["-F", "f=off", "apply", "--auto-approve"]);
    ok(&dir, &["-F", "f=expand", "-F", "old=expand", "apply", "--auto-approve"]);
    ok(&dir, &["-F", "old=expand", "apply", "--auto-approve"]);
    let schema = std::fs::read_to_string(dir.join("schema/s.hcl")).unwrap();
    std::fs::write(dir.join("schema/s.hcl"), schema.replace("feature \"old\" { lifecycle = true }\n", ""))
        .unwrap();
    std::fs::write(dir.join("ruin.toml"), sqlite_toml("contract")).unwrap();

    let out = ok(&dir, &["features", "--live"]);
    assert!(
        out.contains("contract (db at migrate: apply pending)") && !out.contains("ready to finish"),
        "{out}"
    );
    assert!(out.contains("old is recorded in a database (dev: expand)"), "{out}");
    let out = ruin(&dir, &["feature", "finish", "f", "--yes", "--check-db"]);
    assert!(!out.status.success());

    // Deferring contract's drops does not record contract while the old column remains.
    let out = ok(&dir, &["apply", "--auto-approve", "--apply-non-destructive"]);
    assert!(out.contains("stays recorded at migrate"), "{out}");
    let out = ok(&dir, &["features", "--live"]);
    assert!(out.contains("contract (db at migrate: apply pending)"), "{out}");
    ok(&dir, &["apply", "--auto-approve", "--allow-destructive"]);
    let out = ok(&dir, &["features", "--live"]);
    assert!(out.contains("ready to finish"), "{out}");
}

/// Runs `ruin` with `input` on stdin.
fn ruin_with_input(dir: &Path, args: &[&str], input: &str) -> Output {
    use std::io::Write as _;
    let mut child = Command::new(env!("CARGO_BIN_EXE_ruin"))
        .args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    child.wait_with_output().unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn read(path: PathBuf) -> String {
    std::fs::read_to_string(path).unwrap()
}

const RENAME: &str = r#"feature "er" { lifecycle = true }
table "users" {
  column "id" { type = int }
  column "legacy" { type = text }
  column "email_address" {
    type = varchar(255)
    null = false
    replaces {
      column  = column.email
      feature = er
    }
  }
  primary_key { columns = [column.id] }
}
"#;

/// ruin.toml with comments and no features table yet, to check edits keep the rest as written.
const COMMENTED_TOML: &str = "# Environments, in promotion order.\n[env.dev]\nurl    = \"sqlite://dev.db\" # local\nschema = \"schema\"\n\n[env.prod]\nurl = \"sqlite://prod.db\"\n";

#[test]
fn feature_advance_writes_the_stage_and_applies_it() {
    let dir = project("advance", COMMENTED_TOML, RENAME);
    ok(&dir, &["apply", "--auto-approve"]);

    let out = ok(&dir, &["feature", "advance", "er", "--auto-approve"]);
    assert!(out.contains("dev's database is at off; advancing to expand"), "{out}");
    assert!(out.contains("Apply complete!"), "{out}");
    let toml = read(dir.join("ruin.toml"));
    assert!(
        toml.starts_with(
            "# Environments, in promotion order.\n[env.dev]\nurl    = \"sqlite://dev.db\" # local\n"
        ),
        "{toml}"
    );
    assert!(toml.contains("[env.dev.features]\ner = \"expand\""), "{toml}");
    assert!(!toml.contains("[env.prod.features]"), "{toml}");
    // The plan shows the stage as applied, and suggests the next command.
    let out = ok(&dir, &["plan"]);
    assert!(out.contains("No changes"), "{out}");
    assert!(out.contains("`ruin feature advance er`"), "{out}");

    ok(&dir, &["feature", "advance", "er", "--auto-approve"]);
    let out = ok(&dir, &["plan"]);
    assert!(out.contains("`ruin feature advance er --allow-destructive=er`"), "{out}");

    // Contract deletes data: refused without approval, with a hint at the scoped flag, and the
    // stage in ruin.toml put back.
    let out = ruin(&dir, &["feature", "advance", "er", "--auto-approve"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("`ruin feature advance er --allow-destructive=er`"), "{err}");
    assert!(read(dir.join("ruin.toml")).contains("er = \"migrate\""));

    // The unrelated `legacy` column is kept, so er's approval covers the whole plan.
    let out = ok(&dir, &["feature", "advance", "er", "--auto-approve", "--allow-destructive=er"]);
    assert!(out.contains("Apply complete!"), "{out}");
    assert!(read(dir.join("ruin.toml")).contains("er = \"contract\""));
    assert!(ok(&dir, &["plan"]).contains("No changes"));

    let out = ruin(&dir, &["feature", "advance", "er"]);
    assert!(stderr(&out).contains("already at contract"), "{}", stderr(&out));
}

#[test]
fn feature_set_restores_ruin_toml_when_the_apply_fails_or_is_refused() {
    let dir = project("set-restore", COMMENTED_TOML, RENAME);
    ok(&dir, &["apply", "--auto-approve"]);

    // Skipping a stage fails: ruin.toml is left exactly as it was.
    let out = ruin(&dir, &["feature", "set", "er", "migrate", "--auto-approve"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("cannot move from off to migrate"), "{}", stderr(&out));
    assert_eq!(read(dir.join("ruin.toml")), COMMENTED_TOML);

    // No terminal to confirm on: refused straight away (no hang), and ruin.toml restored, even
    // with an answer waiting on stdin.
    let out = ruin_with_input(&dir, &["feature", "set", "er", "expand"], "yes\n");
    assert!(!out.status.success());
    assert!(stderr(&out).contains("stdin is not a terminal") && stderr(&out).contains("--auto-approve"));
    assert_eq!(read(dir.join("ruin.toml")), COMMENTED_TOML);

    // Approved: written and applied; another environment with -e.
    let out = ruin(&dir, &["feature", "set", "er", "expand", "--auto-approve"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(read(dir.join("ruin.toml")).contains("er = \"expand\""));
    let out = ok(&dir, &["-e", "prod", "feature", "set", "er", "expand", "--auto-approve"]);
    assert!(out.contains("Set er = \"expand\" in [env.prod.features]"), "{out}");

    // A bidirectional pair may roll back from migrate; dropping the new column still needs
    // approval, and ruin.toml is restored without it.
    ok(&dir, &["feature", "set", "er", "migrate", "--auto-approve"]);
    let out = ruin(&dir, &["feature", "set", "er", "off", "--auto-approve"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("--allow-destructive"), "{}", stderr(&out));
    assert!(read(dir.join("ruin.toml")).contains("er = \"migrate\""));
    let out = ok(&dir, &["feature", "set", "er", "off", "--auto-approve", "--allow-destructive=er"]);
    assert!(out.contains("rolled back from migrate"), "{out}");
    assert!(read(dir.join("ruin.toml")).contains("er = \"off\""));

    let out = ruin(&dir, &["feature", "set", "er", "later", "--auto-approve"]);
    assert!(stderr(&out).contains("unknown stage `later`"), "{}", stderr(&out));
    let out = ruin(&dir, &["feature", "set", "nope", "expand"]);
    assert!(stderr(&out).contains("unknown feature `nope`"), "{}", stderr(&out));
}

#[test]
fn allow_destructive_can_be_scoped_to_a_feature() {
    let dir = project("scoped-destructive", &sqlite_toml("off").replace("f = ", "er = "), RENAME);
    ok(&dir, &["apply", "--auto-approve"]);
    for stage in ["expand", "migrate"] {
        ok(&dir, &["-F", &format!("er={stage}"), "apply", "--auto-approve"]);
    }
    // Contract drops er's old column; the same plan also drops `legacy`, which no feature owns.
    std::fs::write(dir.join("schema/s.hcl"), RENAME.replace("  column \"legacy\" { type = text }\n", ""))
        .unwrap();
    std::fs::write(dir.join("ruin.toml"), sqlite_toml("contract").replace("f = ", "er = ")).unwrap();

    let out = ruin(&dir, &["apply", "--auto-approve", "--allow-destructive=er"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("approves only changes belonging to er"), "{err}");
    assert!(err.contains("drops column users.legacy"), "{err}");
    assert!(!err.contains("drops column users.email"), "er's own drop is approved: {err}");

    let out = ruin(&dir, &["apply", "--auto-approve", "--allow-destructive=typo"]);
    assert!(stderr(&out).contains("no lifecycle feature `typo`"), "{}", stderr(&out));

    let out = ruin(&dir, &["apply", "--auto-approve"]);
    let err = stderr(&out);
    assert!(err.contains("drops column users.email  [er]"), "{err}");
    assert!(err.contains("The ones marked [er] can be approved on their own"), "{err}");

    // Repeated or comma-separated names; bare approves everything.
    let out = ruin(&dir, &["apply", "--auto-approve", "--allow-destructive=er,er", "--allow-destructive=er"]);
    assert!(!out.status.success());
    ok(&dir, &["apply", "--auto-approve", "--allow-destructive"]);
    assert!(ok(&dir, &["plan"]).contains("No changes"));
}

const PLAIN_TOML: &str = "[env.dev]\nurl = \"sqlite://dev.db\"\nschema = \"schema\"\n";

const ONE_TABLE: &str = r#"table "t" {
  column "id" {
    type = int
  }
  primary_key {
    columns = [column.id]
  }
}
"#;

#[test]
fn plan_on_a_new_project_plans_from_empty_without_creating_the_file() {
    let dir = project("new-project", PLAIN_TOML, ONE_TABLE);
    let out = ok(&dir, &["plan"]);
    assert!(out.contains("database file dev.db does not exist yet; `ruin apply` will create it"), "{out}");
    assert!(out.contains("create table t"), "{out}");
    assert!(!dir.join("dev.db").exists(), "plan created the database file");

    // Commands that read the database still refuse a missing file.
    let out = ruin(&dir, &["dump"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("database file not found"));

    // A plan saved from nothing applies, creating the file.
    ok(&dir, &["plan", "--out", "plan.json"]);
    assert!(!dir.join("dev.db").exists());
    ok(&dir, &["apply", "plan.json"]);
    assert!(dir.join("dev.db").exists());
    let out = ok(&dir, &["plan"]);
    assert!(out.contains("No changes") && !out.contains("does not exist yet"), "{out}");
}

#[test]
fn detailed_exitcode_reports_changes() {
    let dir = project("exitcode", PLAIN_TOML, ONE_TABLE);
    let code = |args: &[&str]| ruin(&dir, args).status.code();
    assert_eq!(code(&["plan", "--detailed-exitcode"]), Some(2));
    ok(&dir, &["apply", "--auto-approve"]);
    assert_eq!(code(&["plan", "--detailed-exitcode"]), Some(0));
    std::fs::write(
        dir.join("schema/s.hcl"),
        ONE_TABLE.replace("type = int", "type = int\n  }\n  column \"x\" {\n    type = text"),
    )
    .unwrap();
    let out = ruin(&dir, &["plan", "--detailed-exitcode"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stdout).contains("add column t.x"));
    std::fs::write(dir.join("schema/s.hcl"), "table {").unwrap();
    assert_eq!(code(&["plan", "--detailed-exitcode"]), Some(1));
    // `drift` is gone: `plan --detailed-exitcode` replaces it.
    assert_eq!(code(&["drift"]), Some(2), "clap's usage error");
}

#[test]
fn an_empty_schema_does_not_drop_everything() {
    let dir = project("empty-schema", PLAIN_TOML, ONE_TABLE);
    ok(&dir, &["apply", "--auto-approve"]);
    std::fs::write(dir.join("schema/s.hcl"), "# nothing here yet\n").unwrap();
    for cmd in [&["plan"][..], &["apply", "--auto-approve", "--allow-destructive"]] {
        let out = ruin(&dir, cmd);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{cmd:?}");
        assert!(err.contains("describe no tables, views or enums, but the database (dev) has t"), "{err}");
        assert!(err.contains("--allow-empty-schema"), "{err}");
    }
    let out = ok(&dir, &["plan", "--allow-empty-schema"]);
    assert!(out.contains("drop table t"), "{out}");
    // Ignored tables don't count.
    std::fs::write(dir.join("schema/s.hcl"), "ignore {\n  tables = [\"t\"]\n}\n").unwrap();
    let out = ok(&dir, &["plan"]);
    assert!(out.contains("No changes"), "{out}");
}

/// Tables that reference each other apply to an empty database, read back as what was declared,
/// and their dump builds the same database again from nothing.
#[test]
fn foreign_key_cycles_apply_from_empty_and_dump_back() {
    let schema = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/foreign_key_cycle/to.hcl"),
    )
    .unwrap();
    let dir = project("fk-cycle", PLAIN_TOML, &schema);
    let out = ok(&dir, &["apply", "--auto-approve"]);
    assert!(out.contains("create table accounts") && out.contains("create table users"), "{out}");
    let out = ok(&dir, &["plan"]);
    assert!(out.contains("No changes"), "{out}");
    let out = ok(&dir, &["dump", "--check"]);
    assert!(out.contains("No changes. The dump plans clean"), "{out}");

    let dumped = ok(&dir, &["dump"]);
    assert!(dumped.contains("foreign_key \"accounts_owner_fk\""), "{dumped}");
    let again = project("fk-cycle-again", PLAIN_TOML, &dumped);
    ok(&again, &["apply", "--auto-approve"]);
    let out = ok(&again, &["plan", "-e", "dev"]);
    assert!(out.contains("No changes"), "{out}");
    std::fs::write(dir.join("schema/s.hcl"), &dumped).unwrap();
    assert_eq!(ruin(&dir, &["plan", "--detailed-exitcode"]).status.code(), Some(0));
}

#[test]
fn dump_check_plans_the_dump_against_its_database() {
    let dir = project("dump-check", PLAIN_TOML, ONE_TABLE);
    ok(&dir, &["apply", "--auto-approve"]);
    let db = rusqlite::Connection::open(dir.join("dev.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE kv (k TEXT PRIMARY KEY) WITHOUT ROWID;
         CREATE TABLE u (id INTEGER PRIMARY KEY, w TEXT);
         CREATE INDEX u_live ON u (w) WHERE w IS NOT NULL;",
    )
    .unwrap();
    drop(db);

    let out = ruin(&dir, &["plan"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("table kv is a WITHOUT ROWID table") && !err.contains("u_live"), "{err}");

    let out = ruin(&dir, &["dump", "--check"]);
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stdout}\n{stderr}");
    assert!(stdout.contains("No changes. The dump plans clean"), "{stdout}");
    assert!(stderr.contains("1 object(s) ruin can't represent are left unmanaged"), "{stderr}");
    assert!(stderr.contains("table kv is a WITHOUT ROWID table"), "{stderr}");

    // The plain dump goes to stdout, the summary to stderr. The partial index is modelled.
    let out = ruin(&dir, &["dump"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("ignore {") && !stdout.contains("left unmanaged, in the"), "{stdout}");
    assert!(stdout.contains("where   = sql(\"w IS NOT NULL\")"), "{stdout}");
    std::fs::write(dir.join("schema/s.hcl"), stdout.as_bytes()).unwrap();
    assert_eq!(ruin(&dir, &["plan", "--detailed-exitcode"]).status.code(), Some(0));
}

#[test]
fn config_urls_read_environment_variables() {
    let dir = project(
        "url-env",
        "[env.dev]\nurl = \"sqlite://${RUIN_TEST_DB}\"\nschema = \"schema\"\n",
        "table \"t\" {\n  column \"id\" { type = int }\n  primary_key { columns = [column.id] }\n}\n",
    );
    let with_var = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ruin"))
            .args(args)
            .current_dir(&dir)
            .env("RUIN_TEST_DB", "from-env.db")
            .output()
            .unwrap()
    };
    let out = with_var(&["apply", "--auto-approve"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(dir.join("from-env.db").exists());
    let out = with_var(&["features", "--live"]);
    assert!(out.status.success(), "{}", stderr(&out));

    // Unset: the error names the env and the variable.
    let out = Command::new(env!("CARGO_BIN_EXE_ruin"))
        .args(["plan"])
        .current_dir(&dir)
        .env_remove("RUIN_TEST_DB")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("[env.dev] url") && err.contains("RUIN_TEST_DB is not set"), "{err}");
    // validate needs no secrets: the scheme is literal here.
    let out = Command::new(env!("CARGO_BIN_EXE_ruin"))
        .args(["validate"])
        .current_dir(&dir)
        .env_remove("RUIN_TEST_DB")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
}

/// A URL that is all `${VAR}` hides the engine where the variable isn't set (CI, a laptop
/// without secrets): `dialect` on the environment, or `--dialect`, says which rules to check.
#[test]
fn validate_takes_the_engine_from_config_or_flag_when_the_url_hides_it() {
    let schema =
        "table \"t\" {\n  column \"id\" { type = int }\n  primary_key { columns = [column.id] }\n}\n";
    let run = |dir: &std::path::Path, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ruin"))
            .args(args)
            .current_dir(dir)
            .env_remove("RUIN_HIDDEN_URL")
            .output()
            .unwrap()
    };
    let hidden = "[env.dev]\nurl = \"${RUIN_HIDDEN_URL}\"\nschema = \"schema\"\n";
    let dir = project("validate-hidden", hidden, schema);
    let out = run(&dir, &["validate"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(text.contains("engine rules skipped") && text.contains("--dialect"), "{text}");
    let text = String::from_utf8_lossy(&run(&dir, &["validate", "--dialect", "sqlite"]).stdout).to_string();
    assert!(text.contains("Schema is valid for sqlite"), "{text}");

    let configured = format!("{hidden}dialect = \"sqlite\"\n");
    let dir = project("validate-configured", &configured, schema);
    let text = String::from_utf8_lossy(&run(&dir, &["validate"]).stdout).to_string();
    assert!(text.contains("Schema is valid for sqlite"), "{text}");

    // A URL that says the engine must agree with `dialect`.
    let clash = "[env.dev]\nurl = \"sqlite://dev.db\"\nschema = \"schema\"\ndialect = \"postgres\"\n";
    let dir = project("validate-clash", clash, schema);
    let out = run(&dir, &["validate"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("dialect is postgres but its url is a sqlite url"), "{}", stderr(&out));
}

#[test]
fn apply_without_a_terminal_refuses_instead_of_waiting() {
    let dir = project(
        "no-tty",
        "[env.dev]\nurl = \"sqlite://dev.db\"\nschema = \"schema\"\n",
        "table \"t\" {\n  column \"id\" { type = int }\n  primary_key { columns = [column.id] }\n}\n",
    );
    // stdin is an open pipe nobody writes to: this used to block forever.
    let child = Command::new(env!("CARGO_BIN_EXE_ruin"))
        .args(["apply"])
        .current_dir(&dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success());
    assert!(stderr(&out).contains("--auto-approve"), "{}", stderr(&out));
    assert!(String::from_utf8_lossy(&out.stdout).contains("create table"), "plan is still shown");
}

#[test]
fn feature_plan_only_shows_the_move_without_applying_it() {
    let dir = project("plan-only", COMMENTED_TOML, RENAME);
    ok(&dir, &["apply", "--auto-approve"]);

    // Expand: the plan is shown, nothing applied, ruin.toml untouched, and no terminal needed.
    let out = ruin_with_input(&dir, &["feature", "advance", "er", "--plan-only"], "");
    assert!(out.status.success(), "{}", stderr(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("advancing to expand") && stdout.contains("email_address"), "{stdout}");
    assert!(stdout.contains("Plan only: nothing applied"), "{stdout}");
    assert_eq!(read(dir.join("ruin.toml")), COMMENTED_TOML);
    let again = ok(&dir, &["feature", "advance", "er", "--plan-only"]);
    assert!(again.contains("dev's database is at off"), "nothing recorded: {again}");

    // Contract: names the approval the apply would need instead of refusing.
    ok(&dir, &["feature", "advance", "er", "--auto-approve"]);
    ok(&dir, &["feature", "advance", "er", "--auto-approve"]);
    let out = ok(&dir, &["feature", "advance", "er", "--plan-only"]);
    assert!(out.contains("To apply:") && out.contains("--allow-destructive=er"), "{out}");
    let again = ok(&dir, &["feature", "advance", "er", "--plan-only"]);
    assert!(again.contains("dev's database is at migrate"), "nothing applied: {again}");

    // --plan-only and --auto-approve contradict each other.
    let out = ruin(&dir, &["feature", "advance", "er", "--plan-only", "--auto-approve"]);
    assert!(!out.status.success());
}

#[test]
fn plans_say_where_the_stage_comes_from() {
    let schema = r#"feature "f" { lifecycle = true }
table "t" {
  column "id" { type = int }
  column "b" {
    type = int
    replaces {
      column  = column.a
      feature = f
    }
  }
  primary_key { columns = [column.id] }
}
"#;
    let dir = project("stage-source", &sqlite_toml("expand"), schema);
    ok(&dir, &["-F", "f=off", "apply", "--auto-approve"]);
    let out = ok(&dir, &["plan"]);
    assert!(
        out.contains("f: ruin.toml says expand; the database recorded off: applying moves it to expand"),
        "{out}"
    );
    let out = ok(&dir, &["features", "--live"]);
    assert!(out.contains("expand (db at off: apply pending)"), "{out}");
    ok(&dir, &["apply", "--auto-approve"]);
    let out = ok(&dir, &["-F", "f=off", "plan"]);
    assert!(
        out.contains("f: -F sets off; the database recorded expand: applying rolls it back to off"),
        "{out}"
    );
    let out = ok(&dir, &["plan"]);
    assert!(out.contains("f: at expand (the database agrees)"), "{out}");
    std::fs::write(dir.join("ruin.toml"), sqlite_toml("off")).unwrap();
    let out = ok(&dir, &["features", "--live"]);
    assert!(out.contains("off (db at expand: apply rolls back)"), "{out}");
}

/// ruin.toml for `project` with environments `dev` and `prod` that both point at `db` (an
/// absolute path, so other project directories can share it).
fn claimed_toml(project: &str, db: &Path) -> String {
    let db = db.display();
    format!(
        "project = \"{project}\"\n[env.dev]\nurl = \"sqlite://{db}\"\nschema = \"schema\"\n\
         [env.prod]\nurl = \"sqlite://{db}\"\nschema = \"schema\"\n"
    )
}

const OTHER_TABLE: &str =
    "table \"u\" {\n  column \"id\" { type = int }\n  primary_key { columns = [column.id] }\n}\n";

#[test]
fn databases_are_claimed_and_other_environments_refused() {
    let dir = project("claim-env", "", ONE_TABLE);
    let db = dir.join("shared.db");
    std::fs::write(dir.join("ruin.toml"), claimed_toml("tessera", &db)).unwrap();

    let out = ok(&dir, &["apply", "--auto-approve"]);
    assert!(out.contains("Claimed this database for project tessera, env dev."), "{out}");
    assert!(ok(&dir, &["plan"]).contains("No changes"));

    // prod's URL points at dev's database: refused, naming both and the override.
    for cmd in [&["-e", "prod", "plan"][..], &["-e", "prod", "apply", "--auto-approve"]] {
        let out = ruin(&dir, cmd);
        assert!(!out.status.success());
        let err = stderr(&out);
        assert!(err.contains("refusing to"), "{err}");
        assert!(err.contains("claimed by env dev of project tessera, but this run uses env prod"), "{err}");
        assert!(err.contains("The url of [env.prod] in ruin.toml") && err.contains("--reclaim"), "{err}");
    }
    // `features --live` shows it too.
    let out = ok(&dir, &["features", "--live"]);
    assert!(out.contains("Databases:"), "{out}");
    assert!(out.contains("dev   tessera/dev (last applied from "), "{out}");
    assert!(out.contains("prod  MISMATCH: claimed by tessera/dev, not tessera/prod"), "{out}");

    // --url without -e compares the project only.
    let url = format!("sqlite://{}", db.display());
    assert!(ok(&dir, &["--url", &url, "plan"]).contains("No changes"));
    assert!(!ruin(&dir, &["--url", &url, "-e", "prod", "plan"]).status.success());

    // --reclaim takes it over.
    let out = ok(&dir, &["-e", "prod", "plan", "--reclaim"]);
    assert!(out.contains("Note: --reclaim:"), "{out}");
    let out = ok(&dir, &["-e", "prod", "apply", "--auto-approve", "--reclaim"]);
    assert!(
        out.contains(
            "Recorded this database as belonging to project tessera, env prod (was project tessera, env dev)"
        ),
        "{out}"
    );
    assert!(!ruin(&dir, &["plan"]).status.success());
    assert!(ok(&dir, &["-e", "prod", "plan"]).contains("No changes"));

    // Another project's configuration pointing at the same file.
    let other = project("claim-project", "", ONE_TABLE);
    std::fs::write(other.join("ruin.toml"), claimed_toml("other", &db)).unwrap();
    let err = stderr(&ruin(&other, &["-e", "prod", "plan"]));
    assert!(
        err.contains("belongs to project tessera (claimed by env prod), but ruin.toml is project other"),
        "{err}"
    );
}

#[test]
fn unclaimed_databases_with_objects_are_claimed_with_a_warning() {
    let unnamed = "[env.dev]\nurl = \"sqlite://dev.db\"\nschema = \"schema\"\n";
    let dir = project("claim-adopt", unnamed, ONE_TABLE);
    // Without a project nothing is recorded or checked.
    let out = ok(&dir, &["apply", "--auto-approve"]);
    assert!(!out.contains("Claimed"), "{out}");
    let out = ok(&dir, &["features", "--live"]);
    assert!(!out.contains("Databases:"), "{out}");

    std::fs::write(dir.join("ruin.toml"), format!("project = \"tessera\"\n{unnamed}")).unwrap();
    let out = ok(&dir, &["plan"]);
    assert!(
        out.contains("! claims this database: it already has objects (t) but no record of the project"),
        "{out}"
    );
    // Only the claim is pending: --detailed-exitcode still reports a change, so pipelines that
    // apply on exit 2 claim it.
    let out = ruin(&dir, &["plan", "--detailed-exitcode"]);
    assert_eq!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stdout));
    let out = ok(&dir, &["features", "--live"]);
    assert!(out.contains("unclaimed: the next apply claims it for project tessera, env dev"), "{out}");
    // Nothing to change, but the apply still claims it.
    let out = ok(&dir, &["apply", "--auto-approve"]);
    assert!(out.contains("Claimed this database for project tessera, env dev."), "{out}");
    let out = ok(&dir, &["plan"]);
    assert!(!out.contains("claims this database") && out.contains("No changes"), "{out}");
    let out = ruin(&dir, &["plan", "--detailed-exitcode"]);
    assert_eq!(out.status.code(), Some(0), "claimed: nothing pending");

    // Dropping the project again: a note, no checks.
    std::fs::write(dir.join("ruin.toml"), unnamed).unwrap();
    let out = ok(&dir, &["plan"]);
    assert!(out.contains("this database is claimed by project tessera, env dev"), "{out}");
}

#[test]
fn drops_in_a_database_another_checkout_applied_are_flagged() {
    let mine = project("checkout-mine", "", ONE_TABLE);
    let db = mine.join("dev.db");
    std::fs::write(mine.join("ruin.toml"), claimed_toml("tessera", &db)).unwrap();
    ok(&mine, &["apply", "--auto-approve"]);

    // My own drops carry no warning.
    std::fs::write(mine.join("schema/s.hcl"), format!("{ONE_TABLE}{OTHER_TABLE}")).unwrap();
    ok(&mine, &["apply", "--auto-approve"]);
    std::fs::write(mine.join("schema/s.hcl"), ONE_TABLE).unwrap();
    let out = ok(&mine, &["plan"]);
    assert!(out.contains("drop table u") && !out.contains("right database"), "{out}");

    // A teammate whose dev URL points at my database (same project, same env name).
    let theirs = project("checkout-theirs", "", OTHER_TABLE);
    std::fs::write(theirs.join("ruin.toml"), claimed_toml("tessera", &db)).unwrap();
    let out = ok(&theirs, &["plan"]);
    let mine_toml = std::fs::canonicalize(mine.join("ruin.toml")).unwrap();
    // "created and last applied from X" when both applies share a timestamp, otherwise
    // "created from X ...; last applied from X": the two applies above may cross a second.
    assert!(out.contains("! This plan drops or rebuilds objects in a database created"), "{out}");
    assert!(out.contains(&format!("last applied from {} by ", mine_toml.display())), "{out}");
    assert!(out.contains("is this the right database?"), "{out}");
    // Only additions: nothing to warn about.
    std::fs::write(theirs.join("schema/s.hcl"), format!("{ONE_TABLE}{OTHER_TABLE}")).unwrap();
    assert!(!ok(&theirs, &["plan"]).contains("right database"));
}

#[test]
fn saved_plans_carry_the_claim() {
    let dir = project("claim-saved", "", ONE_TABLE);
    let db = dir.join("shared.db");
    std::fs::write(dir.join("ruin.toml"), claimed_toml("tessera", &db)).unwrap();
    ok(&dir, &["apply", "--auto-approve"]);
    std::fs::write(dir.join("schema/s.hcl"), format!("{ONE_TABLE}{OTHER_TABLE}")).unwrap();
    ok(&dir, &["plan", "-o", "plan.json"]);
    let saved = read(dir.join("plan.json"));
    assert!(saved.contains("\"identity\"") && saved.contains("\"project\": \"tessera\""), "{saved}");

    // Claimed by another environment since: the plan is stale.
    std::fs::write(dir.join("schema/s.hcl"), ONE_TABLE).unwrap();
    ok(&dir, &["-e", "prod", "apply", "--auto-approve", "--reclaim"]);
    let out = ruin(&dir, &["apply", "plan.json"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("the database's claim changed since the plan was made"), "{err}");

    // A plan made with --reclaim records the takeover when applied.
    std::fs::write(dir.join("schema/s.hcl"), format!("{ONE_TABLE}{OTHER_TABLE}")).unwrap();
    ok(&dir, &["plan", "--reclaim", "-o", "plan.json"]);
    let out = ok(&dir, &["apply", "plan.json"]);
    assert!(out.contains("Recorded this database as belonging to project tessera, env dev"), "{out}");
}

const REFERENCE_DATA: &str = r#"table "plans" {
  column "id" {
    type     = int
    identity = true
  }
  column "code" {
    type = varchar(20)
    null = false
  }
  column "credits" {
    type = int
    null = false
  }
  primary_key { columns = [column.id] }
  unique "plans_code_key" { columns = [column.code] }
}

data "plans" {
  table = table.plans
  key   = [column.code]
  prune = true
  rows  = file("data/plans.csv")
}
"#;

/// Reference rows from a CSV file: planned row by row, applied, converged; a saved plan goes
/// stale when the rows change underneath it; pruning is gated like any data loss; `dump --data`
/// writes the rows back as a data block.
#[test]
fn reference_data_is_planned_applied_and_guarded() {
    let dir = project("data", "[env.dev]\nurl = \"sqlite://dev.db\"\nschema = \"schema\"\n", REFERENCE_DATA);
    std::fs::create_dir_all(dir.join("schema/data")).unwrap();
    let csv = |rows: &str| {
        std::fs::write(dir.join("schema/data/plans.csv"), format!("code,credits\n{rows}")).unwrap()
    };
    csv("free,1000\npro,30000\n");

    let plan = ok(&dir, &["plan"]);
    assert!(plan.contains("+ row plans[free]") && plan.contains("+ row plans[pro]"), "{plan}");
    ok(&dir, &["apply", "--auto-approve"]);
    assert!(ok(&dir, &["plan"]).contains("No changes."));

    // A saved plan covers the rows it was made from: once they change, it is stale.
    csv("free,1000\npro,40000\n");
    let plan = ok(&dir, &["plan", "-o", "plan.json"]);
    assert!(plan.contains("~ row plans[pro]") && plan.contains("credits: 30000 -> 40000"), "{plan}");
    ok(&dir, &["apply", "--auto-approve"]);
    let stale = ruin(&dir, &["apply", "plan.json"]);
    assert!(!stale.status.success() && stderr(&stale).contains("plan is stale"), "{}", stderr(&stale));

    // Rows no longer declared are deleted only with approval.
    csv("pro,40000\n");
    let refused = ruin(&dir, &["apply", "--auto-approve"]);
    assert!(!refused.status.success(), "{}", String::from_utf8_lossy(&refused.stdout));
    assert!(stderr(&refused).contains("deletes row plans[free] (prune = true)"), "{}", stderr(&refused));
    ok(&dir, &["apply", "--auto-approve", "--allow-destructive"]);
    assert!(ok(&dir, &["plan"]).contains("No changes."));

    let dumped = ok(&dir, &["dump", "--data", "plans"]);
    assert!(dumped.contains("data \"plans\" {") && dumped.contains("code = \"pro\""), "{dumped}");
    assert!(dumped.contains("credits = 40000"), "{dumped}");
}

// ---------------------------------------------------------------------------------------------
// ruin init --from-db
// ---------------------------------------------------------------------------------------------

/// An existing (pre-ruin) SQLite database in an empty directory, built from `sql`.
fn legacy(name: &str, sql: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ruin-cli-init-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    rusqlite::Connection::open(dir.join("legacy.db")).unwrap().execute_batch(sql).unwrap();
    dir
}

const LEGACY: &str = r#"
CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL UNIQUE, status TEXT CHECK (status IN ('a', 'b')));
CREATE TABLE "Order Items" (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE);
CREATE TABLE kv (k TEXT PRIMARY KEY) WITHOUT ROWID;
CREATE INDEX users_live ON users (email) WHERE email IS NOT NULL;
CREATE VIEW user_emails AS SELECT email FROM users;
INSERT INTO users VALUES (1, 'a@x', 'a');
"#;

fn files_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn init_adopts_a_database_one_file_per_table() {
    let dir = legacy("split", LEGACY);
    let out = ruin(&dir, &["init", "--from-db", "sqlite://legacy.db"]);
    let (stdout, err) = (String::from_utf8_lossy(&out.stdout), stderr(&out));
    assert!(out.status.success(), "{stdout}\n{err}");

    assert_eq!(files_in(&dir.join("schema")), ["Order_Items.hcl", "ignore.hcl", "users.hcl", "views.hcl"]);
    let toml = read(dir.join("ruin.toml"));
    assert!(toml.contains("[env.dev]\nurl    = \"sqlite://legacy.db\"\nschema = \"schema\"\n"), "{toml}");
    // A project is suggested, not invented.
    assert!(toml.contains("# project = \"legacy\"") && !toml.contains("\nproject"), "{toml}");
    assert!(stdout.contains("set `project = \"legacy\"`"), "{stdout}");

    // Foreign keys stay with their table; the sanitised file still declares the real name.
    let items = read(dir.join("schema/Order_Items.hcl"));
    assert!(items.starts_with("table \"Order Items\" {"), "{items}");
    assert!(items.contains("references = [table.users.column.id]\n    on_delete  = cascade"), "{items}");
    assert!(!read(dir.join("schema/users.hcl")).contains("Order Items"));
    assert!(read(dir.join("schema/views.hcl")).contains("view \"user_emails\""));
    let ignore = read(dir.join("schema/ignore.hcl"));
    assert!(ignore.contains("# is a WITHOUT ROWID table") && ignore.contains("\"kv\","), "{ignore}");
    assert!(!ignore.contains("users_live"), "{ignore}");
    assert!(read(dir.join("schema/users.hcl")).contains("index \"users_live\""));

    // What ruin can't model is listed on stderr; the summary and the check on stdout.
    assert!(
        err.contains("1 object(s) ruin can't represent") && err.contains("table kv is a WITHOUT ROWID"),
        "{err}"
    );
    for expected in [
        "Read sqlite://legacy.db (read-only",
        "schema/Order_Items.hcl  table Order Items",
        "Adopted: 2 tables, 1 view, 0 enums.",
        "Check: the schema files plan clean against the database (\"No changes\").",
        "ruin plan",
        "git add ruin.toml schema",
    ] {
        assert!(stdout.contains(expected), "missing {expected:?}:\n{stdout}");
    }

    // The database was only read: not claimed, no ruin table.
    let db = rusqlite::Connection::open(dir.join("legacy.db")).unwrap();
    let meta: i64 = db
        .query_row("SELECT count(*) FROM sqlite_master WHERE name = '_ruin_meta'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(meta, 0);

    let plan = ruin(&dir, &["plan", "--detailed-exitcode"]);
    assert_eq!(plan.status.code(), Some(0), "{}", String::from_utf8_lossy(&plan.stdout));
}

/// Generated columns are adopted as such (stored and virtual, including SQLite's short `AS (...)`
/// form), plan clean, and survive an apply that changes one of them.
#[test]
fn init_adopts_generated_columns() {
    let dir = legacy(
        "generated",
        "CREATE TABLE lines (id INTEGER PRIMARY KEY, price INT, qty INT, \
           total INT GENERATED ALWAYS AS (price * qty) STORED, \
           half INT AS (price / 2));
         INSERT INTO lines (id, price, qty) VALUES (1, 10, 3);",
    );
    ok(&dir, &["init", "--from-db", "sqlite://legacy.db", "--split", "none"]);
    let schema = read(dir.join("schema/schema.hcl"));
    assert!(schema.contains("generated = sql(\"price * qty\")\n  }"), "{schema}");
    assert!(schema.contains("generated = sql(\"price / 2\")\n    virtual = true"), "{schema}");
    assert!(!schema.contains("ignore"), "{schema}");
    assert_eq!(ruin(&dir, &["plan", "--detailed-exitcode"]).status.code(), Some(0));

    std::fs::write(dir.join("schema/schema.hcl"), schema.replace("price * qty", "price * qty + 1")).unwrap();
    let out = ok(&dir, &["apply", "--auto-approve"]);
    assert!(out.contains("-> generated (price * qty + 1) stored"), "{out}");
    let db = rusqlite::Connection::open(dir.join("legacy.db")).unwrap();
    let total: i64 = db.query_row("SELECT total FROM lines", [], |r| r.get(0)).unwrap();
    assert_eq!(total, 31);
    assert_eq!(ruin(&dir, &["plan", "--detailed-exitcode"]).status.code(), Some(0));
}

#[test]
fn init_split_none_writes_one_file() {
    let dir = legacy("split-none", LEGACY);
    let stdout =
        ok(&dir, &["init", "--from-db", "sqlite://legacy.db", "--split", "none", "--project", "shop"]);
    assert_eq!(files_in(&dir.join("schema")), ["schema.hcl"]);
    let schema = read(dir.join("schema/schema.hcl"));
    assert!(schema.contains("table \"users\"") && schema.contains("view \"user_emails\""), "{schema}");
    assert!(schema.contains("ignore {"), "{schema}");
    let toml = read(dir.join("ruin.toml"));
    assert!(toml.contains("\nproject = \"shop\"\n"), "{toml}");
    assert!(stdout.contains("ruin apply") && stdout.contains("claim the database for shop"), "{stdout}");
    // Unclaimed until the first apply.
    assert_eq!(ruin(&dir, &["plan", "--detailed-exitcode"]).status.code(), Some(2));

    let bad = ruin(&dir, &["init", "--from-db", "sqlite://legacy.db", "--split", "area", "--force"]);
    assert!(!bad.status.success() && stderr(&bad).contains("unknown split `area`"), "{}", stderr(&bad));
}

#[test]
fn init_prefix_split_groups_tables() {
    let dir = legacy(
        "split-prefix",
        "CREATE TABLE billing_invoices (id INTEGER PRIMARY KEY);
         CREATE TABLE billing_payments (id INTEGER PRIMARY KEY, invoice_id INT REFERENCES billing_invoices(id));
         CREATE TABLE user_profiles (id INTEGER PRIMARY KEY);
         CREATE TABLE enums (id INTEGER PRIMARY KEY);",
    );
    ok(&dir, &["init", "--from-db", "sqlite://legacy.db", "--split", "prefix"]);
    // `user_profiles` shares its prefix with no other table; `enums` can't take the enums file's
    // name.
    assert_eq!(files_in(&dir.join("schema")), ["billing.hcl", "enums_2.hcl", "user_profiles.hcl"]);
    let billing = read(dir.join("schema/billing.hcl"));
    assert!(billing.contains("table \"billing_invoices\"") && billing.contains("table \"billing_payments\""));
}

#[test]
fn init_adopts_piece_by_piece() {
    let dir = legacy(
        "filters",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT);
         CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INT REFERENCES users(id));
         CREATE TABLE audit_log (id INTEGER PRIMARY KEY, order_id INT REFERENCES orders(id));
         CREATE TABLE audit_tmp (id INTEGER PRIMARY KEY);
         CREATE TABLE sessions (id INTEGER PRIMARY KEY, user_id INT REFERENCES users(id));
         CREATE VIEW order_users AS SELECT o.id, u.email FROM orders o JOIN users u ON u.id = o.user_id;
         CREATE VIEW user_sessions AS SELECT u.email, s.id FROM users u JOIN sessions s ON s.user_id = u.id;
         CREATE VIEW recent_sessions AS SELECT * FROM user_sessions;",
    );
    let args = [
        "init",
        "--from-db",
        "sqlite://legacy.db",
        "--table",
        "users",
        "--table",
        "orders",
        "--table",
        "audit_*",
        "--table",
        "custmers",
        "--exclude",
        "audit_tmp",
    ];
    let out = ruin(&dir, &args);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}\n{}", stderr(&out));
    assert_eq!(
        files_in(&dir.join("schema")),
        ["audit_log.hcl", "ignore.hcl", "orders.hcl", "users.hcl", "views.hcl"]
    );
    let ignore = read(dir.join("schema/ignore.hcl"));
    for expected in [
        "    # is not adopted yet (left out by --table/--exclude)\n    \"audit_tmp\",",
        "    # is not adopted yet (left out by --table/--exclude)\n    \"sessions\",",
        "    # reads sessions, which is not adopted\n    \"user_sessions\",",
        // Through another view.
        "    # reads user_sessions, which is not adopted\n    \"recent_sessions\",",
    ] {
        assert!(ignore.contains(expected), "missing {expected:?}:\n{ignore}");
    }
    let views = read(dir.join("schema/views.hcl"));
    assert!(views.contains("order_users") && !views.contains("user_sessions"), "{views}");
    assert!(stdout.contains("Not adopted yet: 2 tables."), "{stdout}");
    assert!(stdout.contains("Warning: --table \"custmers\" matches no table."), "{stdout}");
    assert_eq!(ruin(&dir, &["plan", "--detailed-exitcode"]).status.code(), Some(0));

    // An adopted table referencing one not adopted yet: allowed, since the target is ignored.
    let dir = legacy(
        "filters-fk",
        "CREATE TABLE users (id INTEGER PRIMARY KEY);
         CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INT REFERENCES users(id));",
    );
    ok(&dir, &["init", "--from-db", "sqlite://legacy.db", "--table", "orders"]);
    assert!(read(dir.join("schema/orders.hcl")).contains("references = [table.users.column.id]"));
    assert!(read(dir.join("schema/ignore.hcl")).contains("\"users\","));
    assert_eq!(ruin(&dir, &["plan", "--detailed-exitcode"]).status.code(), Some(0));
}

#[test]
fn init_ignores_other_migration_tools_tables() {
    let dir = legacy(
        "tools",
        "CREATE TABLE users (id INTEGER PRIMARY KEY);
         CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL PRIMARY KEY);
         CREATE TABLE schema_migrations (version TEXT PRIMARY KEY);
         CREATE TABLE flyway_schema_history (installed_rank INT PRIMARY KEY, script TEXT);
         CREATE TABLE _sqlx_migrations (version BIGINT PRIMARY KEY);
         CREATE TABLE DATABASECHANGELOG (id TEXT);",
    );
    let stdout = ok(&dir, &["init", "--from-db", "sqlite://legacy.db"]);
    assert_eq!(files_in(&dir.join("schema")), ["ignore.hcl", "users.hcl"]);
    let ignore = read(dir.join("schema/ignore.hcl"));
    for (table, tool) in [
        ("alembic_version", "Alembic"),
        ("schema_migrations", "Rails, golang-migrate or dbmate"),
        ("flyway_schema_history", "Flyway"),
        ("_sqlx_migrations", "SQLx"),
        ("DATABASECHANGELOG", "Liquibase"),
    ] {
        let entry =
            format!("    # is the migration bookkeeping of {tool} (left to that tool)\n    \"{table}\",");
        assert!(ignore.contains(&entry), "missing {entry:?}:\n{ignore}");
    }
    assert!(stdout.contains("Other migration tools: Alembic (alembic_version); "), "{stdout}");
    assert!(stdout.contains("ruin can coexist with them"), "{stdout}");
    assert_eq!(ruin(&dir, &["plan", "--detailed-exitcode"]).status.code(), Some(0));

    // Named exactly, a tool's table is adopted after all.
    let dir = legacy("tools-named", "CREATE TABLE schema_migrations (version TEXT PRIMARY KEY);");
    ok(&dir, &["init", "--from-db", "sqlite://legacy.db", "--table", "schema_migrations"]);
    assert_eq!(files_in(&dir.join("schema")), ["schema_migrations.hcl"]);
}

#[test]
fn init_refuses_to_overwrite_without_force() {
    let dir = legacy("overwrite", LEGACY);
    let existing = "project = \"shop\"\n\n[env.prod]\nurl = \"sqlite://prod.db\" # keep\n";
    std::fs::write(dir.join("ruin.toml"), existing).unwrap();
    let out = ruin(&dir, &["init", "--from-db", "sqlite://legacy.db"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("ruin.toml already exists: refusing to overwrite. Pass --force"), "{err}");
    assert!(!dir.join("schema").exists(), "nothing written");

    std::fs::create_dir_all(dir.join("schema")).unwrap();
    std::fs::write(dir.join("schema/users.hcl"), "# old\n").unwrap();
    std::fs::write(dir.join("schema/notes.txt"), "keep me").unwrap();
    let out = ruin(&dir, &["init", "--from-db", "sqlite://legacy.db"]);
    assert!(stderr(&out).contains("ruin.toml and schema already exist"), "{}", stderr(&out));
    assert_eq!(read(dir.join("schema/users.hcl")), "# old\n");

    let stdout = ok(&dir, &["init", "--from-db", "sqlite://legacy.db", "--force"]);
    assert!(read(dir.join("schema/users.hcl")).contains("table \"users\""), "its own files are rewritten");
    assert_eq!(read(dir.join("schema/notes.txt")), "keep me", "others are kept");
    // The existing ruin.toml keeps its project and other environments, and gains [env.dev].
    let toml = read(dir.join("ruin.toml"));
    assert!(toml.starts_with(existing), "{toml}");
    assert!(toml.contains("[env.dev]\nurl = \"sqlite://legacy.db\"\nschema = \"schema\"\n"), "{toml}");
    assert!(stdout.contains("No changes"), "{stdout}");

    // A stray .hcl file is loaded with the rest, and named when it breaks the check.
    std::fs::write(dir.join("schema/extra.hcl"), "table \"users\" {\n  column \"id\" { type = int }\n}\n")
        .unwrap();
    let out = ruin(&dir, &["init", "--from-db", "sqlite://legacy.db", "--force"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("with files init did not write: extra.hcl"), "{err}");
}

#[test]
fn init_writes_into_another_directory_and_keeps_secrets_out() {
    let root = legacy("dir", LEGACY);
    let stdout = ok(&root, &["init", "--from-db", "sqlite://legacy.db", "--dir", "app", "-e", "local"]);
    assert!(stdout.contains("cd app && ruin plan -e local"), "{stdout}");
    let app = root.join("app");
    // ruin runs from app/, so the path is relative to it.
    let toml = read(app.join("ruin.toml"));
    assert!(toml.contains("[env.local]\nurl    = \"sqlite://../legacy.db\""), "{toml}");
    assert_eq!(ruin(&app, &["plan", "-e", "local", "--detailed-exitcode"]).status.code(), Some(0));

    // A password is never echoed, even when the connection fails, and nothing is written.
    let out = ruin(&root, &["init", "--from-db", "postgres://app:hunter2@127.0.0.1:1/shop", "--dir", "pg"]);
    assert!(!out.status.success());
    let all = format!("{}{}", String::from_utf8_lossy(&out.stdout), stderr(&out));
    assert!(!all.contains("hunter2"), "{all}");
    assert!(!root.join("pg/ruin.toml").exists());

    // `${VAR}` in --from-db is read from the environment and written as it is.
    let out = Command::new(env!("CARGO_BIN_EXE_ruin"))
        .args(["init", "--from-db", "sqlite://${LEGACY_DB}", "--dir", "vars"])
        .env("LEGACY_DB", "legacy.db")
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(read(root.join("vars/ruin.toml")).contains("url    = \"sqlite://${LEGACY_DB}\""));
}

const RETIRE_STEP: &str = r#"
step "retire" {
  description = "Retire payments.request"
  sql         = "UPDATE t SET id = id + 100 WHERE id = 1"
}
"#;

#[test]
fn data_steps_run_once_and_count_as_changes() {
    let dir = project("steps", PLAIN_TOML, ONE_TABLE);
    ok(&dir, &["apply", "--auto-approve"]);
    let sqlite = |sql: &str| {
        let conn = rusqlite::Connection::open(dir.join("dev.db")).unwrap();
        conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap()
    };
    rusqlite::Connection::open(dir.join("dev.db"))
        .unwrap()
        .execute_batch("INSERT INTO t VALUES (1), (2)")
        .unwrap();

    std::fs::write(dir.join("schema/s.hcl"), format!("{ONE_TABLE}{RETIRE_STEP}")).unwrap();
    let out = ruin(&dir, &["plan", "--detailed-exitcode"]);
    assert_eq!(out.status.code(), Some(2), "a pending step is a change");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("> run step retire") && stdout.contains("! writes data"), "{stdout}");
    assert!(stdout.contains("1 data step(s) to run"), "{stdout}");
    let out = ok(&dir, &["features"]);
    assert!(out.contains("Data steps") && out.contains("retire") && out.contains("due"), "{out}");

    let out = ok(&dir, &["apply", "--auto-approve"]);
    assert!(out.contains("Ran step retire: 1 row(s)."), "{out}");
    assert_eq!(sqlite("SELECT max(id) FROM t"), 101);
    assert_eq!(ruin(&dir, &["plan", "--detailed-exitcode"]).status.code(), Some(0));
    let out = ok(&dir, &["features", "--live"]);
    assert!(out.contains("retire") && out.contains("done "), "{out}");

    // Edited after it ran: a warning, and it does not run again.
    std::fs::write(dir.join("schema/s.hcl"), format!("{ONE_TABLE}{}", RETIRE_STEP.replace("+ 100", "+ 200")))
        .unwrap();
    let out = ruin(&dir, &["plan", "--detailed-exitcode"]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Warning: step retire changed after it ran on this database"), "{stdout}");
    assert!(stdout.contains("Give it a new name to run the new SQL"), "{stdout}");
    ok(&dir, &["apply", "--auto-approve"]);
    assert_eq!(sqlite("SELECT max(id) FROM t"), 101);

    // `ruin diff` counts the `from` side's steps as run.
    std::fs::write(dir.join("from.hcl"), format!("{ONE_TABLE}{RETIRE_STEP}")).unwrap();
    std::fs::write(dir.join("to.hcl"), format!("{ONE_TABLE}{RETIRE_STEP}")).unwrap();
    let out = ok(&dir, &["diff", "from.hcl", "to.hcl"]);
    assert!(out.contains("No changes"), "{out}");
}

const RECEIPTS: &str = r#"feature "f" { lifecycle = true }
table "receipts" {
  column "id" { type = int }
  column "version" { type = int }
  primary_key { columns = [column.id] }
}

step "receipts_reissued" {
  feature     = f.migrate
  verify      = sql("SELECT NOT EXISTS (SELECT 1 FROM receipts WHERE version = 1)")
  description = "Run reissue-receipts first"
}

step "stamp" {
  feature = f.migrate
  sql     = "UPDATE receipts SET version = version"
}

step "keep" {
  after = [step.stamp]
  sql   = "UPDATE receipts SET id = id"
}
"#;

#[test]
fn verify_gates_block_advancing_and_finish_removes_steps() {
    let dir = project("step-gate", &sqlite_toml("off"), RECEIPTS);
    let out = ok(&dir, &["apply", "--auto-approve"]);
    assert!(out.contains("stamp (f.migrate): waiting: runs when f reaches migrate"), "{out}");
    assert!(out.contains("keep: waiting: runs after step stamp"), "{out}");
    rusqlite::Connection::open(dir.join("dev.db"))
        .unwrap()
        .execute_batch("INSERT INTO receipts VALUES (1, 1)")
        .unwrap();
    ok(&dir, &["feature", "advance", "f", "--auto-approve"]);
    let out = ok(&dir, &["feature", "advance", "f", "--auto-approve"]);
    assert!(out.contains("Ran step stamp") && out.contains("Ran step keep"), "{out}");
    let out = ok(&dir, &["features", "--live"]);
    assert!(out.contains("blocked by verify"), "{out}");

    // The gate holds f at migrate, saying which step and why.
    let out = ok(&dir, &["feature", "advance", "f", "--plan-only"]);
    assert!(out.contains("? verify step receipts_reissued"), "{out}");
    assert!(
        out.contains("To apply: these checks must pass first") && out.contains("cannot leave migrate"),
        "{out}"
    );
    let out = ruin(&dir, &["feature", "advance", "f", "--auto-approve"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(
        err.contains("step receipts_reissued: verify does not hold, so f cannot leave migrate (Run reissue-receipts first)"),
        "{err}"
    );
    assert!(read(dir.join("ruin.toml")).contains("f = \"migrate\""), "ruin.toml restored");

    rusqlite::Connection::open(dir.join("dev.db"))
        .unwrap()
        .execute_batch("UPDATE receipts SET version = 2")
        .unwrap();
    ok(&dir, &["feature", "advance", "f", "--auto-approve"]);

    // Finished: the feature's steps go from the files; the rest stay, without the `after`.
    let out = ok(&dir, &["feature", "finish", "f", "--yes"]);
    assert!(out.contains("removes 2 data step(s)"), "{out}");
    let schema = read(dir.join("schema/s.hcl"));
    assert!(!schema.contains("receipts_reissued") && !schema.contains("stamp"), "{schema}");
    assert!(schema.contains("step \"keep\" {\n  sql"), "{schema}");
    let out = ok(&dir, &["plan"]);
    assert!(out.contains("No changes"), "{out}");
}

const USERS: &str = r#"table "users" {
  column "id" { type = int }
  column "email" { type = text }
  primary_key { columns = [column.id] }
}
"#;

#[test]
fn constraint_prechecks_refuse_plans_and_applies_with_a_report() {
    let dir = project("prechecks", PLAIN_TOML, USERS);
    ok(&dir, &["apply", "--auto-approve"]);
    let db = || rusqlite::Connection::open(dir.join("dev.db")).unwrap();
    db().execute_batch("INSERT INTO users VALUES (1, 'a'), (2, 'a'), (3, 'b')").unwrap();
    let unique = USERS.replace(
        "primary_key { columns = [column.id] }",
        "primary_key { columns = [column.id] }\n  unique \"users_email_key\" { columns = [column.email] }",
    );
    std::fs::write(dir.join("schema/s.hcl"), &unique).unwrap();

    // Refused like an error (exit 1, even with --detailed-exitcode), with the report, unsaved.
    let out = ruin(&dir, &["plan", "--detailed-exitcode", "--out", "plan.json"]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(
            "  FAILS  users: unique users_email_key (email): 1 duplicated value across 2 rows\n           email = 'a' (2 rows)\n"
        ),
        "{stdout}"
    );
    assert!(stdout.contains("with a data step"), "{stdout}");
    let err = stderr(&out);
    assert!(err.contains("refusing the plan: existing rows violate 1 constraint(s)"), "{err}");
    assert!(!dir.join("plan.json").exists(), "a refused plan was saved");

    // Opting out plans as before; a plan saved that way is checked again when applied.
    let out = ruin(&dir, &["plan", "--skip-prechecks", "--detailed-exitcode", "--out", "plan.json"]);
    assert_eq!(out.status.code(), Some(2));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Constraint pre-checks skipped (--skip-prechecks): 1 constraint(s)"), "{stdout}");
    let out = ruin(&dir, &["apply", "plan.json"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(
        err.contains("refusing to apply: existing rows violate 1 constraint(s) the plan adds or tightens"),
        "{err}"
    );

    // Fixed rows pass; the saved plan (still current: rows are not part of it) applies.
    db().execute_batch("UPDATE users SET email = 'c' WHERE id = 2").unwrap();
    let out = ok(&dir, &["plan"]);
    assert!(out.contains("  ok     users: unique users_email_key (email)\n"), "{out}");
    ok(&dir, &["apply", "plan.json"]);
    assert!(ok(&dir, &["plan"]).contains("No changes"));
}

#[test]
fn contract_lists_the_rows_a_tighten_would_reject() {
    let dir = project(
        "precheck-contract",
        &sqlite_toml("off"),
        r#"feature "f" { lifecycle = true }
table "t" {
  column "id" { type = int }
  column "nick" {
    type = text
    null = false
    tighten {
      feature = f
      fill    = "x"
    }
  }
  primary_key { columns = [column.id] }
}
"#,
    );
    ok(&dir, &["apply", "--auto-approve"]);
    ok(&dir, &["feature", "advance", "f", "--auto-approve"]);
    ok(&dir, &["feature", "advance", "f", "--auto-approve"]);
    // An old app instance still writing rows without a value after the migrate backfill.
    rusqlite::Connection::open(dir.join("dev.db"))
        .unwrap()
        .execute_batch("INSERT INTO t (id) VALUES (7)")
        .unwrap();

    let out = ok(&dir, &["feature", "advance", "f", "--plan-only"]);
    assert!(out.contains("  FAILS  t: nick NOT NULL: 1 row is NULL\n           id = 7\n"), "{out}");
    assert!(out.contains("To apply: fix the rows the pre-checks above found first."), "{out}");
    // Reported once, by the pre-checks, not again as a failing check.
    assert!(!out.contains("still has rows with NULL"), "{out}");

    let out = ruin(&dir, &["feature", "advance", "f", "--auto-approve"]);
    assert!(stderr(&out).contains("existing rows violate 1 constraint(s)"), "{}", stderr(&out));
    assert!(read(dir.join("ruin.toml")).contains("f = \"migrate\""), "ruin.toml restored");
}

#[test]
fn walk_applies_each_stage_in_turn() {
    let dir = project("walk", &sqlite_toml("off"), RECEIPTS);
    ok(&dir, &["apply", "--auto-approve"]);
    rusqlite::Connection::open(dir.join("dev.db"))
        .unwrap()
        .execute_batch("INSERT INTO receipts VALUES (1, 1)")
        .unwrap();
    // A teammate moved dev to contract while this database stayed at off.
    std::fs::write(dir.join("ruin.toml"), sqlite_toml("contract")).unwrap();
    let out = ruin(&dir, &["plan"]);
    assert!(stderr(&out).contains("Pass --walk to apply each stage in turn"), "{}", stderr(&out));

    let out = ok(&dir, &["plan", "--walk"]);
    assert!(out.contains("Walking f off -> expand -> migrate -> contract one stage at a time"), "{out}");
    assert!(out.contains("Step 1 of 3: f: off -> expand"), "{out}");
    assert!(
        out.contains(
            "f: ruin.toml says contract; step 1 of the walk targets expand; the database recorded off"
        ),
        "{out}"
    );
    assert!(out.contains("Then step 2: f: expand -> migrate; step 3: f: migrate -> contract."), "{out}");
    assert!(out.contains("Run: ruin apply --walk"), "{out}");
    let out = ruin(&dir, &["plan", "--walk", "-o", "plan.json"]);
    assert!(stderr(&out).contains("can't be saved as one plan"), "{}", stderr(&out));
    let out = ruin(&dir, &["plan", "--walk", "--detailed-exitcode"]);
    assert_eq!(out.status.code(), Some(2));

    // Each stage as its own apply: migrate's steps run; the verify gate stops the walk at
    // migrate, a stage the database can stay at.
    let out = ruin(&dir, &["apply", "--walk", "--auto-approve"]);
    assert!(!out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Ran step stamp") && stdout.contains("Ran step keep"), "{stdout}");
    assert!(stdout.contains("The walk stopped at step 3 of 3"), "{stdout}");
    assert!(stderr(&out).contains("f cannot leave migrate"), "{}", stderr(&out));
    assert!(ok(&dir, &["features", "--live"]).contains("contract (db at migrate: apply pending)"));

    rusqlite::Connection::open(dir.join("dev.db"))
        .unwrap()
        .execute_batch("UPDATE receipts SET version = 2")
        .unwrap();
    let out = ok(&dir, &["apply", "--walk", "--auto-approve"]);
    assert!(!out.contains("Walking"), "one stage left: no walk\n{out}");
    assert!(ok(&dir, &["plan"]).contains("No changes"));

    // --allow-skip jumps instead, skipping the steps of the stages in between.
    let dir = project("walk-skip", &sqlite_toml("off"), RECEIPTS);
    ok(&dir, &["apply", "--auto-approve"]);
    std::fs::write(dir.join("ruin.toml"), sqlite_toml("contract")).unwrap();
    let out = ok(&dir, &["apply", "--allow-skip", "--auto-approve"]);
    assert!(!out.contains("Ran step stamp"), "{out}");
}

#[test]
fn local_overrides_layer_over_ruin_toml() {
    let dir = project("local", COMMENTED_TOML, RENAME);
    ok(&dir, &["apply", "--auto-approve"]);

    // Advancing only this checkout's database: ruin.toml stays as committed.
    let out = ok(&dir, &["feature", "advance", "er", "--local", "--auto-approve"]);
    assert!(out.contains("Set er = \"expand\" in [env.dev.features] of ruin.local.toml."), "{out}");
    assert!(out.contains("Created ruin.local.toml: keep it out of version control"), "{out}");
    assert_eq!(read(dir.join("ruin.toml")), COMMENTED_TOML);
    assert_eq!(read(dir.join("ruin.local.toml")), "[env.dev.features]\ner = \"expand\"\n");
    let out = ok(&dir, &["plan"]);
    assert!(out.contains("Local overrides (ruin.local.toml, this checkout only): er = expand"), "{out}");
    assert!(out.contains("er: at expand (the database agrees)"), "{out}");
    let out = ok(&dir, &["features"]);
    assert!(out.contains("expand (local)") && out.contains("(local): set in ruin.local.toml"), "{out}");

    // Precedence: -F, then ruin.local.toml, then ruin.toml.
    std::fs::write(dir.join("ruin.toml"), format!("{COMMENTED_TOML}[env.dev.features]\ner = \"off\"\n"))
        .unwrap();
    let out = ok(&dir, &["feature", "set", "er", "migrate", "--local", "--plan-only"]);
    assert!(out.contains("er: ruin.local.toml says migrate; the database recorded expand"), "{out}");
    assert!(out.contains("er = migrate (ruin.toml has off)"), "{out}");
    assert_eq!(read(dir.join("ruin.local.toml")), "[env.dev.features]\ner = \"expand\"\n");
    let out = ok(&dir, &["-F", "er=off", "plan"]);
    assert!(out.contains("er: -F sets off"), "{out}");
    // Writing ruin.toml would be shadowed by the local value.
    let out = ruin(&dir, &["feature", "advance", "er", "--auto-approve"]);
    assert!(
        stderr(&out).contains("ruin.local.toml sets er for dev, which overrides ruin.toml"),
        "{}",
        stderr(&out)
    );

    // The local file holds only per-checkout settings, for environments ruin.toml defines.
    std::fs::write(dir.join("ruin.local.toml"), "[env.dev]\nurl = \"sqlite://other.db\"\n").unwrap();
    assert!(stderr(&ruin(&dir, &["plan"])).contains("it may set only features and disposable"));
    std::fs::write(dir.join("ruin.local.toml"), "[env.staging.features]\ner = \"off\"\n").unwrap();
    assert!(
        stderr(&ruin(&dir, &["plan"]))
            .contains("has [env.staging], but ruin.toml defines no such environment")
    );

    // finish cleans the feature out of the local file too.
    std::fs::write(dir.join("ruin.toml"), format!("{COMMENTED_TOML}[env.dev.features]\ner = \"contract\"\n"))
        .unwrap();
    std::fs::write(dir.join("ruin.local.toml"), "[env.dev.features]\ner = \"contract\"\n").unwrap();
    ok(&dir, &["feature", "finish", "er", "--yes", "--force"]);
    assert!(!read(dir.join("ruin.local.toml")).contains("er ="));
}

#[test]
fn disposable_environments_apply_data_loss_and_walk() {
    let toml = |extra: &str| format!("[env.dev]\nurl = \"sqlite://dev.db\"\nschema = \"schema\"\n{extra}");
    let dir = project("disposable", &toml(""), &format!("{ONE_TABLE}{OTHER_TABLE}"));
    ok(&dir, &["apply", "--auto-approve"]);
    std::fs::write(dir.join("schema/s.hcl"), ONE_TABLE).unwrap();

    // The local file can't make an environment disposable unless ruin.toml allows it.
    std::fs::write(dir.join("ruin.local.toml"), "[env.dev]\ndisposable = true\n").unwrap();
    let err = stderr(&ruin(&dir, &["plan"]));
    assert!(err.contains("must not make a shared database disposable"), "{err}");
    std::fs::write(dir.join("ruin.toml"), toml("allow_local_disposable = true\n")).unwrap();
    let out = ok(&dir, &["plan"]);
    assert!(
        out.contains(
            "[env.dev] is disposable (ruin.local.toml), so `ruin apply` applies it without --allow-destructive"
        ),
        "{out}"
    );
    assert!(out.contains("The database has objects the schema files don't declare: table u."), "{out}");
    assert!(out.contains("To match these files: ruin apply\n"), "{out}");
    // Deferring still defers when asked.
    let out = ok(&dir, &["apply", "--auto-approve", "--apply-non-destructive"]);
    assert!(out.contains("Deferred destructive changes") && out.contains("drop table u"), "{out}");
    let out = ok(&dir, &["apply", "--auto-approve"]);
    assert!(out.contains("Note: [env.dev] is disposable (ruin.local.toml): applying the data loss"), "{out}");
    assert!(out.contains("1 destroyed"), "{out}");

    // Committed `disposable = true` walks lifecycle features without --walk.
    let stage = |s: &str| format!("{}disposable = true\n[env.dev.features]\ner = \"{s}\"\n", toml(""));
    let dir = project("disposable-walk", &stage("off"), RENAME);
    ok(&dir, &["apply", "--auto-approve"]);
    std::fs::write(dir.join("ruin.toml"), stage("contract")).unwrap();
    let out = ok(&dir, &["apply", "--auto-approve"]);
    assert!(
        out.contains("as successive applies would ([env.dev] is disposable (ruin.toml)): 3 steps"),
        "{out}"
    );
    assert!(out.contains("Step 3 of 3: er: migrate -> contract"), "{out}");
    assert!(ok(&dir, &["plan"]).contains("No changes"));
    let out = ok(&dir, &["features"]);
    assert!(out.contains("Disposable: dev"), "{out}");
}

#[test]
fn disposable_does_not_cover_another_checkouts_database() {
    let mine = project("disposable-mine", "", ONE_TABLE);
    let db = mine.join("dev.db");
    std::fs::write(mine.join("ruin.toml"), claimed_toml("tessera", &db)).unwrap();
    std::fs::write(mine.join("schema/s.hcl"), format!("{ONE_TABLE}{OTHER_TABLE}")).unwrap();
    ok(&mine, &["apply", "--auto-approve"]);

    let theirs = project("disposable-theirs", "", ONE_TABLE);
    let toml = claimed_toml("tessera", &db).replace("[env.prod]", "disposable = true\n[env.prod]");
    std::fs::write(theirs.join("ruin.toml"), toml).unwrap();
    let out = ruin(&theirs, &["apply", "--auto-approve"]);
    assert!(!out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout
            .contains("last applied from another checkout, so its data loss still needs --allow-destructive"),
        "{stdout}"
    );
    assert!(stderr(&out).contains("refusing to apply: the plan deletes data"), "{}", stderr(&out));
}

#[test]
fn plans_say_whether_the_database_is_behind_or_ahead() {
    let toml = "[env.dev]\nurl = \"sqlite://dev.db\"\nschema = \"schema\"\n";
    let dir = project("behind", toml, ONE_TABLE);
    ok(&dir, &["apply", "--auto-approve"]);
    std::fs::write(dir.join("schema/s.hcl"), format!("{ONE_TABLE}{OTHER_TABLE}")).unwrap();
    let out = ok(&dir, &["plan"]);
    assert!(
        out.contains("\nYour database is behind the schema files: 1 table to add. Run: ruin apply\n"),
        "{out}"
    );
    let out = ok(&dir, &["-e", "dev", "plan"]);
    assert!(out.contains("Run: ruin apply -e dev\n"), "{out}");
    ok(&dir, &["apply", "--auto-approve"]);
    assert!(!ok(&dir, &["plan"]).contains("behind"));

    // Objects only in the database are named, with the flag dropping them needs.
    rusqlite::Connection::open(dir.join("dev.db"))
        .unwrap()
        .execute_batch("CREATE TABLE experiments (id INT); ALTER TABLE t ADD COLUMN scratch TEXT")
        .unwrap();
    let out = ok(&dir, &["plan"]);
    assert!(
        out.contains(
            "The database has objects the schema files don't declare: table experiments, column t.scratch."
        ),
        "{out}"
    );
    assert!(out.contains("To match these files: ruin apply --allow-destructive\n"), "{out}");
    assert!(!out.contains("behind"), "{out}");
}

#[test]
fn plans_point_at_finished_features_left_in_the_database() {
    let dir = project("behind-finished", &sqlite_toml("expand").replace("f = ", "er = "), RENAME);
    ok(&dir, &["-F", "er=off", "apply", "--auto-approve"]);
    ok(&dir, &["-F", "er=expand", "apply", "--auto-approve"]);
    // A teammate finished er; this database is still at expand.
    std::fs::write(dir.join("ruin.toml"), "[env.dev]\nurl = \"sqlite://dev.db\"\nschema = \"schema\"\n")
        .unwrap();
    std::fs::write(
        dir.join("schema/s.hcl"),
        RENAME
            .replace("feature \"er\" { lifecycle = true }\n", "")
            .replace("    replaces {\n      column  = column.email\n      feature = er\n    }\n", ""),
    )
    .unwrap();
    let out = ok(&dir, &["plan"]);
    assert!(out.contains("column users.email"), "{out}");
    assert!(
        out.contains("recorded lifecycle feature(s) er (at expand) that the schema files no longer declare"),
        "{out}"
    );
}

#[test]
fn walks_run_the_prechecks_of_every_step() {
    let dir = project(
        "walk-precheck",
        &sqlite_toml("off"),
        r#"feature "f" { lifecycle = true }
table "t" {
  column "id" { type = int }
  column "a" {
    type  = text
    until = f
  }
  column "b" {
    type = text
    null = false
    from {
      feature  = f.expand
      backfill = column.a
    }
  }
  primary_key { columns = [column.id] }
}
"#,
    );
    ok(&dir, &["apply", "--auto-approve"]);
    rusqlite::Connection::open(dir.join("dev.db"))
        .unwrap()
        .execute_batch("INSERT INTO t (id, a) VALUES (1, 'x'), (7, NULL)")
        .unwrap();
    std::fs::write(dir.join("ruin.toml"), sqlite_toml("contract")).unwrap();
    // Only contract's NOT NULL meets the row the backfills leave NULL: the walk's last step.
    let out = ruin(&dir, &["apply", "--walk", "--auto-approve", "--allow-destructive=f"]);
    assert!(!out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("FAILS  t: b NOT NULL: 1 row is NULL"), "{stdout}");
    assert!(stdout.contains("The walk stopped at step 3 of 3"), "{stdout}");
    assert!(stderr(&out).contains("existing rows violate 1 constraint(s)"), "{}", stderr(&out));
    assert!(ok(&dir, &["features", "--live"]).contains("contract (db at migrate: apply pending)"));
}

const APP_FLAGS: &str = r#"feature "continuity" {
  default     = false
  description = "Continuity page"
}
feature "er" { lifecycle = true }
table "users" {
  column "id" { type = int }
  primary_key { columns = [column.id] }
}
"#;

fn app_reads(dir: &Path, feature: &str) -> String {
    let conn = rusqlite::Connection::open(dir.join("dev.db")).unwrap();
    conn.query_row("SELECT value FROM _ruin_features WHERE name = ?1", [feature], |r| r.get(0)).unwrap()
}

#[test]
fn feature_values_are_published_for_applications() {
    let toml = "[env.dev]\nurl = \"sqlite://dev.db\"\nschema = \"schema\"\n\
                [env.prod]\nurl = \"sqlite://prod.db\"\nschema = \"schema\"\n";
    let dir = project("app-flags", toml, APP_FLAGS);
    let out = ok(&dir, &["apply", "--auto-approve"]);
    assert!(out.contains("Feature values for applications (_ruin_features):"), "{out}");
    assert!(out.contains("+ continuity (flag) = off") && out.contains("+ er (lifecycle) = off"), "{out}");
    assert_eq!(app_reads(&dir, "continuity"), "off");
    assert_eq!(ruin(&dir, &["plan", "--detailed-exitcode"]).status.code(), Some(0));

    // A flag only the app reads: `feature set` writes ruin.toml and applies the row, no DDL.
    let out = ruin(&dir, &["plan", "-F", "continuity=on", "--detailed-exitcode"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(2), "{stdout}");
    assert!(
        stdout.contains("No schema changes.") && stdout.contains("~ continuity (flag): off -> on"),
        "{stdout}"
    );
    assert!(stdout.contains("behind the schema files: flag continuity off -> on"), "{stdout}");
    // Apps see it change, so it is confirmed like a schema change.
    let out = ruin(&dir, &["apply", "-F", "continuity=on"]);
    assert!(stderr(&out).contains("apply needs confirmation"), "{}", stderr(&out));
    let out = ok(&dir, &["feature", "set", "continuity", "on", "--auto-approve"]);
    assert!(out.contains("Recorded continuity = on (no schema changes needed)."), "{out}");
    assert_eq!(app_reads(&dir, "continuity"), "on");
    assert!(read(dir.join("ruin.toml")).contains("continuity = true"));

    // Lifecycle rows follow the recorded stage; a personal override lands in this database only.
    ok(&dir, &["feature", "advance", "er", "--local", "--auto-approve"]);
    assert_eq!(app_reads(&dir, "er"), "expand");

    // Deploy scripts: JSON and env exports.
    let json: serde_json::Value = serde_json::from_str(&ok(&dir, &["features", "--json", "--live"])).unwrap();
    assert_eq!(json["format"], 1);
    let dev = &json["environments"]["dev"]["features"];
    assert_eq!(dev["continuity"]["value"], "on");
    assert_eq!(dev["continuity"]["source"], "ruin.toml");
    assert_eq!(dev["continuity"]["description"], "Continuity page");
    assert_eq!(dev["continuity"]["database"]["value"], "on");
    assert_eq!(dev["er"]["kind"], "lifecycle");
    assert_eq!(dev["er"]["source"], "ruin.local.toml");
    assert_eq!(dev["er"]["database"]["value"], "expand");
    assert!(json["environments"]["prod"]["database_error"].is_string(), "{json}");
    let prod: serde_json::Value =
        serde_json::from_str(&ok(&dir, &["features", "--json", "-e", "prod"])).unwrap();
    assert_eq!(prod["environments"].as_object().unwrap().len(), 1);
    assert!(prod["environments"]["prod"]["features"]["continuity"].get("database").is_none());

    let out = ok(&dir, &["features", "-e", "dev", "--env-exports", "--prefix", "APP_", "--live"]);
    assert_eq!(out, "export APP_CONTINUITY=true\nexport APP_ER=expand\n");
    let out = ruin(&dir, &["features", "--env-exports"]);
    assert!(stderr(&out).contains("--env-exports needs the environment named with -e"), "{}", stderr(&out));
    let out = ruin(&dir, &["features", "-e", "prod", "--env-exports", "--live"]);
    assert!(stderr(&out).contains("environment prod: cannot read the database"), "{}", stderr(&out));

    // `features --live` compares flags with what the database holds.
    let edited = read(dir.join("ruin.toml")).replace("continuity = true", "continuity = false");
    std::fs::write(dir.join("ruin.toml"), edited).unwrap();
    let out = ok(&dir, &["features", "--live"]);
    assert!(out.contains("off (db says on: apply pending)"), "{out}");
    // `-e` limits the table to one environment.
    let out = ok(&dir, &["features", "-e", "prod"]);
    assert!(out.lines().next().unwrap().ends_with("prod") && !out.contains("dev"), "{out}");
    assert!(stderr(&ruin(&dir, &["features", "-e", "qa"])).contains("environment `qa` is not defined"));
}

/// Plans name the operations that belong together and what each locks; `-v` adds every
/// statement's locks to the SQL, and saved plans work their locks out again (a file from before
/// locks were recorded still applies).
#[test]
fn plans_explain_linked_steps_and_locks() {
    let table = |check: &str| {
        format!(
            r#"table "orders" {{
  column "id" {{ type = int }}
  column "status" {{ type = varchar(20) }}
  primary_key {{ columns = [column.id] }}
  check "status_known" {{ expr = sql("{check}") }}
}}
view "open_orders" {{ sql = "SELECT id FROM orders WHERE status = 'open'" }}
"#
        )
    };
    let toml = "[env.dev]\nurl = \"sqlite://dev.db\"\nschema = \"schema\"\n";
    let dir = project("explain-locks", toml, &table("status IN ('open', 'paid')"));
    ok(&dir, &["apply", "--auto-approve"]);
    std::fs::write(dir.join("schema/s.hcl"), table("status IN ('open', 'paid', 'void')")).unwrap();

    let out = ok(&dir, &["plan"]);
    assert!(out.contains("lock: write lock on the database: writes wait while it rewrites orders"), "{out}");
    assert!(out.contains("Linked steps:\n  rebuild table orders (#0, #1, #2)"), "{out}");
    assert!(out.contains("Note: SQLite applies the plan in one transaction"), "{out}");
    assert!(!out.contains("-- lock:"), "{out}");

    let verbose = ok(&dir, &["plan", "-v"]);
    assert!(
        verbose.contains("-- lock: write lock on the database: writes wait while it rewrites orders"),
        "{verbose}"
    );

    ok(&dir, &["plan", "--out", "plan.json"]);
    let saved = std::fs::read_to_string(dir.join("plan.json")).unwrap();
    assert!(saved.contains("\"locks\"") && saved.contains("\"groups\""), "{saved}");
    // As a file written before plans recorded locks and linked steps.
    let mut json: serde_json::Value = serde_json::from_str(&saved).unwrap();
    json["logical"].as_object_mut().unwrap().remove("groups");
    for step in json["physical"]["steps"].as_array_mut().unwrap() {
        step.as_object_mut().unwrap().remove("locks");
    }
    std::fs::write(dir.join("plan.json"), json.to_string()).unwrap();
    let applied = ok(&dir, &["apply", "plan.json"]);
    assert!(applied.contains("lock: write lock on the database"), "{applied}");
}

const ACCOUNTS: &str = r#"
table "accounts" {
  column "id" { type = int }
  column "status" { type = enum.account_status }
  primary_key { columns = [column.id] }
}
"#;

fn account_status(dir: &Path) -> String {
    rusqlite::Connection::open(dir.join("dev.db"))
        .unwrap()
        .query_row("SELECT status FROM accounts WHERE id = 1", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn a_one_shot_enum_value_rename_moves_rows_and_then_suggests_removing_the_hint() {
    let toml = "[env.dev]\nurl = \"sqlite://dev.db\"\nschema = \"schema\"\n";
    let schema = |values: &str| format!("enum \"account_status\" {{\n  values = [{values}]\n}}\n{ACCOUNTS}");
    let dir = project("enum-rename", toml, &schema("\"pending\", \"active\""));
    ok(&dir, &["apply", "--auto-approve"]);
    rusqlite::Connection::open(dir.join("dev.db"))
        .unwrap()
        .execute_batch("INSERT INTO accounts VALUES (1, 'active'), (2, 'pending')")
        .unwrap();

    // Without the hint, removing the value is refused by the pre-checks: rows still hold it.
    std::fs::write(dir.join("schema/s.hcl"), schema("\"pending\", \"enabled\"")).unwrap();
    let out = ruin(&dir, &["plan"]);
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stdout));

    let hinted = schema("\"pending\", \"enabled\"")
        .replace("values = [", "renamed_values = { active = \"enabled\" }\n  values = [");
    std::fs::write(dir.join("schema/s.hcl"), &hinted).unwrap();
    let out = ok(&dir, &["plan"]);
    assert!(
        out.contains("rewrite values of accounts.status") && out.contains("\"active\" -> \"enabled\""),
        "{out}"
    );
    assert!(out.contains("app versions still writing \"active\" fail"), "{out}");
    assert!(!out.contains("has run on this database"), "{out}");
    ok(&dir, &["apply", "--auto-approve"]);
    assert_eq!(account_status(&dir), "enabled");

    let out = ok(&dir, &["plan"]);
    assert!(out.contains("No changes"), "{out}");
    assert!(
        out.contains("enum account_status: renamed_values { active = \"enabled\" } has run on this database"),
        "{out}"
    );
}

#[test]
fn a_lifecycle_enum_value_rename_walks_and_finishes() {
    let schema = format!(
        "feature \"f\" {{ lifecycle = true }}\nenum \"account_status\" {{\n  values = [\"pending\", \"enabled\"]\n  \
         rename_values {{\n    feature = f\n    values  = {{ active = \"enabled\" }}\n  }}\n}}\n{ACCOUNTS}"
    );
    let dir = project("enum-rename-lifecycle", &sqlite_toml("off"), &schema);
    ok(&dir, &["apply", "--auto-approve"]);
    rusqlite::Connection::open(dir.join("dev.db"))
        .unwrap()
        .execute_batch("INSERT INTO accounts VALUES (1, 'active')")
        .unwrap();
    std::fs::write(dir.join("ruin.toml"), sqlite_toml("contract")).unwrap();
    let out = ok(&dir, &["apply", "--walk", "--auto-approve"]);
    assert!(out.contains("rewrite values of accounts.status") && out.contains("[f]"), "{out}");
    assert!(ok(&dir, &["plan"]).contains("No changes"));
    assert_eq!(account_status(&dir), "enabled");

    let out = ok(&dir, &["feature", "finish", "f", "--yes"]);
    assert!(out.contains("-  rename_values {"), "{out}");
    let written = std::fs::read_to_string(dir.join("schema/s.hcl")).unwrap();
    assert!(!written.contains("rename_values") && !written.contains("feature"), "{written}");
    assert!(ok(&dir, &["plan"]).contains("No changes"));
}

const STATUS_ROLE: &str = r#"
role "status_page" {
  login = true
}
grant {
  role       = role.status_page
  privileges = ["select"]
  on         = [table.t]
}
"#;

/// SQLite has no roles: role and grant blocks are left out of its plans, with a note, and do not
/// count as changes.
#[test]
fn roles_on_sqlite_are_left_out_with_a_note() {
    let dir = project("roles-sqlite", PLAIN_TOML, &format!("{ONE_TABLE}{STATUS_ROLE}"));
    let out = ok(&dir, &["apply", "--auto-approve"]);
    assert!(
        out.contains("Note: role and grant blocks are left out: sqlite has no roles or privileges."),
        "{out}"
    );
    assert!(!out.contains("create role"), "{out}");
    let out = ruin(&dir, &["plan", "--detailed-exitcode"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains("No changes") && stdout.contains("left out"), "{stdout}");
}

/// `ruin diff` takes FROM's roles as managed: changing a grant is a revoke and a grant, not an
/// adoption.
#[test]
fn diff_plans_role_changes() {
    let dir = project("roles-diff", PLAIN_TOML, &format!("{ONE_TABLE}{STATUS_ROLE}"));
    std::fs::create_dir_all(dir.join("next")).unwrap();
    std::fs::write(
        dir.join("next/s.hcl"),
        format!(
            "{ONE_TABLE}{}",
            STATUS_ROLE.replace("[\"select\"]", "[\"insert\"]").replace("login = true", "login = false")
        ),
    )
    .unwrap();
    let out = ok(&dir, &["diff", "schema", "next", "--dialect", "postgres"]);
    assert!(out.contains("~ alter role status_page"), "{out}");
    assert!(out.contains("- revoke select on t from status_page"), "{out}");
    assert!(out.contains("! revokes access: status_page can no longer select from t"), "{out}");
    assert!(out.contains("+ grant insert on t to status_page"), "{out}");
    assert!(out.contains("REVOKE SELECT ON \"t\" FROM \"status_page\";"), "{out}");
    assert!(!out.contains("adopt"), "{out}");
}

#[test]
fn a_table_split_walks_and_finishes() {
    let schema = r#"feature "f" { lifecycle = true }

table "users" {
  column "id" { type = int }
  # Moves to user_profiles.
  column "bio" { type = text }
  index "users_bio_idx" { columns = [column.bio] }

  primary_key { columns = [column.id] }
}

table "user_profiles" {
  from { feature = f }

  column "user_id" { type = int }
  column "bio" {
    type = text
    replaces {
      column  = table.users.column.bio
      feature = f
    }
  }

  primary_key { columns = [column.user_id] }
  foreign_key "user_profiles_user_id_fkey" {
    columns    = [column.user_id]
    references = [table.users.column.id]
    on_delete  = cascade
  }
}
"#;
    let dir = project("table-split", &sqlite_toml("off"), schema);
    let out = ok(&dir, &["apply", "--auto-approve"]);
    assert!(out.contains("users_bio_idx on column bio is removed with it"), "{out}");
    rusqlite::Connection::open(dir.join("dev.db"))
        .unwrap()
        .execute_batch("INSERT INTO users VALUES (1, 'a'), (2, NULL)")
        .unwrap();
    std::fs::write(dir.join("ruin.toml"), sqlite_toml("contract")).unwrap();
    let out = ok(&dir, &["apply", "--walk", "--auto-approve", "--allow-destructive=f"]);
    assert!(out.contains("copy bio from users to user_profiles") && out.contains("[f]"), "{out}");
    assert!(ok(&dir, &["plan"]).contains("No changes"));
    let bio: String = rusqlite::Connection::open(dir.join("dev.db"))
        .unwrap()
        .query_row("SELECT bio FROM user_profiles WHERE user_id = 1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(bio, "a");

    ok(&dir, &["feature", "finish", "f", "--yes"]);
    let written = std::fs::read_to_string(dir.join("schema/s.hcl")).unwrap();
    for gone in ["replaces", "feature", "users_bio_idx", "column \"bio\" { type = text }", "Moves to"] {
        assert!(!written.contains(gone), "{gone}:\n{written}");
    }
    assert!(written.contains("column \"bio\" {\n    type = text\n  }"), "{written}");
    assert!(ok(&dir, &["plan"]).contains("No changes"));
}

/// A database built from scratch and shipped keeps none of ruin's tables (reported from real
/// use: nible dropped them by hand); planning against it still works.
#[test]
fn apply_no_state_leaves_no_bookkeeping() {
    let toml = "[env.dev]\nurl = \"sqlite://dev.db\"\nschema = \"schema\"\n";
    let dir = project("no-state", toml, ONE_TABLE);
    let out = ok(&dir, &["apply", "--auto-approve", "--no-state"]);
    assert!(out.contains("Removed ruin's own tables"), "{out}");
    let conn = rusqlite::Connection::open(dir.join("dev.db")).unwrap();
    let names: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(names, ["t"]);
    let out = ok(&dir, &["plan"]);
    assert!(out.contains("No changes"), "{out}");

    // Data steps run once, which needs the record.
    std::fs::write(dir.join("schema/s.hcl"), format!("{ONE_TABLE}{RETIRE_STEP}")).unwrap();
    let out = ruin(&dir, &["apply", "--auto-approve", "--no-state"]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("data step retire"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// #52: forcing a `replaces` feature back from contract recreates the old column, empty.
#[test]
fn forced_back_from_contract_recreates_the_old_column() {
    let dir = project("forced-back", COMMENTED_TOML, RENAME);
    ok(&dir, &["apply", "--auto-approve"]);
    let conn = rusqlite::Connection::open(dir.join("dev.db")).unwrap();
    conn.execute("INSERT INTO users (id, email) VALUES (1, 'a')", []).unwrap();
    for _ in 0..3 {
        ok(&dir, &["feature", "advance", "er", "--auto-approve", "--allow-destructive=er"]);
    }
    let out = ruin(&dir, &["feature", "set", "er", "migrate", "--auto-approve"]);
    assert!(stderr(&out).contains("pass --allow-backward to force it"), "{}", stderr(&out));
    let out = ok(&dir, &["feature", "set", "er", "migrate", "--auto-approve", "--allow-backward"]);
    assert!(out.contains("Recorded er = migrate") || out.contains("Apply complete!"), "{out}");
    let email: Option<String> =
        conn.query_row("SELECT email FROM users WHERE id = 1", [], |r| r.get(0)).unwrap();
    assert_eq!(email, None);
    // Back to off needs the old column filled: its NOT NULL returns there.
    let out = ruin(
        &dir,
        &["feature", "set", "er", "off", "--auto-approve", "--allow-backward", "--allow-destructive=er"],
    );
    assert!(stderr(&out).contains("existing rows violate"), "{}", stderr(&out));
    let out = ok(&dir, &["feature", "advance", "er", "--auto-approve", "--allow-destructive=er"]);
    assert!(out.contains("Apply complete!"), "{out}");
}

/// A finished feature's stage record outlives it; a new `replaces` reusing its name must still
/// have its typo'd old column caught, not recreated empty while the real one is dropped.
#[test]
fn stale_contract_record_keeps_the_typo_check() {
    let dir =
        project("stale-contract", COMMENTED_TOML, &RENAME.replace("column \"legacy\"", "column \"phone\""));
    ok(&dir, &["apply", "--auto-approve"]);
    for _ in 0..3 {
        ok(&dir, &["feature", "advance", "er", "--auto-approve", "--allow-destructive=er"]);
    }
    ok(&dir, &["feature", "finish", "er", "--yes", "--force"]);
    ok(&dir, &["apply", "--auto-approve"]);
    let reused = r#"feature "er" { lifecycle = true }
table "users" {
  column "id" { type = int }
  column "email_address" {
    type = varchar(255)
    null = false
  }
  column "phone_number" {
    type = text
    replaces {
      column  = column.phnoe
      feature = er
    }
  }
  primary_key { columns = [column.id] }
}
"#;
    std::fs::write(dir.join("schema/s.hcl"), reused).unwrap();
    let out = ruin(&dir, &["plan", "--allow-backward"]);
    assert!(stderr(&out).contains("users.phnoe is the column a `replaces` replaces"), "{}", stderr(&out));
}

/// #53: rolling back a feature and one that requires it takes one `feature set`.
#[test]
fn feature_set_moves_several_features_together() {
    let schema = r#"feature "f" { lifecycle = true }
feature "g" {
  lifecycle = true
  requires  = [feature.f.contract]
}
table "users" {
  column "id" { type = int }
  column "email_address" {
    type = text
    replaces {
      column  = column.email
      feature = f
    }
  }
  column "nick" {
    type = text
    from { feature = g.expand }
  }
  primary_key { columns = [column.id] }
}
"#;
    let dir = project("set-several", COMMENTED_TOML, schema);
    ok(&dir, &["apply", "--auto-approve"]);
    for _ in 0..3 {
        ok(&dir, &["feature", "advance", "f", "--auto-approve", "--allow-destructive=f"]);
    }
    ok(&dir, &["feature", "advance", "g", "--auto-approve"]);
    // f alone breaks g's requirement.
    let out = ruin(&dir, &["feature", "set", "f", "migrate", "--auto-approve", "--allow-backward"]);
    let err = stderr(&out);
    assert!(err.contains("requires f at contract"), "{err}");
    assert!(err.contains("in one apply: `ruin feature set f migrate g off`"), "{err}");
    let out = ruin(&dir, &["feature", "set", "g", "off", "f"]);
    assert!(stderr(&out).contains("takes NAME VALUE pairs; `f` has no value"), "{}", stderr(&out));
    let out = ruin(&dir, &["feature", "set", "g", "off", "g", "expand"]);
    assert!(stderr(&out).contains("g is given twice"), "{}", stderr(&out));
    // A failed apply restores both.
    let before = read(dir.join("ruin.toml"));
    let out = ruin(&dir, &["feature", "set", "g", "off", "f", "migrate", "--auto-approve"]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("g, f are back as they were"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(read(dir.join("ruin.toml")), before);
    // --plan-only plans both and leaves ruin.toml as it was.
    let out = ok(
        &dir,
        &[
            "feature",
            "set",
            "g",
            "off",
            "f",
            "migrate",
            "--plan-only",
            "--allow-backward",
            "--allow-destructive=g",
        ],
    );
    assert!(out.contains("drop column users.nick") && out.contains("add column users.email"), "{out}");
    assert!(out.contains("Run `ruin feature set g off f migrate` to apply"), "{out}");
    assert_eq!(read(dir.join("ruin.toml")), before);
    // Together, in one apply.
    let out = ok(
        &dir,
        &[
            "feature",
            "set",
            "g",
            "off",
            "f",
            "migrate",
            "--auto-approve",
            "--allow-backward",
            "--allow-destructive=g",
        ],
    );
    assert!(out.contains("Set g = \"off\""), "{out}");
    assert!(out.contains("Set f = \"migrate\""), "{out}");
    let toml = read(dir.join("ruin.toml"));
    assert!(toml.contains("f = \"migrate\"") && toml.contains("g = \"off\""), "{toml}");
    let out = ok(&dir, &["features", "--live"]);
    assert!(out.contains("migrate") && !out.contains("db:"), "{out}");
    assert!(ok(&dir, &["plan"]).contains("No changes"));
}

#[test]
fn rollbacks_follow_the_sync_mode() {
    let schema = RENAME.replace("feature = er\n", "feature = er\n      sync    = \"forward\"\n");
    let dir = project("rollback-sync", COMMENTED_TOML, &schema);
    ok(&dir, &["apply", "--auto-approve"]);
    let out = ok(&dir, &["feature", "advance", "er", "--auto-approve"]);
    assert!(out.contains("App versions at expand: the old and the new app version side by side"), "{out}");
    let out = ok(&dir, &["feature", "advance", "er", "--plan-only"]);
    assert!(out.contains("App versions at migrate: only the new app version"), "{out}");

    // Writes the new version makes reach only email_address: rolling back would lose them.
    let out = ruin(&dir, &["feature", "set", "er", "off", "--auto-approve", "--allow-destructive=er"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(
        err.contains("rolling back from expand to off would lose writes: users.email -> users.email_address")
    );
    assert!(err.contains("--allow-backward to roll back anyway"), "{err}");
    assert!(read(dir.join("ruin.toml")).contains("er = \"expand\""));
    // --allow-skip still lifts it, with a deprecation warning.
    let out =
        ok(&dir, &["feature", "set", "er", "off", "--plan-only", "--allow-destructive=er", "--allow-skip"]);
    assert!(out.contains("--allow-skip permitting a backward stage move is deprecated"), "{out}");
    // Forced, through `feature set`.
    let out = ok(
        &dir,
        &["feature", "set", "er", "off", "--auto-approve", "--allow-destructive=er", "--allow-backward"],
    );
    assert!(out.contains("rolled back from expand"), "{out}");
}

/// `b replaces a` under f, `c replaces b` under g: a chained rename.
const CHAIN: &str = r#"feature "f" { lifecycle = true }
feature "g" {
  lifecycle = true
  requires  = [feature.f.contract]
}
table "t" {
  column "id" { type = int }
  column "b" {
    type = text
    replaces {
      column  = column.a
      feature = f
    }
  }
  column "c" {
    type = text
    replaces {
      column  = column.b
      feature = g
    }
  }
  primary_key { columns = [column.id] }
}
"#;

#[test]
fn features_touching_one_column_need_an_order() {
    let toml = "[env.dev]\nurl = \"sqlite://dev.db\"\nschema = \"schema\"\n";
    let unordered = CHAIN.replace("  requires  = [feature.f.contract]\n", "");
    let dir = project("requires-unordered", toml, &unordered);
    let out = ruin(&dir, &["validate"]);
    let err = stderr(&out);
    assert!(
        err.contains("table t, column b: lifecycle features f and g both change it, and neither waits"),
        "{err}"
    );
    assert!(err.contains("requires = [feature.f.contract]"), "{err}");
    // An earlier stage doesn't order them: g's contract would drop b while f's new app uses it.
    let early = CHAIN.replace("feature.f.contract", "feature.f.expand");
    let dir = project("requires-early", toml, &early);
    assert!(stderr(&ruin(&dir, &["validate"])).contains("neither waits for the other's contract"));

    // Cycles and unknown names are refused.
    let cycle = CHAIN.replace(
        "feature \"f\" { lifecycle = true }",
        "feature \"f\" {\n  lifecycle = true\n  requires = [feature.g.expand]\n}",
    );
    let dir = project("requires-cycle", toml, &cycle);
    assert!(stderr(&ruin(&dir, &["validate"])).contains("cycle (f -> g -> f)"));
    let unknown = CHAIN.replace("feature.f.contract", "feature.h.contract");
    let dir = project("requires-unknown", toml, &unknown);
    assert!(stderr(&ruin(&dir, &["validate"])).contains("requires unknown feature `h`"));
}

#[test]
fn feature_requirements_hold_per_environment() {
    let toml = "[env.dev]\nurl = \"sqlite://dev.db\"\nschema = \"schema\"\n\n[env.prod]\nurl = \"sqlite://prod.db\"\nschema = \"schema\"\n[env.prod.features]\nf = \"expand\"\n";
    let dir = project("requires", toml, CHAIN);
    ok(&dir, &["validate"]);
    ok(&dir, &["apply", "--auto-approve"]);

    // g waits for f, and says so.
    let out = ok(&dir, &["features"]);
    assert!(out.contains("off (blocked: requires f.contract)"), "{out}");
    let out = ruin(&dir, &["feature", "advance", "g", "--auto-approve"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("it requires f at contract or later, and f would be at off"),
        "{}",
        stderr(&out)
    );
    assert!(!read(dir.join("ruin.toml")).contains("g ="), "ruin.toml untouched");
    // validate reports an environment set out of order, naming the requirement.
    let out = ruin(&dir, &["-e", "prod", "-F", "g=expand", "validate"]);
    assert!(
        stderr(&out).contains("feature g would be at expand, but it requires f at contract"),
        "{}",
        stderr(&out)
    );
    // validate still checks that g can reach contract (with f there too).
    ok(&dir, &["-e", "prod", "validate"]);

    // A walk takes f to contract before g leaves off.
    let out = ok(
        &dir,
        &[
            "-F",
            "f=contract",
            "-F",
            "g=contract",
            "apply",
            "--walk",
            "--auto-approve",
            "--allow-destructive=f,g",
        ],
    );
    assert!(out.contains("Step 2 of 5: f: expand -> migrate\n"), "{out}");
    assert!(out.contains("Step 3 of 5: f: migrate -> contract, g: off -> expand"), "{out}");
    assert!(ok(&dir, &["-F", "f=contract", "-F", "g=contract", "plan"]).contains("No changes"));
}

#[test]
fn tighten_fills_a_column_replaces_adds() {
    let schema = r#"feature "f" { lifecycle = true }
table "t" {
  column "id" { type = int }
  column "nick" { type = text }
  column "name" {
    type = text
    null = false
    replaces {
      column  = column.nick
      feature = f
    }
    tighten {
      feature = f
      fill    = "anon"
    }
  }
  primary_key { columns = [column.id] }
}
"#;
    let before = r#"table "t" {
  column "id" { type = int }
  column "nick" { type = text }
  primary_key { columns = [column.id] }
}
"#;
    let dir =
        project("tighten-replaces", "[env.dev]\nurl = \"sqlite://dev.db\"\nschema = \"schema\"\n", before);
    ok(&dir, &["apply", "--auto-approve"]);
    let db = || rusqlite::Connection::open(dir.join("dev.db")).unwrap();
    db().execute_batch("INSERT INTO t (id, nick) VALUES (1, 'ann'), (2, NULL)").unwrap();
    std::fs::write(dir.join("schema/s.hcl"), schema).unwrap();
    ok(&dir, &["validate"]);
    ok(&dir, &["-F", "f=expand", "apply", "--auto-approve"]);
    ok(&dir, &["-F", "f=migrate", "apply", "--auto-approve"]);
    // The copy runs, then the fill covers the rows whose old value is NULL, so contract tightens.
    let out = ok(&dir, &["-F", "f=contract", "apply", "--auto-approve", "--allow-destructive=f"]);
    assert!(out.contains("Apply complete!"), "{out}");
    let rows: Vec<(i64, String)> = db()
        .prepare("SELECT id, name FROM t ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows, vec![(1, "ann".to_string()), (2, "anon".to_string())]);

    // Under another feature, it needs an order like any other two features on one column.
    let other =
        schema.replace("    tighten {\n      feature = f", "    tighten {\n      feature = h").replace(
            "feature \"f\" { lifecycle = true }",
            "feature \"f\" { lifecycle = true }\nfeature \"h\" { lifecycle = true }",
        );
    std::fs::write(dir.join("schema/s.hcl"), other).unwrap();
    assert!(stderr(&ruin(&dir, &["validate"])).contains("lifecycle features f and h both change it"));
}

#[test]
fn requires_added_while_out_of_order_can_be_put_right() {
    let schema = r#"feature "f" { lifecycle = true }
feature "g" { lifecycle = true }
table "t" {
  column "id" { type = int }
  column "x" {
    type = text
    from { feature = f }
  }
  column "y" {
    type = text
    from { feature = g }
  }
  primary_key { columns = [column.id] }
}
"#;
    let toml = "[env.dev]\nurl = \"sqlite://dev.db\"\nschema = \"schema\"\n[env.dev.features]\nf = \"expand\"\ng = \"expand\"\n";
    let dir = project("requires-late", toml, schema);
    ok(&dir, &["apply", "--auto-approve"]);
    // g is declared to need f's contract only now, with both at expand.
    let ordered = schema.replace(
        "feature \"g\" { lifecycle = true }",
        "feature \"g\" {\n  lifecycle = true\n  requires  = [feature.f.contract]\n}",
    );
    std::fs::write(dir.join("schema/s.hcl"), ordered).unwrap();

    // Nothing locks up: the state is shown and reported, and what doesn't make it worse runs.
    let out = ok(&dir, &["features", "--live"]);
    assert!(out.contains("expand (out of order: requires f.contract)"), "{out}");
    assert!(stderr(&ruin(&dir, &["validate"])).contains("features out of order in dev"));
    assert!(ok(&dir, &["plan"]).contains("No changes"));
    let out = ruin(&dir, &["feature", "advance", "g", "--auto-approve"]);
    assert!(stderr(&out).contains("requires f at contract"), "{}", stderr(&out));
    ok(&dir, &["feature", "advance", "f", "--auto-approve"]);
    ok(&dir, &["feature", "set", "g", "off", "--auto-approve", "--allow-destructive=g"]);
    ok(&dir, &["validate"]);
}

#[test]
fn examples_are_valid_in_every_environment() {
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    for entry in std::fs::read_dir(&examples).unwrap() {
        let dir = entry.unwrap().path();
        let config = std::fs::read_to_string(dir.join("ruin.toml")).unwrap();
        let envs = config.lines().filter_map(|l| l.strip_prefix("[env.")?.strip_suffix(']'));
        for env in envs.filter(|e| !e.contains('.')) {
            ok(&dir, &["validate", "-e", env]);
        }
    }
}

#[test]
fn reaching_contract_moves_required_features_along() {
    let toml = "[env.dev]\nurl = \"sqlite://dev.db\"\nschema = \"schema\"\n[env.dev.features]\nf = \"migrate\"\ng = \"off\"\n";
    let dir = project(
        "contract-requires",
        toml,
        r#"feature "f" { lifecycle = true }
feature "g" {
  lifecycle = true
  requires  = [feature.f.contract]
}
table "t" {
  column "id" { type = int }
  column "new" {
    type = text
    from { feature = f.contract }
  }
  primary_key { columns = [column.id] }
}
view "v" {
  sql = "SELECT id, new FROM t"
  from { feature = g }
}
"#,
    );
    // g at contract needs f at contract, which its `requires` puts there first: no order note.
    let out = ok(&dir, &["validate"]);
    assert!(!out.contains("Note") && !out.contains("Warning"), "{out}");
}

/// `examples/enum-to-lookup` end to end: planning at off ignores the lookup table's data block
/// (it follows its table), and expand creates and seeds the table before trying the transform
/// that reads it, rather than refusing the plan because the check ran first.
#[test]
fn enum_to_lookup_example_walks_every_stage() {
    let example =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/enum-to-lookup/schema/schema.hcl");
    let dir = project("enum-lookup", COMMENTED_TOML, &read(example));
    ok(&dir, &["apply", "--auto-approve"]);
    let db = || rusqlite::Connection::open(dir.join("dev.db")).unwrap();
    db().execute_batch("INSERT INTO orders (id, status) VALUES (1, 'paid'), (2, 'new')").unwrap();
    let out = ok(&dir, &["feature", "advance", "status_lookup", "--auto-approve"]);
    assert!(out.contains("Apply complete!"), "{out}");
    ok(&dir, &["feature", "advance", "status_lookup", "--auto-approve"]);
    let out = ok(
        &dir,
        &["feature", "advance", "status_lookup", "--auto-approve", "--allow-destructive=status_lookup"],
    );
    assert!(out.contains("Apply complete!"), "{out}");
    assert!(ok(&dir, &["plan"]).contains("No changes"));
    let ids: Vec<i64> = db()
        .prepare("SELECT status_id FROM orders ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(ids, [2, 1]);
}

/// `validate` checks every stage of a lifecycle feature, not only the environment's (#65): a view
/// reading a column of another view that the feature takes away at contract is an error, and a
/// view derived at another stage warns that its derived column is read-only there.
#[test]
fn validate_checks_views_at_every_stage() {
    let schema = r#"
feature "f" { lifecycle = true }
table "items" {
  column "id" { type = int }
  column "cents" { type = int }
  column "price" {
    type = decimal(10,2)
    replaces {
      column  = column.cents
      feature = f
      using   = sql("cents / 100.0")
    }
  }
  primary_key { columns = [column.id] }
}
view "prices" {
  sql = "SELECT id, price FROM items"
}
view "a" {
  sql = "SELECT id, price FROM items"
  before {
    feature = f
    sql     = "SELECT id, cents FROM items"
  }
}
view "b" {
  sql = "SELECT id, cents FROM a"
  until = f
}
"#;
    let dir = project("validate-stages", &sqlite_toml("expand"), schema);
    let out = ok(&dir, &["validate"]);
    assert!(
        out.contains(
            "Warning: view prices: price is read-only through the view on postgres and mysql until f reaches expand"
        ),
        "{out}"
    );
    let broken = schema.replace(
        "  sql = \"SELECT id, cents FROM a\"\n  until = f\n",
        "  sql = \"SELECT id, cents FROM a\"\n",
    );
    let dir = project("validate-stages-broken", &sqlite_toml("expand"), &broken);
    let out = ruin(&dir, &["validate"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    assert!(
        err.contains("feature f at contract") && err.contains("view b: reads a.cents, which does not exist"),
        "{err}"
    );
}

/// `feature finish` writes an old-form view's derived SQL as the environments' engine has it
/// (#65 review): the finished files plan no changes.
#[test]
fn finish_writes_derived_views_as_the_engine_has_them() {
    let schema = r#"
feature "f" { lifecycle = true }
table "items" {
  column "id" { type = int }
  column "ratio" { type = double }
  column "pct" {
    type = int
    replaces {
      column  = column.ratio
      feature = f
      using   = sql("ROUND(ratio * 100)")
      reverse = sql("pct / 100.0")
    }
  }
  primary_key { columns = [column.id] }
}
view "old_v" {
  sql = "SELECT id, ratio FROM items"
}
"#;
    let dir = project("finish-derived", &sqlite_toml("off"), schema);
    ok(&dir, &["apply", "--auto-approve"]);
    for _ in 0..3 {
        ok(&dir, &["feature", "advance", "f", "--auto-approve", "--allow-destructive=f"]);
    }
    ok(&dir, &["feature", "finish", "f", "--yes"]);
    let finished = std::fs::read_to_string(dir.join("schema/s.hcl")).unwrap();
    // Cast as the column's REAL affinity stores it (see `SqliteDialect::view_cast`).
    assert!(
        finished.contains("THEN CAST((items.pct / 100.0) AS REAL) ELSE (items.pct / 100.0) END AS ratio")
            && !finished.contains("ruin_cast"),
        "{finished}"
    );
    let out = ok(&dir, &["plan"]);
    assert!(out.contains("No changes"), "{out}\n{finished}");
}

/// A `*` view over a table a feature changes warns at every command, and stops the feature
/// leaving off as the database records it; a feature already past off goes on, and back (#65).
#[test]
fn star_views_stop_features_leaving_off() {
    let schema = r#"
feature "f" { lifecycle = true }
table "users" {
  column "id" { type = int }
  column "email_address" {
    type = text
    replaces {
      column  = column.email
      feature = f
    }
  }
  primary_key { columns = [column.id] }
}
"#;
    let star = format!("{schema}view \"v\" {{\n  sql = \"SELECT * FROM users\"\n}}\n");
    let dir = project("star-gate", &sqlite_toml("off"), &star);
    let out = ok(&dir, &["apply", "--auto-approve"]);
    assert!(out.contains("Warning: view v: selects * from users"), "{out}");
    let out = ok(&dir, &["validate"]);
    assert!(out.contains("Warning: view v: selects * from users"), "{out}");
    let refused = ruin(&dir, &["-F", "f=expand", "plan"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("view v: selects * from users"));

    // Begun without the view: it only warns, forward and back.
    let dir = project("star-begun", &sqlite_toml("off"), schema);
    ok(&dir, &["apply", "--auto-approve"]);
    ok(&dir, &["feature", "advance", "f", "--auto-approve"]);
    std::fs::write(dir.join("schema/s.hcl"), &star).unwrap();
    ok(&dir, &["feature", "advance", "f", "--auto-approve"]);
    ok(&dir, &["feature", "set", "f", "off", "--auto-approve", "--allow-destructive=f"]);
}

/// A project whose environments use different engines (SQLite dev, Postgres prod): SQLite reads
/// derived views uncast throughout, as `feature finish` can only write them for both engines, so
/// finishing changes nothing dev's readers see (#92 review): dev plans no changes after.
#[test]
fn mixed_engine_projects_read_derived_views_uncast() {
    let schema = r#"
feature "f" { lifecycle = true }
table "items" {
  column "id" { type = int }
  column "ratio" { type = double }
  column "pct" {
    type = int
    replaces {
      column  = column.ratio
      feature = f
      using   = sql("ROUND(ratio * 100)")
      reverse = sql("pct / 100.0")
    }
  }
  primary_key { columns = [column.id] }
}
view "new_v" {
  sql = "SELECT id, pct FROM items"
}
view "old_v" {
  sql = "SELECT id, ratio FROM items"
}
"#;
    let toml = "[env.dev]\nurl = \"sqlite://dev.db\"\nschema = \"schema\"\n[env.dev.features]\nf = \"off\"\n\
                [env.prod]\nurl = \"postgres://u:p@127.0.0.1:1/x\"\nschema = \"schema\"\n[env.prod.features]\nf = \"off\"\n";
    let dir = project("mixed-uncast", toml, schema);
    let out = ok(&dir, &["-e", "dev", "apply", "--auto-approve"]);
    assert!(out.contains("(ROUND(items.ratio * 100)) AS pct") && !out.contains("typeof("), "{out}");
    for _ in 0..3 {
        let out =
            ok(&dir, &["-e", "dev", "feature", "advance", "f", "--auto-approve", "--allow-destructive=f"]);
        assert!(!out.contains("typeof("), "{out}");
    }
    ok(&dir, &["feature", "finish", "f", "--yes", "--force"]);
    let finished = std::fs::read_to_string(dir.join("schema/s.hcl")).unwrap();
    assert!(finished.contains("SELECT id, (items.pct / 100.0) AS ratio FROM items"), "{finished}");
    let out = ok(&dir, &["-e", "dev", "plan"]);
    assert!(out.contains("No changes"), "{out}\n{finished}");
}

/// An environment whose URL is all `${VAR}` and names no `dialect` takes the engine of the
/// variable's value where it is set, so a one-engine project keeps casting derived views; where
/// it isn't set, they are read uncast and the plan says why (#92 re-review).
#[test]
fn whole_variable_urls_name_their_engine() {
    let schema = r#"
feature "f" { lifecycle = true }
table "items" {
  column "id" { type = int }
  column "ratio" { type = double }
  column "pct" {
    type = int
    replaces {
      column  = column.ratio
      feature = f
      using   = sql("ROUND(ratio * 100)")
    }
  }
  primary_key { columns = [column.id] }
}
view "new_v" {
  sql = "SELECT id, pct FROM items"
}
"#;
    let toml = "[env.dev]\nurl = \"sqlite://dev.db\"\nschema = \"schema\"\n[env.dev.features]\nf = \"off\"\n\
                [env.prod]\nurl = \"${RUIN_TEST_PROD_URL}\"\nschema = \"schema\"\n[env.prod.features]\nf = \"off\"\n";
    let dir = project("whole-var-url", toml, schema);
    let plan = |set: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ruin"));
        cmd.args(["-e", "dev", "plan"]).current_dir(&dir);
        if set {
            cmd.env("RUIN_TEST_PROD_URL", "sqlite://prod.db");
        } else {
            cmd.env_remove("RUIN_TEST_PROD_URL");
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let known = plan(true);
    assert!(
        known.contains("CASE WHEN (ROUND(items.ratio * 100))") && !known.contains("derived views uncast"),
        "{known}"
    );
    let unknown = plan(false);
    assert!(
        unknown.contains("Note: derived views uncast: environments don't all name one engine; set `dialect`")
            && unknown.contains("SELECT id, (ROUND(items.ratio * 100)) AS pct")
            && !unknown.contains("CASE WHEN"),
        "{unknown}"
    );
}

/// Environments on different engines: `feature finish` writes derived views uncast (which every
/// engine accepts) and says where the next apply replaces them; `--url` naming another engine
/// than the environments is refused (#65 review).
#[test]
fn finish_with_mixed_engines_writes_uncast_views() {
    let schema = r#"
feature "f" { lifecycle = true }
table "items" {
  column "id" { type = int }
  column "ratio" { type = double }
  column "pct" {
    type = int
    replaces {
      column  = column.ratio
      feature = f
      using   = sql("ROUND(ratio * 100)")
      reverse = sql("pct / 100.0")
    }
  }
  primary_key { columns = [column.id] }
}
view "old_v" {
  sql = "SELECT id, ratio FROM items"
}
"#;
    let toml = "[env.dev]\nurl = \"sqlite://dev.db\"\nschema = \"schema\"\n[env.dev.features]\nf = \"contract\"\n\
                [env.prod]\nurl = \"postgres://u:p@127.0.0.1:1/x\"\nschema = \"schema\"\n[env.prod.features]\nf = \"contract\"\n";
    let dir = project("finish-mixed", toml, schema);
    let refused = ruin(&dir, &["--url", "postgres://u:p@127.0.0.1:1/x", "feature", "finish", "f", "--yes"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("but environment dev is sqlite"));
    let out = ok(&dir, &["feature", "finish", "f", "--yes"]);
    assert!(
        out.contains("view old_v written without casts, since the environments use different engines (postgres, sqlite)"),
        "{out}"
    );
    let finished = std::fs::read_to_string(dir.join("schema/s.hcl")).unwrap();
    assert!(finished.contains("SELECT id, (items.pct / 100.0) AS ratio FROM items"), "{finished}");
}

/// `feature finish` on two rebuilds at once (SQLite: no copy triggers name them): each old
/// table's drop belongs to its own feature, which `--allow-destructive=<feature>` approves though
/// the feature is gone from the files.
#[test]
fn finished_rebuilds_are_approved_by_feature() {
    let schema = r#"feature "fa" { lifecycle = true }
feature "fb" { lifecycle = true }
table "a" {
  rebuild {
    feature = fa
    before {
      column "id" { type = int }
    }
  }
  column "id" { type = bigint }
  primary_key { columns = [column.id] }
}
table "b" {
  rebuild {
    feature = fb
    before {
      column "id" { type = int }
    }
  }
  column "id" { type = bigint }
  primary_key { columns = [column.id] }
}
"#;
    let toml = |stage: &str| {
        sqlite_toml(stage)
            .replace(&format!("f = \"{stage}\""), &format!("fa = \"{stage}\"\nfb = \"{stage}\""))
    };
    let dir = project("finished-rebuilds", &toml("off"), schema);
    ok(&dir, &["apply", "--auto-approve"]);
    for stage in ["expand", "migrate", "contract"] {
        std::fs::write(dir.join("ruin.toml"), toml(stage)).unwrap();
        ok(&dir, &["apply", "--auto-approve"]);
    }
    ok(&dir, &["feature", "finish", "fa", "--yes"]);
    ok(&dir, &["feature", "finish", "fb", "--yes"]);
    let out = ruin(&dir, &["apply", "--auto-approve"]);
    let err = stderr(&out);
    assert!(err.contains("drops table _ruin_old_a and all its rows  [fa]"), "{err}");
    assert!(err.contains("drops table _ruin_old_b and all its rows  [fb]"), "{err}");
    let out = ruin(&dir, &["apply", "--auto-approve", "--allow-destructive=fa"]);
    let err = stderr(&out);
    assert!(err.contains("approves only changes belonging to fa"), "{err}");
    assert!(err.contains("_ruin_old_b"), "{err}");
    ok(&dir, &["apply", "--auto-approve", "--allow-destructive=fa,fb"]);
    assert!(ok(&dir, &["plan"]).contains("No changes"));
}
