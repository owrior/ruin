mod registry;

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use registry::{connect, connect_or_create};
use ruin_core::lifecycle::{self, Stage};
use ruin_core::{Database, Dialect, Hazard, Plan, PlanOptions, Schema, StepKind, state};
use ruin_hcl::{FeatureOverrides, FeatureValue, FeatureValues, Loaded};
use serde::Deserialize;

/// Declarative, Terraform-style schema management for SQL databases.
#[derive(Parser)]
#[command(name = "ruin", version)]
struct Cli {
    /// Environment from ruin.toml [default: dev].
    #[arg(long, short, global = true)]
    env: Option<String>,

    /// Database URL (overrides the environment), e.g. sqlite://dev.db.
    #[arg(long, global = true)]
    url: Option<String>,

    /// Schema file or directory of .hcl files (overrides the environment).
    #[arg(long, short, global = true)]
    schema: Option<PathBuf>,

    /// Set a feature, overriding ruin.toml: `-F billing_v2=on`, `-F email_rename=migrate`. Repeatable.
    #[arg(long = "feature", short = 'F', global = true, value_name = "NAME=VALUE")]
    features: Vec<String>,

    /// Config file.
    #[arg(long, global = true, default_value = "ruin.toml")]
    config: PathBuf,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show the changes needed to make the database match the schema.
    Plan {
        /// Save the plan to a file for a later `ruin apply <file>`.
        #[arg(long, short)]
        out: Option<PathBuf>,
        /// Leave destructive changes out of the plan.
        #[arg(long)]
        non_destructive: bool,
        /// Allow lifecycle features to move more than one stage at once.
        #[arg(long)]
        allow_skip: bool,
    },
    /// Apply a saved plan, or plan and apply in one go.
    ///
    /// Plans containing destructive changes are refused unless one of --allow-destructive or
    /// --apply-non-destructive is given.
    Apply {
        /// Plan file written by `ruin plan --out`.
        plan: Option<PathBuf>,
        /// Skip the interactive confirmation.
        #[arg(long)]
        auto_approve: bool,
        /// Apply everything, including changes that delete data.
        #[arg(long, conflicts_with = "apply_non_destructive")]
        allow_destructive: bool,
        /// Apply only the non-destructive changes; defer the rest.
        #[arg(long)]
        apply_non_destructive: bool,
        /// Allow lifecycle features to move more than one stage at once.
        #[arg(long)]
        allow_skip: bool,
    },
    /// Print the live database schema as HCL.
    Dump,
    /// Check whether the database matches the schema files.
    ///
    /// Exit status: 0 in sync, 2 drift detected, 1 error.
    Drift,
    /// Check schema files for errors without touching a database.
    Validate,
    /// Show every feature's value in every environment, and migrations in progress.
    Features {
        /// Also read the stage each environment's database has recorded.
        #[arg(long)]
        live: bool,
    },
    /// Manage a feature.
    Feature {
        #[command(subcommand)]
        action: FeatureAction,
    },
    /// Plan between two schema files offline, for any dialect.
    Diff {
        from: PathBuf,
        to: PathBuf,
        /// Target dialect, optionally with a version: `sqlite`, `postgres@14`, `sqlite@3.40`.
        #[arg(long, default_value = "sqlite")]
        dialect: String,
    },
}

#[derive(Subcommand)]
enum FeatureAction {
    /// Clean up after a lifecycle feature has reached contract everywhere: delete the old
    /// structures marked `until` it, make `from` structures permanent, and remove the feature
    /// from the schema files and ruin.toml. Shows a diff first.
    Finish {
        name: String,
        /// Write the changes without asking.
        #[arg(long)]
        yes: bool,
        /// Finish even if some environment is not at contract.
        #[arg(long)]
        force: bool,
        /// Also require every environment's database to have recorded contract.
        #[arg(long)]
        check_db: bool,
    },
}

#[derive(Debug, Default, Deserialize)]
struct Config {
    /// In file order, which is usually promotion order (dev, staging, prod).
    #[serde(default)]
    env: indexmap::IndexMap<String, EnvConfig>,
}

#[derive(Debug, Deserialize)]
struct EnvConfig {
    url: String,
    #[serde(default = "default_schema_dir")]
    schema: PathBuf,
    #[serde(default)]
    features: BTreeMap<String, toml::Value>,
}

fn default_schema_dir() -> PathBuf {
    PathBuf::from("schema")
}

