//! Shared convergence harness: every dialect runs the same fixture corpus.
//!
//! Each directory in `fixtures/` holds:
//!
//! - `from.hcl`: starting schema, applied to an empty database (`from.<dialect>.hcl`, and
//!   likewise `to.<dialect>.hcl`, replace it on one engine, for what only that engine supports)
//! - `seed.sql` (optional): rows inserted after `from` is applied
//! - `to.hcl`: target schema
//! - `after.sql` (optional): statements run after migrating, before the check (e.g. inserts
//!   that exercise new defaults or identity columns)
//! - `check.sql` + `check.expected` (optional): query run after migrating and its expected
//!   output; `check.<dialect>.sql` overrides `check.sql` where SQL differs
//! - `prechecks.expected` + `fix.sql` (optional): the constraint pre-check report for planning
//!   `to` right after the seed (whose rows violate it), and statements that fix those rows
//!   before the migration runs; `prechecks.<dialect>.expected` overrides
//!
//! For every fixture the plan from `from` to `to` is applied and then re-planned: a converged
//! database must produce an empty plan. Dialect test suites call [`fixture_tests!`].

use std::path::{Path, PathBuf};

mod groups;
pub use groups::*;

use ruin_core::lifecycle::{self, Stage};
use ruin_core::state::{apply, current_state, current_state_for, read_feature_stages};
use ruin_core::{Database, ExecReport, LogicalOp, Plan, PlanOptions, Schema, plan};

mod security;
mod table_copy;
mod table_replaces;
pub use security::*;
pub use table_copy::*;
pub use table_replaces::*;

/// Every fixture directory, sorted. [`fixture_tests!`] generates one test per entry and checks
/// this list against the directory, so a new fixture cannot be silently skipped.
pub const FIXTURES: &[&str] = &[
    "add_column_in_place",
    "check_constraints",
    "check_replace_expression",
    "check_widen_in_list",
    "column_group",
    "create_from_empty",
    "data_escaping",
    "data_link_prune",
    "data_steps",
    "data_upsert",
    "drop_foreign_key",
    "drop_foreign_key_cycle",
    "drop_tables_in_fk_order",
    "enum_check_names",
    "enum_to_other_enum",
    "enum_value_removed",
    "enum_value_renamed",
    "enums_add_values",
    "expression_default",
    "foreign_key_cycle",
    "generated_columns",
    "generated_columns_turn_plain",
    "generated_unique_precheck",
    "identity_on_existing_rows",
    "index_expression_rename",
    "index_on_dependent_table",
    "key_change_drops_child",
    "key_change_with_foreign_keys",
    "literal_defaults",
    "long_enum_name_value_removed",
    "narrow_types",
    "precheck_violations",
    "primary_key_column_leaves",
    "rebuild_preserves_rows",
    "rename_column_with_rebuild",
    "rename_foreign_key",
    "rename_table_and_column",
    "rename_table_with_rebuild",
    "rich_indexes",
    "self_foreign_key_swap",
    "table_merge",
    "table_rebuild",
    "table_rebuild_swap",
    "table_replaces",
    "table_split",
    "tables_named_like_internals",
    "type_and_default_change",
    "unique_constraints",
    "views",
    "widen_types",
];

pub fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures")
}

pub fn fixture_names() -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(fixtures_dir())
        .expect("fixtures directory")
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

pub fn load(path: &Path) -> Schema {
    ruin_hcl::parse_path(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Plans `desired` against the live database, applies it, and asserts convergence.
pub fn apply_converged(db: &mut dyn Database, desired: &Schema, options: &PlanOptions) -> Plan {
    let current = current_state_for(db, desired).unwrap();
    let plan = plan(&current, desired, db.dialect(), options).unwrap();
    // Every plan that applies passes its pre-checks, and their queries run on this engine.
    let report = ruin_core::prechecks::run(db, &plan.logical, &current, 5).unwrap();
    assert!(
        report.checked.iter().all(|(_, found)| found.as_ref().is_ok_and(|f| f.rows == 0)),
        "pre-checks reject a plan that applies:\n{report}\n{}",
        plan.logical.explain()
    );
    apply(db, &plan).unwrap_or_else(|e| panic!("{e}\n\n{}", plan.physical.to_sql()));

    let after = current_state_for(db, desired).unwrap();
    let mut replan = ruin_core::plan(&after, desired, db.dialect(), options).unwrap();
    // A deferred-destructive plan legitimately leaves the deferred work behind.
    replan.deferred.clear();
    assert!(
        replan.is_empty() && replan.feature_changes.is_empty(),
        "database did not converge; second plan:\n{}\n\nintrospected:\n{}",
        replan.logical.explain(),
        ruin_hcl::to_hcl(&after)
    );
    plan
}

/// A plan as `ruin plan` shows it (operations with their locks, linked steps, locks a
/// transaction holds longer), then its SQL.
fn snapshot(plan: &Plan, db: &dyn Database) -> String {
    format!("{}\n\n{}", explain(plan, db), plan.physical.to_sql())
}

/// The operations of a plan as `ruin plan` shows them, with table sizes (which vary with the
/// server's storage) left out.
fn explain(plan: &Plan, db: &dyn Database) -> String {
    redact_sizes(&plan.explain(db.dialect().capabilities()))
}

/// `~ 16 kB` -> `~ <size>`.
fn redact_sizes(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("~ ") {
        out.push_str(&rest[..at + 2]);
        rest = &rest[at + 2..];
        let digits = rest.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(rest.len());
        let unit =
            ["bytes", "kB", "MB", "GB", "TB"].iter().find(|u| rest[digits..].starts_with(&format!(" {u}")));
        match unit {
            Some(u) if digits > 0 => {
                out.push_str("<size>");
                rest = &rest[digits + 1 + u.len()..];
            }
            _ => {}
        }
    }
    out.push_str(rest);
    out
}

/// Runs one fixture and returns its plan as snapshot text.
pub fn run_fixture(db: &mut dyn Database, name: &str) -> String {
    let dir = fixtures_dir().join(name);
    {
        let schema = load(&schema_file(&dir, "from", db.dialect().name()));
        apply_converged(db, &schema, &PlanOptions::default())
    };
    if let Ok(seed) = std::fs::read_to_string(dir.join("seed.sql")) {
        db.execute_script(&seed).unwrap();
    }
    if let Some(expected) = dialect_file(&dir, "prechecks", "expected", db.dialect().name()) {
        check_prechecks(db, name, &dir, &expected);
    }

    let plan = {
        let schema = load(&schema_file(&dir, "to", db.dialect().name()));
        apply_converged(db, &schema, &PlanOptions::default())
    };
    if let Ok(after) = std::fs::read_to_string(dir.join("after.sql")) {
        db.execute_script(&after).unwrap_or_else(|e| panic!("after.sql for {name}: {e}"));
    }

    let dialect_check = dir.join(format!("check.{}.sql", db.dialect().name()));
    let check =
        std::fs::read_to_string(&dialect_check).or_else(|_| std::fs::read_to_string(dir.join("check.sql")));
    if let Ok(check) = check {
        let expected = std::fs::read_to_string(dir.join("check.expected")).unwrap();
        let got = db.query_scalar(&check).unwrap().unwrap_or_default();
        assert_eq!(got.trim(), expected.trim(), "check query for {name}");
    }
    snapshot(&plan, db)
}

/// `<stem>.<dialect>.hcl` if the fixture has one (what only that engine supports), else
/// `<stem>.hcl`.
pub fn schema_file(dir: &Path, stem: &str, dialect: &str) -> PathBuf {
    let specific = dir.join(format!("{stem}.{dialect}.hcl"));
    if specific.exists() { specific } else { dir.join(format!("{stem}.hcl")) }
}

/// `<stem>.<dialect>.<ext>` if the fixture has one, else `<stem>.<ext>`, read.
fn dialect_file(dir: &Path, stem: &str, ext: &str, dialect: &str) -> Option<String> {
    std::fs::read_to_string(dir.join(format!("{stem}.{dialect}.{ext}")))
        .or_else(|_| std::fs::read_to_string(dir.join(format!("{stem}.{ext}"))))
        .ok()
}

/// A fixture with `prechecks.expected`: its seeded rows violate constraints `to.hcl` adds. The
/// pre-check report must match, the engine must agree (applying fails), and once `fix.sql` has
/// fixed the rows the pre-checks pass (the fixture then applies and converges as usual).
fn check_prechecks(db: &mut dyn Database, name: &str, dir: &Path, expected: &str) {
    use ruin_core::prechecks::{DEFAULT_SAMPLE, run};
    let desired = load(&schema_file(dir, "to", db.dialect().name()));
    let current = current_state_for(db, &desired).unwrap();
    let p = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    let report = run(db, &p.logical, &current, DEFAULT_SAMPLE).unwrap();
    assert_eq!(report.to_string().trim(), expected.trim(), "pre-check report for {name}");
    assert!(report.has_violations(), "{name}: the seeded rows should violate something");
    assert!(apply(db, &p).is_err(), "{name}: the engine accepted rows the pre-checks reject");

    let fix = std::fs::read_to_string(dir.join("fix.sql")).expect("fix.sql next to prechecks.expected");
    db.execute_script(&fix).unwrap_or_else(|e| panic!("fix.sql for {name}: {e}"));
    let current = current_state_for(db, &desired).unwrap();
    let p = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    let report = run(db, &p.logical, &current, DEFAULT_SAMPLE).unwrap();
    assert!(!report.has_violations(), "{name}: still violated after fix.sql:\n{report}");
}

/// Deferring destructive changes keeps doomed tables and columns (with their data) and applies
/// everything else.
pub fn non_destructive_defers_drops(db: &mut dyn Database) -> String {
    let dir = fixtures_dir().join("rebuild_preserves_rows");
    {
        let schema = load(&schema_file(&dir, "from", db.dialect().name()));
        apply_converged(db, &schema, &PlanOptions::default())
    };
    db.execute_script(&std::fs::read_to_string(dir.join("seed.sql")).unwrap()).unwrap();
    db.execute_script("CREATE TABLE scratch (x INTEGER)").unwrap();

    let desired = load(&schema_file(&dir, "to", db.dialect().name()));
    let plan = apply_converged(db, &desired, &PlanOptions::non_destructive());
    assert!(!plan.is_destructive(), "{}", plan.logical.explain());
    let deferred: Vec<String> = plan.deferred.iter().map(ToString::to_string).collect();
    assert_eq!(deferred, ["drop column posts.legacy", "drop table scratch"]);

    let legacy = db.query_scalar("SELECT legacy FROM posts WHERE id = 10").unwrap();
    assert_eq!(legacy.as_deref(), Some("x"), "kept column lost its data");

    // Only the deferred drops remain.
    let after = current_state(db).unwrap();
    let rest = ruin_core::plan(&after, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    assert_eq!(rest.logical.nodes.len(), 2, "{}", rest.logical.explain());
    assert!(rest.is_destructive());
    snapshot(&plan, db)
}

/// A saved plan is refused once the database changes underneath it.
pub fn stale_plan_is_rejected(db: &mut dyn Database) {
    let desired = load(&fixtures_dir().join("create_from_empty/to.hcl"));
    let current = current_state(db).unwrap();
    let plan = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();

    db.execute_script("CREATE TABLE sneaky (x INTEGER)").unwrap();
    let err = plan.verify_against(&current_state(db).unwrap()).unwrap_err();
    assert!(err.to_string().contains("plan is stale"), "{err}");
}

/// Generated columns made outside ruin are read as such: `ruin dump` writes them (stored, and
/// virtual where the engine has them), the dump plans clean against the database it came from,
/// and once ruin has applied the files the `_ruin_meta` record maps the engine's rendering back
/// to the source, so the files plan clean too. See docs/design/generated-columns.md.
pub fn generated_columns_round_trip(db: &mut dyn Database) {
    let virtual_ok = match db.dialect().name() {
        "postgres" => db.dialect().version() >= ruin_core::Version::new(18, 0, 0),
        _ => true,
    };
    let virtual_col = if virtual_ok { ",\n  v INTEGER GENERATED ALWAYS AS (a + 1) VIRTUAL" } else { "" };
    db.execute_script(&format!(
        "CREATE TABLE gen (\n  id INTEGER PRIMARY KEY,\n  a INTEGER,\n  s VARCHAR(20),\n  \
         b INTEGER GENERATED ALWAYS AS (a * 2) STORED,\n  \
         l VARCHAR(30) GENERATED ALWAYS AS (lower(s)) STORED NOT NULL{virtual_col}\n)"
    ))
    .unwrap();
    db.execute_script("INSERT INTO gen (id, a, s) VALUES (1, 4, 'MiXed')").unwrap();

    let dump = ruin_core::state::dump_state(db).unwrap();
    assert!(dump.unmanaged.is_empty() && dump.ignore.is_empty(), "{:?}", dump.unmanaged);
    let b = &dump.tables["gen"].columns["b"];
    assert!(b.is_stored_generated() && b.default.is_none(), "{b:?}");
    assert!(!dump.tables["gen"].columns["l"].nullable);
    if virtual_ok {
        let v = &dump.tables["gen"].columns["v"];
        assert!(v.is_generated() && !v.is_stored_generated(), "{v:?}");
    }
    let dumped = ruin_hcl::to_hcl(&dump);
    assert!(dumped.contains("generated = sql("), "{dumped}");
    assert_eq!(dumped.contains("virtual = true"), virtual_ok, "{dumped}");
    let current = current_state(db).unwrap();
    let p = plan(&current, &load_str(&dumped), db.dialect(), &PlanOptions::default()).unwrap();
    assert!(p.is_empty(), "{dumped}\n{}", p.logical.explain());

    // Written as one would write them: plans clean once applied (the record maps the engine's
    // rendering back), and the values are computed.
    let virtual_hcl = if virtual_ok {
        "\n  column \"v\" {\n    type = int\n    generated = sql(\"a + 1\")\n    virtual = true\n  }"
    } else {
        ""
    };
    let written = format!(
        r#"
table "gen" {{
  column "id" {{ type = int }}
  column "a" {{ type = int }}
  column "s" {{ type = varchar(20) }}
  column "b" {{
    type = int
    generated = sql("a * 3")
  }}
  column "l" {{
    type = varchar(30)
    null = false
    generated = sql("lower(s)")
  }}{virtual_hcl}
  primary_key {{ columns = [column.id] }}
}}
"#
    );
    let desired = load_str(&written);
    let p = apply_converged(db, &desired, &PlanOptions::default());
    assert!(!p.is_destructive(), "replacing a generated column loses nothing: {}", p.logical.explain());
    assert!(!p.is_empty(), "b's expression changed");
    assert_eq!(db.query_scalar("SELECT b FROM gen WHERE id = 1").unwrap().as_deref(), Some("12"));
    assert_eq!(db.query_scalar("SELECT l FROM gen WHERE id = 1").unwrap().as_deref(), Some("mixed"));
}

/// A generated column reading another: Postgres refuses it before planning; elsewhere, changing
/// the one read replaces the one reading it too (MySQL refuses to drop a column a generated
/// column reads), and the values follow.
pub fn generated_columns_reading_generated(db: &mut dyn Database) {
    let schema = |b: &str| {
        format!(
            r#"
table "gg" {{
  column "id" {{ type = int }}
  column "a" {{ type = int }}
  column "b" {{
    type = int
    generated = sql("{b}")
  }}
  column "c" {{
    type = int
    generated = sql("b + 1")
  }}
  primary_key {{ columns = [column.id] }}
}}
"#
        )
    };
    if db.dialect().name() == "postgres" {
        let current = current_state(db).unwrap();
        let err = plan(&current, &load_str(&schema("a * 2")), db.dialect(), &PlanOptions::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("gg.c: reads generated column b"), "{err}");
        return;
    }
    apply_converged(db, &load_str(&schema("a * 2")), &PlanOptions::default());
    db.execute_script("INSERT INTO gg (id, a) VALUES (1, 5)").unwrap();
    let p = apply_converged(db, &load_str(&schema("a * 3")), &PlanOptions::default());
    assert!(!p.is_destructive(), "{}", p.logical.explain());
    assert_eq!(db.query_scalar("SELECT c FROM gg").unwrap().as_deref(), Some("16"));
}

/// A generated column turning plain keeps its values where the engine can (stored columns on
/// Postgres 13+ and MySQL, any column on SQLite); a virtual one on Postgres 18 or MySQL can't, so
/// it is dropped and added again empty: DATA LOSS, deferred by `--apply-non-destructive`.
pub fn generated_columns_turning_plain(db: &mut dyn Database) {
    let dialect = db.dialect();
    let virtual_ok = dialect.name() != "postgres" || dialect.version() >= ruin_core::Version::new(18, 0, 0);
    if !virtual_ok {
        return;
    }
    let schema = |v: &str| {
        format!(
            r#"
table "tp" {{
  column "id" {{ type = int }}
  column "a" {{ type = int }}
  column "v" {{
    type = int{v}
  }}
  primary_key {{ columns = [column.id] }}
}}
"#
        )
    };
    apply_converged(
        db,
        &load_str(&schema("\n    generated = sql(\"a + 1\")\n    virtual = true")),
        &PlanOptions::default(),
    );
    db.execute_script("INSERT INTO tp (id, a) VALUES (1, 5)").unwrap();
    let plain = load_str(&schema(""));
    let current = current_state(db).unwrap();
    let p = plan(&current, &plain, db.dialect(), &PlanOptions::default()).unwrap();
    let keeps = db.dialect().name() == "sqlite";
    assert_eq!(p.is_destructive(), !keeps, "{}", p.logical.explain());
    if !keeps {
        let deferred = plan(&current, &plain, db.dialect(), &PlanOptions::non_destructive()).unwrap();
        assert!(deferred.is_empty() && deferred.deferred.len() == 1, "{}", deferred.logical.explain());
    }
    apply_converged(db, &plain, &PlanOptions::default());
    let v = db.query_scalar("SELECT v FROM tp").unwrap();
    assert_eq!(v.as_deref(), if keeps { Some("6") } else { None });
}

/// A `replaces` whose old column is generated is refused: its triggers would read the old column
/// before the engine computes it and write it, which engines refuse or ignore.
pub fn replaces_from_generated_is_refused(db: &mut dyn Database) {
    let declared = r#"
feature "f" { lifecycle = true }
table "r" {
  column "id" { type = int }
  column "a" { type = int }
  column "g" {
    type = int
    generated = sql("a + 1")
    until = f
  }
  column "g2" {
    type = int
    replaces {
      column  = column.g
      feature = f
    }
  }
  primary_key { columns = [column.id] }
}
"#;
    let err = ruin_hcl::parse_str(declared).unwrap_err().to_string();
    assert!(err.contains("column `g` is generated, so a `replaces` can't move its values"), "{err}");

    db.execute_script(
        "CREATE TABLE r (id INTEGER PRIMARY KEY, a INTEGER, g INTEGER GENERATED ALWAYS AS (a + 1) STORED)",
    )
    .unwrap();
    let undeclared = r#"
feature "f" { lifecycle = true }
table "r" {
  column "id" { type = int }
  column "a" { type = int }
  column "g2" {
    type = int
    replaces {
      column  = column.g
      feature = f
    }
  }
  primary_key { columns = [column.id] }
}
"#;
    let err = plan_stage(db, undeclared, "f", Stage::Expand).unwrap_err().to_string();
    assert!(
        err.contains("r.g is a generated column, which the sync trigger keeping r.g2 in step would"),
        "{err}"
    );

    // A one-off backfill without a sync is a plain update, and may read it.
    let backfill = r#"
feature "f" { lifecycle = true }
table "r" {
  column "id" { type = int }
  column "a" { type = int }
  column "g" {
    type = int
    generated = sql("a + 1")
  }
  column "h" {
    type = int
    from {
      feature  = f.expand
      backfill = sql("g * 2")
    }
  }
  primary_key { columns = [column.id] }
}
"#;
    db.execute_script("INSERT INTO r (id, a) VALUES (1, 4)").unwrap();
    apply_stage(db, backfill, "f", Stage::Expand).unwrap();
    assert_eq!(db.query_scalar("SELECT h FROM r").unwrap().as_deref(), Some("10"));
}

/// Invalid generated columns are refused before planning, naming the column.
pub fn generated_columns_are_validated(db: &mut dyn Database) {
    let current = current_state(db).unwrap();
    let refused = |hcl: &str, want: &str| {
        let err =
            plan(&current, &load_str(hcl), db.dialect(), &PlanOptions::default()).unwrap_err().to_string();
        assert!(err.contains(want), "{err}");
    };
    refused(
        r#"table "t" {
  column "a" { type = int }
  column "b" {
    type = int
    default = 1
    generated = sql("a + 1")
  }
}"#,
        "t.b: a generated column has no default",
    );
    refused(
        r#"table "t" {
  column "a" { type = int }
  column "b" {
    type = int
    generated = sql("c + 1")
  }
}"#,
        "t.b: generated reads c, which is not a column of t",
    );
    refused(
        r#"table "t" {
  column "a" {
    type = int
    generated = sql("1")
  }
  primary_key { columns = [column.a] }
}"#,
        "t.a: a generated column cannot be part of the primary key",
    );
}

/// A table the `ignore` block names is never dropped, created or changed, and the schema
/// files can't also declare it.
pub fn ignored_tables_are_left_alone(db: &mut dyn Database) {
    db.execute_script("CREATE TABLE legacy_audit (id INTEGER PRIMARY KEY, note VARCHAR(50))").unwrap();
    db.execute_script("INSERT INTO legacy_audit (id, note) VALUES (1, 'kept')").unwrap();
    let managed = r#"
table "t" {
  column "id" {
    type = int
  }
  primary_key {
    columns = [column.id]
  }
}
"#;
    let current = current_state(db).unwrap();
    let p = plan(&current, &load_str(managed), db.dialect(), &PlanOptions::default()).unwrap();
    assert!(p.is_destructive(), "without the rule the table is dropped: {}", p.logical.explain());

    let desired = load_str(&format!("{managed}\nignore {{\n  tables = [\"legacy_*\"]\n}}\n"));
    let p = apply_converged(db, &desired, &PlanOptions::default());
    assert!(!p.is_destructive(), "{}", p.logical.explain());
    assert_eq!(db.query_scalar("SELECT note FROM legacy_audit").unwrap().as_deref(), Some("kept"));

    let both = load_str(&format!(
        "{managed}\ntable \"legacy_audit\" {{\n  column \"id\" {{\n    type = int\n  }}\n}}\n\
         ignore {{\n  tables = [\"legacy_*\"]\n}}\n"
    ));
    let current = current_state(db).unwrap();
    let err = plan(&current, &both, db.dialect(), &PlanOptions::default()).unwrap_err().to_string();
    assert!(err.contains("table legacy_audit is declared in the schema files, but also ignored"), "{err}");
}

/// Schema for the expand/migrate/contract walkthrough: rename `users.email` to `email_address`.
pub const LIFECYCLE_RENAME: &str = r#"
feature "email_rename" { lifecycle = true }

table "users" {
  column "id" { type = int }
  column "email" {
    type  = varchar(255)
    null  = false
    until = email_rename
  }
  column "email_address" {
    type = varchar(255)
    null = false
    from {
      feature  = email_rename.expand
      backfill = column.email
    }
  }

  primary_key { columns = [column.id] }

  unique "users_email_key" { columns = [column.email] }
  unique "users_email_address_key" { columns = [column.email_address] }
}
"#;

/// Plans `schema` at a lifecycle stage the way the CLI does: transitions checked against the
/// stages recorded in the database, due backfills included. Returns the plan and the schema it
/// targets.
pub fn plan_stage(
    db: &mut dyn Database,
    schema: &str,
    feature: &str,
    stage: Stage,
) -> ruin_core::Result<(Plan, Schema)> {
    plan_stage_with(db, schema, feature, stage, false)
}

/// [`plan_stage`], deferring destructive changes when `defer` (`--apply-non-destructive`).
pub fn plan_stage_with(
    db: &mut dyn Database,
    schema: &str,
    feature: &str,
    stage: Stage,
    defer: bool,
) -> ruin_core::Result<(Plan, Schema)> {
    plan_stage_forced(db, schema, feature, stage, defer, false)
}

/// [`plan_stage_with`], lifting refused moves when `force` (`--allow-skip --allow-backward`).
pub fn plan_stage_forced(
    db: &mut dyn Database,
    schema: &str,
    feature: &str,
    stage: Stage,
    defer: bool,
    force: bool,
) -> ruin_core::Result<(Plan, Schema)> {
    plan_stages(db, schema, &[(feature, stage)], defer, force)
}

/// [`plan_stage_forced`] with several features set at once.
pub fn plan_stages(
    db: &mut dyn Database,
    schema: &str,
    stages: &[(&str, Stage)],
    defer: bool,
    force: bool,
) -> ruin_core::Result<(Plan, Schema)> {
    let overrides = stages.iter().map(|(f, s)| (f.to_string(), s.to_string())).collect();
    let loaded = ruin_hcl::parse_str_with(schema, &overrides).unwrap_or_else(|e| panic!("{stages:?}: {e}"));
    let current = current_state_for(db, &loaded.schema)?;
    let recorded = read_feature_stages(db)?;
    let transitions = lifecycle::transitions(
        &recorded,
        &loaded.stages,
        &loaded.pairs,
        &loaded.requires,
        current.tables.is_empty(),
        force,
    )?;
    lifecycle::refuse_star_views(&recorded, &loaded.stages, &loaded.star_views)?;
    let options = PlanOptions {
        backfills: lifecycle::due_backfills(&transitions, &loaded.backfills).into_iter().cloned().collect(),
        verifications: lifecycle::due_verifications(&transitions, &loaded.schema, &loaded.bindings),
        bindings: loaded.bindings.clone(),
        feature_stages: loaded.stages.clone(),
        recorded_stages: recorded,
        existing_columns: loaded.existing_columns.clone(),
        defer_destructive: defer,
        flags: loaded.flags(),
        uncast_derived_views: false,
    };
    let plan = plan(&current, &loaded.schema, db.dialect(), &options)?;
    Ok((plan, loaded.schema))
}

/// Plans (see [`plan_stage`]) and applies `schema` at a lifecycle stage, and checks it converged.
pub fn apply_stage(
    db: &mut dyn Database,
    schema: &str,
    feature: &str,
    stage: Stage,
) -> ruin_core::Result<(Plan, ExecReport)> {
    apply_stage_forced(db, schema, feature, stage, false)
}

/// [`apply_stage`], lifting refused moves when `force` (see [`plan_stage_forced`]).
pub fn apply_stage_forced(
    db: &mut dyn Database,
    schema: &str,
    feature: &str,
    stage: Stage,
    force: bool,
) -> ruin_core::Result<(Plan, ExecReport)> {
    let (plan, desired) = plan_stage_forced(db, schema, feature, stage, false, force)?;
    // On servers fills run outside the plan's transaction (SQLite keeps them in it).
    if db.dialect().name() != "sqlite" {
        views_never_missing_across_fills(&plan);
    }
    let report = apply(db, &plan)?;

    // Converged: replanning at the same stage (no transition, no backfill) is empty.
    let replan =
        ruin_core::plan(&current_state_for(db, &desired)?, &desired, db.dialect(), &PlanOptions::default())?;
    assert!(replan.is_empty(), "{stage} did not converge:\n{}", replan.logical.explain());
    assert_eq!(read_feature_stages(db)?.get(feature), Some(&stage), "stage not recorded");
    Ok((plan, report))
}

/// Walks a column rename through every stage while simulating old and new app versions writing
/// in between, and returns every stage's plan as snapshot text.
pub fn lifecycle_rename(db: &mut dyn Database) -> String {
    let mut out = String::new();
    let mut step = |db: &mut dyn Database, stage: Stage| {
        let (plan, _) = apply_stage(db, LIFECYCLE_RENAME, "email_rename", stage).unwrap();
        out.push_str(&format!("=== {stage}\n{}\n\n{}\n", explain(&plan, db), plan.physical.to_sql()));
    };

    step(db, Stage::Off);
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a@example.com')").unwrap();

    // Skipping straight to migrate is refused on a database with data.
    let err = apply_stage(db, LIFECYCLE_RENAME, "email_rename", Stage::Migrate).unwrap_err().to_string();
    assert!(err.contains("cannot move from off to migrate"), "{err}");

    step(db, Stage::Expand);
    // The expand backfill filled existing rows.
    assert_eq!(
        db.query_scalar("SELECT email_address FROM users WHERE id = 1").unwrap().as_deref(),
        Some("a@example.com")
    );
    // An old app instance writes only the old column; a new one only the new column. Both work
    // because NOT NULL is relaxed on both columns until contract.
    db.execute_script("INSERT INTO users (id, email) VALUES (2, 'b@example.com')").unwrap();
    db.execute_script("INSERT INTO users (id, email_address) VALUES (3, 'c@example.com')").unwrap();
    // The new column's unique constraint is already enforced.
    assert!(db.execute_script("INSERT INTO users (id, email_address) VALUES (4, 'c@example.com')").is_err());

    step(db, Stage::Migrate);
    // The migrate backfill caught up the old app's row.
    assert_eq!(
        db.query_scalar("SELECT email_address FROM users WHERE id = 2").unwrap().as_deref(),
        Some("b@example.com")
    );

    step(db, Stage::Contract);
    let filled = db.query_scalar("SELECT count(*) FROM users WHERE email_address IS NOT NULL").unwrap();
    assert_eq!(filled.as_deref(), Some("3"));
    out
}

/// Contract refuses to run while a column it would tighten still has NULL rows (here: a row
/// whose backfill source is NULL, so no backfill can fill it), leaving the database untouched.
pub fn contract_verification_blocks_unfilled_rows(db: &mut dyn Database) {
    let stage = |db: &mut dyn Database, s| apply_stage(db, LIFECYCLE_RENAME, "email_rename", s);
    stage(db, Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a@example.com')").unwrap();
    stage(db, Stage::Expand).unwrap();
    // Neither column has a value: nothing to backfill from. The batch loop must still end.
    db.execute_script("INSERT INTO users (id) VALUES (2)").unwrap();
    stage(db, Stage::Migrate).unwrap();

    // The pre-checks report it with the row, once (the contract's verification and the NOT NULL
    // it guards are the same constraint).
    let (p, _) = plan_stage(db, LIFECYCLE_RENAME, "email_rename", Stage::Contract).unwrap();
    let current = current_state(db).unwrap();
    let report = ruin_core::prechecks::run(db, &p.logical, &current, 5).unwrap().to_string();
    assert!(
        report.contains("FAILS  users: email_address NOT NULL: 1 row is NULL\n           id = 2\n"),
        "{report}"
    );
    assert_eq!(report.matches("email_address NOT NULL").count(), 1, "{report}");

    let err = stage(db, Stage::Contract).unwrap_err().to_string();
    assert!(err.contains("users.email_address still has rows with NULL"), "{err}");
    // Nothing changed: the old column is still there and the stage is still migrate.
    assert_eq!(
        db.query_scalar("SELECT count(*) FROM users WHERE email IS NULL").unwrap().as_deref(),
        Some("1")
    );
    assert_eq!(read_feature_stages(db).unwrap().get("email_rename"), Some(&Stage::Migrate));

    db.execute_script("UPDATE users SET email_address = 'fixed@example.com' WHERE id = 2").unwrap();
    stage(db, Stage::Contract).unwrap();
}

/// Backfills run in batches of `batch_size` rows until none are left.
pub fn backfill_runs_in_batches(db: &mut dyn Database) {
    let schema = LIFECYCLE_RENAME
        .replace("backfill = column.email", "backfill   = column.email\n      batch_size = 100");
    apply_stage(db, &schema, "email_rename", Stage::Off).unwrap();
    db.execute_script(
        "INSERT INTO users (id, email) \
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 250) \
         SELECT i, concat('user', i, '@example.com') FROM n",
    )
    .unwrap();

    let (plan, report) = apply_stage(db, &schema, "email_rename", Stage::Expand).unwrap();
    assert!(plan.physical.to_sql().contains("LIMIT 100"), "{}", plan.physical.to_sql());
    assert_eq!(report, ExecReport { rows: 250, batches: 3, ..ExecReport::default() });
    let filled = db.query_scalar("SELECT count(*) FROM users WHERE email_address = email").unwrap();
    assert_eq!(filled.as_deref(), Some("250"));
}

/// A backfill walks the table by primary key: one batch per `batch_size` rows whatever the
/// transform skips (rows whose source is NULL are read once, not again in every batch), with the
/// configured pause between batches that commit on their own, and progress reports.
pub fn backfill_walks_by_key(db: &mut dyn Database) {
    use ruin_core::batching::{self, BatchProgress};
    use std::cell::RefCell;
    use std::rc::Rc;

    let schema = LIFECYCLE_RENAME
        .replace("backfill = column.email", "backfill   = column.email\n      batch_size = 100");
    apply_stage(db, &schema, "email_rename", Stage::Off).unwrap();
    db.execute_script(
        "INSERT INTO users (id, email) \
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 250) \
         SELECT i, concat('user', i, '@example.com') FROM n",
    )
    .unwrap();
    // Expand relaxes NOT NULL on the old column: rows without a value to copy.
    apply_stage(db, &schema, "email_rename", Stage::Expand).unwrap();
    db.execute_script("UPDATE users SET email = NULL, email_address = NULL WHERE id <= 120").unwrap();

    type Report = (String, u64, Option<u64>, Option<u64>, bool);
    let seen: Rc<RefCell<Vec<Report>>> = Rc::default();
    let sink = Rc::clone(&seen);
    batching::set_progress(Some(Box::new(move |p: &BatchProgress<'_>| {
        sink.borrow_mut().push((p.label.to_string(), p.changed, p.scanned, p.total, p.done));
    })));
    batching::set_pause(std::time::Duration::from_millis(30));
    let started = std::time::Instant::now();
    let result = apply_stage(db, &schema, "email_rename", Stage::Migrate);
    let elapsed = started.elapsed();
    batching::set_progress(None);
    batching::set_pause(std::time::Duration::ZERO);
    let (plan, report) = result.unwrap();

    let sql = plan.physical.to_sql();
    assert!(sql.contains("ORDER BY") && sql.contains(":last"), "{sql}");
    // 250 rows, 100 at a time: three batches, though 120 rows have nothing to copy.
    assert_eq!(report, ExecReport { rows: 0, batches: 3, ..ExecReport::default() });
    let seen = seen.borrow();
    assert_eq!(seen.len(), 3, "{seen:?}");
    let (label, changed, scanned, total, done) = seen.last().unwrap().clone();
    assert_eq!(label, "backfill users.email_address");
    assert_eq!((changed, scanned, done), (0, Some(250), true), "{seen:?}");
    assert!(total.is_none_or(|t| t > 0), "{seen:?}");
    // Two pauses between three batches, except inside SQLite's single plan transaction.
    if db.dialect().name() != "sqlite" {
        assert!(elapsed >= std::time::Duration::from_millis(60), "{elapsed:?}");
    }
    let empty = db.query_scalar("SELECT count(*) FROM users WHERE email_address IS NULL").unwrap();
    assert_eq!(empty.as_deref(), Some("120"));
}

const COMPOSITE_KEY_BACKFILL: &str = r#"
feature "label" { lifecycle = true }

table "accounts" {
  column "tenant" { type = varchar(50) }
  column "id" { type = int }
  column "name" {
    type = varchar(50)
    null = true
  }
  column "label" {
    type = varchar(50)
    null = true
    from {
      feature    = label.expand
      backfill   = column.name
      batch_size = 2
    }
  }
  PRIMARY_KEY
}
"#;

/// A backfill walks a composite text-and-number key (keys read back are written as literals,
/// quotes included), and a table without a primary key falls back to the engine's row locator
/// (or `UPDATE ... LIMIT`), still ending once nothing is left to fill.
pub fn backfill_walks_any_key(db: &mut dyn Database) {
    let rows = "INSERT INTO accounts (tenant, id, name) VALUES \
                ('a', 1, 'one'), ('a', 2, NULL), ('o''b', 1, 'three'), ('o''b', 2, 'four'), ('z', 1, 'five')";
    let keyed =
        COMPOSITE_KEY_BACKFILL.replace("PRIMARY_KEY", "primary_key { columns = [column.tenant, column.id] }");
    apply_stage(db, &keyed, "label", Stage::Off).unwrap();
    db.execute_script(rows).unwrap();
    let (plan, report) = apply_stage(db, &keyed, "label", Stage::Expand).unwrap();
    let sql = plan.physical.to_sql();
    assert!(sql.contains(":last"), "{sql}");
    // MySQL gets no range scan from a row value comparison: spelled out there. SQLite walks rowid.
    match db.dialect().name() {
        "mysql" => {
            assert!(sql.contains("(`tenant` > :after1 OR (`tenant` = :after1 AND `id` > :after2))"), "{sql}")
        }
        "postgres" => {
            assert!(sql.contains("(\"tenant\", \"id\") OPERATOR(pg_catalog.>) (:after1, :after2)"), "{sql}")
        }
        _ => assert!(sql.contains("rowid > :after"), "{sql}"),
    }
    assert_eq!(report, ExecReport { rows: 4, batches: 3, ..ExecReport::default() });
    let filled = db.query_scalar("SELECT count(*) FROM accounts WHERE label = name").unwrap();
    assert_eq!(filled.as_deref(), Some("4"));

    db.execute_script("DROP TABLE accounts").unwrap();
    db.execute_script("DELETE FROM _ruin_meta").unwrap();
    let unkeyed = COMPOSITE_KEY_BACKFILL.replace("PRIMARY_KEY", "");
    apply_stage(db, &unkeyed, "label", Stage::Off).unwrap();
    db.execute_script(rows).unwrap();
    let (_, report) = apply_stage(db, &unkeyed, "label", Stage::Expand).unwrap();
    assert_eq!(report.rows, 4, "{report:?}");
    let filled = db.query_scalar("SELECT count(*) FROM accounts WHERE label = name").unwrap();
    assert_eq!(filled.as_deref(), Some("4"));
    let empty = db.query_scalar("SELECT count(*) FROM accounts WHERE label IS NULL").unwrap();
    assert_eq!(empty.as_deref(), Some("1"));
}

