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

    // Moving back from migrate is not a skip, and says so.
    ok(&dir, &["-F", "f=expand", "apply", "--auto-approve"]);
    ok(&dir, &["-F", "f=migrate", "apply", "--auto-approve"]);
    let out = ruin(&dir, &["-F", "f=expand", "plan"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("cannot move backwards from migrate to expand"), "{err}");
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
    assert!(out.contains("contract (db: migrate)") && !out.contains("ready to finish"), "{out}");
    assert!(out.contains("old is recorded in a database (dev: expand)"), "{out}");
    let out = ruin(&dir, &["feature", "finish", "f", "--yes", "--check-db"]);
    assert!(!out.status.success());

    // Deferring contract's drops does not record contract while the old column remains.
    let out = ok(&dir, &["apply", "--auto-approve", "--apply-non-destructive"]);
    assert!(out.contains("stays recorded at migrate"), "{out}");
    let out = ok(&dir, &["features", "--live"]);
    assert!(out.contains("contract (db: migrate)"), "{out}");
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
fn feature_set_restores_ruin_toml_when_the_apply_fails_or_is_declined() {
    let dir = project("set-restore", COMMENTED_TOML, RENAME);
    ok(&dir, &["apply", "--auto-approve"]);

    // Skipping a stage fails: ruin.toml is left exactly as it was.
    let out = ruin(&dir, &["feature", "set", "er", "migrate", "--auto-approve"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("cannot move from off to migrate"), "{}", stderr(&out));
    assert_eq!(read(dir.join("ruin.toml")), COMMENTED_TOML);

    // Declining the confirmation restores it too.
    let out = ruin_with_input(&dir, &["feature", "set", "er", "expand"], "no\n");
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(String::from_utf8_lossy(&out.stdout).contains("Apply cancelled"));
    assert_eq!(read(dir.join("ruin.toml")), COMMENTED_TOML);

    // Accepted: written and applied; another environment with -e.
    let out = ruin_with_input(&dir, &["feature", "set", "er", "expand"], "yes\n");
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(read(dir.join("ruin.toml")).contains("er = \"expand\""));
    let out = ok(&dir, &["-e", "prod", "feature", "set", "er", "expand", "--auto-approve"]);
    assert!(out.contains("Set er = \"expand\" in [env.prod.features]"), "{out}");

    // Moving backwards past expand follows the rollback rules.
    ok(&dir, &["feature", "set", "er", "migrate", "--auto-approve"]);
    let out = ruin(&dir, &["feature", "set", "er", "off", "--auto-approve"]);
    assert!(stderr(&out).contains("cannot move backwards from migrate to off"), "{}", stderr(&out));
    assert!(read(dir.join("ruin.toml")).contains("er = \"migrate\""));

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