impl Cli {
    fn config(&self) -> Result<Config> {
        if !self.config.exists() {
            return Ok(Config::default());
        }
        let text = std::fs::read_to_string(&self.config)
            .with_context(|| format!("reading {}", self.config.display()))?;
        toml::from_str(&text).with_context(|| format!("parsing {}", self.config.display()))
    }

    fn env_name(&self) -> &str {
        self.env.as_deref().unwrap_or("dev")
    }

    fn env_config(&self) -> Result<Option<EnvConfig>> {
        if !self.config.exists() {
            return Ok(None);
        }
        Ok(self.config()?.env.shift_remove(self.env_name()))
    }

    /// Why the environment can't supply `what` (`--url` or `--schema`).
    fn no_env(&self, flag: &str, value: &str) -> anyhow::Error {
        let config = self.config.display();
        let env = self.env_name();
        if !self.config.exists() {
            anyhow::anyhow!(
                "no {config} found in this directory, and no {flag} given: pass {flag} {value} \
                 (plan and apply need both --url and --schema), or create {config} with an [env.{env}] section"
            )
        } else {
            let names = self.config().map(|c| c.env.keys().cloned().collect::<Vec<_>>()).unwrap_or_default();
            anyhow::anyhow!(
                "{config} has no [env.{env}] (environments: {}); pass {flag} {value} or choose one with -e",
                if names.is_empty() { "none".to_string() } else { names.join(", ") }
            )
        }
    }

    fn url(&self) -> Result<String> {
        if let Some(url) = &self.url {
            return Ok(url.clone());
        }
        self.env_config()?.map(|env| env.url).ok_or_else(|| self.no_env("--url", "<database url>"))
    }

    fn schema_path(&self) -> Result<PathBuf> {
        if let Some(path) = &self.schema {
            return Ok(path.clone());
        }
        if let Some(env) = self.env_config()? {
            return Ok(env.schema);
        }
        // Without a config, `--url` alone works when the schema is in the default place.
        if !self.config.exists() && default_schema_dir().exists() {
            return Ok(default_schema_dir());
        }
        Err(self.no_env("--schema", "<directory or .hcl file>"))
    }

    /// Whether the environment's settings (its `[env.X.features]`) apply: when its database is
    /// the one in use, or it was named with `-e`. With `--url` the database is another one, and
    /// the environment's feature stages would not describe it.
    fn uses_env(&self) -> bool {
        self.url.is_none() || self.env.is_some()
    }

    /// Flag overrides: the environment's `[env.X.features]` (see [`Cli::uses_env`]), then
    /// `--feature` on top.
    fn feature_overrides(&self) -> Result<FeatureOverrides> {
        let configured = if self.uses_env() {
            self.env_config()?.map(|e| e.features).unwrap_or_default()
        } else {
            BTreeMap::new()
        };
        let mut values = config_feature_values(&configured, self.env_name())?;
        for flag in &self.features {
            let (name, value) = ruin_hcl::parse_flag(flag)?;
            values.insert(name, value);
        }
        Ok(values)
    }

    fn load(&self, path: &Path) -> Result<Loaded> {
        if !path.exists() {
            let source = if self.schema.is_some() {
                "--schema".to_string()
            } else {
                format!("[env.{}] in {}", self.env_name(), self.config.display())
            };
            bail!("schema path {} (from {source}) does not exist", path.display());
        }
        let overrides = self.feature_overrides()?;
        let loaded = ruin_hcl::load(path, &overrides);
        if loaded.is_err() && self.uses_env() && self.env_config()?.is_some_and(|e| !e.features.is_empty()) {
            // The error may come from the environment's feature settings rather than the files.
            return loaded.with_context(|| {
                format!(
                    "loading {} with the features set in [env.{}.features] of {}",
                    path.display(),
                    self.env_name(),
                    self.config.display()
                )
            });
        }
        Ok(loaded?)
    }

    fn desired(&self) -> Result<Loaded> {
        self.load(&self.schema_path()?)
    }
}

/// `[env.X.features]` values: booleans for on/off features, strings (stage names) for lifecycle.
fn config_feature_values(configured: &BTreeMap<String, toml::Value>, env: &str) -> Result<FeatureOverrides> {
    configured
        .iter()
        .map(|(name, value)| match value {
            toml::Value::Boolean(b) => Ok((name.clone(), if *b { "on" } else { "off" }.to_string())),
            toml::Value::String(s) => Ok((name.clone(), s.clone())),
            other => bail!("[env.{env}.features] {name}: expected true/false or a stage name, got {other}"),
        })
        .collect()
}

