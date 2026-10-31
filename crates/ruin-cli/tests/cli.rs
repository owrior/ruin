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

#[test]
fn finish_removes_constraints_on_a_derived_old_column() {
    let dir = project(
        "finish-derived",
        &sqlite_toml("contract"),
        r#"feature "f" { lifecycle = true }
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
  unique "users_email_key" { columns = [column.email] }
  check "email_has_at" { expr = sql("email LIKE '%@%'") }
}
"#,
    );
    // Constraints on the old column with no counterpart on the new one vanish at contract.
    let out = ok(&dir, &["validate"]);
    assert!(out.contains("Warning: table users: unique users_email_key on column email"), "{out}");
    ok(&dir, &["feature", "finish", "f", "--yes"]);
    let schema = std::fs::read_to_string(dir.join("schema/s.hcl")).unwrap();
    assert!(!schema.contains("users_email_key") && !schema.contains("email_has_at"), "{schema}");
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