/// A trigger that puts each backfilled row back (here: sets the new column to NULL again) makes
/// the backfill fail, saying so, rather than finish with the rows unfilled (#50). SQLite and
/// Postgres count the rows an `UPDATE` matched, so the keyless catch-up keeps changing rows and
/// the guard against a change that never finishes stops it; MySQL counts only rows whose values
/// changed, so the catch-up sees 0, and the pending rows counted after it stop it.
pub fn backfill_undone_by_a_trigger_fails(db: &mut dyn Database) {
    let schema = format!("{LIFECYCLE_RENAME}\nignore {{\n  triggers = [\"users.users_undo\"]\n}}\n");
    let stage = |db: &mut dyn Database, s| apply_stage(db, &schema, "email_rename", s);
    stage(db, Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a@example.com'), (2, 'b@example.com')")
        .unwrap();
    stage(db, Stage::Expand).unwrap();
    // An old app instance writes only the old column: the migrate backfill has rows to fill.
    db.execute_script("INSERT INTO users (id, email) VALUES (3, 'c@example.com'), (4, 'd@example.com')")
        .unwrap();
    let engine = db.dialect().name();
    match engine {
        "postgres" => {
            db.execute_script(
                "CREATE FUNCTION users_undo() RETURNS trigger LANGUAGE plpgsql AS \
                 $$ BEGIN NEW.email_address := NULL; RETURN NEW; END $$",
            )
            .unwrap();
            db.execute_script(
                "CREATE TRIGGER users_undo BEFORE UPDATE ON users FOR EACH ROW EXECUTE FUNCTION users_undo()",
            )
            .unwrap();
        }
        "mysql" => db
            .execute_script(
                "CREATE TRIGGER users_undo BEFORE UPDATE ON users FOR EACH ROW SET NEW.email_address = NULL",
            )
            .unwrap(),
        _ => db
            .execute_script(
                "CREATE TRIGGER users_undo AFTER UPDATE OF email_address ON users \
                 WHEN NEW.email_address IS NOT NULL \
                 BEGIN UPDATE users SET email_address = NULL WHERE id = NEW.id; END",
            )
            .unwrap(),
    }

    let err = stage(db, Stage::Migrate).unwrap_err().to_string();
    assert!(err.contains("something undoes each batch"), "{engine}: {err}");
    assert_eq!(
        db.query_scalar("SELECT count(*) FROM users WHERE email_address IS NULL").unwrap().as_deref(),
        Some("2")
    );
    assert_eq!(read_feature_stages(db).unwrap().get("email_rename"), Some(&Stage::Expand));

    // Without the trigger the same move fills them.
    let drop =
        if engine == "postgres" { "DROP TRIGGER users_undo ON users" } else { "DROP TRIGGER users_undo" };
    db.execute_script(drop).unwrap();
    stage(db, Stage::Migrate).unwrap();
    assert_eq!(
        db.query_scalar("SELECT count(*) FROM users WHERE email_address IS NULL").unwrap().as_deref(),
        Some("0")
    );
}

/// Backfills walk keys of any type: binary keys (read back as hex), floating point keys and
/// enum keys (which MySQL orders by index but compares as text, so it falls back to the keyless
/// form there). Every row with a value to copy is filled, whatever its key.
pub fn backfill_walks_typed_keys(db: &mut dyn Database) {
    let engine = db.dialect().name();
    let binary = |hex: &str| match engine {
        "postgres" => format!("decode('{hex}', 'hex')"),
        _ => format!("X'{hex}'"),
    };
    let bytes_type = if engine == "mysql" { "native(\"varbinary(4)\")" } else { "bytes" };
    let cases: Vec<(&str, String, Vec<String>)> = vec![
        (
            "binary",
            bytes_type.to_string(),
            ["0101", "4141", "F7F7", "FFFF", "00"].iter().map(|h| binary(h)).collect(),
        ),
        (
            "float",
            "double".to_string(),
            ["-2.25", "0.1", "1.5", "10000000000", "3.75"].map(String::from).to_vec(),
        ),
        ("enum", "enum.k".to_string(), ["'z'", "'a'", "'m'", "'b'", "'y'"].map(String::from).to_vec()),
    ];
    for (case, ty, keys) in cases {
        let schema = format!(
            r#"
feature "label" {{ lifecycle = true }}

enum "k" {{
  values = ["z", "a", "m", "b", "y"]
}}

table "keyed" {{
  column "k" {{ type = {ty} }}
  column "id" {{ type = int }}
  column "name" {{
    type = varchar(50)
    null = true
  }}
  column "label" {{
    type = varchar(50)
    null = true
    from {{
      feature    = label.expand
      backfill   = column.name
      batch_size = 2
    }}
  }}
  primary_key {{ columns = [column.k, column.id] }}
}}
"#
        );
        apply_stage(db, &schema, "label", Stage::Off).unwrap_or_else(|e| panic!("{case}: {e}"));
        let rows: Vec<String> = keys
            .iter()
            .enumerate()
            .map(|(i, k)| {
                let name = if i == 2 { "NULL".to_string() } else { format!("'n{i}'") };
                format!("({k}, 1, {name})")
            })
            .collect();
        db.execute_script(&format!("INSERT INTO keyed (k, id, name) VALUES {}", rows.join(", "))).unwrap();
        let (_, report) =
            apply_stage(db, &schema, "label", Stage::Expand).unwrap_or_else(|e| panic!("{case}: {e}"));
        assert_eq!(report.rows, 4, "{case}: {report:?}");
        let filled = db.query_scalar("SELECT count(*) FROM keyed WHERE label = name").unwrap();
        assert_eq!(filled.as_deref(), Some("4"), "{case}");
        db.execute_script("DROP TABLE keyed").unwrap();
        db.execute_script("DELETE FROM _ruin_meta").unwrap();
    }
}

/// With `sync = true`, triggers keep both columns current while old and new app versions write,
/// including updates after the backfill copied a row, and survive a table rebuild mid-migration.
pub fn sync_keeps_both_columns_current(db: &mut dyn Database) -> String {
    // A view still reading the old column: switched to the new one at contract, same output name.
    let schema = format!(
        "{}\nview \"user_emails\" {{\n  sql = \"SELECT id, email FROM users\"\n}}\n",
        LIFECYCLE_RENAME.replace(
            "backfill = column.email",
            "backfill = column.email\n      sync     = \"bidirectional\""
        )
    );
    let value = |db: &mut dyn Database, sql: &str| db.query_scalar(sql).unwrap();
    let stage = |db: &mut dyn Database, schema: &str, s| apply_stage(db, schema, "email_rename", s).unwrap();

    stage(db, &schema, Stage::Off);
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a@example.com')").unwrap();
    let (expand, _) = stage(db, &schema, Stage::Expand);

    // An old app instance changes the old column after the backfill copied the row.
    db.execute_script("UPDATE users SET email = 'a2@example.com' WHERE id = 1").unwrap();
    assert_eq!(value(db, "SELECT email_address FROM users WHERE id = 1").as_deref(), Some("a2@example.com"));
    // An old app instance inserts without the new column: filled at once, no migrate needed.
    db.execute_script("INSERT INTO users (id, email) VALUES (2, 'b@example.com')").unwrap();
    assert_eq!(value(db, "SELECT email_address FROM users WHERE id = 2").as_deref(), Some("b@example.com"));
    // A new app instance writes only the new column: the old one is filled for old instances.
    db.execute_script("INSERT INTO users (id, email_address) VALUES (3, 'c@example.com')").unwrap();
    assert_eq!(value(db, "SELECT email FROM users WHERE id = 3").as_deref(), Some("c@example.com"));
    db.execute_script("UPDATE users SET email_address = 'c2@example.com' WHERE id = 3").unwrap();
    assert_eq!(value(db, "SELECT email FROM users WHERE id = 3").as_deref(), Some("c2@example.com"));

    // An unrelated change mid-migration (a rebuild on SQLite) keeps the triggers.
    let with_check = schema.replace(
        "  unique \"users_email_address_key\" { columns = [column.email_address] }",
        "  unique \"users_email_address_key\" { columns = [column.email_address] }\n  check \"id_positive\" { expr = sql(\"id > 0\") }",
    );
    stage(db, &with_check, Stage::Expand);
    db.execute_script("UPDATE users SET email = 'a3@example.com' WHERE id = 1").unwrap();
    assert_eq!(value(db, "SELECT email_address FROM users WHERE id = 1").as_deref(), Some("a3@example.com"));

    stage(db, &with_check, Stage::Migrate);
    let (contract, _) = stage(db, &with_check, Stage::Contract);
    assert!(current_state(db).unwrap().syncs.is_empty(), "sync triggers left behind after contract");
    assert_eq!(value(db, "SELECT email FROM user_emails WHERE id = 1").as_deref(), Some("a3@example.com"));
    format!(
        "=== expand\n{}\n\n{}\n=== contract\n{}\n\n{}",
        explain(&expand, db),
        expand.physical.to_sql(),
        explain(&contract, db),
        contract.physical.to_sql()
    )
}

/// With `sync = "forward"`, writes to the old column carry over, but the old column is never
/// written back.
pub fn forward_sync_never_writes_back(db: &mut dyn Database) {
    let schema = LIFECYCLE_RENAME
        .replace("backfill = column.email", "backfill = column.email\n      sync     = \"forward\"");
    apply_stage(db, &schema, "email_rename", Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a@example.com')").unwrap();
    apply_stage(db, &schema, "email_rename", Stage::Expand).unwrap();

    db.execute_script("UPDATE users SET email = 'a2@example.com' WHERE id = 1").unwrap();
    assert_eq!(
        db.query_scalar("SELECT email_address FROM users WHERE id = 1").unwrap().as_deref(),
        Some("a2@example.com")
    );
    db.execute_script("INSERT INTO users (id, email_address) VALUES (2, 'b@example.com')").unwrap();
    assert_eq!(db.query_scalar("SELECT email FROM users WHERE id = 2").unwrap(), None);
}

/// The `replaces` shorthand: only the final shape is written; ruin derives the old column, the
/// backfill, two-way sync and the view switch.
pub const RECIPE_RENAME: &str = r#"
feature "email_rename" { lifecycle = true }

table "users" {
  column "id" { type = int }
  column "email_address" {
    type = text
    null = false
    replaces {
      column  = column.email
      feature = email_rename
    }
  }

  primary_key { columns = [column.id] }
}

view "user_emails" {
  sql = "SELECT id, email FROM users"
}
"#;

pub fn recipe_rename(db: &mut dyn Database) -> String {
    let stage = |db: &mut dyn Database, s| apply_stage(db, RECIPE_RENAME, "email_rename", s).unwrap().0;
    let value = |db: &mut dyn Database, sql: &str| db.query_scalar(sql).unwrap();

    stage(db, Stage::Off);
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a@example.com')").unwrap();
    let expand = stage(db, Stage::Expand);
    assert_eq!(value(db, "SELECT email_address FROM users WHERE id = 1").as_deref(), Some("a@example.com"));
    db.execute_script("INSERT INTO users (id, email_address) VALUES (2, 'b@example.com')").unwrap();
    assert_eq!(value(db, "SELECT email FROM users WHERE id = 2").as_deref(), Some("b@example.com"));
    stage(db, Stage::Migrate);
    let contract = stage(db, Stage::Contract);
    assert_eq!(value(db, "SELECT email FROM user_emails WHERE id = 2").as_deref(), Some("b@example.com"));
    format!("=== expand\n{}\n=== contract\n{}", explain(&expand, db), explain(&contract, db))
}

/// [`RECIPE_RENAME`] with its table renamed to `accounts`.
fn recipe_rename_on_accounts() -> String {
    RECIPE_RENAME
        .replace("table \"users\" {\n", "table \"accounts\" {\n  renamed_from = \"users\"\n")
        .replace("FROM users", "FROM accounts")
}

/// Sync trigger operations in a plan.
fn sync_ops(plan: &Plan) -> Vec<String> {
    plan.logical
        .ops()
        .filter_map(|op| match op {
            LogicalOp::CreateSync { sync } => Some(format!("create {}", sync.name)),
            LogicalOp::DropSync { sync } => Some(format!("drop {}", sync.name)),
            _ => None,
        })
        .collect()
}

/// A table renamed while a column's sync is in flight keeps its triggers (#64): their names
/// don't hash the table, and they are matched by the table they are on, so nothing is dropped or
/// made again. On MySQL a replacement would leave writes unsynced between two statements.
pub fn table_rename_keeps_sync_triggers(db: &mut dyn Database) {
    let value = |db: &mut dyn Database, sql: &str| db.query_scalar(sql).unwrap();
    let renamed = recipe_rename_on_accounts();

    apply_stage(db, RECIPE_RENAME, "email_rename", Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a')").unwrap();
    apply_stage(db, RECIPE_RENAME, "email_rename", Stage::Expand).unwrap();
    let before: Vec<String> = current_state(db).unwrap().syncs.values().map(|s| s.name.clone()).collect();
    assert_eq!(before.len(), 1, "{before:?}");
    db.execute_script("INSERT INTO users (id, email) VALUES (2, 'b')").unwrap();

    let (plan, _) = apply_stage(db, &renamed, "email_rename", Stage::Expand).unwrap();
    assert!(
        plan.logical.ops().any(|op| matches!(op, LogicalOp::RenameTable { .. })),
        "{}",
        plan.logical.explain()
    );
    assert_eq!(sync_ops(&plan), Vec::<String>::new(), "{}", plan.logical.explain());
    let after = current_state(db).unwrap().syncs;
    assert_eq!(after.values().map(|s| s.name.clone()).collect::<Vec<_>>(), before, "trigger kept its name");
    assert!(after.values().all(|s| s.table == "accounts" && !s.incomplete), "{after:?}");

    // Writes after the rename still sync, both ways.
    db.execute_script("UPDATE accounts SET email = 'a2' WHERE id = 1").unwrap();
    db.execute_script("INSERT INTO accounts (id, email) VALUES (3, 'c')").unwrap();
    db.execute_script("INSERT INTO accounts (id, email_address) VALUES (4, 'd')").unwrap();
    assert_eq!(value(db, "SELECT email_address FROM accounts WHERE id = 1").as_deref(), Some("a2"));
    assert_eq!(value(db, "SELECT email_address FROM accounts WHERE id = 2").as_deref(), Some("b"));
    assert_eq!(value(db, "SELECT email_address FROM accounts WHERE id = 3").as_deref(), Some("c"));
    assert_eq!(value(db, "SELECT email FROM accounts WHERE id = 4").as_deref(), Some("d"));

    // The rest of the rollout recognises the trigger by table, column and hash.
    let (migrate, _) = apply_stage(db, &renamed, "email_rename", Stage::Migrate).unwrap();
    assert_eq!(sync_ops(&migrate), Vec::<String>::new(), "{}", migrate.logical.explain());
    db.execute_script("UPDATE accounts SET email_address = 'd2' WHERE id = 4").unwrap();
    assert_eq!(value(db, "SELECT email FROM accounts WHERE id = 4").as_deref(), Some("d2"));
    let (contract, _) = apply_stage(db, &renamed, "email_rename", Stage::Contract).unwrap();
    assert_eq!(sync_ops(&contract), before.iter().map(|n| format!("drop {n}")).collect::<Vec<_>>());
    assert!(current_state(db).unwrap().syncs.is_empty());
    assert_eq!(
        value(db, "SELECT count(*) FROM accounts WHERE email_address IS NOT NULL").as_deref(),
        Some("4")
    );
}

/// Sync triggers made before #64, whose names hashed the table, are recognised rather than
/// replaced (on MySQL a replacement leaves writes unsynced between two statements), also across
/// a later rename of their table.
pub fn legacy_sync_names_are_kept(db: &mut dyn Database) {
    let value = |db: &mut dyn Database, sql: &str| db.query_scalar(sql).unwrap();
    apply_stage(db, RECIPE_RENAME, "email_rename", Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a')").unwrap();

    // Expand as an older ruin made it: the triggers under their old names.
    let (mut expand, desired) = plan_stage(db, RECIPE_RENAME, "email_rename", Stage::Expand).unwrap();
    let mut legacy = Vec::new();
    for sync in desired.syncs.values() {
        let old = lifecycle::legacy_sync_name(sync, &sync.table).unwrap();
        assert_ne!(old, sync.name);
        for step in &mut expand.physical.steps {
            step.sql = step.sql.replace(&sync.name, &old);
        }
        legacy.push(old);
    }
    apply(db, &expand).unwrap();
    let names = |db: &mut dyn Database| current_state(db).unwrap().syncs.into_keys().collect::<Vec<_>>();
    assert_eq!(names(db), legacy);

    // On Postgres the triggers changed since (same-table rules 3, #89): replaced once, then kept.
    let (again, _) = apply_stage(db, RECIPE_RENAME, "email_rename", Stage::Expand).unwrap();
    let replaced = db.dialect().name() == "postgres";
    assert_eq!(again.is_empty(), !replaced, "{}", again.logical.explain());
    let held = if replaced { desired.syncs.keys().cloned().collect() } else { legacy.clone() };
    assert_eq!(names(db), held);
    let (rename, _) = apply_stage(db, &recipe_rename_on_accounts(), "email_rename", Stage::Expand).unwrap();
    assert_eq!(sync_ops(&rename), Vec::<String>::new(), "{}", rename.logical.explain());
    assert_eq!(names(db), held);
    db.execute_script("UPDATE accounts SET email = 'a2' WHERE id = 1").unwrap();
    assert_eq!(value(db, "SELECT email_address FROM accounts WHERE id = 1").as_deref(), Some("a2"));
}

/// A lookup whose correlated column the looked-up table has too, on `table` (renamed from
/// `from`): its stored transform keeps `<table>.code` (#62).
fn shadowed_lookup_schema(table: &str, from: Option<&str>) -> String {
    let renamed = from.map(|f| format!("  renamed_from = \"{f}\"\n")).unwrap_or_default();
    format!(
        r#"
feature "f" {{ lifecycle = true }}
table "statuses" {{
  column "id" {{ type = int }}
  column "code" {{ type = varchar(20) }}
  column "label" {{ type = varchar(20) }}
  primary_key {{ columns = [column.id] }}
  unique "statuses_code_key" {{ columns = [column.code] }}
  unique "statuses_label_key" {{ columns = [column.label] }}
}}
table "{table}" {{
{renamed}  column "id" {{ type = int }}
  column "code" {{ type = varchar(20) }}
  column "label" {{
    type = varchar(20)
    replaces {{
      column  = column.code
      feature = f
      using   = sql("(SELECT s.label FROM statuses s WHERE s.code = {table}.code)")
      reverse = sql("(SELECT s.code FROM statuses s WHERE s.label = {table}.label)")
    }}
  }}
  primary_key {{ columns = [column.id] }}
}}
"#
    )
}

/// A shadowed lookup's trigger made before #62 (named without the `qualified` flag: as #64
/// named it, or before #64 with the table) is kept on Postgres and MySQL, whose triggers of that
/// time read the row's column, and replaced on SQLite, whose read the lookup table's. Either way
/// a later rename of the table keeps it.
pub fn shadowed_lookup_names_survive_upgrade_and_rename(db: &mut dyn Database) {
    let sqlite = db.dialect().name() == "sqlite";
    let orders = shadowed_lookup_schema("orders", None);
    let accounts = shadowed_lookup_schema("accounts", Some("orders"));
    for pre_64 in [false, true] {
        let tables = current_state(db).unwrap().tables.into_keys().collect::<Vec<_>>();
        for t in tables {
            db.execute_script(&format!("DROP TABLE {t}")).unwrap();
        }
        let _ = db.execute_script("DELETE FROM _ruin_features");
        apply_stage(db, &orders, "f", Stage::Off).unwrap();
        db.execute_script(
            "INSERT INTO statuses (id, code, label) VALUES (1, 'new', 'New'), (2, 'paid', 'Paid')",
        )
        .unwrap();
        db.execute_script("INSERT INTO orders (id, code) VALUES (1, 'paid')").unwrap();

        // Expand as an older ruin named it.
        let (mut expand, desired) = plan_stage(db, &orders, "f", Stage::Expand).unwrap();
        let sync = desired.syncs.values().next().expect("one sync").clone();
        let bare = |v: &lifecycle::BackfillSource| lifecycle::hashed_transform(v, &sync.table).0;
        let reverse = sync.reverse.as_ref().map(|r| (r.column.clone(), bare(&r.value)));
        let source = bare(sync.source.as_ref().unwrap());
        let old = if pre_64 {
            lifecycle::legacy_sync_name(&sync, &sync.table).unwrap()
        } else {
            lifecycle::sync_name_under_rules(
                lifecycle::SYNC_RULES,
                &sync.table,
                &sync.column,
                &source,
                reverse.as_ref(),
                sync.default.as_deref(),
            )
        };
        assert_ne!(old, sync.name, "the qualified flag changes the name");
        for step in &mut expand.physical.steps {
            step.sql = step.sql.replace(&sync.name, &old);
        }
        apply(db, &expand).unwrap();

        // Replaced on SQLite (its old triggers read the lookup's column) and on Postgres (its
        // triggers changed since: same-table rules 3, #89); kept on MySQL.
        let replaced = sqlite || db.dialect().name() == "postgres";
        let (upgrade, _) = apply_stage(db, &orders, "f", Stage::Expand).unwrap();
        let expected =
            if replaced { vec![format!("drop {old}"), format!("create {}", sync.name)] } else { Vec::new() };
        let mut ops = sync_ops(&upgrade);
        ops.sort();
        let mut want = expected.clone();
        want.sort();
        assert_eq!(ops, want, "pre_64 = {pre_64}: {}", upgrade.logical.explain());
        let held = current_state(db).unwrap().syncs.into_keys().collect::<Vec<_>>();
        assert_eq!(held, [if replaced { sync.name.clone() } else { old.clone() }]);

        // A later rename keeps it, whatever it is named.
        let (rename, _) = apply_stage(db, &accounts, "f", Stage::Expand).unwrap();
        assert_eq!(sync_ops(&rename), Vec::<String>::new(), "{}", rename.logical.explain());
        assert_eq!(current_state(db).unwrap().syncs.into_keys().collect::<Vec<_>>(), held);
        let value = |db: &mut dyn Database, sql: &str| db.query_scalar(sql).unwrap().unwrap_or_default();
        db.execute_script("UPDATE accounts SET code = 'new' WHERE id = 1").unwrap();
        assert_eq!(value(db, "SELECT label FROM accounts WHERE id = 1"), "New");
        db.execute_script("INSERT INTO accounts (id, label) VALUES (2, 'Paid')").unwrap();
        assert_eq!(value(db, "SELECT code FROM accounts WHERE id = 2"), "paid");
    }
}

/// A table of [`RECIPE_RENAME`]'s shape named `name` (renamed from `from`), without the view.
fn recipe_table(name: &str, from: Option<&str>) -> String {
    let renamed = from.map(|f| format!("  renamed_from = \"{f}\"\n")).unwrap_or_default();
    format!(
        "table \"{name}\" {{\n{renamed}  column \"id\" {{ type = int }}\n  column \"email_address\" {{\n    type = text\n    null = false\n    replaces {{\n      column  = column.email\n      feature = email_rename\n    }}\n  }}\n\n  primary_key {{ columns = [column.id] }}\n}}\n"
    )
}

/// `feature "email_rename"` and these tables.
fn recipe_tables(tables: &[(&str, Option<&str>)]) -> String {
    let mut src = "feature \"email_rename\" { lifecycle = true }\n\n".to_string();
    for (name, from) in tables {
        src.push_str(&recipe_table(name, *from));
    }
    src
}

/// Writes to `table`'s old column reach the new one, and back.
fn assert_syncs(db: &mut dyn Database, table: &str, id: i64) {
    db.execute_script(&format!("INSERT INTO {table} (id, email) VALUES ({id}, 'x{id}')")).unwrap();
    db.execute_script(&format!("INSERT INTO {table} (id, email_address) VALUES ({}, 'y{id}')", id + 1))
        .unwrap();
    let get = |db: &mut dyn Database, col: &str, id: i64| {
        db.query_scalar(&format!("SELECT {col} FROM {table} WHERE id = {id}")).unwrap()
    };
    assert_eq!(get(db, "email_address", id).as_deref(), Some(format!("x{id}").as_str()), "{table}");
    assert_eq!(get(db, "email", id + 1).as_deref(), Some(format!("y{id}").as_str()), "{table}");
}

/// The same sync on two tables whose names share more than the stem keeps: each gets its own
/// trigger. With the table out of the hash, a cut stem alone named both the same, and one
/// replaced the other in the desired schema, leaving its table's writes unsynced.
pub fn long_table_names_keep_their_syncs_apart(db: &mut dyn Database) {
    let eu = "customer_subscription_billing_events_archive_eu";
    let us = "customer_subscription_billing_events_archive_us";
    let src = recipe_tables(&[(eu, None), (us, None)]);
    apply_stage(db, &src, "email_rename", Stage::Off).unwrap();
    let (expand, _) = apply_stage(db, &src, "email_rename", Stage::Expand).unwrap();
    assert_eq!(sync_ops(&expand).len(), 2, "{}", expand.logical.explain());
    assert_eq!(current_state(db).unwrap().syncs.len(), 2);
    assert_syncs(db, eu, 1);
    assert_syncs(db, us, 1);
}

/// A table whose name leaves none of the column in the trigger's stem, renamed mid-sync, keeps
/// its trigger (matched by table and hash alone).
pub fn long_table_rename_keeps_sync_triggers(db: &mut dyn Database) {
    let old = "customer_subscription_billing_events_archive_eu";
    let new = "customer_subscription_billing_events_archive_emea";
    apply_stage(db, &recipe_tables(&[(old, None)]), "email_rename", Stage::Off).unwrap();
    apply_stage(db, &recipe_tables(&[(old, None)]), "email_rename", Stage::Expand).unwrap();
    assert_syncs(db, old, 1);
    let before: Vec<String> = current_state(db).unwrap().syncs.values().map(|s| s.name.clone()).collect();

    let renamed = recipe_tables(&[(new, Some(old))]);
    let (plan, _) = apply_stage(db, &renamed, "email_rename", Stage::Expand).unwrap();
    assert_eq!(sync_ops(&plan), Vec::<String>::new(), "{}", plan.logical.explain());
    assert_eq!(current_state(db).unwrap().syncs.values().map(|s| s.name.clone()).collect::<Vec<_>>(), before);
    assert_syncs(db, new, 3);
    let (contract, _) = {
        apply_stage(db, &renamed, "email_rename", Stage::Migrate).unwrap();
        apply_stage(db, &renamed, "email_rename", Stage::Contract).unwrap()
    };
    assert_eq!(sync_ops(&contract), before.iter().map(|n| format!("drop {n}")).collect::<Vec<_>>());
}

/// `users` renamed to `accounts` mid-sync keeps its trigger, named after `users`. A new `users`
/// with the same sync then gets a trigger of its own, named apart, rather than taking that one
/// for its own (which left its writes unsynced).
pub fn renamed_table_name_reused_mid_sync(db: &mut dyn Database) {
    reused_name_mid_sync(db, "users", "accounts");
}

/// [`renamed_table_name_reused_mid_sync`] with names long enough that the trigger's plain name is
/// the qualified one already: the new table's takes a salted stem instead.
pub fn long_renamed_table_name_reused_mid_sync(db: &mut dyn Database) {
    reused_name_mid_sync(
        db,
        "customer_subscription_billing_events_archive_eu",
        "customer_subscription_billing_events_archive_emea",
    );
}

fn reused_name_mid_sync(db: &mut dyn Database, users: &str, accounts: &str) {
    apply_stage(db, &recipe_tables(&[(users, None)]), "email_rename", Stage::Off).unwrap();
    apply_stage(db, &recipe_tables(&[(users, None)]), "email_rename", Stage::Expand).unwrap();
    let held: Vec<String> = current_state(db).unwrap().syncs.into_keys().collect();
    apply_stage(db, &recipe_tables(&[(accounts, Some(users))]), "email_rename", Stage::Expand).unwrap();

    // The rename done, `renamed_from` goes (it would refuse a `users` table alongside).
    let both = recipe_tables(&[(accounts, None), (users, None)]);
    let (plan, _) = apply_stage(db, &both, "email_rename", Stage::Expand).unwrap();
    let ops = sync_ops(&plan);
    assert!(
        ops.len() == 1 && ops[0].starts_with("create ") && !held.contains(&ops[0][7..].to_string()),
        "{ops:?}"
    );
    let syncs = current_state(db).unwrap().syncs;
    assert_eq!(syncs.len(), 2, "{syncs:?}");
    assert!(syncs.values().any(|s| s.table == accounts && held.contains(&s.name)), "{syncs:?}");
    assert_syncs(db, accounts, 1);
    assert_syncs(db, users, 1);

    let (migrate, _) = apply_stage(db, &both, "email_rename", Stage::Migrate).unwrap();
    assert_eq!(sync_ops(&migrate), Vec::<String>::new(), "{}", migrate.logical.explain());
    let (contract, _) = apply_stage(db, &both, "email_rename", Stage::Contract).unwrap();
    assert_eq!(sync_ops(&contract).len(), 2, "{}", contract.logical.explain());
    assert!(current_state(db).unwrap().syncs.is_empty());
}

/// The `tighten` shorthand: fill NULLs, then add NOT NULL at contract.
pub const RECIPE_TIGHTEN: &str = r#"
feature "status_required" { lifecycle = true }

table "posts" {
  column "id" { type = int }
  column "status" {
    type = text
    null = false
    tighten {
      feature = status_required
      fill    = "draft"
    }
  }

  primary_key { columns = [column.id] }
}
"#;

pub fn recipe_tighten(db: &mut dyn Database) -> String {
    let stage = |db: &mut dyn Database, s| apply_stage(db, RECIPE_TIGHTEN, "status_required", s).unwrap().0;
    let value = |db: &mut dyn Database, sql: &str| db.query_scalar(sql).unwrap();

    stage(db, Stage::Off);
    db.execute_script("INSERT INTO posts (id, status) VALUES (1, NULL), (2, 'live')").unwrap();
    let expand = stage(db, Stage::Expand);
    assert_eq!(value(db, "SELECT status FROM posts WHERE id = 1").as_deref(), Some("draft"));
    // An old app instance may still write NULL until contract.
    db.execute_script("INSERT INTO posts (id, status) VALUES (3, NULL)").unwrap();
    stage(db, Stage::Migrate);
    assert_eq!(value(db, "SELECT status FROM posts WHERE id = 3").as_deref(), Some("draft"));
    let contract = stage(db, Stage::Contract);
    assert!(
        db.execute_script("INSERT INTO posts (id, status) VALUES (4, NULL)").is_err(),
        "NOT NULL enforced"
    );
    assert_eq!(value(db, "SELECT status FROM posts WHERE id = 2").as_deref(), Some("live"));
    format!("=== expand\n{}\n=== contract\n{}", explain(&expand, db), explain(&contract, db))
}

/// An enum value renamed as a lifecycle change (`replaces_values`).
pub const ENUM_RENAME: &str = r#"
feature "status_rename" { lifecycle = true }

enum "account_status" {
  values = ["pending", "enabled", "closed"]
  replaces_values {
    feature    = status_rename
    values     = { active = "enabled" }
    batch_size = 2
  }
}

table "accounts" {
  column "id" { type = int }
  column "status" {
    type    = enum.account_status
    null    = false
    default = "enabled"
  }

  primary_key { columns = [column.id] }
}
"#;

/// Walks an enum value rename through every stage while old and new app versions write: expand
/// admits both values and changes no rows; migrate rewrites the rows (in batches) and translates
/// writes of the old value from then on; contract removes the old value.
pub fn enum_rename_lifecycle(db: &mut dyn Database) -> String {
    let stage = |db: &mut dyn Database, s| apply_stage(db, ENUM_RENAME, "status_rename", s).unwrap().0;
    let status = |db: &mut dyn Database, id: u32| {
        db.query_scalar(&format!("SELECT status FROM accounts WHERE id = {id}")).unwrap().unwrap_or_default()
    };
    let count = |db: &mut dyn Database, value: &str| {
        db.query_scalar(&format!("SELECT count(*) FROM accounts WHERE status = '{value}'")).unwrap()
    };
    let mut out = String::new();
    let mut show = |name: &str, plan: &Plan| {
        out.push_str(&format!("=== {name}\n{}\n\n{}\n", plan.logical.explain(), plan.physical.to_sql()))
    };

    stage(db, Stage::Off);
    db.execute_script("INSERT INTO accounts (id, status) VALUES (1, 'active'), (2, 'pending')").unwrap();
    db.execute_script("INSERT INTO accounts (id) VALUES (3)").unwrap();
    assert_eq!(status(db, 3), "active", "the default is the old value until contract");
    assert!(db.execute_script("INSERT INTO accounts (id, status) VALUES (9, 'enabled')").is_err());

    show("expand", &stage(db, Stage::Expand));
    assert_eq!(status(db, 1), "active", "expand rewrites nothing: old app versions still read the rows");
    // The new app version may write either value, the old one writes the old value.
    db.execute_script("INSERT INTO accounts (id, status) VALUES (4, 'enabled'), (5, 'active')").unwrap();

    let migrate = stage(db, Stage::Migrate);
    show("migrate", &migrate);
    assert_eq!(count(db, "active").as_deref(), Some("0"), "migrate rewrites every row");
    assert_eq!(count(db, "enabled").as_deref(), Some("4"));
    // An old instance still writing the old value: translated.
    db.execute_script("INSERT INTO accounts (id, status) VALUES (6, 'active')").unwrap();
    db.execute_script("INSERT INTO accounts (id) VALUES (7)").unwrap();
    db.execute_script("UPDATE accounts SET status = 'active' WHERE id = 2").unwrap();
    for id in [2, 6, 7] {
        assert_eq!(status(db, id), "enabled", "row {id}: a write of the old value is translated");
    }

    show("contract", &stage(db, Stage::Contract));
    assert_eq!(count(db, "enabled").as_deref(), Some("7"));
    assert!(
        db.execute_script("INSERT INTO accounts (id, status) VALUES (8, 'active')").is_err(),
        "the old value is gone"
    );
    db.execute_script("INSERT INTO accounts (id) VALUES (8)").unwrap();
    assert_eq!(status(db, 8), "enabled", "the default is the new value");
    out
}

/// Rolling an enum value rename back to off (from expand or migrate) moves rows saying the new
/// value back to the old one, before the type stops admitting it.
pub fn enum_rename_rolls_back(db: &mut dyn Database) {
    let stage = |db: &mut dyn Database, s| apply_stage(db, ENUM_RENAME, "status_rename", s).unwrap().0;
    stage(db, Stage::Off);
    db.execute_script("INSERT INTO accounts (id, status) VALUES (1, 'active')").unwrap();
    stage(db, Stage::Expand);
    db.execute_script("INSERT INTO accounts (id, status) VALUES (2, 'enabled')").unwrap();
    let back = stage(db, Stage::Off);
    assert!(
        back.logical.ops().any(|op| matches!(op, LogicalOp::RewriteValues { values, .. }
            if values == &[("enabled".to_string(), "active".to_string())])),
        "{}",
        back.logical.explain()
    );
    let status = db.query_scalar("SELECT status FROM accounts WHERE id = 2").unwrap();
    assert_eq!(status.as_deref(), Some("active"));
    assert!(db.execute_script("INSERT INTO accounts (id, status) VALUES (3, 'enabled')").is_err());

    // From migrate: every row says the new value and the trigger translates the old one. Back to
    // expand is refused (the old version may run there and can't read the rows); back to off
    // drops the trigger first, so the rewrite to the old value sticks.
    stage(db, Stage::Expand);
    stage(db, Stage::Migrate);
    db.execute_script("INSERT INTO accounts (id, status) VALUES (3, 'active')").unwrap();
    let err = plan_stage(db, ENUM_RENAME, "status_rename", Stage::Expand).unwrap_err().to_string();
    assert!(err.contains("roll back to off instead"), "{err}");
    let back = stage(db, Stage::Off);
    let order: Vec<&str> = back
        .logical
        .ops()
        .filter_map(|op| match op {
            LogicalOp::DropSync { .. } => Some("drop sync"),
            LogicalOp::RewriteValues { back: true, .. } => Some("rewrite back"),
            _ => None,
        })
        .collect();
    assert_eq!(order, ["drop sync", "rewrite back"], "{}", back.logical.explain());
    let active = db.query_scalar("SELECT count(*) FROM accounts WHERE status = 'active'").unwrap();
    assert_eq!(active.as_deref(), Some("3"));
    assert!(current_state(db).unwrap().syncs.is_empty());
}

/// Forcing a feature back from contract (`--allow-backward`) recreates the structures contract
/// removed, empty: the old column a `replaces` derives (#52), a moved column's old copy, and an
/// enum's old value. Advancing again removes them once more.
pub fn forced_back_from_contract(db: &mut dyn Database) {
    let insert = "INSERT INTO users (id, email) VALUES (1, 'a')";
    forced_back(db, RECIPE_RENAME, "email_rename", insert, Some(("users", "email")), |db| {
        // The sync triggers are back, both ways.
        db.execute_script("INSERT INTO users (id, email_address) VALUES (2, 'b')").unwrap();
        assert_eq!(value(db, "SELECT email FROM users WHERE id = 2").as_deref(), Some("b"));
        db.execute_script("UPDATE users SET email = 'a2' WHERE id = 1").unwrap();
        assert_eq!(value(db, "SELECT email_address FROM users WHERE id = 1").as_deref(), Some("a2"));
        db.execute_script("UPDATE users SET email_address = 'a3' WHERE id = 1").unwrap();
        assert_eq!(value(db, "SELECT email FROM users WHERE id = 1").as_deref(), Some("a3"));
    });
}

/// [`forced_back_from_contract`] for a table split: the moved column's old copy.
pub fn table_split_forced_back_from_contract(db: &mut dyn Database) {
    let (split, both) = move_sync(db, TABLE_SPLIT);
    let insert = "INSERT INTO users (id, email, bio) VALUES (1, 'a', 'a')";
    forced_back(db, &split, "profile_split", insert, Some(("users", "bio")), |db| {
        // The sync triggers are back: forward always, back too where the engine allows it.
        db.execute_script("UPDATE users SET bio = 'x' WHERE id = 1").unwrap();
        assert_eq!(value(db, "SELECT bio FROM user_profiles WHERE user_id = 1").as_deref(), Some("x"));
        db.execute_script("INSERT INTO users (id, email, bio) VALUES (2, 'b', 'b')").unwrap();
        assert_eq!(value(db, "SELECT bio FROM user_profiles WHERE user_id = 2").as_deref(), Some("b"));
        if both {
            db.execute_script("UPDATE user_profiles SET bio = 'y' WHERE user_id = 1").unwrap();
            assert_eq!(value(db, "SELECT bio FROM users WHERE id = 1").as_deref(), Some("y"));
        }
    });
}

/// [`forced_back_from_contract`] for an enum value rename: the old value is admitted again, and
/// rows keep the new one.
pub fn enum_rename_forced_back_from_contract(db: &mut dyn Database) {
    let insert = "INSERT INTO accounts (id, status) VALUES (1, 'active')";
    forced_back(db, ENUM_RENAME, "status_rename", insert, None, |db| {
        assert_eq!(value(db, "SELECT status FROM accounts WHERE id = 1").as_deref(), Some("enabled"));
        // Writes of the old value are translated again, as at migrate.
        db.execute_script("INSERT INTO accounts (id, status) VALUES (2, 'active')").unwrap();
        assert_eq!(value(db, "SELECT status FROM accounts WHERE id = 2").as_deref(), Some("enabled"));
    });
}

fn value(db: &mut dyn Database, sql: &str) -> Option<String> {
    db.query_scalar(sql).unwrap()
}

/// Takes `feature` to contract, forces it back to migrate, checks the old column (if any) is back
/// and empty, runs `after`, and advances to contract again.
fn forced_back(
    db: &mut dyn Database,
    schema: &str,
    feature: &str,
    insert: &str,
    old: Option<(&str, &str)>,
    after: impl Fn(&mut dyn Database),
) {
    let stage = |db: &mut dyn Database, s, force| {
        apply_stage_forced(db, schema, feature, s, force).unwrap_or_else(|e| panic!("{feature} {s}: {e}")).0
    };
    stage(db, Stage::Off, false);
    db.execute_script(insert).unwrap();
    for s in [Stage::Expand, Stage::Migrate, Stage::Contract] {
        stage(db, s, false);
    }
    // Refused without the flag.
    let err = plan_stage(db, schema, feature, Stage::Migrate).unwrap_err().to_string();
    assert!(err.contains("cannot move backwards from contract"), "{feature}: {err}");
    stage(db, Stage::Migrate, true);
    if let Some((table, column)) = old {
        assert!(
            current_state(db).unwrap().tables[table].columns.contains_key(column),
            "{table}.{column} not recreated"
        );
        let found = value(db, &format!("SELECT {column} FROM {table} WHERE id = 1"));
        assert_eq!(found, None, "{table}.{column} recreated with data");
    }
    after(db);
    // Advancing again removes them once more.
    stage(db, Stage::Contract, false);
    if let Some((table, column)) = old {
        assert!(!current_state(db).unwrap().tables[table].columns.contains_key(column));
    }
}

/// A table split: users.bio and users.avatar move to user_profiles, keyed one to one by users'
/// primary key. `SYNC` is replaced per engine (see [`move_sync`]).
pub const TABLE_SPLIT: &str = r#"
feature "profile_split" { lifecycle = true }

table "users" {
  column "id" { type = int }
  column "email" { type = text }

  primary_key { columns = [column.id] }
}

table "user_profiles" {
  from { feature = profile_split }

  column "user_id" { type = int }
  column "bio" {
    type = text
    replaces {
      column     = table.users.column.bio
      feature    = profile_split
      batch_size = 2
      sync       = "SYNC"
    }
  }
  column "avatar" {
    type = text
    replaces {
      column     = table.users.column.avatar
      feature    = profile_split
      batch_size = 2
      sync       = "SYNC"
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

/// The inverse: user_profiles.bio moves into users, and user_profiles goes at contract.
pub const TABLE_MERGE: &str = r#"
feature "profile_merge" { lifecycle = true }

table "users" {
  column "id" { type = int }
  column "bio" {
    type = text
    replaces {
      column  = table.user_profiles.column.bio
      feature = profile_merge
      sync    = "SYNC"
    }
  }

  primary_key { columns = [column.id] }
}

table "user_profiles" {
  until = profile_merge

  column "user_id" { type = int }

  primary_key { columns = [column.user_id] }
  foreign_key "user_profiles_user_id_fkey" {
    columns    = [column.user_id]
    references = [table.users.column.id]
    on_delete  = cascade
  }
}
"#;

/// Moved columns sync both ways, except on MySQL, which refuses that (a trigger cannot write the
/// table whose statement fired it) and syncs forward only.
fn move_sync(db: &dyn Database, schema: &str) -> (String, bool) {
    let both = db.dialect().name() != "mysql";
    (schema.replace("\"SYNC\"", if both { "\"bidirectional\"" } else { "\"forward\"" }), both)
}

/// Deletes cascade on every engine (SQLite enforces foreign keys only when asked).
fn enforce_foreign_keys(db: &mut dyn Database) {
    if db.dialect().name() == "sqlite" {
        db.execute_script("PRAGMA foreign_keys = ON").unwrap();
    }
}

/// accounts and users reference each other; the key closing the cycle is on a column a lifecycle
/// feature retires.
pub const FOREIGN_KEY_CYCLE_LIFECYCLE: &str = r#"
feature "owner_split" { lifecycle = true }

table "accounts" {
  column "id" { type = int }
  column "owner_user_id" {
    type  = int
    until = owner_split
  }

  primary_key { columns = [column.id] }

  foreign_key "accounts_owner_fk" {
    columns    = [column.owner_user_id]
    references = [table.users.column.id]
  }
}

table "users" {
  column "id" { type = int }
  column "account_id" {
    type = int
    null = false
  }

  primary_key { columns = [column.id] }

  foreign_key "users_account_fk" {
    columns    = [column.account_id]
    references = [table.accounts.column.id]
    on_delete  = cascade
  }
}
"#;

/// Tables in a foreign-key cycle, created from nothing where the key closing the cycle belongs to
/// a lifecycle feature, then walked to contract (which retires that key with its column). Both
/// keys are enforced from the first apply.
pub fn foreign_key_cycle_lifecycle(db: &mut dyn Database) {
    enforce_foreign_keys(db);
    let stage =
        |db: &mut dyn Database, s| apply_stage(db, FOREIGN_KEY_CYCLE_LIFECYCLE, "owner_split", s).unwrap().0;
    let created = stage(db, Stage::Off);
    let headlines: Vec<String> = created.logical.ops().map(LogicalOp::headline).collect();
    if db.dialect().name() == "sqlite" {
        // Inline: SQLite checks foreign keys as rows change, not when the table is created.
        assert_eq!(headlines, ["create table accounts", "create table users"]);
    } else {
        assert_eq!(
            headlines,
            [
                "create table accounts",
                "create table users",
                "add foreign key accounts_owner_fk on accounts(owner_user_id) -> users(id)"
            ]
        );
        // The key split out is labelled with its feature, like the column it is on.
        assert_eq!(created.logical.nodes[2].feature.as_deref(), Some("owner_split"));
    }
    assert!(db.execute_script("INSERT INTO users (id, account_id) VALUES (1, 99)").is_err());
    db.execute_script("INSERT INTO accounts (id) VALUES (1)").unwrap();
    db.execute_script("INSERT INTO users (id, account_id) VALUES (1, 1)").unwrap();
    assert!(db.execute_script("UPDATE accounts SET owner_user_id = 99 WHERE id = 1").is_err());
    db.execute_script("UPDATE accounts SET owner_user_id = 1 WHERE id = 1").unwrap();

    stage(db, Stage::Expand);
    stage(db, Stage::Migrate);
    let contract = stage(db, Stage::Contract);
    let explained = contract.logical.explain();
    assert!(
        explained.contains("- owner_user_id") || explained.contains("drop column accounts.owner_user_id"),
        "{explained}"
    );
    assert_eq!(
        db.query_scalar("SELECT count(*) FROM users WHERE account_id = 1").unwrap().as_deref(),
        Some("1")
    );
    // Dropping both tables at once: the cycle is gone with the retired key, and users goes first.
    apply_converged(db, &Schema::default(), &PlanOptions::default());
}

/// Walks a table split through every stage while old and new app versions write, and returns the
/// expand and contract plans as snapshot text.
pub fn table_split_lifecycle(db: &mut dyn Database) -> String {
    enforce_foreign_keys(db);
    let (schema, both) = move_sync(db, TABLE_SPLIT);
    let stage = |db: &mut dyn Database, s| apply_stage(db, &schema, "profile_split", s).unwrap();
    let value = |db: &mut dyn Database, sql: &str| db.query_scalar(sql).unwrap();
    let profile = |db: &mut dyn Database, id: u32| {
        db.query_scalar(&format!("SELECT coalesce(bio, '-') FROM user_profiles WHERE user_id = {id}"))
            .unwrap()
    };
    if !both {
        let refused = TABLE_SPLIT.replace("\"SYNC\"", "\"bidirectional\"");
        apply_stage(db, &refused, "profile_split", Stage::Off).unwrap();
        let err = plan_stage(db, &refused, "profile_split", Stage::Expand).unwrap_err().to_string();
        assert!(err.contains("MySQL cannot keep users and user_profiles in step both ways"), "{err}");
    }

    stage(db, Stage::Off);
    db.execute_script(
        "INSERT INTO users (id, email, bio, avatar) VALUES (1, 'a', 'a', NULL), (2, 'b', NULL, NULL), \
         (3, 'c', 'c', 'c.png'), (4, 'd', NULL, 'd.png')",
    )
    .unwrap();

    let (expand, report) = stage(db, Stage::Expand);
    // Rows with a value are copied, two at a time (walking users), and then the profiles walked
    // for values to fill in (none: just inserted); a user with nothing to move gets no row.
    assert_eq!(report, ExecReport { rows: 3, batches: 4, ..ExecReport::default() });
    assert_eq!(value(db, "SELECT count(*) FROM user_profiles").as_deref(), Some("3"));
    assert_eq!(profile(db, 2), None);
    assert_eq!(value(db, "SELECT avatar FROM user_profiles WHERE user_id = 3").as_deref(), Some("c.png"));

    // The old app version writes users only.
    db.execute_script("INSERT INTO users (id, email, bio) VALUES (5, 'e', 'e')").unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (6, 'f')").unwrap();
    db.execute_script("UPDATE users SET bio = 'b' WHERE id = 2").unwrap();
    db.execute_script("UPDATE users SET bio = 'a2' WHERE id = 1").unwrap();
    assert_eq!(profile(db, 5).as_deref(), Some("e"), "a row inserted with a value gets its profile");
    assert_eq!(profile(db, 6), None, "no profile row is invented for nothing");
    assert_eq!(profile(db, 2).as_deref(), Some("b"), "the missing row is inserted on update");
    assert_eq!(profile(db, 1).as_deref(), Some("a2"));
    db.execute_script("UPDATE users SET bio = NULL WHERE id = 1").unwrap();
    assert_eq!(profile(db, 1).as_deref(), Some("-"), "the row stays, the value follows");

    // The new app version inserts the user, then its own profile row (none was made for it).
    db.execute_script("INSERT INTO users (id, email) VALUES (7, 'g')").unwrap();
    db.execute_script("INSERT INTO user_profiles (user_id, bio) VALUES (7, 'g')").unwrap();
    if both {
        assert_eq!(value(db, "SELECT bio FROM users WHERE id = 7").as_deref(), Some("g"), "written back");
        db.execute_script("UPDATE user_profiles SET avatar = 'a.png' WHERE user_id = 1").unwrap();
        assert_eq!(value(db, "SELECT avatar FROM users WHERE id = 1").as_deref(), Some("a.png"));
        // Deleting a profile row reads as NULL for the old version.
        db.execute_script("DELETE FROM user_profiles WHERE user_id = 3").unwrap();
        assert_eq!(
            value(db, "SELECT count(*) FROM users WHERE id = 3 AND bio IS NULL AND avatar IS NULL")
                .as_deref(),
            Some("1")
        );
    }
    // Deleting a user deletes its profile (the foreign key cascades).
    db.execute_script("DELETE FROM users WHERE id = 5").unwrap();
    assert_eq!(profile(db, 5), None);

    // An unrelated change to the new table mid-migration (a rebuild on SQLite, which drops and
    // re-creates the trigger on users naming it) keeps the copies in step.
    let with_check = schema.replace(
        "  primary_key { columns = [column.user_id] }",
        "  primary_key { columns = [column.user_id] }\n  check \"user_id_positive\" { expr = sql(\"user_id > 0\") }",
    );
    let stage = |db: &mut dyn Database, s| apply_stage(db, &with_check, "profile_split", s).unwrap();
    stage(db, Stage::Expand);
    db.execute_script("UPDATE users SET bio = 'b3' WHERE id = 2").unwrap();
    assert_eq!(profile(db, 2).as_deref(), Some("b3"));
    db.execute_script("UPDATE users SET bio = 'b' WHERE id = 2").unwrap();

    stage(db, Stage::Migrate);
    let (contract, _) = stage(db, Stage::Contract);
    let after = current_state(db).unwrap();
    assert!(after.syncs.is_empty(), "sync triggers left behind after contract");
    assert!(!after.tables["users"].columns.contains_key("bio"));
    assert_eq!(profile(db, 2).as_deref(), Some("b"));
    assert_eq!(profile(db, 7).as_deref(), Some("g"));
    format!(
        "=== expand\n{}\n\n{}\n=== contract\n{}\n\n{}",
        explain(&expand, db),
        expand.physical.to_sql(),
        explain(&contract, db),
        contract.physical.to_sql()
    )
}

/// Walks a table merge through every stage while old and new app versions write, and returns the
/// expand and contract plans as snapshot text.
pub fn table_merge_lifecycle(db: &mut dyn Database) -> String {
    enforce_foreign_keys(db);
    let (schema, both) = move_sync(db, TABLE_MERGE);
    let stage = |db: &mut dyn Database, s| apply_stage(db, &schema, "profile_merge", s).unwrap();
    let bio = |db: &mut dyn Database, id: u32| {
        db.query_scalar(&format!("SELECT bio FROM users WHERE id = {id}")).unwrap()
    };
    let profile = |db: &mut dyn Database, id: u32| {
        db.query_scalar(&format!("SELECT coalesce(bio, '-') FROM user_profiles WHERE user_id = {id}"))
            .unwrap()
    };

    stage(db, Stage::Off);
    db.execute_script("INSERT INTO users (id) VALUES (1), (2), (3), (4)").unwrap();
    db.execute_script("INSERT INTO user_profiles (user_id, bio) VALUES (1, 'a'), (3, 'c'), (4, NULL)")
        .unwrap();

    let (expand, report) = stage(db, Stage::Expand);
    assert_eq!(report.rows, 2, "rows with a value are copied");
    assert_eq!(bio(db, 1).as_deref(), Some("a"));
    assert_eq!(bio(db, 4), None);

    // The old app version writes user_profiles only.
    db.execute_script("INSERT INTO user_profiles (user_id, bio) VALUES (2, 'b')").unwrap();
    db.execute_script("UPDATE user_profiles SET bio = 'a2' WHERE user_id = 1").unwrap();
    db.execute_script("DELETE FROM user_profiles WHERE user_id = 3").unwrap();
    assert_eq!(bio(db, 2).as_deref(), Some("b"));
    assert_eq!(bio(db, 1).as_deref(), Some("a2"));
    assert_eq!(bio(db, 3), None, "a deleted profile reads as NULL");

    if both {
        // The new app version writes users only.
        db.execute_script("UPDATE users SET bio = 'b2' WHERE id = 2").unwrap();
        db.execute_script("INSERT INTO users (id, bio) VALUES (6, 'f')").unwrap();
        db.execute_script("INSERT INTO users (id) VALUES (7)").unwrap();
        assert_eq!(profile(db, 2).as_deref(), Some("b2"));
        assert_eq!(
            profile(db, 6).as_deref(),
            Some("f"),
            "a missing profile is inserted when there is a value"
        );
        assert_eq!(profile(db, 7), None);
        db.execute_script("UPDATE users SET bio = 'd' WHERE id = 4").unwrap();
        assert_eq!(profile(db, 4).as_deref(), Some("d"));
    }

    stage(db, Stage::Migrate);
    let (contract, _) = stage(db, Stage::Contract);
    let after = current_state(db).unwrap();
    assert!(!after.tables.contains_key("user_profiles"));
    assert!(after.syncs.is_empty(), "sync triggers left behind after contract");
    assert_eq!(bio(db, 1).as_deref(), Some("a2"));
    format!(
        "=== expand\n{}\n\n{}\n=== contract\n{}\n\n{}",
        explain(&expand, db),
        expand.physical.to_sql(),
        explain(&contract, db),
        contract.physical.to_sql()
    )
}

/// Rolling a split back from expand to off drops the new table; with two-way sync the old
/// columns hold what the new app version wrote. With forward sync (MySQL) the rollback would lose
/// those writes, so it is refused.
pub fn table_split_rolls_back(db: &mut dyn Database) {
    let (schema, both) = move_sync(db, TABLE_SPLIT);
    let stage = |db: &mut dyn Database, s| apply_stage(db, &schema, "profile_split", s).unwrap().0;
    stage(db, Stage::Off);
    db.execute_script("INSERT INTO users (id, email, bio) VALUES (1, 'a', 'a')").unwrap();
    stage(db, Stage::Expand);
    db.execute_script("INSERT INTO users (id, email) VALUES (2, 'b')").unwrap();
    db.execute_script("INSERT INTO user_profiles (user_id, bio) VALUES (2, 'b')").unwrap();
    if !both {
        let err = plan_stage(db, &schema, "profile_split", Stage::Off).unwrap_err().to_string();
        assert!(err.contains("would lose writes: users.bio -> user_profiles.bio"), "{err}");
        return;
    }
    let back = stage(db, Stage::Off);
    assert!(
        back.logical
            .ops()
            .any(|op| matches!(op, LogicalOp::DropTable { table } if table.name == "user_profiles")),
        "{}",
        back.logical.explain()
    );
    let after = current_state(db).unwrap();
    assert!(!after.tables.contains_key("user_profiles"));
    assert!(after.syncs.is_empty());
    if both {
        assert_eq!(db.query_scalar("SELECT bio FROM users WHERE id = 2").unwrap().as_deref(), Some("b"));
    }
}

/// A NOT NULL column split off its table: expand relaxes the source's NOT NULL (on SQLite by
/// rebuilding it) before the copy reads it. Found by ruin-sim (the copy was ordered before the
/// rebuild, and planning refused a dependency cycle).
pub fn table_split_not_null(db: &mut dyn Database) {
    let schema = TABLE_SPLIT.replace(
        "    type = text\n    replaces {\n      column     = table.users.column.bio",
        "    type = text\n    null = false\n    replaces {\n      column     = table.users.column.bio",
    );
    assert!(schema.contains("null = false"));
    let (schema, _) = move_sync(db, &schema);
    enforce_foreign_keys(db);
    let stage = |db: &mut dyn Database, s| apply_stage(db, &schema, "profile_split", s).unwrap().0;
    stage(db, Stage::Off);
    db.execute_script("INSERT INTO users (id, email, bio) VALUES (1, 'a', 'x'), (2, 'b', 'y')").unwrap();
    stage(db, Stage::Expand);
    assert_eq!(db.query_scalar("SELECT count(*) FROM user_profiles").unwrap().as_deref(), Some("2"));
    // The old version's inserts keep working, and so do the new version's, which leave bio out.
    db.execute_script("INSERT INTO users (id, email, bio) VALUES (3, 'c', 'z')").unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (4, 'd')").unwrap();
    stage(db, Stage::Migrate);
    stage(db, Stage::Contract);
    assert_eq!(
        db.query_scalar("SELECT bio FROM user_profiles WHERE user_id = 3").unwrap().as_deref(),
        Some("z")
    );
}

/// `replaces` on a column with a default (#21, #27): the new column is added without its
/// default until contract, so the copy fills every existing row (and a carried unique constraint
/// does not see every row get the same default); insert triggers apply one rule per pair.
pub const REPLACES_WITH_DEFAULT: &str = r#"
feature "f" { lifecycle = true }

table "t" {
  column "id" { type = int }
  column "b" {
    type    = varchar(20)
    default = "d"
    replaces {
      column  = column.a
      feature = f
    }
  }

  primary_key { columns = [column.id] }
  unique "t_a_key" { columns = [column.a] }
}
"#;

pub fn replaces_with_default_keeps_values(db: &mut dyn Database) {
    let stage = |db: &mut dyn Database, s| apply_stage(db, REPLACES_WITH_DEFAULT, "f", s).unwrap().0;
    let b = |db: &mut dyn Database, id: u32| {
        db.query_scalar(&format!("SELECT b FROM t WHERE id = {id}")).unwrap()
    };
    let a = |db: &mut dyn Database, id: u32| {
        db.query_scalar(&format!("SELECT a FROM t WHERE id = {id}")).unwrap()
    };

    stage(db, Stage::Off);
    db.execute_script("INSERT INTO t (id, a) VALUES (1, 'one'), (2, 'two')").unwrap();
    let expand = stage(db, Stage::Expand);
    let added = expand.logical.ops().find_map(|op| match op {
        LogicalOp::AddColumn { column, .. } if column.name == "b" => Some(column.default.clone()),
        LogicalOp::RebuildTable { to, .. } => Some(to.columns["b"].default.clone()),
        _ => None,
    });
    assert_eq!(added, Some(None), "added without its default:\n{}", expand.logical.explain());
    assert_eq!(b(db, 1).as_deref(), Some("one"), "the expand copy filled the row");
    assert_eq!(b(db, 2).as_deref(), Some("two"));

    // The new version writes only b: mirrored to a, over a's default. (First: SQLite's triggers
    // run after the insert, which checks a's unique constraint with the default in it.)
    db.execute_script("INSERT INTO t (id, b) VALUES (5, 'five')").unwrap();
    assert_eq!(a(db, 5).as_deref(), Some("five"));
    // The old version writes only a (or leaves it to its default): copied to b.
    db.execute_script("INSERT INTO t (id, a) VALUES (3, 'three')").unwrap();
    db.execute_script("INSERT INTO t (id) VALUES (4)").unwrap();
    assert_eq!(b(db, 3).as_deref(), Some("three"));
    assert_eq!(b(db, 4).as_deref(), Some("d"), "a's default, copied");
    // Updates carry over either way.
    db.execute_script("UPDATE t SET a = 'one2' WHERE id = 1").unwrap();
    db.execute_script("UPDATE t SET b = 'two2' WHERE id = 2").unwrap();
    assert_eq!(b(db, 1).as_deref(), Some("one2"));
    assert_eq!(a(db, 2).as_deref(), Some("two2"));

    stage(db, Stage::Migrate);
    stage(db, Stage::Contract);
    let values = (1..=5).map(|id| b(db, id).unwrap_or_default()).collect::<Vec<_>>();
    assert_eq!(values, ["one2", "two2", "three", "d", "five"]);
    // The default is there from contract on.
    assert_eq!(current_state(db).unwrap().tables["t"].columns["b"].default.as_deref(), Some("'d'"));
}

/// The old column has no default, the new one does: an insert leaving both unset gets the
/// default in both (rule 3 of #27), in either sync mode (forward: the new column only).
pub fn insert_without_either_column_gets_the_default(db: &mut dyn Database) {
    let schema = |sync: &str| {
        format!(
            r#"
feature "f" {{ lifecycle = true }}

table "t" {{
  column "id" {{ type = int }}
  column "a" {{ type = text }}
  column "b" {{
    type    = text
    default = "d"
    replaces {{
      column  = column.a
      feature = f
      sync    = "{sync}"
    }}
  }}

  primary_key {{ columns = [column.id] }}
}}
"#
        )
    };
    let value = |db: &mut dyn Database, sql: &str| db.query_scalar(sql).unwrap();
    for (sync, id) in [("bidirectional", 1), ("forward", 2)] {
        let schema = schema(sync);
        if id == 1 {
            apply_stage(db, &schema, "f", Stage::Off).unwrap();
            apply_stage(db, &schema, "f", Stage::Expand).unwrap();
        } else {
            // A changed definition replaces the triggers.
            apply_stage(db, &schema, "f", Stage::Expand).unwrap();
        }
        db.execute_script(&format!("INSERT INTO t (id) VALUES ({id})")).unwrap();
        assert_eq!(value(db, &format!("SELECT b FROM t WHERE id = {id}")).as_deref(), Some("d"), "{sync}");
        let old = value(db, &format!("SELECT a FROM t WHERE id = {id}"));
        assert_eq!(old.as_deref(), if sync == "forward" { None } else { Some("d") }, "{sync}");
        // A value on either side is copied as is.
        db.execute_script(&format!("INSERT INTO t (id, a) VALUES ({}, 'x')", id + 10)).unwrap();
        assert_eq!(value(db, &format!("SELECT b FROM t WHERE id = {}", id + 10)).as_deref(), Some("x"));
    }
}

/// With sync, the copy is current from expand on, so migrate runs no catch-up, which could only
/// overwrite a NULL the new version wrote on purpose (#27). Without sync it still runs.
pub fn synced_copies_skip_the_catch_up(db: &mut dyn Database) {
    let schema = LIFECYCLE_RENAME
        .replace("backfill = column.email", "backfill = column.email\n      sync     = \"forward\"");
    let stage = |db: &mut dyn Database, s| apply_stage(db, &schema, "email_rename", s).unwrap().0;
    stage(db, Stage::Off);
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a@example.com')").unwrap();
    stage(db, Stage::Expand);
    db.execute_script("UPDATE users SET email_address = NULL WHERE id = 1").unwrap();
    let migrate = stage(db, Stage::Migrate);
    assert!(
        !migrate.logical.ops().any(|op| matches!(op, LogicalOp::Backfill { .. })),
        "{}",
        migrate.logical.explain()
    );
    assert_eq!(db.query_scalar("SELECT email_address FROM users WHERE id = 1").unwrap(), None);
}

/// A copy without sync (#27 review): the new column has no default while the copy runs, and gets
/// it at migrate, after the catch-up, so the new version's inserts from then on get it.
pub const UNSYNCED_COPY_WITH_DEFAULT: &str = r#"
feature "f" { lifecycle = true }

table "t" {
  column "id" { type = int }
  column "a" {
    type  = text
    until = f
  }
  column "b" {
    type    = text
    default = "d"
    from {
      feature  = f
      backfill = sql("upper(a)")
    }
  }

  primary_key { columns = [column.id] }
}
"#;

pub fn unsynced_copy_gets_its_default_at_migrate(db: &mut dyn Database) {
    let stage = |db: &mut dyn Database, s| apply_stage(db, UNSYNCED_COPY_WITH_DEFAULT, "f", s).unwrap().0;
    let b = |db: &mut dyn Database, id: u32| {
        db.query_scalar(&format!("SELECT b FROM t WHERE id = {id}")).unwrap()
    };
    let default = |db: &mut dyn Database| current_state(db).unwrap().tables["t"].columns["b"].default.clone();
    stage(db, Stage::Off);
    db.execute_script("INSERT INTO t (id, a) VALUES (1, 'x')").unwrap();
    stage(db, Stage::Expand);
    assert_eq!(b(db, 1).as_deref(), Some("X"));
    assert_eq!(default(db), None, "no default while the copy runs");
    db.execute_script("INSERT INTO t (id, a) VALUES (2, 'y')").unwrap();
    stage(db, Stage::Migrate);
    assert_eq!(b(db, 2).as_deref(), Some("Y"), "caught up");
    assert_eq!(default(db).as_deref(), Some("'d'"), "the default from migrate on");
    db.execute_script("INSERT INTO t (id, a) VALUES (3, 'z')").unwrap();
    assert_eq!(b(db, 3).as_deref(), Some("d"));
    stage(db, Stage::Contract);
    let values = (1..=3).map(|id| b(db, id).unwrap_or_default()).collect::<Vec<_>>();
    assert_eq!(values, ["X", "Y", "d"]);
}

/// A split into a table the feature creates keeps the new column's default throughout, whatever
/// the sync (#27 review): the table has no rows for it to mask. Forward sync, as on MySQL.
pub fn split_into_a_new_table_keeps_its_default(db: &mut dyn Database) {
    enforce_foreign_keys(db);
    let schema = TABLE_SPLIT.replace("\"SYNC\"", "\"forward\"").replace(
        "  column \"bio\" {\n    type = text\n",
        "  column \"bio\" {\n    type    = text\n    default = \"none\"\n",
    );
    assert!(schema.contains("default = \"none\""));
    let stage = |db: &mut dyn Database, s| apply_stage(db, &schema, "profile_split", s).unwrap().0;
    let profile = |db: &mut dyn Database, id: u32| {
        db.query_scalar(&format!("SELECT bio FROM user_profiles WHERE user_id = {id}")).unwrap()
    };
    stage(db, Stage::Off);
    db.execute_script("INSERT INTO users (id, email, bio) VALUES (1, 'a', 'x')").unwrap();
    stage(db, Stage::Expand);
    assert_eq!(profile(db, 1).as_deref(), Some("x"));
    // The new version inserts a user (writing bio itself, as forward sync asks), then a profile
    // without bio: the column's default.
    db.execute_script("INSERT INTO users (id, email, bio) VALUES (2, 'b', NULL)").unwrap();
    db.execute_script("INSERT INTO user_profiles (user_id, avatar) VALUES (2, 'b.png')").unwrap();
    assert_eq!(profile(db, 2).as_deref(), Some("none"));
    stage(db, Stage::Migrate);
    db.execute_script("INSERT INTO users (id, email, bio) VALUES (3, 'c', NULL)").unwrap();
    db.execute_script("INSERT INTO user_profiles (user_id, avatar) VALUES (3, 'c.png')").unwrap();
    assert_eq!(profile(db, 3).as_deref(), Some("none"));
    stage(db, Stage::Contract);
    assert_eq!(profile(db, 2).as_deref(), Some("none"));
}

/// The new column's default for inserts leaving both columns NULL (rule 3 of #27), where the old
/// column has none, mirrored to the old column. Rows from before expand are copied as they are,
/// NULL included. Not where a unique key covers the pair at any stage (every such row would get
/// the same value): here on the old column of `u`, and only at contract on the new one of `v`.
pub const DEFAULT_FOR_BOTH_UNSET: &str = r#"
feature "f" { lifecycle = true }

table "t" {
  column "id" { type = int }
  column "a" { type = varchar(20) }
  column "b" {
    type    = varchar(20)
    default = "d"
    replaces {
      column  = column.a
      feature = f
    }
  }

  primary_key { columns = [column.id] }
}

table "u" {
  column "id" { type = int }
  column "a" { type = varchar(20) }
  column "b" {
    type    = varchar(20)
    default = "d"
    replaces {
      column  = column.a
      feature = f
    }
  }

  primary_key { columns = [column.id] }
  unique "u_a_key" { columns = [column.a] }
}

table "v" {
  column "id" { type = int }
  column "a" { type = varchar(20) }
  column "b" {
    type    = varchar(20)
    default = "d"
    replaces {
      column  = column.a
      feature = f
    }
  }

  primary_key { columns = [column.id] }
  unique "v_b_key" {
    columns = [column.b]
    from { feature = f.contract }
  }
}
"#;

pub fn default_for_both_unset_on_insert(db: &mut dyn Database) {
    let stage = |db: &mut dyn Database, s| apply_stage(db, DEFAULT_FOR_BOTH_UNSET, "f", s).unwrap().0;
    let row = |db: &mut dyn Database, t: &str, id: u32| {
        db.query_scalar(&format!(
            "SELECT concat(coalesce(a, '-'), '/', coalesce(b, '-')) FROM {t} WHERE id = {id}"
        ))
        .unwrap()
        .unwrap_or_default()
    };
    let loaded =
        ruin_hcl::parse_str_with(DEFAULT_FOR_BOTH_UNSET, &[("f".into(), "expand".into())].into()).unwrap();
    assert!(
        loaded.warnings.iter().any(|w| w.contains("column a has no default and t.b declares 'd'")),
        "{:?}",
        loaded.warnings
    );
    stage(db, Stage::Off);
    db.execute_script("INSERT INTO t (id, a) VALUES (1, NULL), (2, 'x')").unwrap();
    db.execute_script("INSERT INTO u (id, a) VALUES (1, NULL), (2, NULL)").unwrap();
    stage(db, Stage::Expand);
    // Existing rows are copied as they are.
    assert_eq!(row(db, "t", 1), "-/-");
    assert_eq!(row(db, "t", 2), "x/x");
    // An insert leaving both unset gets the default in both.
    db.execute_script("INSERT INTO t (id) VALUES (3)").unwrap();
    assert_eq!(row(db, "t", 3), "d/d");
    // A unique key only from contract still counts: two such inserts stay NULL, and contract
    // can add the key.
    db.execute_script("INSERT INTO v (id) VALUES (1), (2)").unwrap();
    assert_eq!(row(db, "v", 2), "-/-");
    // With a unique key: NULLs stay NULL, and more of them can be written.
    assert_eq!(row(db, "u", 1), "-/-");
    db.execute_script("INSERT INTO u (id) VALUES (3)").unwrap();
    db.execute_script("INSERT INTO u (id, a) VALUES (4, NULL)").unwrap();
    assert_eq!(row(db, "u", 4), "-/-");
    stage(db, Stage::Migrate);
    stage(db, Stage::Contract);
    assert_eq!(db.query_scalar("SELECT count(*) FROM u WHERE b IS NULL").unwrap().as_deref(), Some("4"));
}

/// A transformed pair keeps what each version wrote (#27 review): on SQLite the forward trigger
/// no longer copies the old column back over the new one after the reverse filled it (a lossy
/// `cents / 100` clobbered `cents`), and a NULL transform result does not bring in the default.
pub const TRANSFORMED_PAIRS: &str = r#"
feature "f" { lifecycle = true }

table "p" {
  column "id" { type = int }
  column "price" { type = int }
  column "cents" {
    type = int
    replaces {
      column  = column.price
      feature = f
      using   = sql("price * 100")
      reverse = sql("cents / 100")
    }
  }

  primary_key { columns = [column.id] }
}

table "n" {
  column "id" { type = int }
  column "a" { type = text }
  column "b" {
    type    = text
    default = "d"
    replaces {
      column  = column.a
      feature = f
      using   = sql("nullif(a, 'x')")
      reverse = sql("b")
    }
  }

  primary_key { columns = [column.id] }
}
"#;

pub fn transformed_pairs_keep_what_was_written(db: &mut dyn Database) {
    let stage = |db: &mut dyn Database, s| apply_stage(db, TRANSFORMED_PAIRS, "f", s).unwrap().0;
    let value = |db: &mut dyn Database, sql: &str| db.query_scalar(sql).unwrap();
    stage(db, Stage::Off);
    stage(db, Stage::Expand);
    // The new version writes cents only.
    db.execute_script("INSERT INTO p (id, cents) VALUES (1, 150)").unwrap();
    assert_eq!(value(db, "SELECT cents FROM p WHERE id = 1").as_deref(), Some("150"));
    assert!(value(db, "SELECT price FROM p WHERE id = 1").is_some(), "mirrored to price");
    db.execute_script("UPDATE p SET cents = 250 WHERE id = 1").unwrap();
    assert_eq!(value(db, "SELECT cents FROM p WHERE id = 1").as_deref(), Some("250"));
    // The old version writes price: carried forward.
    db.execute_script("UPDATE p SET price = 4 WHERE id = 1").unwrap();
    assert_eq!(value(db, "SELECT cents FROM p WHERE id = 1").as_deref(), Some("400"));
    // A transform giving NULL for a value: no default, and the old column keeps what was written.
    db.execute_script("INSERT INTO n (id, a) VALUES (1, 'x')").unwrap();
    assert_eq!(value(db, "SELECT a FROM n WHERE id = 1").as_deref(), Some("x"));
    assert_eq!(value(db, "SELECT b FROM n WHERE id = 1"), None);
}

/// A table split into a table that already exists (#54): refused on leaving off, even with
/// the overrides, since the rows ruin would insert there collide with the old app version's own
/// inserts and a rollback would leave them behind. Nothing changes in the database.
pub const TABLE_SPLIT_INTO_EXISTING: &str = r#"
feature "profile_split" { lifecycle = true }

table "users" {
  column "id" { type = int }
  column "email" { type = text }
  column "bio" { type = text }

  primary_key { columns = [column.id] }
}

table "user_profiles" {
  column "user_id" { type = int }
  column "avatar" { type = text }
  column "bio" {
    type    = text
    default = "none"
    replaces {
      column  = table.users.column.bio
      feature = profile_split
      sync    = "SYNC"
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

pub fn table_split_into_existing_table_is_refused(db: &mut dyn Database) {
    enforce_foreign_keys(db);
    let (schema, _) = move_sync(db, TABLE_SPLIT_INTO_EXISTING);
    apply_stage(db, &schema, "profile_split", Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email, bio) VALUES (1, 'a', 'bio1'), (2, 'b', NULL)").unwrap();
    db.execute_script("INSERT INTO user_profiles (user_id, avatar) VALUES (2, 'av2')").unwrap();
    for force in [false, true] {
        let err =
            apply_stage_forced(db, &schema, "profile_split", Stage::Expand, force).unwrap_err().to_string();
        assert!(err.contains("into user_profiles, which already exists"), "{err}");
        assert!(err.contains("new table instead"), "{err}");
    }
    let after = current_state(db).unwrap();
    assert!(!after.tables["user_profiles"].columns.contains_key("bio"));
    assert!(read_feature_stages(db).unwrap().get("profile_split").is_none_or(|s| *s == Stage::Off));
    assert_eq!(db.query_scalar("SELECT count(*) FROM user_profiles").unwrap().as_deref(), Some("1"));
}

/// Inserting a row on the old side of a move keeps what the new version already wrote on the
/// other side, instead of overwriting it with NULL (#27): a merge with forward sync, where the
/// new version writes the parent's copy and the old version then inserts the child row.
pub fn table_moves_keep_new_values_on_insert(db: &mut dyn Database) {
    enforce_foreign_keys(db);
    let schema = TABLE_MERGE.replace("\"SYNC\"", "\"forward\"").replace(
        "  column \"bio\" {\n    type = text\n",
        "  column \"bio\" {\n    type    = text\n    default = \"none\"\n",
    );
    assert!(schema.contains("default = \"none\""));
    let stage = |db: &mut dyn Database, s| apply_stage(db, &schema, "profile_merge", s).unwrap().0;
    let bio = |db: &mut dyn Database, id: u32| {
        db.query_scalar(&format!("SELECT bio FROM users WHERE id = {id}")).unwrap()
    };
    stage(db, Stage::Off);
    db.execute_script("INSERT INTO users (id) VALUES (1)").unwrap();
    db.execute_script("INSERT INTO user_profiles (user_id, bio) VALUES (1, 'a')").unwrap();
    stage(db, Stage::Expand);
    assert_eq!(bio(db, 1).as_deref(), Some("a"));

    // The new version writes users.bio; the old one then inserts the profile row without it.
    db.execute_script("INSERT INTO users (id, bio) VALUES (2, 'b')").unwrap();
    db.execute_script("INSERT INTO user_profiles (user_id) VALUES (2)").unwrap();
    assert_eq!(bio(db, 2).as_deref(), Some("b"), "kept");
    // With nothing on the new side, the old side's value is copied.
    db.execute_script("INSERT INTO users (id) VALUES (3)").unwrap();
    db.execute_script("INSERT INTO user_profiles (user_id, bio) VALUES (3, 'c')").unwrap();
    assert_eq!(bio(db, 3).as_deref(), Some("c"));

    stage(db, Stage::Migrate);
    // The old version still runs at migrate: the parent's copy has no default yet (a merge keeps
    // it back until contract), so its profile rows still reach it (#46 review).
    db.execute_script("INSERT INTO users (id) VALUES (4)").unwrap();
    db.execute_script("INSERT INTO user_profiles (user_id, bio) VALUES (4, 'd')").unwrap();
    assert_eq!(bio(db, 4).as_deref(), Some("d"));
    stage(db, Stage::Contract);
    assert_eq!(bio(db, 2).as_deref(), Some("b"));
    assert_eq!(bio(db, 4).as_deref(), Some("d"));
}

/// Privileges on the tables of a split or merge follow them through the stages: a grant on a
/// split's new table is made once the table exists (expand), and a grant on a merge's `until`
/// table goes with it at contract, while the plans keep converging.
pub fn table_moves_keep_grants(db: &mut dyn Database) {
    if !db.dialect().capabilities().roles {
        return;
    }
    let tag =
        format!("{}_{}", std::process::id(), NEXT_ROLE_SET.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
    let reader = format!("ruin_mover_{tag}");
    drop_roles(db, &[&reader]);
    let granted = |db: &mut dyn Database, table: &str| {
        current_state(db).unwrap().grants.contains(&ruin_core::Grant {
            role: reader.clone(),
            object: table.into(),
            privilege: "select".into(),
        })
    };

    let (split, _) = move_sync(db, TABLE_SPLIT);
    let split = format!(
        "{split}{}",
        role_block(&reader, false, &[("\"select\"", "table.users, table.user_profiles")])
    );
    apply_stage(db, &split, "profile_split", Stage::Off).unwrap();
    assert!(granted(db, "users") && !granted(db, "user_profiles"));
    apply_stage(db, &split, "profile_split", Stage::Expand).unwrap();
    assert!(granted(db, "user_profiles"), "granted once the split's table exists");
    apply_stage(db, &split, "profile_split", Stage::Migrate).unwrap();
    apply_stage(db, &split, "profile_split", Stage::Contract).unwrap();
    assert!(granted(db, "users") && granted(db, "user_profiles"));

    // The same tables, merged back (another feature).
    let (merge, _) = move_sync(db, TABLE_MERGE);
    let merge = format!(
        "{merge}{}",
        role_block(&reader, false, &[("\"select\"", "table.users, table.user_profiles")])
    );
    apply_stage(db, &merge, "profile_merge", Stage::Off).unwrap();
    assert!(granted(db, "user_profiles"));
    apply_stage(db, &merge, "profile_merge", Stage::Expand).unwrap();
    apply_stage(db, &merge, "profile_merge", Stage::Migrate).unwrap();
    apply_stage(db, &merge, "profile_merge", Stage::Contract).unwrap();
    assert!(granted(db, "users") && !granted(db, "user_profiles"), "the privilege went with the table");
    drop_roles(db, &[&reader]);
}

/// Position of the first node matching `pred` in a plan.
fn position(plan: &Plan, pred: impl Fn(&LogicalOp) -> bool) -> usize {
    plan.logical
        .ops()
        .position(pred)
        .unwrap_or_else(|| panic!("operation not in plan:\n{}", plan.logical.explain()))
}

/// A column replace with views on both sides of it: `v_new` reads the new column (switched to
/// read the old one before expand), `v_old` the old one (switched to read the new one at
/// contract), and `v_ids` neither. See docs/design/view-switching.md.
pub const VIEW_SWITCH: &str = r#"
feature "f" { lifecycle = true }
table "users" {
  column "id" { type = int }
  column "email_address" {
    type = varchar(255)
    null = false
    replaces {
      column  = column.email
      feature = f
    }
  }
  primary_key { columns = [column.id] }
}
view "v_new" {
  sql = "SELECT id, email_address FROM users"
}
view "v_old" {
  sql = "SELECT id, email FROM users"
}
view "v_ids" {
  sql = "SELECT id FROM users"
}
"#;

/// Where the plan replaces `view` in place, if it does.
fn replaced_view(plan: &Plan, view: &str) -> Option<usize> {
    plan.logical.ops().position(|op| matches!(op, LogicalOp::ReplaceView { to, .. } if to.name == view))
}

/// Whether the plan drops `view`.
fn drops_view(plan: &Plan, view: &str) -> bool {
    plan.logical.ops().any(|op| matches!(op, LogicalOp::DropView { view: v } if v.name == view))
}

/// The in-place switch of a view that reads a replaced column, at expand and at contract
/// (#63). Postgres and MySQL replace the view in place (`CREATE OR REPLACE VIEW`), never
/// dropping it; SQLite drops and creates it, in the plan's transaction, or with the table where
/// the change rebuilds it. Expand switches the view to the new column only after the backfill
/// filled it, so it never reads NULLs; contract switches the old-form view to the new column
/// before the old one is dropped.
pub fn views_switch_in_place_after_backfills(db: &mut dyn Database) {
    let in_place = db.dialect().name() != "sqlite";
    apply_stage(db, VIEW_SWITCH, "f", Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a@x')").unwrap();

    let (plan, _) = apply_stage(db, VIEW_SWITCH, "f", Stage::Expand).unwrap();
    let explain = plan.logical.explain();
    let backfill = position(&plan, |op| matches!(op, LogicalOp::Backfill { .. }));
    match replaced_view(&plan, "v_new") {
        Some(replace) => {
            assert!(replace > backfill, "v_new switched before the backfill:\n{explain}");
            assert!(!drops_view(&plan, "v_new"), "v_new dropped:\n{explain}");
        }
        None => assert!(!in_place, "v_new not replaced in place:\n{explain}"),
    }
    if in_place {
        assert!(plan.physical.to_sql().contains("CREATE OR REPLACE VIEW"), "{}", plan.physical.to_sql());
    }
    assert_eq!(db.query_scalar("SELECT email_address FROM v_new").unwrap().as_deref(), Some("a@x"));
    assert_eq!(db.query_scalar("SELECT email FROM v_old").unwrap().as_deref(), Some("a@x"));

    apply_stage(db, VIEW_SWITCH, "f", Stage::Migrate).unwrap();
    let (plan, _) = apply_stage(db, VIEW_SWITCH, "f", Stage::Contract).unwrap();
    let explain = plan.logical.explain();
    let drop = plan.logical.ops().position(|op| {
        matches!(op, LogicalOp::DropColumn { table, column } if table == "users" && column.name == "email")
    });
    match replaced_view(&plan, "v_old") {
        Some(replace) => {
            if let Some(drop) = drop {
                assert!(replace < drop, "v_old switched after its column was dropped:\n{explain}");
            }
            assert!(!drops_view(&plan, "v_old"), "v_old dropped:\n{explain}");
        }
        None => assert!(!in_place, "v_old not replaced in place:\n{explain}"),
    }
    assert_eq!(db.query_scalar("SELECT email FROM v_old").unwrap().as_deref(), Some("a@x"));
    assert_eq!(db.query_scalar("SELECT email_address FROM v_new").unwrap().as_deref(), Some("a@x"));

    // A view that reads neither column is left alone (unless the whole table is rebuilt).
    let rebuilt = plan.logical.ops().any(|op| matches!(op, LogicalOp::RebuildTable { .. }));
    let touched = plan.logical.ops().any(|op| match op {
        LogicalOp::DropView { view } | LogicalOp::CreateView { view } => view.name == "v_ids",
        LogicalOp::ReplaceView { to, .. } => to.name == "v_ids",
        _ => false,
    });
    assert!(rebuilt || !touched, "v_ids recreated:\n{explain}");
}

/// Rolling a column replace back to off switches the view reading the new column back to the
/// old one before the new column is dropped (#63): Postgres would refuse the drop, and MySQL
/// would let it through and fail every read of the view after.
pub fn views_switch_back_before_rollback_drops(db: &mut dyn Database) {
    let in_place = db.dialect().name() != "sqlite";
    apply_stage(db, VIEW_SWITCH, "f", Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a@x')").unwrap();
    apply_stage(db, VIEW_SWITCH, "f", Stage::Expand).unwrap();
    db.execute_script("INSERT INTO users (id, email_address) VALUES (2, 'b@x')").unwrap();

    let (plan, _) = apply_stage(db, VIEW_SWITCH, "f", Stage::Off).unwrap();
    let explain = plan.logical.explain();
    let drop = plan.logical.ops().position(|op| {
        matches!(op, LogicalOp::DropColumn { table, column } if table == "users" && column.name == "email_address")
    });
    match replaced_view(&plan, "v_new") {
        Some(replace) => {
            if let Some(drop) = drop {
                assert!(replace < drop, "v_new switched back after its column was dropped:\n{explain}");
            }
            assert!(!drops_view(&plan, "v_new"), "v_new dropped:\n{explain}");
        }
        None => assert!(!in_place, "v_new not replaced in place:\n{explain}"),
    }
    assert_eq!(
        db.query_scalar("SELECT email_address FROM v_new WHERE id = 2").unwrap().as_deref(),
        Some("b@x")
    );

    // And forward again: the view switches after the backfill each time.
    let (plan, _) = apply_stage(db, VIEW_SWITCH, "f", Stage::Expand).unwrap();
    if let Some(replace) = replaced_view(&plan, "v_new") {
        let backfill = position(&plan, |op| matches!(op, LogicalOp::Backfill { .. }));
        assert!(replace > backfill, "{}", plan.logical.explain());
    }
    assert_eq!(
        db.query_scalar("SELECT count(*) FROM v_new WHERE email_address IS NULL").unwrap().as_deref(),
        Some("0")
    );
}

/// Replaces with `using`, and views on both sides (docs/design/view-switching.md, slice 1b):
/// `v_new` is written in final shape (reading `price` and `status`), so before expand it reads
/// the `using` expressions, cast to the new columns' types (one a lookup in another table);
/// `v_old` reads the old `cents`, so from contract it reads `reverse`; `v_dep` reads `v_new`.
pub const VIEW_DERIVE: &str = r#"
feature "f" { lifecycle = true }
table "statuses" {
  column "id" { type = int }
  column "code" { type = varchar(20) }
  primary_key { columns = [column.id] }
}
table "items" {
  column "id" { type = int }
  column "cents" { type = int }
  column "price" {
    type = decimal(10,2)
    replaces {
      column  = column.cents
      feature = f
      using   = sql("cents / 100.0")
      reverse = sql("ROUND(price * 100)")
    }
  }
  column "status_id" { type = int }
  column "status" {
    type = varchar(20)
    replaces {
      column  = column.status_id
      feature = f
      using   = sql("(SELECT s.code FROM statuses s WHERE s.id = status_id)")
    }
  }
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
view "v_new" {
  sql = "SELECT i.id, i.price, i.status FROM items i"
}
view "v_old" {
  sql = "SELECT id, cents, ratio FROM items"
}
view "v_dep" {
  sql = "SELECT id, price FROM v_new WHERE price > 0"
}
"#;

/// Views over columns a `replaces` with `using` changes are derived at the stages before and
/// after (#65): a final-shape view reads the cast `using` expression until expand's backfill
/// has filled the new columns, then switches in place (Postgres and MySQL; SQLite drops and
/// creates it); an old-form view reads the cast `reverse` from contract, switched before the
/// old column goes. Each reads the same values throughout, and the view over a view is left
/// alone where the engine replaces in place.
pub fn views_derive_using_and_reverse(db: &mut dyn Database) {
    let in_place = db.dialect().name() != "sqlite";
    let check = |db: &mut dyn Database, when: &str| {
        let got = db
            .query_rows(
                "SELECT CASE WHEN price = 1.5 THEN 'ok' ELSE 'no' END, status FROM v_new WHERE id = 1",
            )
            .unwrap();
        assert_eq!(got, [[Some("ok".to_string()), Some("open".to_string())]], "v_new {when}");
        let dep = db.query_scalar("SELECT CASE WHEN price = 1.5 THEN 'ok' ELSE 'no' END FROM v_dep").unwrap();
        assert_eq!(dep.as_deref(), Some("ok"), "v_dep {when}");
        let old = db
            .query_scalar("SELECT CASE WHEN cents = 150 AND ratio = 0.25 THEN 'ok' ELSE 'no' END FROM v_old")
            .unwrap();
        assert_eq!(old.as_deref(), Some("ok"), "v_old {when}");
    };

    let (plan, _) = apply_stage(db, VIEW_DERIVE, "f", Stage::Off).unwrap();
    if db.dialect().name() == "postgres" {
        let sql = plan.physical.to_sql();
        assert!(sql.contains("AS NUMERIC(10,2))") && sql.contains("AS VARCHAR(20))"), "{sql}");
    }
    db.execute_script(
        "INSERT INTO statuses (id, code) VALUES (1, 'open'); \
         INSERT INTO items (id, cents, status_id, ratio) VALUES (1, 150, 1, 0.25)",
    )
    .unwrap();
    check(db, "at off");
    // Planning off again changes nothing: the derived view is stable.
    let (again, _) = apply_stage(db, VIEW_DERIVE, "f", Stage::Off).unwrap();
    assert!(again.is_empty(), "{}", again.logical.explain());

    let (plan, _) = apply_stage(db, VIEW_DERIVE, "f", Stage::Expand).unwrap();
    let explain = plan.logical.explain();
    let backfills: Vec<usize> = plan
        .logical
        .ops()
        .enumerate()
        // The backfills of what v_new reads.
        .filter(|(_, op)| {
            matches!(op, LogicalOp::Backfill { column, .. } if column == "price" || column == "status")
        })
        .map(|(i, _)| i)
        .collect();
    let rebuilt = plan.logical.ops().any(|op| matches!(op, LogicalOp::RebuildTable { .. }));
    match replaced_view(&plan, "v_new") {
        Some(replace) => {
            assert!(backfills.iter().all(|&b| replace > b), "v_new switched before a backfill:\n{explain}");
            assert!(!drops_view(&plan, "v_new"), "v_new dropped:\n{explain}");
        }
        None => assert!(!in_place, "v_new not replaced in place:\n{explain}"),
    }
    if in_place {
        assert!(view_ops(&plan, "v_dep").is_empty(), "v_dep touched:\n{explain}");
    } else if !rebuilt {
        assert!(view_ops(&plan, "v_new").iter().all(|&i| backfills.iter().all(|&b| i > b)), "{explain}");
    }
    check(db, "at expand");

    apply_stage(db, VIEW_DERIVE, "f", Stage::Migrate).unwrap();
    let (plan, _) = apply_stage(db, VIEW_DERIVE, "f", Stage::Contract).unwrap();
    let explain = plan.logical.explain();
    let drop = plan.logical.ops().position(|op| {
        matches!(op, LogicalOp::DropColumn { table, column } if table == "items" && column.name == "cents")
    });
    match replaced_view(&plan, "v_old") {
        Some(replace) => {
            if let Some(drop) = drop {
                assert!(replace < drop, "v_old switched after its column was dropped:\n{explain}");
            }
            assert!(!drops_view(&plan, "v_old"), "v_old dropped:\n{explain}");
        }
        None => assert!(!in_place, "v_old not replaced in place:\n{explain}"),
    }
    check(db, "at contract");
    let (again, _) = apply_stage(db, VIEW_DERIVE, "f", Stage::Contract).unwrap();
    assert!(again.is_empty(), "{}", again.logical.explain());

    // `feature finish` writes v_old's derived SQL as the engine has it: nothing left to change.
    let finished = finish_plans_nothing(db, VIEW_DERIVE, "f");
    assert!(!finished.contains("ruin_cast"), "{finished}");
    check(db, "after finish");
}

/// A final-shape view and an old-form one over `replaces` with `using` (and `reverse`), one per
/// kind of value whose representation a bare stand-in can change: a decimal, an integer from a
/// real, text from a number, a date.
pub const DERIVED_VALUES: &str = r#"
feature "f" { lifecycle = true }
table "m" {
  column "id" { type = int }
  column "cents" { type = int }
  column "price" {
    type = decimal(10,2)
    replaces {
      column  = column.cents
      feature = f
      using   = sql("cents / 100.0")
      reverse = sql("ROUND(price * 100)")
    }
  }
  column "ratio" { type = double }
  column "pct" {
    type = int
    replaces {
      column  = column.ratio
      feature = f
      using   = sql("ratio * 100")
      reverse = sql("pct / 100.0")
    }
  }
  column "amount" { type = decimal(6,2) }
  column "label" {
    type = varchar(20)
    replaces {
      column  = column.amount
      feature = f
      using   = sql("amount * 1")
    }
  }
  column "units" { type = decimal(8,2) }
  column "qty" {
    type = int
    replaces {
      column  = column.units
      feature = f
      using   = sql("units * 100")
    }
  }
  column "created_at" { type = timestamp }
  column "created_on" {
    type = date
    replaces {
      column  = column.created_at
      feature = f
      using   = sql("date(created_at)")
    }
  }
  primary_key { columns = [column.id] }
}
view "v_new" {
  sql = "SELECT id, price, pct, label, created_on FROM m"
}
view "v_old" {
  sql = "SELECT id, cents, ratio FROM m WHERE id = 1"
}
view "v_int" {
  sql = "SELECT id, qty FROM m"
}
"#;

/// Every value of `view`, as the engine returns it: its text (MySQL and Postgres send values as
/// text), and on SQLite its storage class too, which tells `250` from `250.0`.
fn view_values(db: &mut dyn Database, view: &str, columns: &[&str]) -> Vec<Vec<Option<String>>> {
    let select: Vec<String> = if db.dialect().name() == "sqlite" {
        columns.iter().map(|c| format!("quote({c}) || ':' || typeof({c})")).collect()
    } else {
        columns.iter().map(|c| c.to_string()).collect()
    };
    db.query_rows(&format!("SELECT {} FROM {view} ORDER BY id", select.join(", "))).unwrap()
}

/// Readers see the same values, in the same representation, before and after a derived view
/// switches (#76): a final-shape view at expand (from the cast `using` to the new columns), an
/// old-form one at contract (from the old columns to the cast `reverse`). MySQL would otherwise
/// show `2.5000` before and `2.50` after, SQLite `250.0` before and `250` after. Row 3's `pct`
/// (12.5) is one an INTEGER column keeps on SQLite, which a plain `CAST` would truncate.
pub fn derived_views_keep_their_values(db: &mut dyn Database) {
    let new_columns = ["id", "price", "pct", "label", "created_on"];
    let old_columns = ["id", "cents", "ratio"];
    apply_stage(db, DERIVED_VALUES, "f", Stage::Off).unwrap();
    db.execute_script(
        "INSERT INTO m (id, cents, ratio, amount, units, created_at) VALUES (1, 250, 0.25, 2.5, 2.5, '2024-01-02 10:30:00'); \
         INSERT INTO m (id, cents, ratio, amount, units, created_at) VALUES (2, 1999, 0.5, 7, 0.07, '2023-12-31 23:59:59')",
    )
    .unwrap();
    // MySQL reads an integer stand-in bare (no `CAST` matches assignment for every source), so
    // a stand-in the column would round (12.5) reads unrounded until the switch: only where the
    // engine casts it.
    if db.dialect().name() != "mysql" {
        db.execute_script("INSERT INTO m (id, cents, ratio, amount, created_at) VALUES (3, 5, 0.125, 0, '2020-02-29 00:00:00')")
            .unwrap();
    }
    let at_off = view_values(db, "v_new", &new_columns);
    let int_at_off = view_values(db, "v_int", &["id", "qty"]);
    let (again, _) = apply_stage(db, DERIVED_VALUES, "f", Stage::Off).unwrap();
    assert!(again.is_empty(), "{}", again.logical.explain());
    let (plan, _) = apply_stage(db, DERIVED_VALUES, "f", Stage::Expand).unwrap();
    assert!(!view_ops(&plan, "v_new").is_empty(), "v_new not switched:\n{}", plan.logical.explain());
    assert_eq!(view_values(db, "v_new", &new_columns), at_off, "v_new from off to expand");
    let int_at_expand = view_values(db, "v_int", &["id", "qty"]);
    if db.dialect().name() == "mysql" {
        // The documented trade-off: MySQL reads an integer stand-in bare (no `CAST` matches
        // assignment from every source), so a decimal stand-in shows its scale until the switch.
        assert_eq!(int_at_off[0][1].as_deref(), Some("250.00"), "v_int at off");
        assert_eq!(int_at_expand[0][1].as_deref(), Some("250"), "v_int at expand");
    } else {
        assert_eq!(int_at_expand, int_at_off, "v_int from off to expand");
    }
    if db.dialect().name() == "mysql" {
        // As the column shows it (bare, `cents / 100.0` shows 2.5000).
        assert_eq!(at_off[0][1].as_deref(), Some("2.50"));
    }
    if db.dialect().name() == "sqlite" {
        assert_eq!(at_off[0][2].as_deref(), Some("25:integer"));
        assert_eq!(at_off[1][2].as_deref(), Some("50:integer"));
        assert_eq!(at_off[2][2].as_deref(), Some("12.5:real"));
        assert_eq!(at_off[0][3].as_deref(), Some("'2.5':text"));
    }
    apply_stage(db, DERIVED_VALUES, "f", Stage::Migrate).unwrap();
    assert_eq!(view_values(db, "v_new", &new_columns), at_off, "v_new at migrate");
    let at_migrate = view_values(db, "v_old", &old_columns);
    let (plan, _) = apply_stage(db, DERIVED_VALUES, "f", Stage::Contract).unwrap();
    assert!(!view_ops(&plan, "v_old").is_empty(), "v_old not switched:\n{}", plan.logical.explain());
    assert_eq!(view_values(db, "v_old", &old_columns), at_migrate, "v_old from migrate to contract");
    let (again, _) = apply_stage(db, DERIVED_VALUES, "f", Stage::Contract).unwrap();
    assert!(again.is_empty(), "{}", again.logical.explain());
    finish_plans_nothing(db, DERIVED_VALUES, "f");
    assert_eq!(view_values(db, "v_old", &old_columns), at_migrate, "v_old after finish");
}

/// A database whose derived views a ruin before #76 made on MySQL or SQLite (the stand-ins
/// bare) has each replaced once (SQLite: dropped and created), then plans no changes; MySQL keeps
/// the view's `ALGORITHM`, `SQL SECURITY` and `DEFINER` through it (#73). Postgres cast them
/// already.
pub fn derived_views_recast_once(db: &mut dyn Database) {
    let engine = db.dialect().name();
    if engine == "postgres" {
        return;
    }
    // v_new at off as an earlier ruin derived it.
    let bare = "SELECT id, (m.cents / 100.0) AS price, (m.ratio * 100) AS pct, (m.amount * 1) AS label, \
                (date(m.created_at)) AS created_on FROM m";
    let older = DERIVED_VALUES.replace("SELECT id, price, pct, label, created_on FROM m", bare);
    apply_stage(db, &older, "f", Stage::Off).unwrap();
    db.execute_script("INSERT INTO m (id, cents, ratio, amount, created_at) VALUES (1, 250, 0.25, 2.5, '2024-01-02 10:30:00')")
        .unwrap();
    if engine == "mysql" {
        db.execute_script(&format!(
            "CREATE OR REPLACE ALGORITHM = MERGE SQL SECURITY INVOKER VIEW v_new AS {bare}"
        ))
        .unwrap();
    }
    let (plan, _) = apply_stage(db, DERIVED_VALUES, "f", Stage::Off).unwrap();
    let explain = plan.logical.explain();
    let ops = view_ops(&plan, "v_new");
    match engine {
        "mysql" => assert!(replaced_view(&plan, "v_new").is_some() && ops.len() == 1, "{explain}"),
        _ => assert!(drops_view(&plan, "v_new") && ops.len() == 2, "{explain}"),
    }
    assert!(view_ops(&plan, "v_old").is_empty(), "{explain}");
    let (again, _) = apply_stage(db, DERIVED_VALUES, "f", Stage::Off).unwrap();
    assert!(again.is_empty(), "{}", again.logical.explain());
    if engine == "mysql" {
        let security = db
            .query_scalar("SELECT SECURITY_TYPE FROM information_schema.VIEWS WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'v_new'")
            .unwrap();
        assert_eq!(security.as_deref(), Some("INVOKER"));
        let create = db.query_rows("SHOW CREATE VIEW v_new").unwrap();
        let create = create[0][1].clone().unwrap_or_default();
        assert!(
            create.starts_with("CREATE ALGORITHM=MERGE ") && create.contains("as decimal(10,2))"),
            "{create}"
        );
    }
}

/// The rows of `view`, as `id, bio` by id.
fn bios(db: &mut dyn Database, view: &str) -> Vec<(String, Option<String>)> {
    db.query_rows(&format!("SELECT id, bio FROM {view} ORDER BY id"))
        .unwrap()
        .into_iter()
        .map(|r| (r[0].clone().unwrap_or_default(), r[1].clone()))
        .collect()
}

fn rows(expected: &[(u32, Option<&str>)]) -> Vec<(String, Option<String>)> {
    expected.iter().map(|(id, bio)| (id.to_string(), bio.map(str::to_string))).collect()
}

/// Asserts the plan changes `view` before it drops `table.column` (where it does): the view
/// must stop reading a column before the column goes (Postgres refuses the drop, MySQL lets it
/// through and fails every read of the view after). Where the engine replaces in place
/// (Postgres, MySQL), the view is replaced, never dropped.
fn view_changes_before_drop(plan: &Plan, view: &str, table: &str, column: &str, in_place: bool) {
    let explain = plan.logical.explain();
    let ops = view_ops(plan, view);
    assert!(!ops.is_empty(), "{view} not changed:\n{explain}");
    if in_place {
        assert!(
            replaced_view(plan, view).is_some() && !drops_view(plan, view),
            "{view} not in place:\n{explain}"
        );
    }
    let drop = plan.logical.ops().position(|op| match op {
        LogicalOp::DropColumn { table: t, column: c } => t == table && c.name == column,
        LogicalOp::DropTable { table: t } => t.name == table,
        _ => false,
    });
    // Dropped and created (SQLite, in the plan's transaction): the drop goes first.
    if let (Some(drop), Some(&first)) = (drop, ops.first()) {
        assert!(first < drop, "{view} changed after {table}.{column} went:\n{explain}");
    }
}

/// Views over a column that moves to another table read the other table's copy, by a correlated
/// scalar subquery on the one-to-one key, where their own copy is absent (#68): an old-form view
/// over a split's parent from contract (switched before the column is dropped), and a
/// final-shape view over a merge's parent before expand (switched after the copy, and back before
/// a rollback drops the column). Each shows the same rows throughout, and `feature finish`
/// leaves nothing to change.
pub fn views_derive_across_tables(db: &mut dyn Database) {
    enforce_foreign_keys(db);
    let in_place = db.dialect().name() != "sqlite";
    let (split, both) = move_sync(db, TABLE_SPLIT);
    let split = format!(
        "{split}\nview \"bios\" {{\n  sql = \"SELECT u.id, u.bio FROM users u\"\n}}\n\
         view \"with_bio\" {{\n  sql = \"SELECT id, 'x' AS bio FROM users WHERE bio IS NOT NULL\"\n}}\n"
    );
    let stage = |db: &mut dyn Database, s| apply_stage(db, &split, "profile_split", s).unwrap().0;
    stage(db, Stage::Off);
    db.execute_script("INSERT INTO users (id, email, bio) VALUES (1, 'a', 'x'), (2, 'b', NULL)").unwrap();
    let want = rows(&[(1, Some("x")), (2, None)]);
    for s in [Stage::Expand, Stage::Migrate] {
        let plan = stage(db, s);
        assert!(view_ops(&plan, "bios").is_empty(), "{s}:\n{}", plan.logical.explain());
        assert_eq!(bios(db, "bios"), want, "{s}");
    }
    let contract = stage(db, Stage::Contract);
    view_changes_before_drop(&contract, "bios", "users", "bio", in_place);
    view_changes_before_drop(&contract, "with_bio", "users", "bio", in_place);
    assert_eq!(bios(db, "bios"), want, "contract");
    assert_eq!(bios(db, "with_bio"), rows(&[(1, Some("x"))]), "contract");
    // The new version's rows show through.
    db.execute_script("INSERT INTO users (id, email) VALUES (3, 'c'); INSERT INTO user_profiles (user_id, bio) VALUES (3, 'z')")
        .unwrap();
    assert_eq!(bios(db, "bios"), rows(&[(1, Some("x")), (2, None), (3, Some("z"))]));
    let again = stage(db, Stage::Contract);
    assert!(again.is_empty(), "{}", again.logical.explain());
    let finished = finish_plans_nothing(db, &split, "profile_split");
    assert!(finished.contains("user_profiles _m WHERE _m.user_id"), "{finished}");

    // A merge, into a parent of its own.
    apply_converged(db, &Schema::default(), &PlanOptions::default());
    let (merge, _) = move_sync(db, TABLE_MERGE);
    let merge = format!("{merge}\nview \"bios\" {{\n  sql = \"SELECT id, bio FROM users\"\n}}\n");
    let stage = |db: &mut dyn Database, s| apply_stage(db, &merge, "profile_merge", s).unwrap().0;
    stage(db, Stage::Off);
    db.execute_script("INSERT INTO users (id) VALUES (1), (2), (3)").unwrap();
    db.execute_script("INSERT INTO user_profiles (user_id, bio) VALUES (1, 'a'), (3, NULL)").unwrap();
    let want = rows(&[(1, Some("a")), (2, None), (3, None)]);
    assert_eq!(bios(db, "bios"), want, "off");
    let expand = stage(db, Stage::Expand);
    let explain = expand.logical.explain();
    let copy = position(&expand, |op| matches!(op, LogicalOp::CopyAcross { .. }));
    let ops = view_ops(&expand, "bios");
    assert!(!ops.is_empty() && ops.iter().all(|&i| i > copy), "bios switched before the copy:\n{explain}");
    if in_place {
        assert!(replaced_view(&expand, "bios").is_some() && !drops_view(&expand, "bios"), "{explain}");
    }
    assert_eq!(bios(db, "bios"), want, "expand");
    if both {
        let back = stage(db, Stage::Off);
        view_changes_before_drop(&back, "bios", "users", "bio", in_place);
        assert_eq!(bios(db, "bios"), want, "rolled back");
        stage(db, Stage::Expand);
    }
    for s in [Stage::Migrate, Stage::Contract] {
        let plan = stage(db, s);
        assert!(view_ops(&plan, "bios").is_empty(), "{s}:\n{}", plan.logical.explain());
        assert_eq!(bios(db, "bios"), want, "{s}");
    }
    finish_plans_nothing(db, &merge, "profile_merge");
}

/// A split's view with `before`: the user's own SQL before the stage (the parent's column), the
/// final shape (a join of the child) from it, changed before the parent's column goes; `feature
/// finish` deletes the block (#68).
pub const VIEW_BEFORE: &str = r#"
view "user_bios" {
  sql = "SELECT u.id, p.bio FROM users u LEFT JOIN user_profiles p ON p.user_id = u.id"
  before {
    feature = profile_split
    sql     = "SELECT id, bio FROM users"
  }
}
"#;

/// [`VIEW_BEFORE`] through a split's stages, at contract and with `profile_split.migrate`.
pub fn view_before_switches_at_its_stage(db: &mut dyn Database) {
    enforce_foreign_keys(db);
    let in_place = db.dialect().name() != "sqlite";
    let (split, _) = move_sync(db, TABLE_SPLIT);
    for at in [Stage::Contract, Stage::Migrate] {
        let schema = match at {
            Stage::Contract => format!("{split}{VIEW_BEFORE}"),
            _ => format!(
                "{split}{}",
                VIEW_BEFORE.replace("feature = profile_split\n", "feature = profile_split.migrate\n")
            ),
        };
        apply_converged(db, &Schema::default(), &PlanOptions::default());
        let stage = |db: &mut dyn Database, s| apply_stage(db, &schema, "profile_split", s).unwrap().0;
        stage(db, Stage::Off);
        db.execute_script("INSERT INTO users (id, email, bio) VALUES (1, 'a', 'x'), (2, 'b', NULL)").unwrap();
        let want = rows(&[(1, Some("x")), (2, None)]);
        for s in [Stage::Expand, Stage::Migrate, Stage::Contract] {
            let plan = stage(db, s);
            let explain = plan.logical.explain();
            if s == at {
                // Same output columns: in place where the engine can.
                view_changes_before_drop(&plan, "user_bios", "users", "bio", in_place);
                let sql = plan.physical.to_sql();
                assert!(sql.contains("LEFT JOIN user_profiles"), "{at}: {sql}");
            } else if in_place {
                assert!(view_ops(&plan, "user_bios").is_empty(), "{at}, {s}:\n{explain}");
            }
            assert_eq!(bios(db, "user_bios"), want, "{at}, {s}");
        }
        let finished = finish_plans_nothing(db, &schema, "profile_split");
        assert!(!finished.contains("before") && finished.contains("LEFT JOIN user_profiles"), "{finished}");
    }

    // Without sync, the child's copy is complete only after migrate's catch-up copy: a view
    // switching at migrate goes after it.
    let unsynced = format!(
        "{}{}",
        TABLE_SPLIT.replace("\"SYNC\"", "\"none\""),
        VIEW_BEFORE.replace("feature = profile_split\n", "feature = profile_split.migrate\n")
    );
    apply_converged(db, &Schema::default(), &PlanOptions::default());
    let stage = |db: &mut dyn Database, s| apply_stage(db, &unsynced, "profile_split", s).unwrap().0;
    stage(db, Stage::Off);
    db.execute_script("INSERT INTO users (id, email, bio) VALUES (1, 'a', 'x')").unwrap();
    stage(db, Stage::Expand);
    // The old version writes the parent only; nothing copies its new row until migrate.
    db.execute_script("INSERT INTO users (id, email, bio) VALUES (2, 'b', 'y')").unwrap();
    let migrate = stage(db, Stage::Migrate);
    let explain = migrate.logical.explain();
    let copy = position(&migrate, |op| matches!(op, LogicalOp::CopyAcross { .. }));
    let ops = view_ops(&migrate, "user_bios");
    assert!(
        !ops.is_empty() && ops.iter().all(|&i| i > copy),
        "user_bios switched before the catch-up:\n{explain}"
    );
    assert_eq!(bios(db, "user_bios"), rows(&[(1, Some("x")), (2, Some("y"))]));
}

/// A database a ruin before #68 applied with the two-blocks-one-name pattern, at each stage: the
/// same files now fail to load, with a message showing the `before` block that replaces them;
/// with it, the database plans no changes (the same SQL at every stage).
pub fn two_view_blocks_upgrade_to_before(db: &mut dyn Database) {
    enforce_foreign_keys(db);
    let (split, _) = move_sync(db, TABLE_SPLIT);
    let old_sql = "SELECT id, bio FROM users";
    let new_sql = "SELECT u.id, p.bio FROM users u LEFT JOIN user_profiles p ON p.user_id = u.id";
    let two_blocks = format!(
        "{split}\nview \"user_bios\" {{\n  sql   = \"{old_sql}\"\n  until = profile_split\n}}\n\
         view \"user_bios\" {{\n  sql = \"{new_sql}\"\n  from {{ feature = profile_split.contract }}\n}}\n"
    );
    for s in [Stage::Off, Stage::Expand, Stage::Migrate, Stage::Contract] {
        // What the earlier ruin applied: the block present at this stage.
        let sql = if s == Stage::Contract { new_sql } else { old_sql };
        let applied = format!("{split}\nview \"user_bios\" {{\n  sql = \"{sql}\"\n}}\n");
        apply_stage(db, &applied, "profile_split", s).unwrap();
        let overrides = [("profile_split".to_string(), s.to_string())].into();
        let err = ruin_hcl::parse_str_with(&two_blocks, &overrides).unwrap_err().to_string();
        let block = err
            .split_once("plans no changes):\n")
            .unwrap_or_else(|| panic!("{s}: no equivalent block in: {err}"))
            .1;
        let (plan, _) = plan_stage(db, &format!("{split}\n{block}\n"), "profile_split", s).unwrap();
        assert!(plan.is_empty(), "{s}: the `before` block changes the database:\n{}", plan.logical.explain());
    }
}

/// Views joining with `USING (email)` or `NATURAL JOIN` read `users.email` without naming it
/// qualified: widening it (which Postgres refuses under a view reading the column) drops and
/// creates them around the change (#79 review).
pub fn views_joining_using_follow_column_changes(db: &mut dyn Database) {
    let schema = |width: u32| {
        format!(
            r#"
table "users" {{
  column "id" {{ type = int }}
  column "email" {{ type = varchar({width}) }}
  primary_key {{ columns = [column.id] }}
}}
table "orders" {{
  column "id" {{ type = int }}
  column "email" {{ type = varchar(50) }}
  column "total" {{ type = int }}
  primary_key {{ columns = [column.id] }}
}}
view "uo" {{
  sql = "SELECT o.id, o.email, o.total FROM users u JOIN orders o USING (email)"
}}
view "un" {{
  sql = "SELECT u.id, u.email FROM users u NATURAL JOIN orders o"
}}
"#
        )
    };
    apply_converged(db, &load_str(&schema(50)), &PlanOptions::default());
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a'); INSERT INTO orders (id, email, total) VALUES (1, 'a', 5)")
        .unwrap();
    apply_converged(db, &load_str(&schema(100)), &PlanOptions::default());
    assert_eq!(db.query_scalar("SELECT total FROM uo").unwrap().as_deref(), Some("5"));
    assert_eq!(db.query_scalar("SELECT email FROM un").unwrap().as_deref(), Some("a"));
}

/// Two view blocks under one name gated by an on/off feature (`enabled = feature.v2` and
/// `enabled = !feature.v2`) are one view at a time, as with tables: still allowed (#79 review).
pub fn on_off_view_variants(db: &mut dyn Database) {
    let schema = r#"
feature "v2" { default = false }
table "users" {
  column "id" { type = int }
  column "email" { type = text }
  primary_key { columns = [column.id] }
}
view "emails" {
  enabled = !feature.v2
  sql     = "SELECT id, email FROM users"
}
view "emails" {
  enabled = feature.v2
  sql     = "SELECT id, lower(email) AS email FROM users"
}
"#;
    for (v2, want) in [("off", "A"), ("on", "a"), ("off", "A")] {
        let overrides = [("v2".to_string(), v2.to_string())].into();
        let loaded = ruin_hcl::parse_str_with(schema, &overrides).unwrap_or_else(|e| panic!("v2={v2}: {e}"));
        apply_converged(db, &loaded.schema, &PlanOptions::default());
        if db.query_scalar("SELECT count(*) FROM users").unwrap().as_deref() == Some("0") {
            db.execute_script("INSERT INTO users (id, email) VALUES (1, 'A')").unwrap();
        }
        assert_eq!(db.query_scalar("SELECT email FROM emails").unwrap().as_deref(), Some(want), "v2={v2}");
    }
}

/// A database a ruin before #65 applied at off holds a final-shape `email_address AS email` view
/// as `email AS email`; now it derives `email`. The same query, so planning changes nothing
/// (an `OR REPLACE` would also reset MySQL's view attributes, #73).
pub fn older_trivial_aliases_plan_nothing(db: &mut dyn Database) {
    let with_view = |sql: &str| format!("{VIEW_SWITCH}\nview \"v_alias\" {{\n  sql = \"{sql}\"\n}}\n");
    apply_stage(db, &with_view("SELECT id, email AS email FROM users"), "f", Stage::Off).unwrap();
    let (plan, _) =
        apply_stage(db, &with_view("SELECT id, email_address AS email FROM users"), "f", Stage::Off).unwrap();
    assert!(plan.is_empty(), "{}", plan.logical.explain());
}

/// A plain copy into a column of another type (`int` -> `bigint`), with a final-shape and an
/// old-form view: a database a ruin before #65 derived (the bare column, as `amount AS
/// amount_big` / `amount_big AS amount`) plans no changes at off and at contract: plain copies
/// are never cast, so a wider value can't break the view or be truncated.
pub fn older_typed_copies_plan_nothing(db: &mut dyn Database) {
    let tables = r#"
feature "f" { lifecycle = true }
table "t" {
  column "id" { type = int }
  column "amount" {
    type  = int
    until = f
  }
  column "amount_big" {
    type = bigint
    replaces {
      column  = column.amount
      feature = f
    }
  }
  primary_key { columns = [column.id] }
}
"#;
    let views = |final_v: &str, old_v: &str| {
        format!(
            "{tables}view \"final_v\" {{\n  sql = \"{final_v}\"\n}}\nview \"old_v\" {{\n  sql = \"{old_v}\"\n}}\n"
        )
    };
    let schema = views("SELECT id, amount_big FROM t", "SELECT id, amount FROM t");
    // At off, as derived before.
    apply_stage(
        db,
        &views("SELECT id, amount AS amount_big FROM t", "SELECT id, amount FROM t"),
        "f",
        Stage::Off,
    )
    .unwrap();
    let (plan, _) = apply_stage(db, &schema, "f", Stage::Off).unwrap();
    assert!(plan.is_empty(), "at off:\n{}", plan.logical.explain());
    db.execute_script("INSERT INTO t (id, amount) VALUES (1, 7)").unwrap();
    apply_stage(db, &schema, "f", Stage::Expand).unwrap();
    apply_stage(db, &schema, "f", Stage::Migrate).unwrap();
    apply_stage(
        db,
        &views("SELECT id, amount_big FROM t", "SELECT id, amount_big AS amount FROM t"),
        "f",
        Stage::Contract,
    )
    .unwrap();
    let (plan, _) = apply_stage(db, &schema, "f", Stage::Contract).unwrap();
    assert!(plan.is_empty(), "at contract:\n{}", plan.logical.explain());
    // A value only the new type holds reads through the old-form view.
    db.execute_script("INSERT INTO t (id, amount_big) VALUES (2, 3000000000)").unwrap();
    assert_eq!(
        db.query_scalar("SELECT amount FROM old_v WHERE id = 2").unwrap().as_deref(),
        Some("3000000000")
    );
}

/// `ruin feature finish` on `schema` (at contract in `db`), as the engine in use spells derived
/// casts; the finished files must plan no changes. Returns them.
pub fn finish_plans_nothing(db: &mut dyn Database, schema: &str, feature: &str) -> String {
    let overrides = [(feature.to_string(), "contract".to_string())].into();
    let at_contract = ruin_hcl::parse_str_with(schema, &overrides).unwrap();
    let dialect = db.dialect();
    let cast_type =
        |e: &str, ty: &ruin_core::types::LogicalType, c: Option<&str>| dialect.view_cast(e, ty, c);
    let inputs = ruin_hcl::finish_inputs(&at_contract, feature, &cast_type).unwrap();
    let (out, _) = ruin_hcl::finish_feature(schema, feature, &inputs).unwrap();
    let desired = load_str(&out);
    let plan = ruin_core::plan(
        &current_state_for(db, &desired).unwrap(),
        &desired,
        db.dialect(),
        &PlanOptions::default(),
    )
    .unwrap();
    assert!(plan.is_empty(), "finish left changes:\n{}\n{out}", plan.logical.explain());
    out
}

/// Where the plan drops, creates or replaces `view`.
fn view_ops(plan: &Plan, view: &str) -> Vec<usize> {
    plan.logical
        .ops()
        .enumerate()
        .filter(|(_, op)| match op {
            LogicalOp::DropView { view: v } | LogicalOp::CreateView { view: v } => v.name == view,
            LogicalOp::ReplaceView { to, .. } => to.name == view,
            _ => false,
        })
        .map(|(i, _)| i)
        .collect()
}

/// Asserts no view of the plan is dropped before a fill (a backfill or copy, which may run
/// outside the plan's transaction) and created only after it: it would be missing for both app
/// versions for as long as the fill runs.
fn views_never_missing_across_fills(plan: &Plan) {
    let ops: Vec<&LogicalOp> = plan.logical.ops().collect();
    let fills: Vec<usize> = (0..ops.len())
        .filter(|&i| matches!(ops[i], LogicalOp::Backfill { .. } | LogicalOp::CopyAcross { .. }))
        .collect();
    for (d, op) in ops.iter().enumerate() {
        let LogicalOp::DropView { view } = op else { continue };
        let Some(c) = (d..ops.len())
            .find(|&i| matches!(ops[i], LogicalOp::CreateView { view: v } if v.name == view.name))
        else {
            continue;
        };
        assert!(
            !fills.iter().any(|&f| d < f && f < c),
            "{} is missing while #{} fills:\n{}",
            view.name,
            fills.iter().find(|&&f| d < f && f < c).expect("checked"),
            plan.logical.explain()
        );
    }
}

/// A view switched to a new column of another type (`varchar(100)` copied to `varchar(255)`)
/// can't be replaced in place on Postgres: it is dropped and created, with the view reading it.
/// Both stay as they were until the backfill has filled the new column, and are dropped and
/// created after it, so neither reads it half filled (#63). Where the table is rebuilt around
/// them (SQLite) they go before, in the plan's one transaction.
pub fn views_dropped_and_created_wait_for_backfills(db: &mut dyn Database) {
    let schema = r#"
feature "f" { lifecycle = true }
table "users" {
  column "id" { type = int }
  column "email" {
    type  = varchar(100)
    until = f
  }
  column "email_address" {
    type = varchar(255)
    replaces {
      column  = column.email
      feature = f
    }
  }
  primary_key { columns = [column.id] }
}
view "v_new" {
  sql = "SELECT id, email_address FROM users"
}
view "v_dep" {
  sql = "SELECT id, email_address FROM v_new"
}
"#;
    apply_stage(db, schema, "f", Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a@x')").unwrap();
    let (plan, _) = apply_stage(db, schema, "f", Stage::Expand).unwrap();
    let explain = plan.logical.explain();
    let backfill = position(&plan, |op| matches!(op, LogicalOp::Backfill { .. }));
    let rebuilt = plan.logical.ops().any(|op| matches!(op, LogicalOp::RebuildTable { .. }));
    if !rebuilt {
        for view in ["v_new", "v_dep"] {
            assert!(
                view_ops(&plan, view).iter().all(|&i| i > backfill),
                "{view} before the backfill:\n{explain}"
            );
        }
        assert!(!view_ops(&plan, "v_new").is_empty(), "v_new not switched:\n{explain}");
    }
    assert_eq!(db.query_scalar("SELECT email_address FROM v_dep").unwrap().as_deref(), Some("a@x"));
}

/// A `NATURAL JOIN` view reads any column of the tables it joins, so a view switched to a new
/// column dropped and created around a change (Postgres, another type) and the NATURAL view
/// itself are recreated. Neither switches before the backfill fills the column (#85): the
/// NATURAL view's drop no longer has to precede the column's addition (its join stands for the
/// columns there when it was made), which had made a loop that sent every view back before the
/// fill.
pub fn natural_join_views_wait_for_backfills(db: &mut dyn Database) {
    let schema = r#"
feature "f" { lifecycle = true }
table "users" {
  column "id" { type = int }
  column "email" {
    type  = varchar(100)
    until = f
  }
  column "email_address" {
    type = varchar(255)
    replaces {
      column  = column.email
      feature = f
    }
  }
  primary_key { columns = [column.id] }
}
table "orders" {
  column "id" { type = int }
  column "total" { type = int }
  primary_key { columns = [column.id] }
}
view "v_new" {
  sql = "SELECT id, email_address FROM users"
}
view "v_nat" {
  sql = "SELECT u.id, u.email_address, o.total FROM users u NATURAL JOIN orders o"
}
"#;
    apply_stage(db, schema, "f", Stage::Off).unwrap();
    db.execute_script(
        "INSERT INTO users (id, email) VALUES (1, 'a@x'); INSERT INTO orders (id, total) VALUES (1, 5)",
    )
    .unwrap();
    let (plan, _) = apply_stage(db, schema, "f", Stage::Expand).unwrap();
    let explain = plan.logical.explain();
    let backfill = position(&plan, |op| matches!(op, LogicalOp::Backfill { .. }));
    let rebuilt = plan.logical.ops().any(|op| matches!(op, LogicalOp::RebuildTable { .. }));
    if !rebuilt {
        for view in ["v_new", "v_nat"] {
            let ops = view_ops(&plan, view);
            assert!(!ops.is_empty(), "{view} not switched:\n{explain}");
            assert!(ops.iter().all(|&i| i > backfill), "{view} switched before the backfill:\n{explain}");
        }
    }
    views_never_missing_across_fills(&plan);
    assert_eq!(db.query_scalar("SELECT email_address FROM v_new").unwrap().as_deref(), Some("a@x"));
    assert_eq!(db.query_scalar("SELECT email_address FROM v_nat").unwrap().as_deref(), Some("a@x"));
    for s in [Stage::Migrate, Stage::Contract] {
        apply_stage(db, schema, "f", s).unwrap();
        assert_eq!(
            db.query_scalar("SELECT email_address FROM v_nat").unwrap().as_deref(),
            Some("a@x"),
            "{s}"
        );
    }
    finish_plans_nothing(db, schema, "f");
}

/// Views whose drop has to go before the fill can't wait for it: `vb` reads `kind`, which the
/// enum recreation converts, `vb2`'s derived old-form query casts to the enum (`'high'::tier`),
/// and the new column's transform needs the recreated type first. They go back before the fill,
/// drop and create, so they read the new column while it fills but are never missing meanwhile:
/// the backfill runs outside the plan's transaction, and a view dropped before it and created
/// after would be gone for both app versions (#85 review). Postgres: the only engine here
/// recreating a type around its columns.
pub fn looped_views_stay_present_through_fills(db: &mut dyn Database) {
    if db.dialect().name() != "postgres" {
        return;
    }
    let schema = |values: &str| {
        format!(
            r#"
feature "f" {{ lifecycle = true }}
enum "tier" {{
  values = [{values}]
}}
table "b" {{
  column "id" {{ type = int }}
  column "kind" {{ type = enum.tier }}
  column "level" {{
    type  = int
    until = f
  }}
  column "rank" {{
    type = enum.tier
    replaces {{
      column  = column.level
      feature = f
      using   = sql("CASE WHEN level > 5 THEN 'high'::tier ELSE 'low'::tier END")
    }}
  }}
  primary_key {{ columns = [column.id] }}
}}
view "vb" {{
  sql = "SELECT id, kind, rank FROM b"
}}
view "vb2" {{
  sql = "SELECT id, rank FROM b"
}}
"#
        )
    };
    apply_stage(db, &schema(r#""low", "high", "legacy""#), "f", Stage::Off).unwrap();
    db.execute_script("INSERT INTO b (id, kind, level) VALUES (1, 'low', 7)").unwrap();
    let (plan, _) = apply_stage(db, &schema(r#""low", "high", "top""#), "f", Stage::Expand).unwrap();
    let explain = plan.logical.explain();
    let backfill = position(&plan, |op| matches!(op, LogicalOp::Backfill { .. }));
    views_never_missing_across_fills(&plan);
    let recreated = position(&plan, |op| matches!(op, LogicalOp::RecreateEnum { .. }));
    for v in ["vb", "vb2"] {
        let dropped = position(&plan, |op| matches!(op, LogicalOp::DropView { view } if view.name == v));
        let created = position(&plan, |op| matches!(op, LogicalOp::CreateView { view } if view.name == v));
        assert!(dropped < recreated, "{v} dropped after the type changed:\n{explain}");
        assert!(created < backfill, "{v} missing while the column fills:\n{explain}");
    }
    assert_eq!(db.query_scalar("SELECT rank::text FROM vb2").unwrap().as_deref(), Some("high"));
    assert_eq!(db.query_scalar("SELECT rank::text FROM vb").unwrap().as_deref(), Some("high"));
}

/// A view that casts to an enum (`CAST(label AS tier)`) over a table with no column of it is
/// recreated around the type's recreation: Postgres won't drop the old type while a view casts to
/// it (#83 review). A column or alias merely named like the type is no cast.
pub fn views_casting_to_a_recreated_enum_follow_it(db: &mut dyn Database) {
    if db.dialect().name() != "postgres" {
        return;
    }
    let schema = |values: &str| {
        format!(
            r#"
enum "tier" {{
  values = [{values}]
}}
table "t" {{
  column "id" {{ type = int }}
  column "kind" {{ type = enum.tier }}
  primary_key {{ columns = [column.id] }}
}}
table "t2" {{
  column "id" {{ type = int }}
  column "label" {{ type = text }}
  column "tier" {{ type = text }}
  primary_key {{ columns = [column.id] }}
}}
view "vc" {{
  sql = "SELECT id, CAST(label AS tier) AS k FROM t2"
}}
view "vt" {{
  sql = "SELECT id, tier FROM t2"
}}
"#
        )
    };
    apply_converged(db, &load_str(&schema(r#""low", "high", "legacy""#)), &PlanOptions::default());
    db.execute_script("INSERT INTO t2 (id, label, tier) VALUES (1, 'high', 'x')").unwrap();
    let plan = apply_converged(db, &load_str(&schema(r#""low", "high""#)), &PlanOptions::default());
    let explain = plan.logical.explain();
    assert!(!view_ops(&plan, "vc").is_empty(), "vc not recreated:\n{explain}");
    assert!(view_ops(&plan, "vt").is_empty(), "vt recreated:\n{explain}");
    assert_eq!(db.query_scalar("SELECT k::text FROM vc").unwrap().as_deref(), Some("high"));
}

/// A view created on top of a chain of views goes after every view down the chain is in place,
/// not only the one it reads (#80: MySQL checks the whole chain, `View 'vm' references invalid
/// table(s)`, while `vz` under it still read the renamed table).
pub fn views_order_by_their_whole_chain(db: &mut dyn Database) {
    let before = r#"
table "t1" {
  column "id" { type = int }
  primary_key { columns = [column.id] }
}
view "vz" {
  sql = "SELECT id FROM t1"
}
view "vm" {
  sql = "SELECT id FROM vz"
}
"#;
    apply_converged(db, &load_str(before), &PlanOptions::default());
    db.execute_script("INSERT INTO t1 (id) VALUES (7)").unwrap();
    let after = r#"
table "t2" {
  renamed_from = "t1"
  column "id" { type = int }
  primary_key { columns = [column.id] }
}
view "vz" {
  sql = "SELECT id FROM t2"
}
view "vm" {
  sql = "SELECT id FROM vz"
}
view "va" {
  sql = "SELECT id FROM vm"
}
"#;
    let plan = apply_converged(db, &load_str(after), &PlanOptions::default());
    let explain = plan.logical.explain();
    let created = position(&plan, |op| matches!(op, LogicalOp::CreateView { view } if view.name == "va"));
    for op in view_ops(&plan, "vz") {
        assert!(op < created, "va created before vz under it changed:\n{explain}");
    }
    let renamed = position(&plan, |op| matches!(op, LogicalOp::RenameTable { .. }));
    assert!(renamed < created, "{explain}");
    assert_eq!(db.query_scalar("SELECT id FROM va").unwrap().as_deref(), Some("7"));
}

/// A bare `CASE` transform with a `reverse` (#82): Postgres's sync trigger put it unparenthesized
/// in a plpgsql `IF` condition, which ended at the `CASE`'s own `THEN`. Both directions sync.
pub fn case_transforms_sync_both_ways(db: &mut dyn Database) {
    let schema = r#"
feature "f" { lifecycle = true }
table "t" {
  column "id" { type = int }
  column "level" {
    type  = int
    until = f
  }
  column "big" {
    type = bool
    replaces {
      column  = column.level
      feature = f
      using   = sql("CASE WHEN level > 5 THEN true ELSE false END")
      reverse = sql("CASE WHEN big THEN 10 ELSE 1 END")
    }
  }
  primary_key { columns = [column.id] }
}
"#;
    apply_stage(db, schema, "f", Stage::Off).unwrap();
    db.execute_script("INSERT INTO t (id, level) VALUES (1, 7), (2, 3)").unwrap();
    apply_stage(db, schema, "f", Stage::Expand).unwrap();
    let big = |db: &mut dyn Database, id: i32| {
        db.query_scalar(&format!("SELECT CASE WHEN big THEN 'y' ELSE 'n' END FROM t WHERE id = {id}"))
            .unwrap()
    };
    let level = |db: &mut dyn Database, id: i32| {
        db.query_scalar(&format!("SELECT level FROM t WHERE id = {id}")).unwrap()
    };
    assert_eq!(big(db, 1).as_deref(), Some("y"));
    assert_eq!(big(db, 2).as_deref(), Some("n"));
    // The old version writes level; the new version writes big.
    db.execute_script("INSERT INTO t (id, level) VALUES (3, 9)").unwrap();
    assert_eq!(big(db, 3).as_deref(), Some("y"));
    db.execute_script("UPDATE t SET level = 2 WHERE id = 1").unwrap();
    assert_eq!(big(db, 1).as_deref(), Some("n"));
    db.execute_script("INSERT INTO t (id, big) VALUES (4, true)").unwrap();
    assert_eq!(level(db, 4).as_deref(), Some("10"));
    db.execute_script("UPDATE t SET big = true WHERE id = 2").unwrap();
    assert_eq!(level(db, 2).as_deref(), Some("10"));
    for s in [Stage::Migrate, Stage::Contract] {
        apply_stage(db, schema, "f", s).unwrap();
    }
    assert_eq!(big(db, 4).as_deref(), Some("y"));
    finish_plans_nothing(db, schema, "f");
}

/// A transform casting to an enum type created at the same stage (Postgres; #83): its check on
/// every row, sync trigger and backfill run once `CREATE TYPE` has, as do those casting to a value
/// added to an existing type.
pub fn transforms_wait_for_the_types_they_cast_to(db: &mut dyn Database) {
    if db.dialect().name() != "postgres" {
        return;
    }
    let schema = r#"
feature "f" { lifecycle = true }
enum "tier" {
  values = ["low", "high"]
  from { feature = f }
}
table "t" {
  column "id" { type = int }
  column "level" {
    type  = int
    until = f
  }
  column "tier" {
    type = enum.tier
    replaces {
      column  = column.level
      feature = f
      using   = sql("(CASE WHEN level > 5 THEN 'high' ELSE 'low' END)::tier")
      reverse = sql("CASE WHEN tier = 'high' THEN 10 ELSE 1 END")
    }
  }
  primary_key { columns = [column.id] }
}
"#;
    apply_stage(db, schema, "f", Stage::Off).unwrap();
    db.execute_script("INSERT INTO t (id, level) VALUES (1, 7), (2, 3)").unwrap();
    let (plan, _) = plan_stage(db, schema, "f", Stage::Expand).unwrap();
    let explain = plan.logical.explain();
    let created = position(&plan, |op| matches!(op, LogicalOp::CreateEnum { .. }));
    for (i, op) in plan.logical.ops().enumerate() {
        if matches!(
            op,
            LogicalOp::VerifyEvaluates { .. } | LogicalOp::CreateSync { .. } | LogicalOp::Backfill { .. }
        ) {
            assert!(created < i, "#{i} runs before the type it casts to:\n{explain}");
        }
    }
    apply(db, &plan).unwrap();
    assert_eq!(db.query_scalar("SELECT tier::text FROM t WHERE id = 1").unwrap().as_deref(), Some("high"));
    db.execute_script("INSERT INTO t (id, level) VALUES (3, 1)").unwrap();
    assert_eq!(db.query_scalar("SELECT tier::text FROM t WHERE id = 3").unwrap().as_deref(), Some("low"));
    for s in [Stage::Migrate, Stage::Contract] {
        apply_stage(db, schema, "f", s).unwrap();
    }
    finish_plans_nothing(db, schema, "f");

    // A value added to the type at the stage the transform first casts to it.
    let added = r#"
feature "g" { lifecycle = true }
enum "tier" {
  values = ["low", "high", "top"]
}
table "t" {
  column "id" { type = int }
  column "tier" {
    type  = enum.tier
    until = g
  }
  column "rank" {
    type = enum.tier
    replaces {
      column  = column.tier
      feature = g
      using   = sql("CASE WHEN tier = 'high' THEN 'top'::tier ELSE tier END")
    }
  }
  primary_key { columns = [column.id] }
}
"#;
    let (plan, _) = plan_stage(db, added, "g", Stage::Expand).unwrap();
    let explain = plan.logical.explain();
    let value = position(&plan, |op| matches!(op, LogicalOp::AddEnumValue { .. }));
    for (i, op) in plan.logical.ops().enumerate() {
        if matches!(
            op,
            LogicalOp::VerifyEvaluates { .. } | LogicalOp::CreateSync { .. } | LogicalOp::Backfill { .. }
        ) {
            assert!(value < i, "#{i} runs before the value it casts to:\n{explain}");
        }
    }
    apply(db, &plan).unwrap();
    assert_eq!(db.query_scalar("SELECT rank::text FROM t WHERE id = 1").unwrap().as_deref(), Some("top"));
}

/// A view reading a same-named column of another table (`o.email` beside `u.email`) is switched
/// off `users.email` before contract drops it: the other table's `email` isn't it (#63).
pub fn view_switch_tells_tables_apart(db: &mut dyn Database) {
    let schema = format!(
        "{VIEW_SWITCH}\ntable \"orders\" {{\n  column \"id\" {{ type = int }}\n  column \"email\" {{ type = varchar(255) }}\n  \
         primary_key {{ columns = [column.id] }}\n}}\n\
         view \"v_join\" {{\n  sql = \"SELECT u.id, u.email, o.email AS order_email FROM users u JOIN orders o ON o.id = u.id\"\n}}\n"
    );
    let in_place = db.dialect().name() != "sqlite";
    apply_stage(db, &schema, "f", Stage::Off).unwrap();
    db.execute_script(
        "INSERT INTO users (id, email) VALUES (1, 'a@x'); INSERT INTO orders (id, email) VALUES (1, 'o@x')",
    )
    .unwrap();
    apply_stage(db, &schema, "f", Stage::Expand).unwrap();
    apply_stage(db, &schema, "f", Stage::Migrate).unwrap();
    let (plan, _) = apply_stage(db, &schema, "f", Stage::Contract).unwrap();
    let explain = plan.logical.explain();
    let drop = plan.logical.ops().position(|op| {
        matches!(op, LogicalOp::DropColumn { table, column } if table == "users" && column.name == "email")
    });
    match (replaced_view(&plan, "v_join"), drop) {
        (Some(replace), Some(drop)) => {
            assert!(replace < drop, "v_join switched after users.email went:\n{explain}")
        }
        (None, _) => assert!(!in_place, "v_join not replaced in place:\n{explain}"),
        _ => {}
    }
    assert_eq!(
        db.query_rows("SELECT email, order_email FROM v_join").unwrap(),
        vec![vec![Some("a@x".to_string()), Some("o@x".to_string())]]
    );
}

/// A `using` transform written with table-qualified columns works inside the sync trigger, and
/// is tried on every row before the trigger is installed.
pub fn qualified_transforms_sync(db: &mut dyn Database) {
    let schema = r#"
feature "f" { lifecycle = true }
table "p" {
  column "id" { type = int }
  column "price" { type = decimal(10, 2) }
  column "cents" {
    type = bigint
    replaces {
      column  = column.price
      feature = f
      using   = sql("ROUND(p.price * 100)")
      reverse = sql("p.cents / 100.0")
    }
  }
  primary_key { columns = [column.id] }
}
"#;
    apply_stage(db, schema, "f", Stage::Off).unwrap();
    db.execute_script("INSERT INTO p (id, price) VALUES (1, 1.5)").unwrap();
    let (plan, _) = apply_stage(db, schema, "f", Stage::Expand).unwrap();
    let verify = position(&plan, |op| matches!(op, LogicalOp::VerifyEvaluates { .. }));
    let sync = position(&plan, |op| matches!(op, LogicalOp::CreateSync { .. }));
    assert!(verify < sync, "{}", plan.logical.explain());
    assert!(plan.hazards().iter().any(|h| h.to_string().contains("old-app writes fail")));

    // Old and new app writes both go through the triggers.
    db.execute_script("INSERT INTO p (id, price) VALUES (2, 2.25)").unwrap();
    db.execute_script("UPDATE p SET price = 4 WHERE id = 1").unwrap();
    db.execute_script("INSERT INTO p (id, cents) VALUES (3, 550)").unwrap();
    let value = |db: &mut dyn Database, sql: &str| db.query_scalar(sql).unwrap().unwrap_or_default();
    assert_eq!(value(db, "SELECT cents FROM p WHERE id = 1"), "400");
    assert_eq!(value(db, "SELECT cents FROM p WHERE id = 2"), "225");
    assert_eq!(value(db, "SELECT count(*) FROM p WHERE id = 3 AND price = 5.5"), "1");
}

/// The enum → lookup table migration: a lifecycle feature adds a `statuses` table with its
/// reference rows (a `data` block on a feature-created table) and replaces `orders.status` (an
/// enum) with `orders.status_id`, a foreign key filled by looking the code up in `statuses`. At
/// expand the plan creates and seeds the lookup table before trying the transform on every row
/// and before backfilling; old and new app writes stay in step through migrate; contract drops
/// the enum column and the enum. `examples/enum-to-lookup` is the same schema.
pub fn enum_to_lookup_table(db: &mut dyn Database) -> String {
    let schema = enum_to_lookup_schema(db);
    let mut out = String::new();
    let mut step = |db: &mut dyn Database, stage: Stage| -> Plan {
        let (plan, _) =
            apply_stage(db, &schema, "status_lookup", stage).unwrap_or_else(|e| panic!("{stage}: {e}"));
        out.push_str(&format!("=== {stage}\n{}\n", explain(&plan, db)));
        plan
    };
    let value = |db: &mut dyn Database, sql: &str| db.query_scalar(sql).unwrap().unwrap_or_default();

    // Off: no lookup table yet (its data block follows it), the enum column in use.
    step(db, Stage::Off);
    assert!(!db.has_table("statuses").unwrap());
    db.execute_script("INSERT INTO orders (id, status) VALUES (1, 'new'), (2, 'paid')").unwrap();

    // Expand: the table and its rows come before the check that tries the lookup on every row,
    // and before the backfill that runs it.
    let plan = step(db, Stage::Expand);
    let created =
        position(&plan, |op| matches!(op, LogicalOp::CreateTable { table } if table.name == "statuses"));
    let seeded =
        position(&plan, |op| matches!(op, LogicalOp::InsertRow { table, .. } if table == "statuses"));
    let verified = position(&plan, |op| matches!(op, LogicalOp::VerifyEvaluates { .. }));
    let backfilled = position(&plan, |op| matches!(op, LogicalOp::Backfill { .. }));
    assert!(created < seeded && seeded < verified && verified < backfilled, "{}", plan.logical.explain());
    assert_eq!(value(db, "SELECT count(*) FROM orders WHERE status_id IS NULL"), "0");
    assert_eq!(value(db, "SELECT status_id FROM orders WHERE id = 2"), "2");

    // Old app writes the enum, the new one the id: the triggers fill the other.
    db.execute_script("INSERT INTO orders (id, status) VALUES (3, 'shipped')").unwrap();
    db.execute_script("INSERT INTO orders (id, status_id) VALUES (4, 2)").unwrap();
    assert_eq!(value(db, "SELECT status_id FROM orders WHERE id = 3"), "3");
    assert_eq!(value(db, "SELECT status FROM orders WHERE id = 4"), "paid");

    step(db, Stage::Migrate);
    db.execute_script("UPDATE orders SET status_id = 3 WHERE id = 1").unwrap();
    assert_eq!(value(db, "SELECT status FROM orders WHERE id = 1"), "shipped");

    // Contract: the enum column goes, the id is required.
    step(db, Stage::Contract);
    assert_eq!(value(db, "SELECT count(*) FROM orders WHERE status_id = 3"), "2");
    assert!(db.execute_script("INSERT INTO orders (id) VALUES (5)").is_err());
    assert_eq!(value(db, "SELECT code FROM statuses WHERE id = 3"), "shipped");
    out
}

/// `examples/enum-to-lookup`, with the casts Postgres needs to compare and convert its enum
/// (SQLite and MySQL compare the text).
fn enum_to_lookup_schema(db: &dyn Database) -> String {
    let (code, status) = match db.dialect().name() {
        "postgres" => ("CAST(s.code AS order_status)", "CAST(orders.status AS TEXT)"),
        _ => ("s.code", "orders.status"),
    };
    include_str!("../../../examples/enum-to-lookup/schema/schema.hcl")
        .replace("WHERE s.code = orders.status", &format!("WHERE s.code = {status}"))
        .replace("SELECT s.code FROM", &format!("SELECT {code} FROM"))
}

/// The enum → lookup migration rolled back from migrate: to expand (the sync is bidirectional,
/// so the enum column holds what the new app wrote), then to off, which drops `status_id` and
/// the lookup table, leaving the enum column as the app left it.
pub fn enum_to_lookup_rolls_back(db: &mut dyn Database) {
    let schema = enum_to_lookup_schema(db);
    let value = |db: &mut dyn Database, sql: &str| db.query_scalar(sql).unwrap().unwrap_or_default();
    let step = |db: &mut dyn Database, stage: Stage| {
        apply_stage(db, &schema, "status_lookup", stage).unwrap_or_else(|e| panic!("{stage}: {e}"));
    };
    step(db, Stage::Off);
    db.execute_script("INSERT INTO orders (id, status) VALUES (1, 'new')").unwrap();
    step(db, Stage::Expand);
    step(db, Stage::Migrate);
    // The new app writes ids only.
    db.execute_script("INSERT INTO orders (id, status_id) VALUES (2, 3)").unwrap();
    db.execute_script("UPDATE orders SET status_id = 2 WHERE id = 1").unwrap();

    step(db, Stage::Expand);
    assert_eq!(value(db, "SELECT count(*) FROM orders WHERE status IS NULL"), "0");
    step(db, Stage::Off);
    assert!(!db.has_table("statuses").unwrap());
    assert_eq!(value(db, "SELECT status FROM orders WHERE id = 1"), "paid");
    assert_eq!(value(db, "SELECT status FROM orders WHERE id = 2"), "shipped");
    db.execute_script("INSERT INTO orders (id, status) VALUES (3, 'new')").unwrap();
}

/// A transform reading another table runs after the plan creates that table, also without
/// reference rows (#25), and the plan points out one reading a table that does not exist at
/// this stage, naming the table, rather than leaving the rows to take the blame.
pub fn transforms_wait_for_the_tables_they_read(db: &mut dyn Database) {
    let schema = |lookup: &str| {
        format!(
            r#"
feature "f" {{ lifecycle = true }}
table "codes" {{
  {lookup}
  column "id" {{ type = int }}
  column "code" {{ type = varchar(20) }}
  primary_key {{ columns = [column.id] }}
  unique "codes_code_key" {{ columns = [column.code] }}
}}
table "items" {{
  column "id" {{ type = int }}
  column "code" {{ type = varchar(20) }}
  column "code_id" {{
    type = int
    replaces {{
      column  = column.code
      feature = f
      using   = sql("(SELECT c.id FROM codes c WHERE c.code = items.code)")
    }}
  }}
  primary_key {{ columns = [column.id] }}
}}
"#
        )
    };
    let added = schema("from { feature = f }");
    apply_stage(db, &added, "f", Stage::Off).unwrap();
    db.execute_script("INSERT INTO items (id, code) VALUES (1, 'a')").unwrap();

    // Read at expand, but there only from migrate on.
    let later = schema("from { feature = f.migrate }");
    let (plan, _) = plan_stage(db, &later, "f", Stage::Expand).unwrap();
    assert!(
        plan.notes
            .iter()
            .any(|n| n.contains("transform reads table codes, which does not exist at this stage")),
        "{:?}",
        plan.notes
    );

    let (plan, _) = plan_stage(db, &added, "f", Stage::Expand).unwrap();
    let created =
        position(&plan, |op| matches!(op, LogicalOp::CreateTable { table } if table.name == "codes"));
    let verified = position(&plan, |op| matches!(op, LogicalOp::VerifyEvaluates { .. }));
    assert!(created < verified, "{}", plan.logical.explain());
    apply(db, &plan).unwrap();
}

/// The rows of a lookup table's parents (by `ref()`) move ahead of the transform with its own.
pub fn lookup_rows_bring_their_parents(db: &mut dyn Database) {
    let schema = r#"
feature "f" { lifecycle = true }
table "groups" {
  from { feature = f }
  column "id" { type = int }
  column "name" { type = varchar(20) }
  primary_key { columns = [column.id] }
  unique "groups_name_key" { columns = [column.name] }
}
data "groups" {
  table = table.groups
  key   = [column.name]
  rows  = [{ id = 10, name = "open" }]
}
table "kinds" {
  from { feature = f }
  column "id" { type = int }
  column "code" { type = varchar(20) }
  column "group_id" { type = int }
  primary_key { columns = [column.id] }
  unique "kinds_code_key" { columns = [column.code] }
  foreign_key "kinds_group_fk" {
    columns    = [column.group_id]
    references = [table.groups.column.id]
  }
}
data "kinds" {
  table = table.kinds
  key   = [column.code]
  rows  = [{ id = 1, code = "a", group_id = ref(table.groups, "open") }]
}
table "items" {
  column "id" { type = int }
  column "code" { type = varchar(20) }
  column "kind_id" {
    type = int
    replaces {
      column  = column.code
      feature = f
      using   = sql("(SELECT k.id FROM kinds k WHERE k.code = items.code)")
    }
  }
  primary_key { columns = [column.id] }
}
"#;
    apply_stage(db, schema, "f", Stage::Off).unwrap();
    db.execute_script("INSERT INTO items (id, code) VALUES (1, 'a')").unwrap();
    let (plan, _) = apply_stage(db, schema, "f", Stage::Expand).unwrap();
    let parent = position(&plan, |op| matches!(op, LogicalOp::InsertRow { table, .. } if table == "groups"));
    let child = position(&plan, |op| matches!(op, LogicalOp::InsertRow { table, .. } if table == "kinds"));
    let verified = position(&plan, |op| matches!(op, LogicalOp::VerifyEvaluates { .. }));
    assert!(parent < child && child < verified, "{}", plan.logical.explain());
    assert_eq!(db.query_scalar("SELECT kind_id FROM items").unwrap().as_deref(), Some("1"));
}

/// Transforms reading each other's tables still plan (each waits only for what it reads), and
/// one reading a table ruin ignores is neither refused nor noted.
pub fn transform_lookups_across_tables(db: &mut dyn Database) {
    let schema = r#"
feature "f" { lifecycle = true }
ignore { tables = ["legacy_codes"] }
table "a" {
  column "id" { type = int }
  column "x" { type = int }
  column "x2" {
    type = int
    replaces {
      column  = column.x
      feature = f
      using   = sql("(SELECT max(b.id) FROM b WHERE b.y = a.x)")
    }
  }
  primary_key { columns = [column.id] }
}
table "b" {
  column "id" { type = int }
  column "y" { type = int }
  column "y2" {
    type = int
    replaces {
      column  = column.y
      feature = f
      using   = sql("(SELECT max(a.id) FROM a WHERE a.x = b.y)")
    }
  }
  primary_key { columns = [column.id] }
}
table "c" {
  column "id" { type = int }
  column "v" { type = varchar(20) }
  column "v2" {
    type = int
    replaces {
      column  = column.v
      feature = f
      using   = sql("(SELECT max(l.id) FROM legacy_codes l WHERE l.code = c.v)")
    }
  }
  primary_key { columns = [column.id] }
}
"#;
    apply_stage(db, schema, "f", Stage::Off).unwrap();
    db.execute_script("CREATE TABLE legacy_codes (id INT PRIMARY KEY, code VARCHAR(20))").unwrap();
    db.execute_script("INSERT INTO legacy_codes (id, code) VALUES (7, 'q')").unwrap();
    db.execute_script("INSERT INTO a (id, x) VALUES (1, 5)").unwrap();
    db.execute_script("INSERT INTO b (id, y) VALUES (2, 5)").unwrap();
    db.execute_script("INSERT INTO c (id, v) VALUES (3, 'q')").unwrap();
    let (plan, _) = apply_stage(db, schema, "f", Stage::Expand).unwrap();
    // No table is missing; each lookup is noted as not following its looked-up table.
    assert!(!plan.notes.iter().any(|n| n.contains("does not exist")), "{:?}", plan.notes);
    for column in ["a.x2", "b.y2", "c.v2"] {
        assert!(
            plan.notes
                .iter()
                .any(|n| n.starts_with(column) && n.contains("not when the looked-up table does")),
            "{column}: {:?}",
            plan.notes
        );
    }
    let value = |db: &mut dyn Database, sql: &str| db.query_scalar(sql).unwrap().unwrap_or_default();
    assert_eq!(value(db, "SELECT x2 FROM a"), "2");
    assert_eq!(value(db, "SELECT y2 FROM b"), "1");
    assert_eq!(value(db, "SELECT v2 FROM c"), "7");
}

/// A single-column `replaces` whose `using` and `reverse` look values up in another table,
/// written with unqualified names (#62). Both tables have `id` and `code`, so only the scope
/// rules tell the row's columns from the lookup's: `using` reads exactly `status_id` and
/// `reverse` exactly `status_code` (so it has a target and syncs both ways), and neither
/// trigger takes the lookup's `code` or `id` for the row's (`NEW.code`, `NEW.id`). A lookup
/// that may match several rows is refused when planned.
pub fn lookups_in_replaces_sync_both_ways(db: &mut dyn Database) {
    let schema = |reverse_lookup: &str| {
        format!(
            r#"
feature "f" {{ lifecycle = true }}
table "statuses" {{
  column "id" {{ type = int }}
  column "code" {{ type = varchar(20) }}
  column "label" {{ type = varchar(20) }}
  primary_key {{ columns = [column.id] }}
  unique "statuses_code_key" {{ columns = [column.code] }}
}}
table "orders" {{
  column "id" {{ type = int }}
  column "code" {{ type = varchar(20) }}
  column "status_id" {{ type = int }}
  column "status_code" {{
    type = varchar(20)
    replaces {{
      column  = column.status_id
      feature = f
      using   = sql("(SELECT code FROM statuses WHERE id = status_id)")
      reverse = sql("{reverse_lookup}")
    }}
  }}
  primary_key {{ columns = [column.id] }}
}}
"#
        )
    };
    let good = schema("(SELECT id FROM statuses WHERE code = status_code)");
    let value = |db: &mut dyn Database, sql: &str| db.query_scalar(sql).unwrap().unwrap_or_default();

    apply_stage(db, &good, "f", Stage::Off).unwrap();
    db.execute_script(
        "INSERT INTO statuses (id, code, label) VALUES (1, 'new', 'New'), (2, 'paid', 'Paid'), (3, 'sent', 'Sent')",
    )
    .unwrap();
    // `orders.code` and `orders.id` differ from the statuses they would match by mistake.
    db.execute_script("INSERT INTO orders (id, code, status_id) VALUES (2, 'sent', 1), (3, 'new', 2)")
        .unwrap();

    // A lookup matching on a column with no unique key may match several rows: the feature may
    // not leave off, with no override.
    let loose = schema("(SELECT s.id FROM statuses s WHERE s.label = orders.status_code)");
    for force in [false, true] {
        let err = plan_stage_forced(db, &loose, "f", Stage::Expand, false, force)
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(err.contains("may match more than one row") && err.contains("(id) or (code)"), "{err}");
    }

    let (plan, _) = apply_stage(db, &good, "f", Stage::Expand).unwrap();
    let sync = plan
        .logical
        .nodes
        .iter()
        .find_map(|n| match &n.op {
            LogicalOp::CreateSync { sync } => Some(sync.clone()),
            _ => None,
        })
        .expect("a sync trigger");
    assert_eq!(sync.source_columns(), ["status_id"]);
    assert_eq!(
        sync.reverse.as_ref().map(|r| r.column.as_str()),
        Some("status_id"),
        "reverse writes status_id"
    );
    assert_eq!(value(db, "SELECT status_code FROM orders WHERE id = 2"), "new");
    assert_eq!(value(db, "SELECT status_code FROM orders WHERE id = 3"), "paid");

    // Old app: writes status_id; the lookup fills status_code.
    db.execute_script("INSERT INTO orders (id, code, status_id) VALUES (4, 'paid', 3)").unwrap();
    assert_eq!(value(db, "SELECT status_code FROM orders WHERE id = 4"), "sent");
    db.execute_script("UPDATE orders SET status_id = 3 WHERE id = 2").unwrap();
    assert_eq!(value(db, "SELECT status_code FROM orders WHERE id = 2"), "sent");
    // New app: writes status_code; the reverse lookup fills status_id.
    db.execute_script("INSERT INTO orders (id, code, status_code) VALUES (5, 'new', 'paid')").unwrap();
    assert_eq!(value(db, "SELECT status_id FROM orders WHERE id = 5"), "2");
    db.execute_script("UPDATE orders SET status_code = 'new' WHERE id = 3").unwrap();
    assert_eq!(value(db, "SELECT status_id FROM orders WHERE id = 3"), "1");
    // Writes to other columns, `code` included, leave the pair alone.
    db.execute_script("UPDATE orders SET code = 'paid' WHERE id = 3").unwrap();
    assert_eq!(value(db, "SELECT status_code FROM orders WHERE id = 3"), "new");

    // A feature already past off (planned before the rule) keeps loading and moving, warned.
    let overrides = [("f".to_string(), Stage::Migrate.to_string())].into_iter().collect();
    let loaded = ruin_hcl::parse_str_with(&loose, &overrides).unwrap();
    assert!(
        loaded.warnings.iter().any(|w| w.contains("may match more than one row")),
        "{:?}",
        loaded.warnings
    );
    plan_stage(db, &loose, "f", Stage::Migrate).unwrap();

    apply_stage(db, &good, "f", Stage::Migrate).unwrap();
    apply_stage(db, &good, "f", Stage::Contract).unwrap();
    assert_eq!(
        value(
            db,
            "SELECT count(*) FROM orders WHERE (id = 2 AND status_code = 'sent') OR (id = 3 AND status_code = 'new') \
             OR (id = 4 AND status_code = 'sent') OR (id = 5 AND status_code = 'paid')"
        ),
        "4"
    );
}

/// A lookup whose correlated column the looked-up table has too (`s.code = orders.code`):
/// the trigger reads the row's `code`, on every engine. (Before #62 SQLite's update trigger read
/// `s.code = code`, which compares the lookup table's column with itself.)
pub fn shadowed_lookup_reads_the_row(db: &mut dyn Database) {
    let schema = r#"
feature "f" { lifecycle = true }
table "statuses" {
  column "id" { type = int }
  column "code" { type = varchar(20) }
  column "label" { type = varchar(20) }
  primary_key { columns = [column.id] }
  unique "statuses_code_key" { columns = [column.code] }
}
table "orders" {
  column "id" { type = int }
  column "code" { type = varchar(20) }
  column "label" {
    type = varchar(20)
    replaces {
      column  = column.code
      feature = f
      using   = sql("(SELECT s.label FROM statuses s WHERE s.code = orders.code)")
      sync    = "forward"
    }
  }
  primary_key { columns = [column.id] }
}
"#;
    let value = |db: &mut dyn Database, sql: &str| db.query_scalar(sql).unwrap().unwrap_or_default();
    apply_stage(db, schema, "f", Stage::Off).unwrap();
    db.execute_script("INSERT INTO statuses (id, code, label) VALUES (1, 'new', 'New'), (2, 'paid', 'Paid')")
        .unwrap();
    db.execute_script("INSERT INTO orders (id, code) VALUES (1, 'paid')").unwrap();
    apply_stage(db, schema, "f", Stage::Expand).unwrap();
    assert_eq!(value(db, "SELECT label FROM orders WHERE id = 1"), "Paid");
    db.execute_script("INSERT INTO orders (id, code) VALUES (2, 'new')").unwrap();
    assert_eq!(value(db, "SELECT label FROM orders WHERE id = 2"), "New");
    db.execute_script("UPDATE orders SET code = 'new' WHERE id = 1").unwrap();
    assert_eq!(value(db, "SELECT label FROM orders WHERE id = 1"), "New");
    db.execute_script("UPDATE orders SET code = 'paid' WHERE id = 2").unwrap();
    assert_eq!(value(db, "SELECT label FROM orders WHERE id = 2"), "Paid");
}

/// A foreign key pointing at a column that `replaces` another keeps pointing at the old column
/// until contract (the new one is not backfilled before that), then moves to the new one.
pub fn foreign_keys_follow_replaced_columns(db: &mut dyn Database) {
    let before = r#"
table "orgs" {
  column "id" { type = int }
  column "code" {
    type = varchar(20)
    null = false
  }
  primary_key { columns = [column.id] }
  unique "orgs_code_key" { columns = [column.code] }
}
table "users" {
  column "id" { type = int }
  column "org_code" { type = varchar(20) }
  primary_key { columns = [column.id] }
  foreign_key "users_org_fk" {
    columns    = [column.org_code]
    references = [table.orgs.column.code]
    on_update  = cascade
  }
}
"#;
    let after = r#"
feature "f" { lifecycle = true }
table "orgs" {
  column "id" { type = int }
  column "slug" {
    type = varchar(20)
    null = false
    replaces {
      column  = column.code
      feature = f
    }
  }
  primary_key { columns = [column.id] }
  unique "orgs_code_key" { columns = [column.code] }
  unique "orgs_slug_key" { columns = [column.slug] }
}
table "users" {
  column "id" { type = int }
  column "org_code" { type = varchar(20) }
  primary_key { columns = [column.id] }
  foreign_key "users_org_fk" {
    columns    = [column.org_code]
    references = [table.orgs.column.slug]
    on_update  = cascade
  }
}
"#;
    apply_converged(db, &load_str(before), &PlanOptions::default());
    db.execute_script("INSERT INTO orgs (id, code) VALUES (1, 'acme')").unwrap();
    db.execute_script("INSERT INTO users (id, org_code) VALUES (1, 'acme')").unwrap();

    let fk_changes = |plan: &Plan| {
        plan.logical
            .ops()
            .filter(|op| match op {
                LogicalOp::AddForeignKey { .. } | LogicalOp::DropForeignKey { .. } => true,
                LogicalOp::RebuildTable { from, to } => from.foreign_keys != to.foreign_keys,
                _ => false,
            })
            .count()
    };
    for stage in [Stage::Off, Stage::Expand, Stage::Migrate] {
        let (plan, _) = apply_stage(db, after, "f", stage).unwrap();
        assert_eq!(fk_changes(&plan), 0, "{stage}: foreign key changed early:\n{}", plan.logical.explain());
    }
    let (plan, _) = apply_stage(db, after, "f", Stage::Contract).unwrap();
    assert!(fk_changes(&plan) > 0, "{}", plan.logical.explain());
    assert!(
        db.execute_script("INSERT INTO users (id, org_code) VALUES (2, 'nope')").is_err(),
        "foreign key not enforced after contract"
    );
    db.execute_script("INSERT INTO users (id, org_code) VALUES (2, 'acme')").unwrap();
}

/// Rolling back expand -> off makes the old columns NOT NULL again; it checks for NULLs first and
/// refuses before changing anything.
pub fn rollback_verifies_old_columns(db: &mut dyn Database) {
    let stage = |db: &mut dyn Database, s| apply_stage(db, RECIPE_RENAME, "email_rename", s);
    stage(db, Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a@example.com')").unwrap();
    stage(db, Stage::Expand).unwrap();
    // Written with neither column: nothing for the triggers to copy.
    db.execute_script("INSERT INTO users (id) VALUES (2)").unwrap();

    let err = stage(db, Stage::Off).unwrap_err().to_string();
    assert!(err.contains("users.email still has rows with NULL"), "{err}");
    assert_eq!(read_feature_stages(db).unwrap().get("email_rename"), Some(&Stage::Expand));
    // Nothing was dropped: the view and the new column are still there.
    assert_eq!(db.query_scalar("SELECT count(*) FROM user_emails").unwrap().as_deref(), Some("2"));
    assert!(db.query_scalar("SELECT count(email_address) FROM users").is_ok());

    db.execute_script("UPDATE users SET email = 'b@example.com' WHERE id = 2").unwrap();
    stage(db, Stage::Off).unwrap();
}

/// With bidirectional sync the old column stays current while only the new app version writes
/// (migrate), so rolling back from migrate is allowed and keeps those writes; with forward sync
/// the same rollback, and even expand -> off, is refused, naming the pair.
pub fn rollbacks_follow_the_sync_mode(db: &mut dyn Database) {
    let stage = |db: &mut dyn Database, s| apply_stage(db, RECIPE_RENAME, "email_rename", s);
    stage(db, Stage::Off).unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a@example.com')").unwrap();
    stage(db, Stage::Expand).unwrap();
    stage(db, Stage::Migrate).unwrap();
    // The new version writes only the new column; the triggers fill the old one.
    db.execute_script("INSERT INTO users (id, email_address) VALUES (2, 'b@example.com')").unwrap();
    db.execute_script("UPDATE users SET email_address = 'c@example.com' WHERE id = 1").unwrap();
    stage(db, Stage::Expand).unwrap();
    stage(db, Stage::Migrate).unwrap();
    stage(db, Stage::Off).unwrap();
    let email = |db: &mut dyn Database, id: i32| {
        db.query_scalar(&format!("SELECT email FROM users WHERE id = {id}")).unwrap()
    };
    assert_eq!(email(db, 1).as_deref(), Some("c@example.com"), "the new version's update survives");
    assert_eq!(email(db, 2).as_deref(), Some("b@example.com"), "the new version's insert survives");
    assert_eq!(db.query_scalar("SELECT count(*) FROM user_emails").unwrap().as_deref(), Some("2"));

    let forward = RECIPE_RENAME
        .replace("feature = email_rename\n", "feature = email_rename\n      sync    = \"forward\"\n");
    let stage = |db: &mut dyn Database, s| apply_stage(db, &forward, "email_rename", s);
    stage(db, Stage::Expand).unwrap();
    let err = stage(db, Stage::Off).unwrap_err().to_string();
    assert!(err.contains("would lose writes: users.email -> users.email_address"), "{err}");
    stage(db, Stage::Migrate).unwrap();
    for back in [Stage::Expand, Stage::Off] {
        let err = stage(db, back).unwrap_err().to_string();
        assert!(err.contains("rolling back from migrate"), "{err}");
    }
    assert_eq!(read_feature_stages(db).unwrap().get("email_rename"), Some(&Stage::Migrate));
}

/// `--allow-destructive=<feature>` approves only that feature's data loss: at contract, a plan
/// that drops the feature's old column and, alongside, an unrelated column (in one table rebuild
/// on SQLite) reports the two separately, and approving the feature leaves the other unapproved.
pub fn destructive_approval_is_per_feature(db: &mut dyn Database) {
    let with_legacy = RECIPE_RENAME.replace(
        "  column \"id\" { type = int }",
        "  column \"id\" { type = int }\n  column \"legacy\" { type = text }",
    );
    for stage in [Stage::Off, Stage::Expand, Stage::Migrate] {
        apply_stage(db, &with_legacy, "email_rename", stage).unwrap();
    }
    db.execute_script("INSERT INTO users (id, email_address, legacy) VALUES (1, 'a@example.com', 'x')")
        .unwrap();

    let (plan, _) = plan_stage(db, RECIPE_RENAME, "email_rename", Stage::Contract).unwrap();
    let changes: Vec<String> = plan.destructive_changes().iter().map(ToString::to_string).collect();
    let mut sorted = changes.clone();
    sorted.sort();
    assert_eq!(
        sorted,
        ["DATA LOSS: drops column users.email  [email_rename]", "DATA LOSS: drops column users.legacy"],
        "{}",
        plan.logical.explain()
    );
    let unapproved = plan.unapproved_destructive(&["email_rename".to_string()]);
    assert_eq!(unapproved.len(), 1);
    assert_eq!(unapproved[0].hazard.to_string(), "DATA LOSS: drops column users.legacy");
    assert!(plan.unapproved_destructive(&["other".to_string()]).len() == 2);

    // A saved plan keeps what it needs to attribute its changes.
    let saved: Plan = serde_json::from_str(&serde_json::to_string(&plan).unwrap()).unwrap();
    assert_eq!(saved.unapproved_destructive(&["email_rename".to_string()]), unapproved);

    // Without the unrelated drop, approving the feature covers the whole contract.
    let (plan, _) = plan_stage(db, &with_legacy, "email_rename", Stage::Contract).unwrap();
    assert!(plan.is_destructive());
    assert!(plan.unapproved_destructive(&["email_rename".to_string()]).is_empty());
    apply_stage(db, &with_legacy, "email_rename", Stage::Contract).unwrap();
    assert_eq!(db.query_scalar("SELECT legacy FROM users WHERE id = 1").unwrap().as_deref(), Some("x"));
}

/// `replaces` carries the old column's constraints to the new one: a unique constraint, a
/// composite index, a check (rewritten) and a foreign key on it get equivalents on the new column
/// from expand, enforced alongside the old ones; a foreign key referencing the old column moves to
/// the new one at contract, through the carried unique key.
pub const CARRIED_CONSTRAINTS: &str = r#"
feature "er" { lifecycle = true }

table "allowed" {
  column "addr" { type = varchar(255) }
  primary_key { columns = [column.addr] }
}

table "users" {
  column "id" { type = int }
  column "team" { type = varchar(20) }
  column "email_address" {
    type = varchar(255)
    null = false
    replaces {
      column  = column.email
      feature = er
    }
  }
  primary_key { columns = [column.id] }

  unique "users_email_key" { columns = [column.email] }
  index "users_team_email_idx" { columns = [column.team, column.email] }
  check "email_has_at" { expr = sql("email LIKE '%@%'") }
  foreign_key "users_email_fk" {
    columns    = [column.email]
    references = [table.allowed.column.addr]
  }
}

table "invites" {
  column "id" { type = int }
  column "user_email" { type = varchar(255) }
  primary_key { columns = [column.id] }
  foreign_key "invites_user_fk" {
    columns    = [column.user_email]
    references = [table.users.column.email]
  }
}
"#;

pub fn replaces_carries_constraints(db: &mut dyn Database) -> String {
    let schema = CARRIED_CONSTRAINTS;
    let constraints = |db: &mut dyn Database| -> Vec<String> {
        let users = current_state(db).unwrap().tables["users"].clone();
        let mut names: Vec<String> = users
            .indexes
            .keys()
            .chain(users.uniques.keys())
            .chain(users.checks.keys())
            .cloned()
            .chain(users.foreign_keys.iter().map(|fk| fk.display_name("users")))
            .filter(|n| !n.contains("_enum"))
            .collect();
        names.sort();
        names.dedup();
        names
    };
    let fails = |db: &mut dyn Database, sql: &str| {
        assert!(db.execute_script(sql).is_err(), "accepted: {sql}");
    };

    apply_stage(db, schema, "er", Stage::Off).unwrap();
    db.execute_script("INSERT INTO allowed (addr) VALUES ('a@x'), ('b@x'), ('c@x'), ('d@x')").unwrap();
    db.execute_script("INSERT INTO users (id, team, email) VALUES (1, 't', 'a@x')").unwrap();
    db.execute_script("INSERT INTO invites (id, user_email) VALUES (1, 'a@x')").unwrap();

    let (expand, _) = apply_stage(db, schema, "er", Stage::Expand).unwrap();
    let have = constraints(db);
    for carried in [
        "email_address_has_at",
        "users_email_address_fk",
        "users_email_address_key",
        "users_team_email_address_idx",
    ] {
        assert!(have.iter().any(|n| n == carried), "{carried} missing at expand: {have:?}");
    }
    assert!(have.iter().any(|n| n == "users_email_key"), "old constraints stay until contract: {have:?}");
    // A new app instance writing only the new column is held to the carried constraints.
    db.execute_script("INSERT INTO users (id, team, email_address) VALUES (2, 't', 'b@x')").unwrap();
    assert_eq!(db.query_scalar("SELECT email FROM users WHERE id = 2").unwrap().as_deref(), Some("b@x"));

    apply_stage(db, schema, "er", Stage::Migrate).unwrap();
    let (contract, _) = apply_stage(db, schema, "er", Stage::Contract).unwrap();
    let have = constraints(db);
    assert_eq!(
        have,
        [
            "email_address_has_at",
            "users_email_address_fk",
            "users_email_address_key",
            "users_team_email_address_idx"
        ],
        "only the carried constraints remain"
    );
    let invites = current_state(db).unwrap().tables["invites"].clone();
    assert_eq!(invites.foreign_keys[0].ref_columns, ["email_address"]);

    // Every carried constraint is enforced on the new column.
    fails(db, "INSERT INTO users (id, team, email_address) VALUES (3, 't', 'a@x')"); // unique
    fails(db, "INSERT INTO users (id, team, email_address) VALUES (3, 't', 'no-at')"); // check
    fails(db, "INSERT INTO users (id, team, email_address) VALUES (3, 't', 'z@x')"); // foreign key
    fails(db, "INSERT INTO invites (id, user_email) VALUES (2, 'nobody@x')"); // moved foreign key
    db.execute_script("INSERT INTO users (id, team, email_address) VALUES (3, 't', 'c@x')").unwrap();
    db.execute_script("INSERT INTO invites (id, user_email) VALUES (2, 'c@x')").unwrap();
    format!("=== expand\n{}\n=== contract\n{}", explain(&expand, db), explain(&contract, db))
}

fn load_str(src: &str) -> Schema {
    ruin_hcl::parse_str(src).unwrap()
}

/// The database identity record (which project and environment claimed the database, and who
/// applied last) round-trips through `_ruin_meta` next to ruin's other records, survives applies,
/// and a saved plan notices when the claim changes underneath it.
pub fn identity_is_recorded(db: &mut dyn Database) {
    use ruin_core::identity::{self, Claim, PlanIdentity, Stamp};

    assert_eq!(identity::read(db).unwrap(), None);
    let desired = load(&fixtures_dir().join("create_from_empty/to.hcl"));
    apply_converged(db, &desired, &PlanOptions::default());

    let dev = Claim { project: "tessera".into(), env: Some("dev".into()) };
    let ana = Stamp {
        env: Some("dev".into()),
        by: "ana@laptop".into(),
        from: "/home/ana/tessera's \"checkout\"/ruin.toml".into(),
        at: identity::rfc3339(1_793_527_323),
    };
    let claimed = identity::after_apply(None, &dev, &ana);
    identity::write(db, &claimed).unwrap();
    assert_eq!(identity::read(db).unwrap().as_ref(), Some(&claimed));

    // A later apply leaves the record alone (the front end updates it), and the record doesn't
    // disturb the other ones.
    let current = current_state(db).unwrap();
    let options =
        PlanOptions { feature_stages: [("f".into(), Stage::Expand)].into(), ..PlanOptions::default() };
    let mut saved = plan(&current, &desired, db.dialect(), &options).unwrap();
    saved.identity = Some(PlanIdentity { target: dev.clone(), recorded: Some(dev.clone()) });
    apply(db, &saved).unwrap();
    assert_eq!(identity::read(db).unwrap().as_ref(), Some(&claimed));
    assert_eq!(read_feature_stages(db).unwrap().get("f"), Some(&Stage::Expand));
    saved.verify_identity(Some(&claimed)).unwrap();

    // Reclaimed by prod: the saved plan is stale, and the new record reads back.
    let prod = Claim { project: "tessera".into(), env: Some("prod".into()) };
    let ben = Stamp { by: "ben@ci".into(), ..ana.clone() };
    let reclaimed = identity::after_apply(Some(&claimed), &prod, &ben);
    identity::write(db, &reclaimed).unwrap();
    let now = identity::read(db).unwrap().unwrap();
    assert_eq!((now.claim(), &now.claimed, &now.last_applied), (prod, &ben, &ben));
    let err = saved.verify_identity(Some(&now)).unwrap_err().to_string();
    assert!(err.contains("claim changed since the plan was made"), "{err}");
}

/// Enum columns reject values outside the enum: natively where the engine has enum types,
/// through a generated check elsewhere.
pub fn enum_values_are_enforced(db: &mut dyn Database) {
    let desired = load(&fixtures_dir().join("enums_add_values/to.hcl"));
    apply_converged(db, &desired, &PlanOptions::default());
    db.execute_script("INSERT INTO posts (id, status, visibility) VALUES (1, 'draft', 'public')").unwrap();
    assert!(
        db.execute_script("INSERT INTO posts (id, status, visibility) VALUES (2, 'deleted', 'public')")
            .is_err(),
        "a value outside the enum was accepted"
    );
}

fn kind_check(values: &str) -> Schema {
    load_str(&format!(
        r#"
table "t" {{
  column "id" {{ type = int }}
  column "kind" {{ type = varchar(10) }}
  primary_key {{ columns = [column.id] }}
  check "t_kind_known" {{
    expr = sql("kind IN ({values})")
  }}
}}
"#
    ))
}

/// Narrowing a check is a replacement that may fail. When existing rows violate the new
/// expression the apply fails and leaves the old check enforcing exactly what it did (nothing
/// half-done that would reject writes the old check allows); once the rows are fixed, the same
/// change applies and converges.
pub fn narrowing_a_check_may_fail(db: &mut dyn Database) {
    apply_converged(db, &kind_check("'a', 'b', 'c'"), &PlanOptions::default());
    db.execute_script("INSERT INTO t (id, kind) VALUES (1, 'a'), (2, 'c')").unwrap();

    let narrow = kind_check("'a', 'b'");
    let current = current_state_for(db, &narrow).unwrap();
    let p = plan(&current, &narrow, db.dialect(), &PlanOptions::default()).unwrap();
    let explained = p.logical.explain();
    assert!(explained.contains("may fail"), "{explained}");
    assert!(!explained.contains("widen check"), "{explained}");
    let err = apply(db, &p).expect_err("rows violate the narrowed check").to_string();
    assert!(err.contains("t_kind_known") || err.contains("check"), "{err}");

    // The old check still decides: 'c' is accepted, 'z' is not.
    db.execute_script("INSERT INTO t (id, kind) VALUES (3, 'c')").unwrap();
    assert!(db.execute_script("INSERT INTO t (id, kind) VALUES (4, 'z')").is_err(), "the old check is gone");
    let again =
        plan(&current_state_for(db, &narrow).unwrap(), &narrow, db.dialect(), &PlanOptions::default())
            .unwrap();
    assert!(!again.is_empty(), "a failed narrowing must be planned again");

    db.execute_script("DELETE FROM t WHERE kind = 'c'").unwrap();
    apply_converged(db, &narrow, &PlanOptions::default());
    assert!(
        db.execute_script("INSERT INTO t (id, kind) VALUES (5, 'c')").is_err(),
        "the new check is not enforced"
    );
}

/// The pre-check report for planning `desired` against the database now.
fn precheck_report(db: &mut dyn Database, desired: &Schema) -> ruin_core::prechecks::Report {
    let current = current_state_for(db, desired).unwrap();
    let p = plan(&current, desired, db.dialect(), &PlanOptions::default()).unwrap();
    ruin_core::prechecks::run(db, &p.logical, &current, 5).unwrap()
}

/// Pre-checks query the names the database has now: a column renamed in the same plan that adds
/// a unique constraint and a check on it is checked (and shown) under its old name.
pub fn prechecks_follow_renames(db: &mut dyn Database) {
    let from = r#"
table "t" {
  column "id" { type = int }
  column "mail" { type = varchar(50) }
  primary_key { columns = [column.id] }
}
"#;
    let to = r#"
table "t" {
  column "id" { type = int }
  column "email" {
    type         = varchar(50)
    renamed_from = "mail"
  }
  primary_key { columns = [column.id] }
  unique "t_email_key" { columns = [column.email] }
  check "t_email_set" { expr = sql("email <> ''") }
}
"#;
    apply_converged(db, &load_str(from), &PlanOptions::default());
    db.execute_script("INSERT INTO t (id, mail) VALUES (1, 'x'), (2, 'x'), (3, ''), (4, 'y')").unwrap();
    let report = precheck_report(db, &load_str(to)).to_string();
    assert!(
        report.contains(
            "FAILS  t: unique t_email_key (email): 1 duplicated value across 2 rows\n           mail = 'x' (2 rows)\n"
        ),
        "{report}"
    );
    assert!(report.contains("FAILS  t: check t_email_set (email <> ''): 1 row violates it"), "{report}");
    assert!(report.contains("id = 3: mail = ''"), "{report}");

    db.execute_script("UPDATE t SET mail = 'z' WHERE id = 2; UPDATE t SET mail = 'w' WHERE id = 3").unwrap();
    assert!(!precheck_report(db, &load_str(to)).has_violations());
    apply_converged(db, &load_str(to), &PlanOptions::default());
}

/// A constraint on rows the plan itself changes first (here, a column it adds with a default) is
/// left to the apply and listed as such; a new NOT NULL column without a default needs an empty
/// table, except on MySQL, which fills it (a hazard of its own).
pub fn prechecks_defer_what_the_plan_fills(db: &mut dyn Database) {
    let from = r#"
table "t" {
  column "id" { type = int }
  primary_key { columns = [column.id] }
}
"#;
    apply_converged(db, &load_str(from), &PlanOptions::default());
    db.execute_script("INSERT INTO t (id) VALUES (1), (2)").unwrap();

    let with_default = r#"
table "t" {
  column "id" { type = int }
  column "b" {
    type    = int
    null    = false
    default = 0
  }
  primary_key { columns = [column.id] }
  check "t_b_positive" { expr = sql("b > 0") }
}
"#;
    let report = precheck_report(db, &load_str(with_default));
    assert!(!report.has_violations(), "{report}");
    let text = report.to_string();
    assert!(
        text.contains("Checked when applied (this plan changes the rows first):\n  -      t: check t_b_positive (b > 0): b is added by this plan"),
        "{text}"
    );

    let without_default = r#"
table "t" {
  column "id" { type = int }
  column "c" {
    type = int
    null = false
  }
  primary_key { columns = [column.id] }
}
"#;
    let report = precheck_report(db, &load_str(without_default));
    if db.dialect().name() == "mysql" {
        assert!(report.is_empty(), "{report}");
    } else {
        let text = report.to_string();
        assert!(
            text.contains(
                "FAILS  t: new column c, NOT NULL without a default: the table has 2 rows and no value to give them\n           id = 1\n           id = 2\n"
            ),
            "{text}"
        );
    }
}

/// Removing an enum value that rows still use is found on every engine: a recreated type on
/// Postgres, a narrowed generated check elsewhere.
pub fn prechecks_find_removed_enum_values(db: &mut dyn Database) {
    let schema = |values: &str| {
        load_str(&format!(
            r#"
enum "status" {{
  values = [{values}]
}}
table "posts" {{
  column "id" {{ type = int }}
  column "status" {{ type = enum.status }}
  primary_key {{ columns = [column.id] }}
}}
"#
        ))
    };
    apply_converged(db, &schema(r#""draft", "published", "archived""#), &PlanOptions::default());
    db.execute_script("INSERT INTO posts (id, status) VALUES (1, 'draft'), (2, 'archived'), (3, NULL)")
        .unwrap();
    let report = precheck_report(db, &schema(r#""draft", "published""#));
    let text = report.to_string();
    assert_eq!(report.violations().len(), 1, "{text}");
    assert!(text.contains("           id = 2: status = 'archived'\n"), "{text}");
}

/// Changes made outside ruin show up in the next plan.
pub fn drift_is_detected(db: &mut dyn Database) {
    let desired = load(&fixtures_dir().join("create_from_empty/to.hcl"));
    apply_converged(db, &desired, &PlanOptions::default());
    db.execute_script("ALTER TABLE posts ADD COLUMN extra INTEGER").unwrap();

    let current = current_state(db).unwrap();
    let plan = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    let drops_extra = plan.logical.ops().any(|op| match op {
        LogicalOp::DropColumn { column, .. } => column.name == "extra",
        LogicalOp::RebuildTable { from, to } => {
            from.columns.contains_key("extra") && !to.columns.contains_key("extra")
        }
        _ => false,
    });
    assert!(drops_extra, "{}", plan.logical.explain());
}

const BEHIND_BASE: &str = r#"
enum "mood" {
  values = ["ok", "bad"]
}
table "t" {
  column "id" { type = int }
  column "mood" { type = enum.mood }
  primary_key { columns = [column.id] }
}
view "v" {
  sql = "SELECT id FROM t"
}
"#;

const BEHIND_FILES: &str = r#"
table "owners" {
  column "id" { type = int }
  primary_key { columns = [column.id] }
}
table "t" {
  column "id" { type = int }
  column "mood" { type = enum.mood }
  column "owner_id" { type = int }
  primary_key { columns = [column.id] }
  index "t_owner_idx" { columns = [column.owner_id] }
  foreign_key "t_owner_fk" {
    columns    = [column.owner_id]
    references = [table.owners.column.id]
  }
}
"#;

/// The one-line summary under a plan tells a database that is only behind the schema files from
/// one with objects they don't declare, whatever operations the engine needs (SQLite rebuilds the
/// table and recreates the view reading it; generated enum checks are not objects of their own).
pub fn divergence_tells_behind_from_ahead(db: &mut dyn Database) {
    use ruin_core::divergence::divergence;
    apply_converged(db, &load_str(BEHIND_BASE), &PlanOptions::default());
    let files = load_str(&BEHIND_BASE.replace(
        "table \"t\" {\n  column \"id\" { type = int }\n  column \"mood\" { type = enum.mood }\n  primary_key { columns = [column.id] }\n}\n",
        BEHIND_FILES,
    ));
    let current = current_state(db).unwrap();
    let behind = plan(&current, &files, db.dialect(), &PlanOptions::default()).unwrap();
    let d = divergence(&behind);
    assert!(d.is_behind(), "{d:?}\n{}", behind.logical.explain());
    assert_eq!(
        d.describe_behind(),
        "1 table, 1 column, 1 index, 1 constraint to add",
        "{}",
        behind.logical.explain()
    );
    apply_converged(db, &files, &PlanOptions::default());

    // Another branch's table and column, made in this database.
    db.execute_script("CREATE TABLE stray (id INT); ALTER TABLE t ADD COLUMN scratch INT").unwrap();
    let current = current_state(db).unwrap();
    let ahead = plan(&current, &files, db.dialect(), &PlanOptions::default()).unwrap();
    let d = divergence(&ahead);
    assert!(!d.is_behind(), "{d:?}");
    assert_eq!(d.describe_extra(5), "table stray, column t.scratch", "{}", ahead.logical.explain());
    assert_eq!(d.describe_behind(), "", "{}", ahead.logical.explain());
}

const STEP_TABLE: &str = r#"
table "t" {
  column "id" {
    type = int
  }
  column "n" {
    type    = int
    null    = false
    default = 0
  }
  primary_key { columns = [column.id] }
}
"#;

const FLAGS: &str = r#"
feature "continuity" { default = false }
feature "billing" { default = true }
feature "email_rename" { lifecycle = true }

table "t" {
  column "id" {
    type = int
  }
  primary_key { columns = [column.id] }
}

table "invoices" {
  enabled = feature.billing
  column "id" {
    type = int
  }
  primary_key { columns = [column.id] }
}
"#;

/// Plans `schema` with feature `overrides` the way `ruin plan` does (flags and stages published).
pub(crate) fn plan_features(db: &mut dyn Database, schema: &str, overrides: &[(&str, &str)]) -> Plan {
    let overrides = overrides.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let loaded = ruin_hcl::parse_str_with(schema, &overrides).unwrap();
    let current = current_state_for(db, &loaded.schema).unwrap();
    let options = PlanOptions {
        flags: loaded.flags(),
        feature_stages: loaded.stages.clone(),
        recorded_stages: read_feature_stages(db).unwrap(),
        bindings: loaded.bindings.clone(),
        ..PlanOptions::default()
    };
    plan(&current, &loaded.schema, db.dialect(), &options).unwrap()
}

/// The value an application reads, with the documented query.
fn app_reads(db: &mut dyn Database, feature: &str) -> Option<String> {
    db.query_scalar(&format!("SELECT value FROM _ruin_features WHERE name = '{feature}'")).unwrap()
}

/// Every declared feature's value is published to `_ruin_features` on apply, readable with plain
/// SQL on every engine: flags only applications read flip with no DDL, rows changed by hand are
/// put back (and make saved plans stale), lifecycle rows follow the recorded stage, a flag
/// turning off is published before the schema changes, and rows of features no longer declared
/// stay.
pub fn feature_values_are_published(db: &mut dyn Database) {
    use ruin_core::features;
    assert!(features::read(db).unwrap().is_empty(), "no table yet: no rows");

    let p = plan_features(db, FLAGS, &[]);
    let shown: Vec<String> = p.feature_changes.iter().map(ToString::to_string).collect();
    assert_eq!(
        shown,
        ["+ billing (flag) = on", "+ continuity (flag) = off", "+ email_rename (lifecycle) = off"]
    );
    apply(db, &p).unwrap();
    let rows =
        db.query_rows("SELECT name, kind, value, updated_at FROM _ruin_features ORDER BY name").unwrap();
    let cells: Vec<Vec<String>> =
        rows.iter().map(|r| r.iter().take(3).map(|c| c.clone().unwrap_or_default()).collect()).collect();
    assert_eq!(
        cells,
        [["billing", "flag", "on"], ["continuity", "flag", "off"], ["email_rename", "lifecycle", "off"]]
    );
    let at = rows[0][3].clone().unwrap();
    assert!(at.len() == 20 && at.ends_with('Z') && at.as_bytes()[10] == b'T', "{at}");
    let p = plan_features(db, FLAGS, &[]);
    assert!(p.is_empty() && p.feature_changes.is_empty(), "{:?}", p.feature_changes);

    // A flag only the app reads: no DDL, one row; the others keep their updated_at.
    db.execute_script("UPDATE _ruin_features SET updated_at = '2000-01-01T00:00:00Z'").unwrap();
    let p = plan_features(db, FLAGS, &[("continuity", "on")]);
    assert!(p.is_empty(), "{}", p.logical.explain());
    assert_eq!(
        p.feature_changes.iter().map(ToString::to_string).collect::<Vec<_>>(),
        ["~ continuity (flag): off -> on"]
    );
    apply(db, &p).unwrap();
    assert_eq!(app_reads(db, "continuity").as_deref(), Some("on"));
    let untouched = db.query_scalar("SELECT updated_at FROM _ruin_features WHERE name = 'billing'").unwrap();
    assert_eq!(untouched.as_deref(), Some("2000-01-01T00:00:00Z"));
    let touched = db.query_scalar("SELECT updated_at FROM _ruin_features WHERE name = 'continuity'").unwrap();
    assert_ne!(touched.as_deref(), Some("2000-01-01T00:00:00Z"));

    // Flipped by hand: a saved plan goes stale, and the next plan puts it back.
    let saved = plan_features(db, FLAGS, &[("continuity", "on")]);
    db.execute_script("UPDATE _ruin_features SET value = 'off' WHERE name = 'continuity'").unwrap();
    assert!(
        saved.verify_against(&current_state(db).unwrap()).is_err(),
        "a flipped flag makes a saved plan stale"
    );
    let p = plan_features(db, FLAGS, &[("continuity", "on")]);
    assert_eq!(p.feature_changes.len(), 1);
    apply(db, &p).unwrap();
    assert_eq!(app_reads(db, "continuity").as_deref(), Some("on"));

    // A lifecycle row follows the stage, recorded in the same transaction.
    let expand = [("continuity", "on"), ("email_rename", "expand")];
    let p = plan_features(db, FLAGS, &expand);
    apply(db, &p).unwrap();
    assert_eq!(app_reads(db, "email_rename").as_deref(), Some("expand"));
    assert_eq!(read_feature_stages(db).unwrap().get("email_rename"), Some(&Stage::Expand));

    // A flag turning off is published before the schema changes run: a step failing after them
    // leaves it off (the table it gated is gone), while what is written after them is not.
    let failing = format!(
        "{FLAGS}\nstep \"fails\" {{\n  sql    = \"UPDATE t SET id = id\"\n  verify = sql(\"SELECT 1 = 0\")\n}}\n"
    );
    let p =
        plan_features(db, &failing, &[("continuity", "on"), ("email_rename", "migrate"), ("billing", "off")]);
    assert!(p.feature_changes.iter().any(|c| c.before_ddl()));
    assert!(apply(db, &p).is_err(), "the step's verify fails");
    assert_eq!(app_reads(db, "billing").as_deref(), Some("off"));
    assert_eq!(app_reads(db, "email_rename").as_deref(), Some("expand"));

    // No longer declared: the row stays as it was.
    let without = FLAGS.replace("feature \"continuity\" { default = false }\n", "");
    let p = plan_features(db, &without, &[("email_rename", "expand"), ("billing", "off")]);
    assert!(p.feature_changes.is_empty(), "{:?}", p.feature_changes);
    apply(db, &p).unwrap();
    assert_eq!(app_reads(db, "continuity").as_deref(), Some("on"));

    // So is a lifecycle feature moving back (its DDL removes what the newer stage's code uses);
    // the stage record itself moves only once the apply completes.
    let p = plan_features(db, &failing, &[("continuity", "on"), ("email_rename", "off"), ("billing", "off")]);
    let back: Vec<String> =
        p.feature_changes.iter().filter(|c| c.before_ddl()).map(ToString::to_string).collect();
    assert_eq!(back, ["~ email_rename (lifecycle): expand -> off"]);
    assert!(apply(db, &p).is_err(), "the step's verify fails");
    assert_eq!(app_reads(db, "email_rename").as_deref(), Some("off"));
    assert_eq!(read_feature_stages(db).unwrap().get("email_rename"), Some(&Stage::Expand));
}

fn step_record(db: &mut dyn Database, name: &str) -> Option<ruin_core::steps::StepRecord> {
    ruin_core::steps::read_records(db).unwrap().remove(name)
}

fn step_status(plan: &Plan, name: &str) -> ruin_core::steps::Status {
    plan.steps.iter().find(|s| s.name == name).unwrap_or_else(|| panic!("no step {name}")).status.clone()
}

/// A step runs once and is recorded; it never runs again, also not after its SQL changes (the
/// plan says so instead). A step whose SQL deletes rows is a destructive change.
pub fn steps_run_once(db: &mut dyn Database) {
    let bump = |sql: &str| load_str(&format!("{STEP_TABLE}\nstep \"bump\" {{\n  sql = \"{sql}\"\n}}\n"));
    apply_converged(db, &load_str(STEP_TABLE), &PlanOptions::default());
    db.execute_script("INSERT INTO t (id) VALUES (1), (2)").unwrap();

    let plan = apply_converged(db, &bump("UPDATE t SET n = n + 1"), &PlanOptions::default());
    assert!(matches!(plan.logical.nodes[0].op, LogicalOp::RunStep { .. }), "{}", plan.logical.explain());
    assert_eq!(db.query_scalar("SELECT sum(n) FROM t").unwrap().as_deref(), Some("2"));
    let rec = step_record(db, "bump").expect("recorded");
    assert_eq!((rec.status, rec.rows), (ruin_core::steps::RecordStatus::Done, 2));

    // Changed after it ran: not run again, and the plan says why.
    let changed = bump("UPDATE t SET n = n + 10");
    let plan = apply_converged(db, &changed, &PlanOptions::default());
    assert!(plan.is_empty(), "{}", plan.logical.explain());
    assert!(matches!(step_status(&plan, "bump"), ruin_core::steps::Status::Done { changed: true, .. }));
    assert_eq!(db.query_scalar("SELECT sum(n) FROM t").unwrap().as_deref(), Some("2"));

    // Deleting rows is data loss: deferred by --apply-non-destructive, gated otherwise.
    let purge =
        load_str(&format!("{STEP_TABLE}\nstep \"purge\" {{\n  sql = \"DELETE FROM t WHERE id = 2\"\n}}\n"));
    let current = current_state(db).unwrap();
    let p = ruin_core::plan(&current, &purge, db.dialect(), &PlanOptions::default()).unwrap();
    assert!(p.is_destructive(), "{}", p.logical.explain());
    let p = ruin_core::plan(&current, &purge, db.dialect(), &PlanOptions::non_destructive()).unwrap();
    assert!(p.is_empty() && p.deferred.len() == 1, "{}", p.logical.explain());
    assert_eq!(p.deferred[0].to_string(), "run step purge (deletes data: its SQL uses DELETE)");
}

/// A step with `before = [unique.x]` runs ahead of the plan's schema changes when the plan adds
/// that key to an existing table: the duplicates are cleared and the key added in one apply. On
/// a database where the table is new, it runs after them as usual.
pub fn steps_run_before_constraints(db: &mut dyn Database) {
    let table = |unique: &str| {
        format!(
            "table \"users\" {{\n  column \"id\" {{ type = int }}\n  column \"email\" {{ type = varchar(100) }}\n  \
             primary_key {{ columns = [column.id] }}\n{unique}}}\n"
        )
    };
    let with_key = format!(
        "{}\nstep \"dedupe_emails\" {{\n  sql = <<-SQL\n    UPDATE users SET email = NULL\n    WHERE id NOT IN \
         (SELECT keep FROM (SELECT min(id) AS keep FROM users GROUP BY email) k)\n  SQL\n  before = \
         [unique.users_email_key]\n}}\n",
        table("  unique \"users_email_key\" { columns = [column.email] }\n")
    );
    apply_converged(db, &load_str(&table("")), &PlanOptions::default());
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a@x'), (2, 'a@x'), (3, 'b@x')").unwrap();

    let desired = load_str(&with_key);
    let plan = apply_converged(db, &desired, &PlanOptions::default());
    let run = position(&plan, |op| matches!(op, LogicalOp::RunStep { before_ddl: true, .. }));
    let key = plan
        .logical
        .ops()
        .position(|op| op.table_name() == "users" && !matches!(op, LogicalOp::RunStep { .. }));
    assert!(key.is_some_and(|k| run < k), "{}", plan.logical.explain());
    assert_eq!(
        db.query_scalar("SELECT count(*) FROM users WHERE email IS NULL").unwrap().as_deref(),
        Some("1")
    );
    assert!(step_record(db, "dedupe_emails").is_some());
    assert!(db.execute_script("INSERT INTO users (id, email) VALUES (4, 'b@x')").is_err());

    // A new table has nothing to prepare: the step runs after it is created.
    db.execute_script("DROP TABLE users").unwrap();
    let key = db.dialect().quote_ident("key");
    db.execute_script(&format!(
        "DELETE FROM {} WHERE {key} = 'step:dedupe_emails'",
        ruin_core::state::META_TABLE
    ))
    .unwrap();
    let plan = apply_converged(db, &desired, &PlanOptions::default());
    let last = plan.logical.nodes.last().map(|n| &n.op);
    assert!(matches!(last, Some(LogicalOp::RunStep { before_ddl: false, .. })), "{}", plan.logical.explain());
}

/// Where the apply lock is released around a step that runs ahead of the schema changes
/// (SQLite), the schema is checked again once it is retaken, and a change made meanwhile refuses
/// the rest of the plan, naming it (#49). Another apply in that window is stood in for by the
/// step itself creating a table. Where the lock is held throughout (Postgres, MySQL), no other
/// apply can get in, and nothing is checked.
pub fn before_steps_recheck_the_schema(db: &mut dyn Database) {
    let table = |unique: &str| {
        format!(
            "table \"users\" {{\n  column \"id\" {{ type = int }}\n  column \"email\" {{ type = varchar(100) }}\n  \
             primary_key {{ columns = [column.id] }}\n{unique}}}\n"
        )
    };
    let with_key = |sql: &str| {
        format!(
            "{}\nstep \"dedupe_emails\" {{\n  sql = \"{sql}\"\n  before = [unique.users_email_key]\n}}\n",
            table("  unique \"users_email_key\" { columns = [column.email] }\n")
        )
    };
    apply_converged(db, &load_str(&table("")), &PlanOptions::default());
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a@x'), (2, 'a@x'), (3, 'b@x')").unwrap();

    let intrude = "UPDATE users SET email = NULL WHERE id = 2; CREATE TABLE intruder (id INT)";
    let result = plan_and_apply(db, &load_str(&with_key(intrude)));
    let released = db.dialect().apply_lock().is_some_and(|l| !l.whole_apply);
    if !released {
        result.unwrap();
        return;
    }
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("the schema changed while the apply lock was released for step dedupe_emails"),
        "{err}"
    );
    assert!(err.contains("tables.intruder added"), "{err}");
    // The step ran, but the key it prepares was not added: the step is reopened, so it runs again.
    assert_eq!(
        db.query_scalar("SELECT count(*) FROM users WHERE email IS NULL").unwrap().as_deref(),
        Some("1")
    );
    assert!(
        step_record(db, "dedupe_emails")
            .is_some_and(|r| r.status == ruin_core::steps::RecordStatus::Reopened)
    );
    // Without the key, a duplicate arrives meanwhile.
    db.execute_script("INSERT INTO users (id, email) VALUES (4, 'b@x')").unwrap();

    // Planned again against the database as it is now: the step runs again, then the key goes in.
    db.execute_script("DROP TABLE intruder").unwrap();
    let dedupe = "UPDATE users SET email = NULL WHERE id IN (2, 4)";
    let plan = apply_converged(db, &load_str(&with_key(dedupe)), &PlanOptions::default());
    assert!(
        plan.logical.ops().any(|op| matches!(op, LogicalOp::RunStep { before_ddl: true, .. })),
        "{}",
        plan.logical.explain()
    );
    assert_eq!(
        db.query_scalar("SELECT count(*) FROM users WHERE email IS NULL").unwrap().as_deref(),
        Some("2")
    );
    assert!(db.execute_script("INSERT INTO users (id, email) VALUES (5, 'b@x')").is_err());

    // A step that changes only rows passes the check.
    db.execute_script("DROP TABLE users").unwrap();
    let key = db.dialect().quote_ident("key");
    db.execute_script(&format!(
        "DELETE FROM {} WHERE {key} = 'step:dedupe_emails'",
        ruin_core::state::META_TABLE
    ))
    .unwrap();
    apply_converged(db, &load_str(&table("")), &PlanOptions::default());
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a@x'), (2, 'a@x')").unwrap();
    apply_converged(
        db,
        &load_str(&with_key("UPDATE users SET email = NULL WHERE id = 2")),
        &PlanOptions::default(),
    );
}

/// Plans `desired` against the database (with its rows and step records) and applies it.
fn plan_and_apply(db: &mut dyn Database, desired: &Schema) -> ruin_core::Result<Plan> {
    let current = current_state_for(db, desired)?;
    let plan = plan(&current, desired, db.dialect(), &PlanOptions::default())?;
    apply(db, &plan)?;
    Ok(plan)
}

/// The rest of `before`: a step waits while its key is switched off, runs again when the key it
/// prepared fails to go in, and runs just before the key, after a column the same plan adds for
/// it (SQLite, which adds both in one table rebuild, refuses instead).
pub fn before_steps_wait_and_retry(db: &mut dyn Database) {
    let schema = |key_on: bool, step_sql: &str| {
        format!(
            r#"
feature "uniq" {{ default = {key_on} }}
table "users" {{
  column "id" {{ type = int }}
  column "email" {{ type = varchar(100) }}
  primary_key {{ columns = [column.id] }}
  unique "users_email_key" {{
    columns = [column.email]
    enabled = feature.uniq
  }}
}}
step "dedupe" {{
  sql    = "{step_sql}"
  before = [unique.users_email_key]
}}
"#
        )
    };
    let load = |src: &str| ruin_hcl::parse_str(src).unwrap();
    let count = |db: &mut dyn Database, sql: &str| db.query_scalar(sql).unwrap().unwrap_or_default();
    db.execute_script("CREATE TABLE users (id INT PRIMARY KEY, email VARCHAR(100))").unwrap();
    db.execute_script("INSERT INTO users (id, email) VALUES (1, 'a'), (2, 'a'), (3, 'b'), (4, 'b')").unwrap();

    // The key is off: the step waits instead of running now.
    let half = "UPDATE users SET email = NULL WHERE id = 2";
    let plan = plan_and_apply(db, &load(&schema(false, half))).unwrap();
    assert!(matches!(step_status(&plan, "dedupe"), ruin_core::steps::Status::Waiting(_)), "{:?}", plan.steps);
    assert!(step_record(db, "dedupe").is_none());

    // The key goes on, but the step leaves a duplicate: the key fails, and the step is reopened
    // rather than done; the next plan says it runs again.
    assert!(plan_and_apply(db, &load(&schema(true, half))).is_err());
    let rec = step_record(db, "dedupe").expect("recorded");
    assert_eq!(rec.status, ruin_core::steps::RecordStatus::Reopened);
    db.execute_script("UPDATE users SET email = 'a' WHERE id = 2").unwrap();
    let full = "UPDATE users SET email = NULL WHERE id IN (2, 4)";
    let current = current_state_for(db, &load(&schema(true, full))).unwrap();
    let plan =
        ruin_core::plan(&current, &load(&schema(true, full)), db.dialect(), &PlanOptions::default()).unwrap();
    assert_eq!(step_status(&plan, "dedupe"), ruin_core::steps::Status::Rerun);
    let run = position(&plan, |op| matches!(op, LogicalOp::RunStep { rerun: true, .. }));
    assert!(
        plan.logical.nodes[run].hazards.iter().any(|h| h.to_string().contains("runs again")),
        "{}",
        plan.logical.explain()
    );
    apply(db, &plan).unwrap();
    assert_eq!(count(db, "SELECT count(*) FROM users WHERE email IS NULL"), "2");
    assert_eq!(step_record(db, "dedupe").map(|r| r.status), Some(ruin_core::steps::RecordStatus::Done));

    // A batched `set` step on a column the plan adds with its key: after the column, before the key.
    let lower = r#"
table "users" {
  column "id" { type = int }
  column "email" { type = varchar(100) }
  column "email_lower" { type = varchar(100) }
  primary_key { columns = [column.id] }
  unique "users_email_key" { columns = [column.email] }
  unique "users_email_lower_key" { columns = [column.email_lower] }
}
step "dedupe" {
  sql    = "UPDATE users SET email = NULL WHERE id IN (2, 4)"
  before = [unique.users_email_key]
}
step "fill_lower" {
  table  = table.users
  set    = { email_lower = sql("lower(email)") }
  before = [unique.users_email_lower_key]
}
"#;
    let result = plan_and_apply(db, &load(lower));
    if db.dialect().name() == "sqlite" {
        let err = result.unwrap_err().to_string();
        assert!(err.contains("users.email_lower does not exist yet"), "{err}");
        return;
    }
    let plan = result.unwrap();
    let added = position(
        &plan,
        |op| matches!(op, LogicalOp::AddColumn { column, .. } if column.name == "email_lower"),
    );
    let run = position(
        &plan,
        |op| matches!(op, LogicalOp::RunStep { step, before_ddl: true, .. } if step.name == "fill_lower"),
    );
    let key = position(
        &plan,
        |op| matches!(op, LogicalOp::AddUnique { unique, .. } if unique.name == "users_email_lower_key"),
    );
    assert!(added < run && run < key, "{}", plan.logical.explain());
    assert_eq!(count(db, "SELECT email_lower FROM users WHERE id = 3"), "b");
}

/// A step ahead of a constraint is reopened only when that constraint fails: a failure on
/// another change of the plan leaves it done (running `cents * 100` twice would not be
/// harmless). What the plan does that the constraint doesn't need goes after the step, in one
/// transaction with the constraint where the engine has transactional DDL, so it rolls back too.
/// A `sql` step mentioning a column the plan adds only later is pointed out.
pub fn before_steps_keep_the_plan_together(db: &mut dyn Database) {
    let load = |src: &str| ruin_hcl::parse_str(src).unwrap();
    let value = |db: &mut dyn Database, sql: &str| db.query_scalar(sql).unwrap().unwrap_or_default();
    db.execute_script("CREATE TABLE p (id INT PRIMARY KEY, cents INT, sku VARCHAR(20))").unwrap();
    db.execute_script("INSERT INTO p (id, cents, sku) VALUES (1, 5, 'x'), (2, 7, 'x')").unwrap();
    let schema = |extra: &str| {
        format!(
            r#"
table "p" {{
  column "id" {{ type = int }}
  column "cents" {{ type = int }}
  column "sku" {{ type = varchar(20) }}
  column "note" {{ type = varchar(20) }}
  primary_key {{ columns = [column.id] }}
  check "p_cents_min" {{ expr = "cents >= 100" }}
  unique "p_sku_key" {{ columns = [column.sku] }}
}}
table "other" {{
  column "id" {{ type = int }}
  primary_key {{ columns = [column.id] }}
}}
step "to_cents" {{
  sql    = "UPDATE p SET cents = cents * 100{extra}"
  before = [check.p_cents_min]
}}
"#
        )
    };
    let desired = load(&schema(""));
    let current = current_state_for(db, &desired).unwrap();
    let plan = ruin_core::plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    assert!(plan.notes.iter().any(|n| n.contains("commits in parts")), "{:?}", plan.notes);
    assert!(apply(db, &plan).is_err(), "the duplicate sku fails the key");
    assert_eq!(step_record(db, "to_cents").map(|r| r.status), Some(ruin_core::steps::RecordStatus::Done));
    assert_eq!(value(db, "SELECT cents FROM p WHERE id = 1"), "500");
    if db.dialect().capabilities().transactional_ddl {
        // `other` and `p.note` went after the step, with the key, and rolled back with it.
        assert!(!db.has_table("other").unwrap());
    }

    db.execute_script("UPDATE p SET sku = 'y' WHERE id = 2").unwrap();
    let plan = plan_and_apply(db, &desired).unwrap();
    assert!(
        !plan.logical.ops().any(|op| matches!(op, LogicalOp::RunStep { .. })),
        "{}",
        plan.logical.explain()
    );
    assert_eq!(value(db, "SELECT cents FROM p WHERE id = 1"), "500");

    // A step mentioning a column added after it is pointed out.
    let later = schema("")
        .replace("cents * 100", "cents")
        .replace("step \"to_cents\"", "step \"fill\"")
        .replace("column \"note\" {", "column \"label\" { type = varchar(20) }\n  column \"note\" {");
    let later = later
        .replace(
            "check \"p_cents_min\" { expr = \"cents >= 100\" }",
            "check \"p_label\" { expr = \"label IS NULL OR label <> ''\" }",
        )
        .replace("before = [check.p_cents_min]", "before = [check.p_label]")
        .replace("UPDATE p SET cents = cents", "UPDATE p SET label = 'a'");
    let desired = load(&later);
    let current = current_state_for(db, &desired).unwrap();
    let plan = ruin_core::plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    if db.dialect().name() == "sqlite" {
        assert!(plan.notes.iter().any(|n| n.contains("its SQL mentions p.label")), "{:?}", plan.notes);
    }
}

/// Which keys a before-step is reopened for: a unique index named as `index.x` (MySQL adds it
/// as a unique constraint), a composite unique key (SQLite names its columns, under a rebuild's
/// temporary table), and a foreign key (SQLite's commit check names it by its columns).
pub fn before_steps_name_every_kind_of_key(db: &mut dyn Database) {
    let load = |src: &str| ruin_hcl::parse_str(src).unwrap();
    let value = |db: &mut dyn Database, sql: &str| db.query_scalar(sql).unwrap().unwrap_or_default();
    let reopened = |db: &mut dyn Database, name: &str| {
        step_record(db, name).map(|r| r.status) == Some(ruin_core::steps::RecordStatus::Reopened)
    };
    db.execute_script("CREATE TABLE u (id INT PRIMARY KEY, email VARCHAR(50))").unwrap();
    db.execute_script("CREATE TABLE m (id INT PRIMARY KEY, a INT, b INT)").unwrap();
    db.execute_script("CREATE TABLE parent (id INT PRIMARY KEY)").unwrap();
    db.execute_script("CREATE TABLE child (id INT PRIMARY KEY, pid INT)").unwrap();
    db.execute_script("INSERT INTO u (id, email) VALUES (1, 'a'), (2, 'a')").unwrap();
    db.execute_script("INSERT INTO m (id, a, b) VALUES (1, 1, 1), (2, 1, 1), (3, 1, 1)").unwrap();
    db.execute_script("INSERT INTO parent (id) VALUES (1)").unwrap();
    db.execute_script("INSERT INTO child (id, pid) VALUES (1, 9), (2, 9)").unwrap();
    let tables = r#"
table "u" {
  column "id" { type = int }
  column "email" { type = varchar(50) }
  primary_key { columns = [column.id] }
}
table "m" {
  column "id" { type = int }
  column "a" { type = int }
  column "b" { type = int }
  primary_key { columns = [column.id] }
}
table "parent" {
  column "id" { type = int }
  primary_key { columns = [column.id] }
}
table "child" {
  column "id" { type = int }
  column "pid" { type = int }
  primary_key { columns = [column.id] }
}
"#;
    let with = |table: &str, key: &str, step: &str| {
        tables.replace(&format!("table \"{table}\" {{\n"), &format!("table \"{table}\" {{\n  {key}\n")) + step
    };

    // A unique index named as an index: the step runs ahead of it, and the index goes in.
    let index = with(
        "u",
        "index \"u_email_idx\" {\n    columns = [column.email]\n    unique  = true\n  }",
        "step \"dedupe_u\" {\n  sql    = \"UPDATE u SET email = NULL WHERE id = 2\"\n  before = [index.u_email_idx]\n}\n",
    );
    let plan = plan_and_apply(db, &load(&index)).unwrap();
    assert!(
        plan.logical.ops().any(|op| matches!(op, LogicalOp::RunStep { before_ddl: true, .. })),
        "{}",
        plan.logical.explain()
    );
    assert_eq!(value(db, "SELECT count(*) FROM u WHERE email IS NULL"), "1");

    // A composite key the step leaves one duplicate pair for: reopened.
    let composite = with(
        "m",
        "unique \"m_ab_key\" { columns = [column.a, column.b] }",
        "step \"dedupe_m\" {\n  sql    = \"UPDATE m SET b = NULL WHERE id = 2\"\n  before = [unique.m_ab_key]\n}\n",
    );
    assert!(plan_and_apply(db, &load(&composite)).is_err());
    assert!(reopened(db, "dedupe_m"), "{:?}", step_record(db, "dedupe_m"));

    // A foreign key the step leaves an orphan for: reopened.
    let fk = with(
        "child",
        "foreign_key \"child_pid_fk\" {\n    columns    = [column.pid]\n    references = [table.parent.column.id]\n  }",
        "step \"orphans\" {\n  sql    = \"UPDATE child SET pid = NULL WHERE id = 1\"\n  before = [foreign_key.child_pid_fk]\n}\n",
    );
    assert!(plan_and_apply(db, &load(&fk)).is_err());
    assert!(reopened(db, "orphans"), "{:?}", step_record(db, "orphans"));

    // With a verify, the step says itself whether its work holds: here it does, so a failing
    // key leaves it done (the orphan is another row's).
    db.execute_script("UPDATE child SET pid = 9 WHERE id = 1").unwrap();
    let verified = fk.replace(
        "step \"orphans\" {",
        "step \"orphans_checked\" {\n  verify = \"SELECT count(*) = 0 FROM child WHERE id = 1 AND pid IS NOT NULL\"",
    );
    let desired = load(&verified);
    assert!(plan_and_apply(db, &desired).is_err());
    assert_eq!(
        step_record(db, "orphans_checked").map(|r| r.status),
        Some(ruin_core::steps::RecordStatus::Done)
    );
}

const STEP_LIFECYCLE: &str = r#"
feature "owners" { lifecycle = true }

table "accounts" {
  column "id" {
    type = int
  }
  column "owner_id" {
    type = int
    from {
      feature = owners.expand
    }
  }
  primary_key { columns = [column.id] }
}

step "fill_owners" {
  feature = owners.expand
  table   = table.accounts
  set     = { owner_id = sql("id * 10") }
  where   = sql("owner_id IS NULL")
}
"#;

/// A step attached to a lifecycle stage waits until the feature gets there, then runs after that
/// move's schema changes (here: the column it fills is added by the same apply).
pub fn steps_run_at_their_stage(db: &mut dyn Database) -> String {
    let (plan, _) = apply_stage(db, STEP_LIFECYCLE, "owners", Stage::Off).unwrap();
    assert!(
        matches!(step_status(&plan, "fill_owners"), ruin_core::steps::Status::Waiting(_)),
        "{:?}",
        plan.steps
    );
    db.execute_script("INSERT INTO accounts (id) VALUES (1), (2), (3)").unwrap();

    let (expand, report) = apply_stage(db, STEP_LIFECYCLE, "owners", Stage::Expand).unwrap();
    let ops: Vec<&LogicalOp> = expand.logical.ops().collect();
    let add =
        ops.iter().position(|op| matches!(op, LogicalOp::AddColumn { .. } | LogicalOp::RebuildTable { .. }));
    let run = ops.iter().position(|op| matches!(op, LogicalOp::RunStep { .. }));
    assert!(add.is_some() && add < run, "{}", expand.logical.explain());
    assert_eq!(report.steps.len(), 1);
    assert_eq!(report.steps[0].rows, 3);
    assert_eq!(db.query_scalar("SELECT sum(owner_id) FROM accounts").unwrap().as_deref(), Some("60"));

    // Done: moving on doesn't run it again.
    let (plan, _) = apply_stage(db, STEP_LIFECYCLE, "owners", Stage::Migrate).unwrap();
    assert!(
        !plan.logical.ops().any(|op| matches!(op, LogicalOp::RunStep { .. })),
        "{}",
        plan.logical.explain()
    );
    format!("{}\n\n{}", explain(&expand, db), expand.physical.to_sql())
}

const STEP_GATE: &str = r#"
feature "receipts_v2" { lifecycle = true }

table "receipts" {
  column "id" {
    type = int
  }
  column "version" {
    type = int
    null = false
  }
  primary_key { columns = [column.id] }
}

step "receipts_reissued" {
  feature     = receipts_v2.migrate
  verify      = sql("SELECT NOT EXISTS (SELECT 1 FROM receipts WHERE version = 1)")
  description = "Run `tessera-api reissue-receipts` first"
}
"#;

/// A verify-only step is a gate: its feature cannot leave the step's stage until the verify
/// holds (the application does the transform), and it is recorded done once it does. A step
/// with SQL attached to a stage blocks leaving it until it has run.
pub fn step_verify_gates_leaving_its_stage(db: &mut dyn Database) -> String {
    let gate = |db: &mut dyn Database, stage| apply_stage(db, STEP_GATE, "receipts_v2", stage);
    gate(db, Stage::Off).unwrap();
    db.execute_script("INSERT INTO receipts (id, version) VALUES (1, 1), (2, 2)").unwrap();
    gate(db, Stage::Expand).unwrap();
    let (plan, _) = gate(db, Stage::Migrate).unwrap();
    assert_eq!(step_status(&plan, "receipts_reissued"), ruin_core::steps::Status::AwaitingGate);

    let (plan, _) = plan_stage(db, STEP_GATE, "receipts_v2", Stage::Contract).unwrap();
    let snapshot = format!("{}\n\n{}", explain(&plan, db), plan.physical.to_sql());
    let err = gate(db, Stage::Contract).unwrap_err().to_string();
    assert!(
        err.contains("step receipts_reissued: verify does not hold, so receipts_v2 cannot leave migrate"),
        "{err}"
    );
    assert!(err.contains("reissue-receipts"), "the description says what to do: {err}");
    assert_eq!(read_feature_stages(db).unwrap().get("receipts_v2"), Some(&Stage::Migrate));
    assert!(step_record(db, "receipts_reissued").is_none());

    // The application reissues; now the feature may move on, and the step is done.
    db.execute_script("UPDATE receipts SET version = 2").unwrap();
    gate(db, Stage::Contract).unwrap();
    let rec = step_record(db, "receipts_reissued").expect("recorded once it held");
    assert_eq!(rec.status, ruin_core::steps::RecordStatus::Done);

    // A step with SQL added while at a stage must run there before the feature leaves it.
    let late = STEP_GATE.replace(
        "step \"receipts_reissued\"",
        "step \"stamp\" {\n  feature = receipts_v2.contract\n  sql     = \"UPDATE receipts SET version = 3\"\n}\n\nstep \"receipts_reissued\"",
    );
    let (plan, _) = apply_stage(db, &late, "receipts_v2", Stage::Contract).unwrap();
    assert_eq!(plan.logical.nodes.len(), 1, "{}", plan.logical.explain());
    assert_eq!(db.query_scalar("SELECT min(version) FROM receipts").unwrap().as_deref(), Some("3"));
    snapshot
}

const STEP_HELD_BACK: &str = r#"
feature "f" { lifecycle = true }

table "t" {
  column "id" {
    type = int
  }
  column "old" {
    type  = text
    until = f
  }
  column "n" {
    type    = int
    null    = false
    default = 0
  }
  primary_key { columns = [column.id] }
}

step "at_contract" {
  feature = f.contract
  sql     = "UPDATE t SET n = n + 1"
}

step "then" {
  after = [step.at_contract]
  sql   = "UPDATE t SET n = n + 10"
}

step "unrelated" {
  sql = "UPDATE t SET n = n + 100"
}
"#;

/// When `--apply-non-destructive` holds a feature back at migrate (its contract drops deferred),
/// steps attached to contract, and steps after them, are deferred with it; other steps run. The
/// next apply that completes the move runs them.
pub fn steps_wait_for_a_held_back_contract(db: &mut dyn Database) {
    // `unrelated` is declared later, so it runs alongside the held-back move.
    let base = STEP_HELD_BACK.split("step \"unrelated\"").next().unwrap();
    apply_stage(db, base, "f", Stage::Off).unwrap();
    db.execute_script("INSERT INTO t (id) VALUES (1)").unwrap();
    apply_stage(db, base, "f", Stage::Expand).unwrap();
    apply_stage(db, base, "f", Stage::Migrate).unwrap();
    db.execute_script("UPDATE t SET n = 0").unwrap();

    let (plan, _) = plan_stage_with(db, STEP_HELD_BACK, "f", Stage::Contract, true).unwrap();
    assert_eq!(plan.held_back, ["f"]);
    let deferred: Vec<String> = plan.deferred.iter().map(ToString::to_string).collect();
    assert!(
        deferred.contains(
            &"run step at_contract (f's move to contract is held back with its deferred drops; it stays at \
              migrate)"
                .to_string()
        ),
        "{deferred:?}"
    );
    assert!(
        deferred.contains(&"run step then (runs after step at_contract, which is deferred)".to_string()),
        "{deferred:?}"
    );
    let runs: Vec<&str> = plan
        .logical
        .ops()
        .filter_map(|op| match op {
            LogicalOp::RunStep { step, .. } => Some(step.name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(runs, ["unrelated"], "{}", plan.logical.explain());
    apply(db, &plan).unwrap();
    assert_eq!(db.query_scalar("SELECT n FROM t").unwrap().as_deref(), Some("100"));
    assert_eq!(read_feature_stages(db).unwrap().get("f"), Some(&Stage::Migrate));
    assert!(step_record(db, "at_contract").is_none() && step_record(db, "then").is_none());

    // Approving the drops completes the move, and the held-back steps run with it.
    apply_stage(db, STEP_HELD_BACK, "f", Stage::Contract).unwrap();
    assert_eq!(db.query_scalar("SELECT n FROM t").unwrap().as_deref(), Some("111"));
}

const STEP_RESUME: &str = r#"
table "items" {
  column "id" {
    type = int
  }
  column "n" {
    type    = int
    null    = false
    default = 0
  }
  column "score" {
    type = int
  }
  primary_key { columns = [column.id] }
  check "score_not_negative" { expr = sql("score >= 0") }
}

table "src" {
  column "id" {
    type = int
  }
  column "v" {
    type = int
  }
  primary_key { columns = [column.id] }
}

step "rescore" {
  table      = table.items
  set        = { n = sql("n + 1"), score = sql("(SELECT v FROM src WHERE src.id = items.id)") }
  batch_size = 50
  verify     = sql("SELECT count(*) = 0 FROM items WHERE score IS NULL")
}
"#;

/// A batched step commits each batch with its progress: interrupted (here by a row that fails a
/// check), the next apply resumes after the last committed batch instead of starting over.
pub fn batched_step_resumes(db: &mut dyn Database) {
    let tables = STEP_RESUME.split("step \"rescore\"").next().unwrap();
    apply_converged(db, &load_str(tables), &PlanOptions::default());
    let rows = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 250) SELECT i";
    db.execute_script(&format!("INSERT INTO items (id) {rows} FROM n")).unwrap();
    db.execute_script(&format!("INSERT INTO src (id, v) {rows}, i FROM n")).unwrap();
    db.execute_script("UPDATE src SET v = -1 WHERE id = 120").unwrap();

    let desired = load_str(STEP_RESUME);
    let current = current_state(db).unwrap();
    let first = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    let err = apply(db, &first).unwrap_err().to_string();
    assert!(err.contains("step rescore failed in batch 3"), "{err}");
    let rec = step_record(db, "rescore").expect("progress recorded");
    assert_eq!(rec.status, ruin_core::steps::RecordStatus::Running);
    assert_eq!((rec.batches, rec.rows, rec.last_key.clone()), (2, 100, Some(vec!["100".to_string()])));
    assert_eq!(db.query_scalar("SELECT count(*) FROM items WHERE n = 1").unwrap().as_deref(), Some("100"));

    // Fixed; the next plan resumes.
    db.execute_script("UPDATE src SET v = 5 WHERE id = 120").unwrap();
    let current = current_state(db).unwrap();
    let again = plan(&current, &desired, db.dialect(), &PlanOptions::default()).unwrap();
    assert!(
        again.logical.explain().contains("resumes after batch 2 (100 rows"),
        "{}",
        again.logical.explain()
    );
    let report = apply(db, &again).unwrap();
    assert_eq!(report.steps[0].resumed_after, Some(2));
    assert_eq!((report.steps[0].batches, report.steps[0].rows), (5, 250));
    // Every row was updated exactly once.
    assert_eq!(db.query_scalar("SELECT count(*) FROM items WHERE n = 1").unwrap().as_deref(), Some("250"));
    let rec = step_record(db, "rescore").unwrap();
    assert_eq!((rec.status, rec.last_key), (ruin_core::steps::RecordStatus::Done, None));
    let after = current_state(db).unwrap();
    assert!(plan(&after, &desired, db.dialect(), &PlanOptions::default()).unwrap().is_empty());
}

pub(crate) static NEXT_ROLE_SET: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Drops roles left by an earlier run (or this one): on Postgres, their privileges here first.
fn drop_roles(db: &mut dyn Database, names: &[&str]) {
    let existing: Vec<String> = db.read_roles(&[]).unwrap().roles.into_iter().map(|r| r.name).collect();
    for name in names.iter().filter(|n| existing.iter().any(|e| e == *n)) {
        let sql = match db.dialect().name() {
            "postgres" => format!("DROP OWNED BY \"{name}\"; DROP ROLE \"{name}\""),
            _ => format!("DROP USER '{name}'@'%'"),
        };
        db.execute_script(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

const ROLES_BASE: &str = r#"
table "calls" {
  column "id" { type = int }
  column "ms" { type = int }
  primary_key { columns = [column.id] }
}
table "receipts" {
  column "id" { type = int }
  primary_key { columns = [column.id] }
}
view "slow_calls" {
  sql = "SELECT id FROM calls WHERE ms > 1000"
}
"#;

fn role_block(name: &str, login: bool, grants: &[(&str, &str)]) -> String {
    let mut src = format!("role \"{name}\" {{\n  login = {login}\n}}\n");
    for (privileges, on) in grants {
        src.push_str(&format!(
            "grant {{\n  role       = role.{name}\n  privileges = [{privileges}]\n  on         = [{on}]\n}}\n"
        ));
    }
    src
}

/// A database with roles in every state, and schema files that change all of them: for the
/// dialects' lowering snapshots (no database needed). Returns (current, desired).
///
/// The database has `status` (managed, no login; `select` on calls, `insert` on receipts),
/// `legacy` (managed, no longer declared: dropped), `shared` (managed, no longer declared, used in
/// another database: released), `adoptme` (made by hand, now declared) and `hand` (made by hand,
/// not declared: left alone). The files rename `calls` to `api_calls`, change the view, let
/// `status` log in, add `reporting`, and grant `adoptme` what it has plus nothing else.
pub fn roles_lowering_case() -> (Schema, Schema) {
    use ruin_core::{Grant, Role};
    let mut current = load_str(ROLES_BASE);
    let managed = |name: &str, login: bool| Role { managed: true, ..Role::new(name, login) };
    for role in [
        managed("status", false),
        managed("legacy", false),
        Role { held_by: vec!["has privileges in database billing".into()], ..managed("shared", false) },
        Role::new("adoptme", true),
        Role::new("hand", true),
    ] {
        current.roles.insert(role.name.clone(), role);
    }
    for (role, object, privilege) in [
        ("status", "calls", "select"),
        ("status", "receipts", "insert"),
        ("status", "slow_calls", "select"),
        ("legacy", "calls", "select"),
        ("shared", "receipts", "select"),
        ("adoptme", "receipts", "select"),
        ("adoptme", "receipts", "delete"),
        ("hand", "receipts", "select"),
    ] {
        current.grants.insert(Grant {
            role: role.into(),
            object: object.into(),
            privilege: privilege.into(),
        });
    }
    let desired = load_str(&format!(
        "{}{}{}{}",
        ROLES_BASE
            .replace("table \"calls\" {", "table \"api_calls\" {\n  renamed_from = [\"calls\"]")
            .replace("SELECT id FROM calls WHERE ms > 1000", "SELECT id, ms FROM api_calls WHERE ms > 2000"),
        role_block("status", true, &[("\"select\"", "table.api_calls, view.slow_calls, table.receipts")]),
        role_block("reporting", true, &[("\"select\"", "table.api_calls")]),
        role_block("adoptme", false, &[("\"select\"", "table.receipts")]),
    ));
    (current, desired)
}

/// Roles and privileges: created, granted, revoked, granted again on a recreated view, kept
/// across a table rename, adopted, released and dropped, with roles ruin does not manage left
/// alone. Engines without roles leave the blocks out with a note.
pub fn roles_and_grants(db: &mut dyn Database) {
    let tag =
        format!("{}_{}", std::process::id(), NEXT_ROLE_SET.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
    let [status, adopted, shared, hand] =
        ["status", "adopted", "shared", "hand"].map(|r| format!("ruin_{r}_{tag}"));
    let ops = |plan: &Plan| -> Vec<String> { plan.logical.ops().map(LogicalOp::headline).collect() };
    let has = |s: &Schema, role: &str, object: &str, privilege: &str| {
        s.grants.contains(&ruin_core::Grant {
            role: role.into(),
            object: object.into(),
            privilege: privilege.into(),
        })
    };

    if !db.dialect().capabilities().roles {
        let desired =
            load_str(&format!("{ROLES_BASE}{}", role_block(&status, true, &[("\"select\"", "table.calls")])));
        let plan = apply_converged(db, &desired, &PlanOptions::default());
        assert_eq!(ops(&plan), ["create table calls", "create table receipts", "create view slow_calls"]);
        assert_eq!(plan.notes, ["role and grant blocks are left out: sqlite has no roles or privileges"]);
        return;
    }
    drop_roles(db, &[&status, &adopted, &shared, &hand]);

    // A role nobody declares, with a privilege here: never touched.
    apply_converged(db, &load_str(ROLES_BASE), &PlanOptions::default());
    let by_hand = [
        db.dialect().create_role(&ruin_core::Role::new(hand.clone(), false)),
        db.dialect().grant(&hand, "receipts", &["select".into()]),
    ];
    for sql in &by_hand {
        db.execute_script(sql).unwrap();
    }

    let status_v1 = role_block(
        &status,
        true,
        &[("\"select\"", "table.calls, view.slow_calls"), ("\"select\", \"insert\"", "table.receipts")],
    );
    let plan = apply_converged(db, &load_str(&format!("{ROLES_BASE}{status_v1}")), &PlanOptions::default());
    assert_eq!(
        ops(&plan),
        [
            format!("create role {status}"),
            format!("grant select on calls to {status}"),
            format!("grant select, insert on receipts to {status}"),
            format!("grant select on slow_calls to {status}"),
        ]
    );
    let current = current_state(db).unwrap();
    assert!(current.roles[&status].managed && current.roles[&status].login);
    assert!(!current.roles[&hand].managed);
    assert!(has(&current, &hand, "receipts", "select"), "hand-made privilege lost");

    // A privilege taken away: revoked, not destructive, with its hazard.
    let status_v2 =
        role_block(&status, true, &[("\"select\"", "table.calls, view.slow_calls, table.receipts")]);
    let plan = apply_converged(db, &load_str(&format!("{ROLES_BASE}{status_v2}")), &PlanOptions::default());
    assert_eq!(ops(&plan), [format!("revoke insert on receipts from {status}")]);
    assert!(!plan.is_destructive());
    assert!(plan.hazards().iter().any(|h| matches!(h, ruin_core::Hazard::RevokesAccess(_))));

    // The view recreated and the table renamed: the privileges follow (granted again where the
    // engine drops them with the view, moved where they stay on the old name).
    let base = ROLES_BASE
        .replace("table \"calls\" {", "table \"api_calls\" {\n  renamed_from = [\"calls\"]")
        .replace("SELECT id FROM calls WHERE ms > 1000", "SELECT id, ms FROM api_calls WHERE ms > 2000");
    let status_v3 =
        role_block(&status, true, &[("\"select\"", "table.api_calls, view.slow_calls, table.receipts")]);
    let plan = apply_converged(db, &load_str(&format!("{base}{status_v3}")), &PlanOptions::default());
    let privileges: Vec<String> =
        ops(&plan).into_iter().filter(|o| o.starts_with("grant") || o.starts_with("revoke")).collect();
    if db.dialect().capabilities().grants_follow_objects {
        assert_eq!(privileges, [format!("grant select on slow_calls to {status}")]);
    } else {
        assert_eq!(
            privileges,
            [
                format!("revoke select on calls from {status}"),
                format!("grant select on api_calls to {status}")
            ]
        );
    }

    // Roles made by hand, then declared: adopted (and their privileges here managed from then on).
    let made = [
        db.dialect().create_role(&ruin_core::Role::new(adopted.clone(), true)),
        db.dialect().create_role(&ruin_core::Role::new(shared.clone(), false)),
        db.dialect().grant(&adopted, "receipts", &["select".into(), "delete".into()]),
    ];
    for sql in &made {
        db.execute_script(sql).unwrap();
    }
    let adopted_v1 = role_block(&adopted, false, &[("\"select\"", "table.receipts")]);
    let shared_v1 = role_block(&shared, false, &[("\"select\"", "table.receipts")]);
    let plan = apply_converged(
        db,
        &load_str(&format!("{base}{status_v3}{adopted_v1}{shared_v1}")),
        &PlanOptions::default(),
    );
    assert_eq!(
        ops(&plan),
        [
            format!("adopt role {adopted}"),
            format!("adopt role {shared}"),
            format!("revoke delete on receipts from {adopted}"),
            format!("grant select on receipts to {shared}"),
        ]
    );
    assert!(!current_state(db).unwrap().roles[&adopted].login);
    let mut recorded = ruin_core::roles::recorded(db).unwrap();
    recorded.sort();
    let mut expected = vec![status.clone(), adopted.clone(), shared.clone()];
    expected.sort();
    assert_eq!(recorded, expected);

    // Something outside the plan uses `shared`: no longer declared, it is released, not dropped.
    let elsewhere = match db.dialect().name() {
        "postgres" => {
            let here = db.query_scalar("SELECT current_database()").unwrap().unwrap();
            format!("GRANT CONNECT ON DATABASE \"{here}\" TO \"{shared}\"")
        }
        _ => {
            let here = db.query_scalar("SELECT DATABASE()").unwrap().unwrap();
            format!("GRANT SELECT ON `{here}`.* TO '{shared}'@'%'")
        }
    };
    db.execute_script(&elsewhere).unwrap();
    let plan =
        apply_converged(db, &load_str(&format!("{base}{status_v3}{adopted_v1}")), &PlanOptions::default());
    assert_eq!(
        ops(&plan),
        [format!("revoke select on receipts from {shared}"), format!("release role {shared}")]
    );
    assert!(!plan.is_destructive(), "{}", plan.logical.explain());
    let current = current_state(db).unwrap();
    assert!(current.roles.contains_key(&shared) && !current.roles[&shared].managed);

    // A declared role ruin must not take over: the one it connects as.
    let me = db.query_scalar("SELECT current_user").unwrap().unwrap();
    let me = me.split('@').next().unwrap().to_string();
    let mine = load_str(&format!("{ROLES_BASE}{}", role_block(&me, true, &[])));
    let current = current_state_for(db, &mine).unwrap();
    let err =
        ruin_core::plan(&current, &mine, db.dialect(), &PlanOptions::default()).unwrap_err().to_string();
    assert!(err.contains("ruin manages only roles for applications"), "{err}");

    // `status` and `adopted` no longer declared: held back by a non-destructive plan (privileges
    // and all), dropped by a full one after their privileges here are revoked.
    let last = load_str(&base);
    let current = current_state_for(db, &last).unwrap();
    let held = ruin_core::plan(&current, &last, db.dialect(), &PlanOptions::non_destructive()).unwrap();
    let deferred: Vec<String> = held.deferred.iter().map(ToString::to_string).collect();
    assert_eq!(deferred, [format!("drop role {adopted}"), format!("drop role {status}")]);
    assert!(held.is_empty(), "{}", held.logical.explain());
    let plan = apply_converged(db, &last, &PlanOptions::default());
    assert!(plan.is_destructive());
    assert_eq!(
        ops(&plan),
        [
            format!("revoke select on receipts from {adopted}"),
            format!("revoke select on api_calls from {status}"),
            format!("revoke select on receipts from {status}"),
            format!("revoke select on slow_calls from {status}"),
            format!("drop role {adopted}"),
            format!("drop role {status}"),
        ]
    );
    let current = current_state(db).unwrap();
    assert!(!current.roles.contains_key(&status) && !current.roles.contains_key(&adopted));
    assert!(has(&current, &hand, "receipts", "select"), "hand-made privilege lost");
    assert!(ruin_core::roles::recorded(db).unwrap().is_empty());

    drop_roles(db, &[&status, &adopted, &shared, &hand]);
}

/// Generates the shared test suite for a dialect. `$db` must evaluate to a fresh, empty
/// `Box<dyn Database>` each time; any attributes (e.g. `#[ignore = "..."]`) apply to every
/// database-backed test.
///
/// ```ignore
/// ruin_testkit::fixture_tests!(fresh_db());
/// ```
#[macro_export]
macro_rules! fixture_tests {
    ($db:expr $(, #[$attr:meta])* $(,)?) => {
        $crate::fixture_tests!(@each $db, [$(#[$attr])*],
            add_column_in_place,
            check_constraints,
            check_replace_expression,
            check_widen_in_list,
            column_group,
            create_from_empty,
            data_escaping,
            data_link_prune,
            data_steps,
            data_upsert,
            drop_foreign_key,
            drop_foreign_key_cycle,
            drop_tables_in_fk_order,
            enum_check_names,
            enum_to_other_enum,
            enum_value_removed,
            enum_value_renamed,
            enums_add_values,
            expression_default,
            foreign_key_cycle,
            generated_columns,
            generated_columns_turn_plain,
            generated_unique_precheck,
            identity_on_existing_rows,
            index_expression_rename,
            index_on_dependent_table,
            key_change_drops_child,
            key_change_with_foreign_keys,
            literal_defaults,
            long_enum_name_value_removed,
            narrow_types,
            precheck_violations,
            primary_key_column_leaves,
            rebuild_preserves_rows,
            rename_column_with_rebuild,
            rename_foreign_key,
            rename_table_and_column,
            rename_table_with_rebuild,
            rich_indexes,
            self_foreign_key_swap,
            table_merge,
            table_rebuild,
            table_rebuild_swap,
            table_replaces,
            table_split,
            tables_named_like_internals,
            type_and_default_change,
            unique_constraints,
            views,
            widen_types,
        );

        #[test]
        $(#[$attr])*
        fn non_destructive_plan_defers_drops() {
            let mut db = $db;
            ::insta::assert_snapshot!(
                "non_destructive_plan_defers_drops",
                $crate::non_destructive_defers_drops(&mut *db)
            );
        }

        #[test]
        $(#[$attr])*
        fn column_split_lifecycle() {
            let mut db = $db;
            ::insta::assert_snapshot!("column_split_lifecycle", $crate::column_split_lifecycle(&mut *db));
        }

        #[test]
        $(#[$attr])*
        fn column_merge_lifecycle() {
            let mut db = $db;
            ::insta::assert_snapshot!("column_merge_lifecycle", $crate::column_merge_lifecycle(&mut *db));
        }

        #[test]
        $(#[$attr])*
        fn group_insert_rules() {
            let mut db = $db;
            $crate::group_insert_rules(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn group_lossy_round_trip() {
            let mut db = $db;
            $crate::group_lossy_round_trip(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn group_lookups() {
            let mut db = $db;
            $crate::group_lookups(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn group_using_collision_is_refused() {
            let mut db = $db;
            $crate::group_using_collision_is_refused(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn group_tighten_fills_after_the_backfill() {
            let mut db = $db;
            $crate::group_tighten_fills_after_the_backfill(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn group_follows_other_columns_using_reads() {
            let mut db = $db;
            $crate::group_follows_other_columns_using_reads(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn group_unique_keys_are_checked() {
            let mut db = $db;
            $crate::group_unique_keys_are_checked(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn unique_precheck_reports_only_real_duplicates() {
            let mut db = $db;
            $crate::unique_precheck_reports_only_real_duplicates(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn single_column_sync_names_are_unchanged() {
            let mut db = $db;
            $crate::single_column_sync_names_are_unchanged(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn stale_plan_is_rejected() {
            let mut db = $db;
            $crate::stale_plan_is_rejected(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn generated_columns_round_trip() {
            let mut db = $db;
            $crate::generated_columns_round_trip(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn generated_columns_reading_generated() {
            let mut db = $db;
            $crate::generated_columns_reading_generated(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn generated_columns_turning_plain() {
            let mut db = $db;
            $crate::generated_columns_turning_plain(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn replaces_from_generated_is_refused() {
            let mut db = $db;
            $crate::replaces_from_generated_is_refused(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn generated_columns_are_validated() {
            let mut db = $db;
            $crate::generated_columns_are_validated(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn divergence_tells_behind_from_ahead() {
            let mut db = $db;
            $crate::divergence_tells_behind_from_ahead(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn ignored_tables_are_left_alone() {
            let mut db = $db;
            $crate::ignored_tables_are_left_alone(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn prechecks_follow_renames() {
            let mut db = $db;
            $crate::prechecks_follow_renames(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn prechecks_defer_what_the_plan_fills() {
            let mut db = $db;
            $crate::prechecks_defer_what_the_plan_fills(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn prechecks_find_removed_enum_values() {
            let mut db = $db;
            $crate::prechecks_find_removed_enum_values(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn drift_is_detected() {
            let mut db = $db;
            $crate::drift_is_detected(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn lifecycle_rename() {
            let mut db = $db;
            ::insta::assert_snapshot!("lifecycle_rename", $crate::lifecycle_rename(&mut *db));
        }

        #[test]
        $(#[$attr])*
        fn contract_verification_blocks_unfilled_rows() {
            let mut db = $db;
            $crate::contract_verification_blocks_unfilled_rows(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn backfill_runs_in_batches() {
            let mut db = $db;
            $crate::backfill_runs_in_batches(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn backfill_walks_by_key() {
            let mut db = $db;
            $crate::backfill_walks_by_key(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn backfill_walks_typed_keys() {
            let mut db = $db;
            $crate::backfill_walks_typed_keys(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn backfill_walks_any_key() {
            let mut db = $db;
            $crate::backfill_walks_any_key(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn backfill_undone_by_a_trigger_fails() {
            let mut db = $db;
            $crate::backfill_undone_by_a_trigger_fails(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn sync_keeps_both_columns_current() {
            let mut db = $db;
            ::insta::assert_snapshot!("sync_keeps_both_columns_current", $crate::sync_keeps_both_columns_current(&mut *db));
        }

        #[test]
        $(#[$attr])*
        fn table_rename_keeps_sync_triggers() {
            let mut db = $db;
            $crate::table_rename_keeps_sync_triggers(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn long_table_names_keep_their_syncs_apart() {
            let mut db = $db;
            $crate::long_table_names_keep_their_syncs_apart(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn long_table_rename_keeps_sync_triggers() {
            let mut db = $db;
            $crate::long_table_rename_keeps_sync_triggers(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn renamed_table_name_reused_mid_sync() {
            let mut db = $db;
            $crate::renamed_table_name_reused_mid_sync(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn long_renamed_table_name_reused_mid_sync() {
            let mut db = $db;
            $crate::long_renamed_table_name_reused_mid_sync(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn shadowed_lookup_names_survive_upgrade_and_rename() {
            let mut db = $db;
            $crate::shadowed_lookup_names_survive_upgrade_and_rename(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn legacy_sync_names_are_kept() {
            let mut db = $db;
            $crate::legacy_sync_names_are_kept(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn forward_sync_never_writes_back() {
            let mut db = $db;
            $crate::forward_sync_never_writes_back(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn recipe_rename() {
            let mut db = $db;
            ::insta::assert_snapshot!("recipe_rename", $crate::recipe_rename(&mut *db));
        }

        #[test]
        $(#[$attr])*
        fn recipe_tighten() {
            let mut db = $db;
            ::insta::assert_snapshot!("recipe_tighten", $crate::recipe_tighten(&mut *db));
        }

        #[test]
        $(#[$attr])*
        fn enum_rename_lifecycle() {
            let mut db = $db;
            ::insta::assert_snapshot!("enum_rename_lifecycle", $crate::enum_rename_lifecycle(&mut *db));
        }

        #[test]
        $(#[$attr])*
        fn forced_back_from_contract() {
            let mut db = $db;
            $crate::forced_back_from_contract(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_split_forced_back_from_contract() {
            let mut db = $db;
            $crate::table_split_forced_back_from_contract(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn enum_rename_forced_back_from_contract() {
            let mut db = $db;
            $crate::enum_rename_forced_back_from_contract(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn enum_rename_rolls_back() {
            let mut db = $db;
            $crate::enum_rename_rolls_back(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_split_lifecycle() {
            let mut db = $db;
            ::insta::assert_snapshot!("table_split_lifecycle", $crate::table_split_lifecycle(&mut *db));
        }

        #[test]
        $(#[$attr])*
        fn table_rebuild_lifecycle() {
            let mut db = $db;
            ::insta::assert_snapshot!("table_rebuild_lifecycle", $crate::table_rebuild_lifecycle(&mut *db));
        }

        #[test]
        $(#[$attr])*
        fn table_rebuild_copy_resumes() {
            let mut db = $db;
            $crate::table_rebuild_copy_resumes(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rebuild_keeps_privileges() {
            let mut db = $db;
            $crate::table_rebuild_keeps_privileges(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rebuild_as_app_role() {
            let mut db = $db;
            $crate::table_rebuild_as_app_role(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rebuild_long_names() {
            let mut db = $db;
            $crate::table_rebuild_long_names(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rebuild_checks_nulls() {
            let mut db = $db;
            $crate::table_rebuild_checks_nulls(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rebuild_refuses_unmanaged_dependents() {
            let mut db = $db;
            $crate::table_rebuild_refuses_unmanaged_dependents(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rebuild_resists_search_path_attacks() {
            let mut db = $db;
            $crate::table_rebuild_resists_search_path_attacks(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rebuild_types_without_ordering() {
            let mut db = $db;
            $crate::table_rebuild_types_without_ordering(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rebuild_refuses_tables_it_didnt_make() {
            let mut db = $db;
            $crate::table_rebuild_refuses_tables_it_didnt_make(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rebuild_finishes_together() {
            let mut db = $db;
            $crate::table_rebuild_finishes_together(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn search_path_attacks_before_plan_and_apply() {
            let mut db = $db;
            $crate::search_path_attacks_before_plan_and_apply(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_moves_work_for_dml_only_roles() {
            let mut db = $db;
            $crate::table_moves_work_for_dml_only_roles(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_merges_fill_declared_defaults() {
            let mut db = $db;
            $crate::table_merges_fill_declared_defaults(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn link_triggers_compare_by_their_types() {
            let mut db = $db;
            $crate::link_triggers_compare_by_their_types(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn cross_table_trigger_functions_are_locked_down() {
            let mut db = $db;
            $crate::cross_table_trigger_functions_are_locked_down(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn untrusted_roles_are_reported() {
            let mut db = $db;
            $crate::untrusted_roles_are_reported(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn not_valid_checks_are_differences() {
            let mut db = $db;
            $crate::not_valid_checks_are_differences(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn link_triggers_run_as_the_tables_owner() {
            let mut db = $db;
            $crate::link_triggers_run_as_the_tables_owner(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn trust_is_checked_again_inside_each_transaction() {
            let mut db = $db;
            $crate::trust_is_checked_again_inside_each_transaction(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rebuild_leaves_its_tables_to_ruin() {
            let mut db = $db;
            $crate::table_rebuild_leaves_its_tables_to_ruin(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rebuild_changes_the_key() {
            let mut db = $db;
            $crate::table_rebuild_changes_the_key(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rebuild_refusals() {
            let mut db = $db;
            $crate::table_rebuild_refusals(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rebuild_keeps_sequences() {
            let mut db = $db;
            $crate::table_rebuild_keeps_sequences(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rebuild_is_checked() {
            let mut db = $db;
            $crate::table_rebuild_is_checked(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rename_lifecycle() {
            let mut db = $db;
            ::insta::assert_snapshot!("table_rename_lifecycle", $crate::table_rename_lifecycle(&mut *db));
        }

        #[test]
        $(#[$attr])*
        fn table_rename_forced_back_from_contract() {
            let mut db = $db;
            $crate::table_rename_forced_back_from_contract(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rename_keeps_privileges() {
            let mut db = $db;
            $crate::table_rename_keeps_privileges(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rename_with_a_column_replace() {
            let mut db = $db;
            $crate::table_rename_with_a_column_replace(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rename_refusals() {
            let mut db = $db;
            $crate::table_rename_refusals(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rename_keeps_the_owner() {
            let mut db = $db;
            $crate::table_rename_keeps_the_owner(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rename_keeps_old_form_views() {
            let mut db = $db;
            $crate::table_rename_keeps_old_form_views(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn renamed_enum_checks_make_way() {
            let mut db = $db;
            $crate::renamed_enum_checks_make_way(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rename_after_a_move() {
            let mut db = $db;
            $crate::table_rename_after_a_move(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rename_keeps_data_refs() {
            let mut db = $db;
            $crate::table_rename_keeps_data_refs(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rename_leaves_ctes_alone() {
            let mut db = $db;
            $crate::table_rename_leaves_ctes_alone(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rename_old_form_views_follow_column_replaces() {
            let mut db = $db;
            $crate::table_rename_old_form_views_follow_column_replaces(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rename_then_column_replace_old_form_views() {
            let mut db = $db;
            $crate::table_rename_then_column_replace_old_form_views(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rename_rewrites_mysql_syntax() {
            let mut db = $db;
            $crate::table_rename_rewrites_mysql_syntax(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn stranded_views_are_refused() {
            let mut db = $db;
            $crate::stranded_views_are_refused(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rename_rewrites_qualified_names() {
            let mut db = $db;
            $crate::table_rename_rewrites_qualified_names(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rename_self_named_ctes() {
            let mut db = $db;
            $crate::table_rename_self_named_ctes(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rename_leaves_other_schemas_alone() {
            let mut db = $db;
            $crate::table_rename_leaves_other_schemas_alone(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rename_with_before_views() {
            let mut db = $db;
            $crate::table_rename_with_before_views(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn finish_rewrites_qualified_views() {
            let mut db = $db;
            $crate::finish_rewrites_qualified_views(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_rename_is_checked() {
            let mut db = $db;
            $crate::table_rename_is_checked(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_merge_lifecycle() {
            let mut db = $db;
            ::insta::assert_snapshot!("table_merge_lifecycle", $crate::table_merge_lifecycle(&mut *db));
        }

        #[test]
        $(#[$attr])*
        fn foreign_key_cycle_lifecycle() {
            let mut db = $db;
            $crate::foreign_key_cycle_lifecycle(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_moves_keep_grants() {
            let mut db = $db;
            $crate::table_moves_keep_grants(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn replaces_with_default_keeps_values() {
            let mut db = $db;
            $crate::replaces_with_default_keeps_values(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn insert_without_either_column_gets_the_default() {
            let mut db = $db;
            $crate::insert_without_either_column_gets_the_default(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn synced_copies_skip_the_catch_up() {
            let mut db = $db;
            $crate::synced_copies_skip_the_catch_up(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_split_into_existing_table_is_refused() {
            let mut db = $db;
            $crate::table_split_into_existing_table_is_refused(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_moves_keep_new_values_on_insert() {
            let mut db = $db;
            $crate::table_moves_keep_new_values_on_insert(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn unsynced_copy_gets_its_default_at_migrate() {
            let mut db = $db;
            $crate::unsynced_copy_gets_its_default_at_migrate(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn split_into_a_new_table_keeps_its_default() {
            let mut db = $db;
            $crate::split_into_a_new_table_keeps_its_default(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn default_for_both_unset_on_insert() {
            let mut db = $db;
            $crate::default_for_both_unset_on_insert(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn transformed_pairs_keep_what_was_written() {
            let mut db = $db;
            $crate::transformed_pairs_keep_what_was_written(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_split_not_null() {
            let mut db = $db;
            $crate::table_split_not_null(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn table_split_rolls_back() {
            let mut db = $db;
            $crate::table_split_rolls_back(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn views_switch_in_place_after_backfills() {
            let mut db = $db;
            $crate::views_switch_in_place_after_backfills(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn views_switch_back_before_rollback_drops() {
            let mut db = $db;
            $crate::views_switch_back_before_rollback_drops(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn views_dropped_and_created_wait_for_backfills() {
            let mut db = $db;
            $crate::views_dropped_and_created_wait_for_backfills(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn views_derive_using_and_reverse() {
            let mut db = $db;
            $crate::views_derive_using_and_reverse(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn derived_views_keep_their_values() {
            let mut db = $db;
            $crate::derived_views_keep_their_values(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn derived_views_recast_once() {
            let mut db = $db;
            $crate::derived_views_recast_once(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn views_derive_across_tables() {
            let mut db = $db;
            $crate::views_derive_across_tables(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn view_before_switches_at_its_stage() {
            let mut db = $db;
            $crate::view_before_switches_at_its_stage(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn two_view_blocks_upgrade_to_before() {
            let mut db = $db;
            $crate::two_view_blocks_upgrade_to_before(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn views_joining_using_follow_column_changes() {
            let mut db = $db;
            $crate::views_joining_using_follow_column_changes(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn on_off_view_variants() {
            let mut db = $db;
            $crate::on_off_view_variants(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn older_trivial_aliases_plan_nothing() {
            let mut db = $db;
            $crate::older_trivial_aliases_plan_nothing(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn older_typed_copies_plan_nothing() {
            let mut db = $db;
            $crate::older_typed_copies_plan_nothing(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn natural_join_views_wait_for_backfills() {
            let mut db = $db;
            $crate::natural_join_views_wait_for_backfills(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn views_order_by_their_whole_chain() {
            let mut db = $db;
            $crate::views_order_by_their_whole_chain(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn case_transforms_sync_both_ways() {
            let mut db = $db;
            $crate::case_transforms_sync_both_ways(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn transforms_wait_for_the_types_they_cast_to() {
            let mut db = $db;
            $crate::transforms_wait_for_the_types_they_cast_to(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn looped_views_stay_present_through_fills() {
            let mut db = $db;
            $crate::looped_views_stay_present_through_fills(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn views_casting_to_a_recreated_enum_follow_it() {
            let mut db = $db;
            $crate::views_casting_to_a_recreated_enum_follow_it(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn view_switch_tells_tables_apart() {
            let mut db = $db;
            $crate::view_switch_tells_tables_apart(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn qualified_transforms_sync() {
            let mut db = $db;
            $crate::qualified_transforms_sync(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn enum_to_lookup_table() {
            let mut db = $db;
            ::insta::assert_snapshot!("enum_to_lookup_table", $crate::enum_to_lookup_table(&mut *db));
        }

        #[test]
        $(#[$attr])*
        fn enum_to_lookup_rolls_back() {
            let mut db = $db;
            $crate::enum_to_lookup_rolls_back(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn transforms_wait_for_the_tables_they_read() {
            let mut db = $db;
            $crate::transforms_wait_for_the_tables_they_read(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn lookup_rows_bring_their_parents() {
            let mut db = $db;
            $crate::lookup_rows_bring_their_parents(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn transform_lookups_across_tables() {
            let mut db = $db;
            $crate::transform_lookups_across_tables(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn shadowed_lookup_reads_the_row() {
            let mut db = $db;
            $crate::shadowed_lookup_reads_the_row(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn lookups_in_replaces_sync_both_ways() {
            let mut db = $db;
            $crate::lookups_in_replaces_sync_both_ways(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn foreign_keys_follow_replaced_columns() {
            let mut db = $db;
            $crate::foreign_keys_follow_replaced_columns(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn rollback_verifies_old_columns() {
            let mut db = $db;
            $crate::rollback_verifies_old_columns(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn rollbacks_follow_the_sync_mode() {
            let mut db = $db;
            $crate::rollbacks_follow_the_sync_mode(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn replaces_carries_constraints() {
            let mut db = $db;
            ::insta::assert_snapshot!("replaces_carries_constraints", $crate::replaces_carries_constraints(&mut *db));
        }

        #[test]
        $(#[$attr])*
        fn destructive_approval_is_per_feature() {
            let mut db = $db;
            $crate::destructive_approval_is_per_feature(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn enum_values_are_enforced() {
            let mut db = $db;
            $crate::enum_values_are_enforced(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn narrowing_a_check_may_fail() {
            let mut db = $db;
            $crate::narrowing_a_check_may_fail(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn identity_is_recorded() {
            let mut db = $db;
            $crate::identity_is_recorded(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn steps_run_once() {
            let mut db = $db;
            $crate::steps_run_once(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn feature_values_are_published() {
            let mut db = $db;
            $crate::feature_values_are_published(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn steps_run_at_their_stage() {
            let mut db = $db;
            ::insta::assert_snapshot!("steps_run_at_their_stage", $crate::steps_run_at_their_stage(&mut *db));
        }

        #[test]
        $(#[$attr])*
        fn step_verify_gates_leaving_its_stage() {
            let mut db = $db;
            ::insta::assert_snapshot!(
                "step_verify_gates_leaving_its_stage",
                $crate::step_verify_gates_leaving_its_stage(&mut *db)
            );
        }

        #[test]
        $(#[$attr])*
        fn steps_wait_for_a_held_back_contract() {
            let mut db = $db;
            $crate::steps_wait_for_a_held_back_contract(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn steps_run_before_constraints() {
            let mut db = $db;
            $crate::steps_run_before_constraints(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn before_steps_recheck_the_schema() {
            let mut db = $db;
            $crate::before_steps_recheck_the_schema(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn before_steps_wait_and_retry() {
            let mut db = $db;
            $crate::before_steps_wait_and_retry(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn before_steps_keep_the_plan_together() {
            let mut db = $db;
            $crate::before_steps_keep_the_plan_together(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn before_steps_name_every_kind_of_key() {
            let mut db = $db;
            $crate::before_steps_name_every_kind_of_key(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn batched_step_resumes() {
            let mut db = $db;
            $crate::batched_step_resumes(&mut *db);
        }

        #[test]
        $(#[$attr])*
        fn roles_and_grants() {
            let mut db = $db;
            $crate::roles_and_grants(&mut *db);
        }

        #[test]
        fn every_fixture_has_a_test() {
            assert_eq!($crate::fixture_names(), $crate::FIXTURES, "update FIXTURES and fixture_tests!");
        }
    };
    (@each $db:expr, $attrs:tt, $($name:ident),* $(,)?) => {
        $( $crate::fixture_tests!(@one $db, $attrs, $name); )*
    };
    (@one $db:expr, [$($attr:tt)*], $name:ident) => {
        #[test]
        $($attr)*
        fn $name() {
            let mut db = $db;
            ::insta::assert_snapshot!(stringify!($name), $crate::run_fixture(&mut *db, stringify!($name)));
        }
    };
}

/// The `ruin` binary, for end-to-end tests of the live suites: `$RUIN_BIN`, else the workspace's
/// `target/debug/ruin`. The scripts in `scripts/` build it before running the suites.
pub fn ruin_bin() -> PathBuf {
    if let Ok(bin) = std::env::var("RUIN_BIN") {
        return PathBuf::from(bin);
    }
    let target = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let bin = target.join("debug/ruin");
    assert!(
        bin.exists(),
        "{} not found: run `cargo build -p ruin-cli` first, or set RUIN_BIN",
        bin.display()
    );
    bin
}

/// Runs the `ruin` binary in `dir` with extra environment variables; returns (exit code,
/// stdout, stderr).
pub fn run_ruin(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let out = std::process::Command::new(ruin_bin())
        .args(args)
        .envs(env.iter().copied())
        .current_dir(dir)
        .output()
        .unwrap_or_else(|e| panic!("running ruin: {e}"));
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// An empty scratch directory for one test.
pub fn scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ruin-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A merge whose old column is declared without a default: an old-version insert of the child
/// row leaving both copies unset gives the parent's copy its declared default (rule 3 of #27),
/// through the link trigger (on Postgres, a `SECURITY DEFINER` function whose search path then
/// takes the schema after `pg_catalog`).
pub fn table_merges_fill_declared_defaults(db: &mut dyn Database) {
    enforce_foreign_keys(db);
    let (schema, _) = move_sync(db, TABLE_MERGE);
    let schema = schema
        .replace("  column \"bio\" {\n    type = text\n", "  column \"bio\" {\n    type    = text\n    default = \"none\"\n")
        .replace(
            "  column \"user_id\" { type = int }\n",
            "  column \"user_id\" { type = int }\n  column \"bio\" {\n    type  = text\n    null  = true\n    until = profile_merge\n  }\n",
        );
    assert!(
        schema.contains("default = \"none\"") && schema.contains("until = profile_merge\n  }\n"),
        "{schema}"
    );
    let stage = |db: &mut dyn Database, s| apply_stage(db, &schema, "profile_merge", s).unwrap().0;
    stage(db, Stage::Off);
    db.execute_script("INSERT INTO users (id) VALUES (1)").unwrap();
    stage(db, Stage::Expand);
    db.execute_script("INSERT INTO users (id) VALUES (2)").unwrap();
    db.execute_script("INSERT INTO user_profiles (user_id) VALUES (1)").unwrap();
    db.execute_script("INSERT INTO user_profiles (user_id) VALUES (2)").unwrap();
    for id in [1, 2] {
        assert_eq!(
            db.query_scalar(&format!("SELECT bio FROM users WHERE id = {id}")).unwrap().as_deref(),
            Some("none"),
            "user {id}"
        );
    }
    stage(db, Stage::Migrate);
    stage(db, Stage::Contract);
}