fn print_features(features: &FeatureValues) {
    let flags: Vec<_> = features
        .iter()
        .filter(|(_, v)| matches!(v, FeatureValue::Flag(_)))
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    if !flags.is_empty() {
        println!("Features: {}\n", flags.join(", "));
    }
}

/// Lifecycle features this plan moves, or that are mid-migration, with what to do next.
fn print_migrations(plan: &Plan) {
    let lines: Vec<String> = plan
        .feature_stages
        .iter()
        .filter_map(|(feature, &to)| {
            let from = plan.recorded_stages.get(feature).copied().unwrap_or(Stage::Off);
            let moving = from != to;
            let in_progress = matches!(to, Stage::Expand | Stage::Migrate);
            (moving || in_progress).then(|| {
                let stage = if moving { format!("{from} -> {to}") } else { to.to_string() };
                format!("  {feature}: {stage}\n    next: {}", to.guidance_after(from, feature))
            })
        })
        .collect();
    if !lines.is_empty() {
        println!("Migrations in progress:\n{}\n", lines.join("\n"));
    }
    for feature in &plan.held_back {
        let stage = plan.feature_stages.get(feature).copied().unwrap_or(Stage::Off);
        println!(
            "Note: {feature}'s drops are deferred, so it stays recorded at {stage} rather than contract. \
             Apply with --allow-destructive to finish the move.\n"
        );
    }
}

/// Warnings from loading the schema files: allowed, but probably not what was meant.
fn print_warnings(loaded: &Loaded) {
    for warning in &loaded.warnings {
        println!("Warning: {warning}");
    }
    if !loaded.warnings.is_empty() {
        println!();
    }
}

/// Planning inputs for lifecycle features: enforces the one-step rule against the stages the
/// database recorded, and picks the backfills the transitions trigger.
fn plan_options(
    db: &mut dyn Database,
    current: &Schema,
    desired: &Loaded,
    defer_destructive: bool,
    allow_skip: bool,
) -> Result<PlanOptions> {
    let recorded = state::read_feature_stages(db)?;
    let transitions =
        lifecycle::transitions(&recorded, &desired.stages, current.tables.is_empty(), allow_skip)?;
    let backfills = lifecycle::due_backfills(&transitions, &desired.backfills).into_iter().cloned().collect();
    let verifications = lifecycle::due_verifications(&transitions, &desired.schema, &desired.bindings);
    Ok(PlanOptions {
        defer_destructive,
        backfills,
        verifications,
        bindings: desired.bindings.clone(),
        feature_stages: desired.stages.clone(),
        recorded_stages: recorded,
        existing_columns: desired.existing_columns.clone(),
    })
}

/// Whether applying `plan` changes the stages recorded in the database, even with no DDL to run
/// (e.g. a `tighten` whose column is already relaxed).
fn moves_stages(plan: &Plan) -> bool {
    plan.feature_stages
        .iter()
        .any(|(feature, stage)| plan.recorded_stages.get(feature).copied().unwrap_or(Stage::Off) != *stage)
}

/// Engines without transactional DDL (MySQL) can't roll a failed plan back.
fn print_atomicity(dialect: &dyn Dialect, plan: &Plan) {
    if !dialect.capabilities().transactional_ddl && !plan.is_empty() {
        println!(
            "\nNote: {} commits each DDL statement on its own, so if a step fails the earlier ones stay \
             applied. Fix the cause and run `ruin apply` again: it plans from where the database is.",
            dialect.name()
        );
    }
}

fn print_plan(plan: &Plan) {
    if plan.is_empty() {
        if plan.deferred.is_empty() {
            println!("No changes. The database matches the schema.");
        } else {
            println!("No non-destructive changes.");
        }
    } else {
        println!("ruin will perform the following actions:\n");
        println!("{}\n", plan.logical.explain());
        println!("SQL ({} {}):\n", plan.dialect, plan.dialect_version);
        print!("{}", plan.physical.to_sql());
    }
    if !plan.deferred.is_empty() {
        println!("\nDeferred destructive changes (not in this plan):");
        for d in &plan.deferred {
            println!("  - {d}");
        }
    }
}

