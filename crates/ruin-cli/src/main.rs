use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use ruin_core::{Database, Dialect, Hazard, Plan, PlanOptions};
use ruin_hcl::{FeatureValues, Loaded};
use ruin_postgres::PostgresDialect;
use ruin_sqlite::{SqliteDatabase, SqliteDialect};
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

    /// Set a feature flag, overriding ruin.toml: `--feature billing_v2=on`. Repeatable.
    #[arg(long = "feature", short = 'F', global = true, value_name = "NAME=on|off")]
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
    },
    /// Print the live database schema as HCL.
    Dump,
    /// Check schema files for errors without touching a database.
    Validate,
    /// Plan between two schema files offline, for any dialect.
    Diff {
        from: PathBuf,
        to: PathBuf,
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
    features: FeatureValues,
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
    fn feature_overrides(&self) -> Result<FeatureValues> {
        let mut values = self.env_config()?.map(|e| e.features).unwrap_or_default();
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

fn connect(url: &str) -> Result<Box<dyn Database>> {
    if url.starts_with("sqlite:") || url.ends_with(".db") || url.ends_with(".sqlite") {
        return Ok(Box::new(SqliteDatabase::from_url(url)?));
    }
    if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        bail!(
            "the postgres driver is not implemented yet (offline lowering works: `ruin diff --dialect postgres`)"
        );
    }
    bail!("unrecognised database url: {url}")
}

fn dialect_named(name: &str) -> Result<&'static dyn Dialect> {
    match name {
        "sqlite" => Ok(&SqliteDialect),
        "postgres" | "postgresql" => Ok(&PostgresDialect),
        other => bail!("unknown dialect `{other}` (sqlite, postgres)"),
    }
}

fn print_features(features: &FeatureValues) {
    if features.is_empty() {
        return;
    }
    let list: Vec<_> =
        features.iter().map(|(k, v)| format!("{k}={}", if *v { "on" } else { "off" })).collect();
    println!("Features: {}\n", list.join(", "));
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
        println!("SQL ({}):\n", plan.dialect);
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
        Command::Plan { out, non_destructive } => {
            let desired = cli.desired()?;
            let mut db = connect(&cli.url()?)?;
            let current = db.introspect()?;
            let options = PlanOptions { defer_destructive: *non_destructive };
            let plan = ruin_core::plan(&current, &desired.schema, db.dialect(), &options)?;
            print_features(&desired.features);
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

        Command::Apply { plan: plan_file, auto_approve, allow_destructive, apply_non_destructive } => {
            let mut db = connect(&cli.url()?)?;
            let current = db.introspect()?;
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
                    plan
                }
                None => {
                    let desired = cli.desired()?;
                    print_features(&desired.features);
                    let options = PlanOptions { defer_destructive: *apply_non_destructive };
                    ruin_core::plan(&current, &desired.schema, db.dialect(), &options)?
                }
            };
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
            db.execute(&plan.physical)?;
            let s = plan.logical.summary();
            println!("\nApply complete! {} added, {} changed, {} destroyed.", s.create, s.change, s.destroy);
            if !plan.deferred.is_empty() {
                println!("{} destructive change(s) deferred.", plan.deferred.len());
            }
        }

        Command::Dump => {
            let mut db = connect(&cli.url()?)?;
            print!("{}", ruin_hcl::to_hcl(&db.introspect()?));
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
            let plan =
                ruin_core::plan(&from.schema, &to.schema, dialect_named(dialect)?, &PlanOptions::default())?;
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
    if plan.dialect != dialect.name() {
        bail!("{} targets {}, but the database is {}", path.display(), plan.dialect, dialect.name());
    }
    Ok(plan)
}
