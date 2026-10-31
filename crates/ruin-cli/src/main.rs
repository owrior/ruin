mod registry;

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use registry::connect;
use ruin_core::lifecycle::{self, Stage};
use ruin_core::{Database, Dialect, Hazard, Plan, PlanOptions, Schema, state};
use ruin_hcl::{FeatureOverrides, FeatureValue, FeatureValues, Loaded};
use serde::Deserialize;

/// Declarative, Terraform-style schema management for SQL databases.
#[derive(Parser)]
#[command(name = "ruin", version)]
struct Cli {
    /// Environment from ruin.toml.
    #[arg(long, short, global = true, default_value = "dev")]
    env: String,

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
    /// Plan between two schema files offline, for any dialect.
    Diff {
        from: PathBuf,
        to: PathBuf,
        /// Target dialect, optionally with a version: `sqlite`, `postgres@14`, `sqlite@3.40`.
        #[arg(long, default_value = "sqlite")]
        dialect: String,
    },
}

#[derive(Debug, Default, Deserialize)]
struct Config {
    #[serde(default)]
    env: BTreeMap<String, EnvConfig>,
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
    fn env_config(&self) -> Result<Option<EnvConfig>> {
        if !self.config.exists() {
            return Ok(None);
        }
        let text = std::fs::read_to_string(&self.config)
            .with_context(|| format!("reading {}", self.config.display()))?;
        let mut config: Config =
            toml::from_str(&text).with_context(|| format!("parsing {}", self.config.display()))?;
        Ok(config.env.remove(&self.env))
    }

    fn url(&self) -> Result<String> {
        if let Some(url) = &self.url {
            return Ok(url.clone());
        }
        match self.env_config()? {
            Some(env) => Ok(env.url),
            None => {
                bail!("no database: pass --url or define [env.{}] in {}", self.env, self.config.display())
            }
        }
    }

    fn schema_path(&self) -> Result<PathBuf> {
        if let Some(path) = &self.schema {
            return Ok(path.clone());
        }
        Ok(self.env_config()?.map(|e| e.schema).unwrap_or_else(default_schema_dir))
    }

    /// Flag overrides: the environment's `[env.X.features]`, then `--feature` on top.
    fn feature_overrides(&self) -> Result<FeatureOverrides> {
        let configured = self.env_config()?.map(|e| e.features).unwrap_or_default();
        let mut values = config_feature_values(&configured, &self.env)?;
        for flag in &self.features {
            let (name, value) = ruin_hcl::parse_flag(flag)?;
            values.insert(name, value);
        }
        Ok(values)
    }

    fn load(&self, path: &Path) -> Result<Loaded> {
        Ok(ruin_hcl::load(path, &self.feature_overrides()?)?)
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
                format!("  {feature}: {stage}\n    next: {}", to.guidance(feature))
            })
        })
        .collect();
    if !lines.is_empty() {
        println!("Migrations in progress:\n{}\n", lines.join("\n"));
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
    Ok(PlanOptions {
        defer_destructive,
        backfills,
        bindings: desired.bindings.clone(),
        feature_stages: desired.stages.clone(),
        recorded_stages: recorded,
    })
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
            print_migrations(&plan);
            print_plan(&plan);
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
            let mut db = connect(&cli.url()?)?;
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
                    let options =
                        plan_options(db.as_mut(), &current, &desired, *apply_non_destructive, *allow_skip)?;
                    ruin_core::plan(&current, &desired.schema, db.dialect(), &options)?
                }
            };
            print_migrations(&plan);
            print_plan(&plan);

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
            if plan.is_empty() {
                return Ok(());
            }
            // A saved plan was already reviewed when it was written.
            if plan_file.is_none() && !auto_approve && !confirm()? {
                println!("Apply cancelled.");
                return Ok(());
            }
            state::apply(db.as_mut(), &plan)?;
            let s = plan.logical.summary();
            println!("\nApply complete! {}.", s.describe("added", "changed", "replaced", "destroyed"));
            if !plan.deferred.is_empty() {
                println!("{} destructive change(s) deferred.", plan.deferred.len());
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
            desired.schema.validate().map_err(anyhow::Error::msg)?;
            print_features(&desired.features);
            println!("Schema is valid: {} table(s).", desired.schema.tables.len());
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
    let plan: Plan = serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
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
    Ok(plan)
}