/// Runs the plan's checks (e.g. "column has no NULL rows" before contract) against the
/// database now, returning the failures. Apply runs them again inside the plan.
fn failed_checks(db: &mut dyn Database, plan: &Plan) -> Result<Vec<String>> {
    let mut failures = Vec::new();
    for step in &plan.physical.steps {
        if let StepKind::Check { expect, message } = &step.kind {
            match db.query_scalar(&step.sql) {
                Ok(got) if got.as_deref().unwrap_or_default() == expect => {}
                Ok(got) => failures.push(format!("{message} (found {})", got.unwrap_or_default())),
                Err(e) => failures.push(format!("{message} ({e})")),
            }
        }
    }
    Ok(failures)
}

fn destructive_hazards(plan: &Plan) -> Vec<Hazard> {
    plan.hazards().into_iter().filter(Hazard::is_destructive).collect()
}

fn confirm() -> Result<bool> {
    print!("Do you want to perform these actions? Only 'yes' will be accepted: ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim() == "yes")
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match &cli.command {
        Command::Plan { out, non_destructive, allow_skip } => {
            let desired = cli.desired()?;
            let mut db = connect(&cli.url()?)?;
            let current = state::current_state(db.as_mut())?;
            let options = plan_options(db.as_mut(), &current, &desired, *non_destructive, *allow_skip)?;
            let plan = ruin_core::plan(&current, &desired.schema, db.dialect(), &options)?;
            print_features(&desired.features);
            print_warnings(&desired);
            print_migrations(&plan);
            print_plan(&plan);
            print_atomicity(db.dialect(), &plan);
            let failures = failed_checks(db.as_mut(), &plan)?;
            if !failures.is_empty() {
                println!(
                    "\nThese checks fail against the database now, so `ruin apply` would stop before changing anything:"
                );
                for f in &failures {
                    println!("  - {f}");
                }
            }
            if plan.is_destructive() {
                println!(
                    "\nThis plan deletes data. `ruin apply` will refuse it unless given \
                     --allow-destructive (apply all) or --apply-non-destructive (skip those changes)."
                );
            }
            if let Some(out) = out {
                std::fs::write(out, serde_json::to_string_pretty(&plan)?)?;
                println!("\nSaved plan to {}. Apply it with: ruin apply {}", out.display(), out.display());
            }
        }

        Command::Apply {
            plan: plan_file,
            auto_approve,
            allow_destructive,
            apply_non_destructive,
            allow_skip,
        } => {
            // A saved plan was made against an existing database; only a fresh apply creates one.
            let url = cli.url()?;
            let mut db = if plan_file.is_some() { connect(&url)? } else { connect_or_create(&url)? };
            let current = state::current_state(db.as_mut())?;
            let plan = match plan_file {
                Some(path) => {
                    if *apply_non_destructive {
                        bail!(
                            "--apply-non-destructive cannot filter a saved plan; \
                             re-plan with `ruin plan --non-destructive --out <file>`"
                        );
                    }
                    let plan = load_plan(path, db.dialect())?;
                    plan.verify_against(&current)?;
                    plan.verify_stages(&state::read_feature_stages(db.as_mut())?)?;
                    plan
                }
                None => {
                    let desired = cli.desired()?;
                    print_features(&desired.features);
                    print_warnings(&desired);
                    let options =
                        plan_options(db.as_mut(), &current, &desired, *apply_non_destructive, *allow_skip)?;
                    ruin_core::plan(&current, &desired.schema, db.dialect(), &options)?
                }
            };
            print_migrations(&plan);
            print_plan(&plan);
            print_atomicity(db.dialect(), &plan);

            let failures = failed_checks(db.as_mut(), &plan)?;
            if !failures.is_empty() {
                bail!("refusing to apply: checks fail:\n  - {}", failures.join("\n  - "));
            }

            let destructive = destructive_hazards(&plan);
            if !destructive.is_empty() && !allow_destructive {
                let list: Vec<_> = destructive.iter().map(|h| format!("  - {h}")).collect();
                bail!(
                    "refusing to apply: the plan deletes data:\n{}\n\n\
                     Re-run with --apply-non-destructive to apply everything else, \
                     or --allow-destructive to apply all of it.",
                    list.join("\n")
                );
            }
            if plan.is_empty() && !moves_stages(&plan) {
                return Ok(());
            }
            if plan.is_empty() {
                // Nothing to run, but the stage still moves: record it, or the next move would be
                // checked against the old stage.
                state::apply(db.as_mut(), &plan)?;
                let stages: Vec<String> = plan
                    .feature_stages
                    .iter()
                    .filter(|(f, s)| plan.recorded_stages.get(*f).copied().unwrap_or(Stage::Off) != **s)
                    .map(|(f, s)| format!("{f} = {s}"))
                    .collect();
                println!("\nRecorded {} (no schema changes needed).", stages.join(", "));
                return Ok(());
            }
            // A saved plan was already reviewed when it was written.
            if plan_file.is_none() && !auto_approve && !confirm()? {
                println!("Apply cancelled.");
                return Ok(());
            }
            let report = state::apply(db.as_mut(), &plan)?;
            let s = plan.logical.summary();
            println!("\nApply complete! {}.", s.describe("added", "changed", "replaced", "destroyed"));
            if !plan.deferred.is_empty() {
                println!("{} destructive change(s) deferred.", plan.deferred.len());
            }
            if report.rows > 0 {
                println!("Backfilled {} row(s) in {} batch(es).", report.rows, report.batches);
            }
        }

        Command::Dump => {
            let mut db = connect(&cli.url()?)?;
            print!("{}", ruin_hcl::to_hcl(&state::current_state(db.as_mut())?));
        }

        Command::Drift => {
            let desired = cli.desired()?;
            let mut db = connect(&cli.url()?)?;
            let current = state::current_state(db.as_mut())?;
            let options = plan_options(db.as_mut(), &current, &desired, false, true)?;
            let plan = ruin_core::plan(&current, &desired.schema, db.dialect(), &options)?;
            print_features(&desired.features);
            if plan.is_empty() {
                println!("No drift. The database matches the schema.");
                return Ok(());
            }
            println!("Drift detected. Changes needed to match the schema:\n");
            println!("{}", plan.logical.explain());
            std::process::exit(2);
        }

        Command::Validate => {
            let desired = cli.desired()?;
            // The engine's rules (name clashes, identifier lengths) need to know the engine, which
            // the URL says; no connection is made.
            let url = match &cli.url {
                Some(url) => Some(url.clone()),
                None => cli.env_config()?.map(|e| e.url),
            };
            let dialect = url.as_deref().map(registry::dialect_for_url).transpose()?;
            match &dialect {
                Some(dialect) => ruin_core::validate::validate_for(&desired.schema, dialect.as_ref())?,
                None => desired.schema.validate().map_err(anyhow::Error::msg)?,
            }
            print_features(&desired.features);
            print_warnings(&desired);
            // Every lifecycle feature must be able to reach contract (e.g. views switchable).
            for (feature, value) in &desired.features {
                if matches!(value, FeatureValue::Stage(s) if *s < Stage::Contract) {
                    let mut overrides = cli.feature_overrides()?;
                    overrides.insert(feature.clone(), Stage::Contract.to_string());
                    if let Err(e) = ruin_hcl::load(&cli.schema_path()?, &overrides) {
                        bail!("feature {feature} cannot reach contract: {e}");
                    }
                }
            }
            match &dialect {
                Some(d) => {
                    println!("Schema is valid for {}: {} table(s).", d.name(), desired.schema.tables.len())
                }
                None => println!(
                    "Schema is valid: {} table(s). Engine-specific rules (name clashes, identifier length) \
                     were not checked: pass --url or define an environment to check them.",
                    desired.schema.tables.len()
                ),
            }
            let config = cli.config()?;
            if !config.env.is_empty() {
                for feature in FeatureTable::load(&config, false)?.ready_to_finish() {
                    println!(
                        "\n{feature} is at contract in every environment. \
                         Run `ruin feature finish {feature}` to clean up."
                    );
                }
            }
        }

        Command::Features { live } => {
            let config = cli.config()?;
            if config.env.is_empty() {
                bail!("no environments defined in {}", cli.config.display());
            }
            let table = FeatureTable::load(&config, *live)?;
            table.print();
        }

        Command::Feature { action: FeatureAction::Finish { name, yes, force, check_db } } => {
            finish_feature(&cli, name, *yes, *force, *check_db)?;
        }

        Command::Diff { from, to, dialect } => {
            let from = cli.load(from)?;
            let to = cli.load(to)?;
            let dialect = registry::dialect(dialect)?;
            let options = PlanOptions { bindings: to.bindings.clone(), ..PlanOptions::default() };
            let plan = ruin_core::plan(&from.schema, &to.schema, dialect.as_ref(), &options)?;
            print_features(&to.features);
            print_plan(&plan);
        }
    }
    Ok(())
}

fn load_plan(path: &Path, dialect: &dyn Dialect) -> Result<Plan> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut plan: Plan =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    if plan.version != ruin_core::planner::PLAN_FORMAT_VERSION {
        bail!("{} was written by an incompatible ruin version", path.display());
    }
    if plan.dialect != dialect.name() || plan.dialect_version != dialect.version() {
        bail!(
            "{} was made for {} {}, but the database is {} {}; re-plan against this database",
            path.display(),
            plan.dialect,
            plan.dialect_version,
            dialect.name(),
            dialect.version()
        );
    }
    rederive(&mut plan, dialect).with_context(|| path.display().to_string())?;
    Ok(plan)
}

/// A plan file is only data: its hazards are worked out again from its operations, so the
/// destructive-change gate can't be bypassed by editing them, and its SQL must be exactly what
/// the operations lower to, so edited SQL (or steps pointing at the wrong operation) is refused.
fn rederive(plan: &mut Plan, dialect: &dyn Dialect) -> Result<()> {
    for node in &mut plan.logical.nodes {
        node.hazards = dialect.hazards(&node.op);
    }
    if dialect.lower(&plan.logical)? != plan.physical {
        bail!(
            "the plan's SQL does not match its operations (was the file edited?); re-plan with `ruin plan --out`"
        );
    }
    Ok(())
}

/// Every feature's value per environment, for `ruin features` and finish checks.
struct FeatureTable {
    envs: Vec<String>,
    /// feature -> (lifecycle?, value per env)
    rows: BTreeMap<String, (bool, Vec<FeatureValue>)>,
    /// Recorded stage per env, with --live (None when the env could not be reached).
    recorded: Option<Vec<Option<lifecycle::Stages>>>,
}

impl FeatureTable {
    fn load(config: &Config, live: bool) -> Result<Self> {
        let envs: Vec<String> = config.env.keys().cloned().collect();
        let mut rows: BTreeMap<String, (bool, Vec<FeatureValue>)> = BTreeMap::new();
        let mut recorded = live.then(Vec::new);
        for (i, (env_name, env)) in config.env.iter().enumerate() {
            let overrides = config_feature_values(&env.features, env_name)?;
            let loaded =
                ruin_hcl::load(&env.schema, &overrides).with_context(|| format!("environment {env_name}"))?;
            for (feature, value) in &loaded.features {
                let lifecycle = matches!(value, FeatureValue::Stage(_));
                let row = rows.entry(feature.clone()).or_insert_with(|| (lifecycle, Vec::new()));
                row.1.resize(i, *value);
                row.1.push(*value);
            }
            if let Some(recorded) = &mut recorded {
                let stages =
                    connect(&env.url).and_then(|mut db| Ok(state::read_feature_stages(db.as_mut())?));
                recorded.push(stages.ok());
            }
        }
        Ok(FeatureTable { envs, rows, recorded })
    }

    fn stages<'a>(&'a self, values: &'a [FeatureValue]) -> impl Iterator<Item = Stage> + 'a {
        values.iter().filter_map(|v| match v {
            FeatureValue::Stage(s) => Some(*s),
            FeatureValue::Flag(_) => None,
        })
    }

    fn ready_to_finish(&self) -> Vec<String> {
        self.rows
            .iter()
            .filter(|(name, (lifecycle, values))| {
                *lifecycle
                    && self.stages(values).all(|s| s == Stage::Contract)
                    && self.recorded_contract(name)
            })
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// With --live, whether every reachable database has recorded contract for `feature`.
    fn recorded_contract(&self, feature: &str) -> bool {
        self.recorded.as_ref().is_none_or(|recorded| {
            recorded.iter().flatten().all(|stages| stages.get(feature) == Some(&Stage::Contract))
        })
    }

    /// Features some database has recorded a stage for that no environment's schema declares.
    fn undeclared(&self) -> BTreeMap<String, Vec<String>> {
        let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (env, stages) in self.envs.iter().zip(self.recorded.iter().flatten()) {
            for (feature, stage) in stages.iter().flatten() {
                if !self.rows.contains_key(feature) {
                    out.entry(feature.clone()).or_default().push(format!("{env}: {stage}"));
                }
            }
        }
        out
    }

    fn status(&self, feature: &str, values: &[FeatureValue]) -> &'static str {
        let stages: Vec<Stage> = self.stages(values).collect();
        if stages.is_empty() {
            ""
        } else if stages.iter().all(|s| *s == Stage::Contract) {
            if self.recorded_contract(feature) { "ready to finish" } else { "in progress (databases behind)" }
        } else if stages.iter().any(|s| matches!(s, Stage::Expand | Stage::Migrate))
            || stages.windows(2).any(|w| w[0] != w[1])
        {
            "in progress"
        } else {
            ""
        }
    }

    fn print(&self) {
        let mut grid = vec![{
            let mut header = vec!["FEATURE".to_string(), "KIND".to_string()];
            header.extend(self.envs.iter().cloned());
            header.push(String::new());
            header
        }];
        for (feature, (lifecycle, values)) in &self.rows {
            let mut row = vec![feature.clone(), if *lifecycle { "lifecycle" } else { "flag" }.to_string()];
            for (i, value) in values.iter().enumerate() {
                let mut cell = value.to_string();
                if let (Some(recorded), FeatureValue::Stage(want)) = (&self.recorded, value) {
                    match &recorded[i] {
                        None => cell.push_str(" (db: ?)"),
                        Some(stages) => {
                            let have = stages.get(feature).copied().unwrap_or(Stage::Off);
                            if have != *want {
                                cell.push_str(&format!(" (db: {have})"));
                            }
                        }
                    }
                }
                row.push(cell);
            }
            row.push(match self.status(feature, values) {
                "" => String::new(),
                status => format!("<- {status}"),
            });
            grid.push(row);
        }
        let widths: Vec<usize> = (0..grid[0].len())
            .map(|c| grid.iter().map(|r| r.get(c).map_or(0, String::len)).max().unwrap_or(0))
            .collect();
        for row in grid {
            let line: Vec<String> =
                row.iter().enumerate().map(|(c, cell)| format!("{cell:<w$}", w = widths[c])).collect();
            println!("{}", line.join("  ").trim_end());
        }
        for (feature, envs) in self.undeclared() {
            println!(
                "\n{feature} is recorded in a database ({}) but not declared in the schema files. If it was \
                 finished, the next apply there clears the record; otherwise declare it again.",
                envs.join(", ")
            );
        }
    }
}

fn schema_files(path: &Path) -> Result<Vec<PathBuf>> {
    if !path.is_dir() {
        return Ok(vec![path.to_path_buf()]);
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(path)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|ext| ext == "hcl"))
        .collect();
    files.sort();
    Ok(files)
}

fn print_diff(path: &Path, old: &str, new: &str) {
    let name = path.display().to_string();
    print!(
        "{}",
        similar::TextDiff::from_lines(old, new).unified_diff().context_radius(2).header(&name, &name)
    );
}

fn finish_feature(cli: &Cli, name: &str, yes: bool, force: bool, check_db: bool) -> Result<()> {
    let config = cli.config()?;
    let table = FeatureTable::load(&config, check_db)?;
    let Some((lifecycle, values)) = table.rows.get(name) else {
        bail!("unknown feature `{name}`");
    };
    if !lifecycle {
        bail!("`{name}` is an on/off feature; finishing applies to lifecycle features");
    }

    let mut blockers: Vec<String> = table
        .envs
        .iter()
        .zip(values)
        .filter(|(_, v)| **v != FeatureValue::Stage(Stage::Contract))
        .map(|(env, v)| format!("{env} is configured at {v}"))
        .collect();
    if let Some(recorded) = &table.recorded {
        for (env, stages) in table.envs.iter().zip(recorded) {
            match stages {
                None => blockers.push(format!("{env}: could not read the database")),
                Some(stages) if stages.get(name) != Some(&Stage::Contract) => {
                    let have = stages.get(name).copied().unwrap_or(Stage::Off);
                    blockers.push(format!("{env}'s database has recorded {have}"));
                }
                Some(_) => {}
            }
        }
    }
    if !blockers.is_empty() && !force {
        bail!(
            "{name} has not reached contract everywhere:\n  {}\n(--force to finish anyway)",
            blockers.join("\n  ")
        );
    }

    // Views ruin switches to the new columns at contract: write that SQL into the files.
    let mut overrides = cli.feature_overrides()?;
    overrides.insert(name.to_string(), Stage::Contract.to_string());
    let at_contract = ruin_hcl::load(&cli.schema_path()?, &overrides)?;
    let view_sql: BTreeMap<String, String> = at_contract
        .bindings
        .iter()
        .filter_map(|b| match &b.element {
            // A view `until` the feature is absent at contract: finishing deletes it instead.
            lifecycle::Element::View { view } if b.feature == name => {
                at_contract.schema.views.get(view).map(|v| (view.clone(), v.sql.clone()))
            }
            _ => None,
        })
        .collect();

    let mut edits: Vec<(PathBuf, String, String)> = Vec::new();
    let mut removed = 0;
    let mut permanent = 0;
    let mut switched = 0;
    for file in schema_files(&cli.schema_path()?)? {
        let old = std::fs::read_to_string(&file)?;
        let (new, report) =
            ruin_hcl::finish_feature(&old, name, &view_sql).with_context(|| file.display().to_string())?;
        removed += report.removed.len();
        permanent += report.made_permanent.len();
        switched += report.switched_views.len();
        if new != old {
            edits.push((file, old, new));
        }
    }
    if cli.config.exists() {
        let old = std::fs::read_to_string(&cli.config)?;
        let mut doc: toml_edit::DocumentMut =
            old.parse().with_context(|| cli.config.display().to_string())?;
        if let Some(envs) = doc.get_mut("env").and_then(|e| e.as_table_like_mut()) {
            for (_, env) in envs.iter_mut() {
                if let Some(features) = env.get_mut("features").and_then(|f| f.as_table_like_mut()) {
                    features.remove(name);
                }
            }
        }
        let new = doc.to_string();
        if new != old {
            edits.push((cli.config.clone(), old, new));
        }
    }

    if edits.is_empty() {
        println!("Nothing to clean up for {name}.");
        return Ok(());
    }
    for (path, old, new) in &edits {
        print_diff(path, old, new);
    }
    println!(
        "\nFinishing {name}: removes {removed} old element(s), makes {permanent} permanent, \
         switches {switched} view(s) to the new columns."
    );
    if !yes {
        print!("Write these changes? Only 'yes' will be accepted: ");
        std::io::stdout().flush()?;
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        if line.trim() != "yes" {
            println!("Cancelled.");
            return Ok(());
        }
    }
    for (path, _, new) in &edits {
        std::fs::write(path, new)?;
    }
    println!("Done. `ruin plan` in each environment should now show no changes.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cli(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("ruin").chain(args.iter().copied())).unwrap()
    }

    #[test]
    fn destructive_flags_are_mutually_exclusive() {
        let err = Cli::try_parse_from(["ruin", "apply", "--allow-destructive", "--apply-non-destructive"])
            .err()
            .expect("conflict");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        assert!(err.to_string().contains("cannot be used with"), "{err}");
    }

    #[test]
    fn a_missing_config_says_so() {
        let c = cli(&["--config", "/nonexistent/ruin.toml", "plan"]);
        let err = c.schema_path().unwrap_err().to_string();
        assert!(err.contains("no /nonexistent/ruin.toml found") && err.contains("--schema"), "{err}");
        let err = c.url().unwrap_err().to_string();
        assert!(err.contains("--url"), "{err}");
        let c = cli(&["--config", "/nonexistent/ruin.toml", "--schema", "s", "--url", "sqlite://x", "plan"]);
        assert_eq!(c.schema_path().unwrap(), PathBuf::from("s"));
    }

    #[test]
    fn environment_features_follow_the_environment() {
        assert!(cli(&["plan"]).uses_env());
        assert!(cli(&["--schema", "s", "plan"]).uses_env(), "the env's database is still the target");
        assert!(!cli(&["--url", "sqlite://x", "plan"]).uses_env());
        assert!(cli(&["--url", "sqlite://x", "-e", "dev", "plan"]).uses_env());
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn saved_plans_are_rederived() {
        let dialect = registry::dialect("sqlite").unwrap();
        let from = ruin_hcl::parse_str("table \"t\" {\n  column \"id\" { type = int }\n}\n").unwrap();
        let to = Schema::default();
        let plan = ruin_core::plan(&from, &to, dialect.as_ref(), &PlanOptions::default()).unwrap();
        assert!(plan.is_destructive());
        let saved: Plan = serde_json::from_str(&serde_json::to_string(&plan).unwrap()).unwrap();

        let mut ok = saved.clone();
        rederive(&mut ok, dialect.as_ref()).unwrap();
        assert_eq!(ok, plan);

        // Stripped hazards come back, so the destructive gate still applies.
        let mut stripped = saved.clone();
        stripped.logical.nodes.iter_mut().for_each(|n| n.hazards.clear());
        rederive(&mut stripped, dialect.as_ref()).unwrap();
        assert!(stripped.is_destructive());

        // Edited SQL is refused.
        let mut edited = saved;
        edited.physical.steps[0].sql = "DROP TABLE important".into();
        let err = rederive(&mut edited, dialect.as_ref()).unwrap_err().to_string();
        assert!(err.contains("does not match its operations"), "{err}");
    }
}
