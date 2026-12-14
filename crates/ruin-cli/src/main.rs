mod init;
mod registry;

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use registry::{connect, connect_or_create};
use ruin_core::identity::{self, Claim, Identity, Mismatch, PlanIdentity, Stamp};
use ruin_core::lifecycle::{self, Stage};
use ruin_core::{
    Database, DestructiveChange, Dialect, Plan, PlanOptions, Schema, StepKind, prechecks, state,
};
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

    /// Show plans in full: each SQL statement with the locks it takes.
    #[arg(long, short, global = true)]
    verbose: bool,

    /// Plan and apply even where roles ruin's role doesn't trust could run code as it (Postgres:
    /// they can create in a schema on its search path, or own a table or a function ruin runs),
    /// warning instead of refusing. See docs/design/security.md.
    #[arg(long, global = true)]
    allow_untrusted_roles: bool,

    /// Trust this role with code ruin runs (Postgres): what it owns, holds or can create isn't
    /// refused. For a role that is yours (an owner group role, a platform's admin role), where
    /// --allow-untrusted-roles would let everything through. Repeatable; adds to the
    /// environment's `trusted_roles`.
    #[arg(long = "trust-role", global = true, value_name = "ROLE")]
    trust_roles: Vec<String>,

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
        /// Allow lifecycle features to move forward more than one stage at once.
        #[arg(long)]
        allow_skip: bool,
        /// Allow lifecycle features to roll back where their sync would lose the new app version's
        /// writes, or from contract (which recreates the removed structures empty).
        #[arg(long)]
        allow_backward: bool,
        /// Move lifecycle features more than one stage behind through each stage in turn (the
        /// plan shows the first step). Implied for a disposable environment.
        #[arg(long, conflicts_with = "allow_skip")]
        walk: bool,
        /// Exit 0 when there are no changes, 2 when there are, 1 on error (for CI drift checks).
        #[arg(long)]
        detailed_exitcode: bool,
        /// Plan even though the schema files describe nothing and the database has tables.
        #[arg(long)]
        allow_empty_schema: bool,
        /// Plan against a database claimed by another project or environment; applying the plan
        /// records it as this one's.
        #[arg(long)]
        reclaim: bool,
        /// Don't count the existing rows that would violate constraints the plan adds or
        /// tightens (each is a scan of its table; the engine still checks them when applying).
        #[arg(long)]
        skip_prechecks: bool,
    },
    /// Apply a saved plan, or plan and apply in one go.
    ///
    /// Plans containing destructive changes are refused unless one of --allow-destructive or
    /// --apply-non-destructive is given.
    Apply {
        /// Plan file written by `ruin plan --out`.
        plan: Option<PathBuf>,
        #[command(flatten)]
        flags: ApplyFlags,
        /// Leave none of ruin's own tables (`_ruin_meta`, `_ruin_features`) in the database:
        /// for a database built from scratch and shipped (inside an app, say), which ruin never
        /// applies to again. Refused when the schema has lifecycle features or data steps, which
        /// need what those tables record.
        #[arg(long)]
        no_state: bool,
    },
    /// Print the live database schema as HCL.
    ///
    /// Objects ruin can't represent go into an `ignore` block; they are also listed on stderr.
    Dump {
        /// Instead of printing the dump, plan it against the same database: exit 0 when that
        /// shows no changes, 2 (printing the plan) when it does.
        #[arg(long)]
        check: bool,
        /// Instead of the schema, print a `data` block holding TABLE's current rows (keyed by its
        /// primary key, else its first unique key), to adopt existing reference data.
        /// Repeatable.
        #[arg(long, value_name = "TABLE", conflicts_with = "check")]
        data: Vec<String>,
    },
    /// Adopt an existing database: write ruin.toml and the schema files from it, then check that
    /// they plan clean against it.
    ///
    /// Read-only: nothing is written to the database, and it is not claimed (the first `ruin
    /// apply` does that). A password in the URL is written to ruin.toml as `${VAR}`. Objects
    /// ruin can't model, tables left out by --table/--exclude, other migration tools' tables and
    /// views reading any of them go into schema/ignore.hcl, each with the reason. The
    /// environment is `-e` (default dev).
    Init {
        /// The database to adopt, e.g. postgres://app:secret@db/shop. `${VAR}` references are
        /// read from the environment.
        #[arg(long, value_name = "URL")]
        from_db: String,
        /// Directory to write ruin.toml and schema/ into.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
        /// Project name for ruin.toml (see `project`); suggested from the database name if left out.
        #[arg(long)]
        project: Option<String>,
        /// Adopt only tables matching this glob (`*`, `?`); the rest are ignored as "not adopted
        /// yet". Repeatable.
        #[arg(long = "table", value_name = "GLOB")]
        tables: Vec<String>,
        /// Leave tables matching this glob out (ignored as "not adopted yet"). Repeatable.
        #[arg(long, value_name = "GLOB")]
        exclude: Vec<String>,
        /// How to split the schema into files: `table` (one per table), `prefix` (tables sharing a
        /// name prefix before `_` together) or `none` (one schema.hcl).
        #[arg(long, default_value = "table")]
        split: init::Split,
        /// Write over an existing ruin.toml and schema files (only the files init writes; others
        /// are kept, and an existing ruin.toml keeps its other settings).
        #[arg(long)]
        force: bool,
    },
    /// Check schema files for errors without touching a database.
    Validate {
        /// The engine whose rules to check, optionally with a version (`sqlite`, `postgres@14`):
        /// for when the URL doesn't say (it comes from an unset environment variable).
        #[arg(long)]
        dialect: Option<String>,
    },
    /// Show every feature's value in every environment, and migrations in progress.
    ///
    /// Applications read the values applied to their database from its `_ruin_features` table;
    /// `--json` and `--env-exports` are for deploy scripts and services that can't.
    Features {
        /// Also read each environment's database: the stage it recorded and the feature values
        /// its `_ruin_features` table holds.
        #[arg(long)]
        live: bool,
        /// Print the values as JSON (a stable, documented format; `-e` limits it to one
        /// environment).
        #[arg(long, conflicts_with = "env_exports")]
        json: bool,
        /// Print `export NAME=value` lines for one environment (`-e` is required): flags as
        /// true/false, lifecycle features as their stage. With --live, the values the database
        /// holds. For `eval "$(ruin features -e prod --env-exports --prefix APP_)"`.
        #[arg(long)]
        env_exports: bool,
        /// Prefix for the variable names of --env-exports (`APP_` makes `APP_CONTINUITY`).
        #[arg(long, requires = "env_exports", default_value = "")]
        prefix: String,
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

/// How `apply` (and the feature commands that apply) handle confirmation and data loss.
#[derive(clap::Args, Clone, Debug, Default)]
struct ApplyFlags {
    /// Skip the interactive confirmation.
    #[arg(long)]
    auto_approve: bool,
    /// Apply changes that delete data: all of them, or with `=FEATURE` only those belonging to
    /// that lifecycle feature (repeatable, or comma-separated).
    #[arg(
        long,
        value_name = "FEATURE",
        num_args = 0..=1,
        require_equals = true,
        value_delimiter = ',',
        conflicts_with = "apply_non_destructive"
    )]
    allow_destructive: Option<Vec<String>>,
    /// Apply only the non-destructive changes; defer the rest.
    #[arg(long)]
    apply_non_destructive: bool,
    /// Allow lifecycle features to move forward more than one stage at once.
    #[arg(long)]
    allow_skip: bool,
    /// Allow lifecycle features to roll back where their sync would lose the new app version's
    /// writes, or from contract (which recreates the removed structures empty).
    #[arg(long)]
    allow_backward: bool,
    /// Move lifecycle features more than one stage behind through each stage in turn, as
    /// successive applies would (each stage's backfills, data steps and checks, in order).
    /// Implied for a disposable environment.
    #[arg(long, conflicts_with = "allow_skip")]
    walk: bool,
    /// Apply even though the schema files describe nothing and the database has tables.
    #[arg(long)]
    allow_empty_schema: bool,
    /// Apply to a database claimed by another project or environment (see `project` in
    /// ruin.toml), recording it as this one's.
    #[arg(long)]
    reclaim: bool,
    /// Don't count the existing rows that would violate constraints the plan adds or tightens
    /// before applying (each is a scan of its table; the engine still checks them).
    #[arg(long)]
    skip_prechecks: bool,
    /// Postgres: the longest a statement that makes reads or writes wait may wait for its lock
    /// (`lock_timeout`), meanwhile queueing the table's other queries behind it: `2s` (the
    /// default), `500ms`, or `0` to wait as long as it takes.
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    lock_timeout: Option<std::time::Duration>,
    /// How many times a statement (or its transaction) runs again after it waited longer than
    /// --lock-timeout (Postgres) or was rolled back as a deadlock's victim (Postgres, MySQL),
    /// after a pause of 1s, 2s, 4s... (default 5).
    #[arg(long, value_name = "N")]
    lock_retries: Option<u32>,
    /// Pause between batches of backfills, copies, enum value rewrites and data steps
    /// (`250ms`, `2s`), to leave room for replicas and other writers. Overrides the
    /// environment's `batch_pause` in ruin.toml.
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    batch_pause: Option<std::time::Duration>,
    /// Show the plan and stop (set by `feature set/advance --plan-only`).
    #[arg(skip)]
    plan_only: bool,
}

/// `250ms`, `2s`, `1m`, or a bare `0`.
fn parse_duration(s: &str) -> std::result::Result<std::time::Duration, String> {
    let s = s.trim();
    if s == "0" {
        return Ok(std::time::Duration::ZERO);
    }
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (n, unit) = s.split_at(split);
    let n: u64 = n.parse().map_err(|_| format!("`{s}`: expected a number and a unit, like 250ms or 2s"))?;
    match unit.trim() {
        "ms" => Ok(std::time::Duration::from_millis(n)),
        "s" => Ok(std::time::Duration::from_secs(n)),
        "m" => Ok(std::time::Duration::from_secs(n * 60)),
        _ => Err(format!("`{s}`: expected a unit of ms, s or m, like 250ms or 2s")),
    }
}

/// Prints how far long-running batched changes have got, to stderr: once one has run for a few
/// seconds, every few seconds and when it finishes. Short ones stay quiet (apply's summary
/// reports their rows).
fn progress_sink() -> Box<dyn FnMut(&ruin_core::batching::BatchProgress<'_>)> {
    use std::time::{Duration, Instant};
    const EVERY: Duration = Duration::from_secs(3);
    let mut current: Option<(String, Instant, Instant, bool)> = None;
    Box::new(move |p| {
        let now = Instant::now();
        let fresh = current.as_ref().is_none_or(|(label, ..)| label != p.label) || p.batches == 1;
        if fresh {
            current = Some((p.label.to_string(), now, now, false));
        }
        let (_, started, last, printed) = current.as_mut().expect("set above");
        let due = now.duration_since(*last) >= EVERY && now.duration_since(*started) >= EVERY;
        if !(due || (p.done && *printed)) {
            return;
        }
        *last = now;
        *printed = true;
        let mut line = format!("  {}: ", p.label);
        match (p.scanned, p.total) {
            (Some(scanned), Some(total)) => {
                let pct = (scanned as f64 / total.max(scanned) as f64 * 100.0).round();
                line.push_str(&format!("{scanned} of ~{total} rows walked ({pct}%), {} changed", p.changed));
            }
            (Some(scanned), None) => line.push_str(&format!("{scanned} rows walked, {} changed", p.changed)),
            _ => line.push_str(&format!("{} rows changed", p.changed)),
        }
        line.push_str(&format!(
            ", {} batch(es), {}s{}",
            p.batches,
            now.duration_since(*started).as_secs(),
            if p.done { ", done" } else { "" }
        ));
        eprintln!("{line}");
    })
}

impl ApplyFlags {
    /// The lock timeout policy these flags ask for, the defaults filling in the rest.
    fn lock_timeout(&self) -> ruin_core::locks::LockTimeout {
        let default = ruin_core::locks::LockTimeout::default();
        ruin_core::locks::LockTimeout {
            timeout: self.lock_timeout.unwrap_or(default.timeout),
            retries: self.lock_retries.unwrap_or(default.retries),
        }
    }
}

#[derive(Subcommand)]
enum FeatureAction {
    /// Set one or more features' values for an environment in ruin.toml (`[env.X.features]`),
    /// then apply them together, as `ruin apply` would. ruin.toml is restored if the apply fails
    /// or is declined.
    Set {
        name: String,
        /// A stage (off, expand, migrate, contract) for a lifecycle feature; on or off otherwise.
        value: String,
        /// More features to set in the same apply, as further NAME VALUE pairs (`ruin feature set
        /// g off f migrate`): for moves that are only allowed together, such as rolling back a
        /// feature and one that requires it.
        #[arg(value_name = "NAME VALUE")]
        more: Vec<String>,
        /// Show what the move would do (plan, checks, approvals needed) without applying it or
        /// changing ruin.toml.
        #[arg(long, conflicts_with = "auto_approve")]
        plan_only: bool,
        /// Write the value into ruin.local.toml (this checkout only) instead of ruin.toml.
        #[arg(long)]
        local: bool,
        #[command(flatten)]
        flags: ApplyFlags,
    },
    /// Move a lifecycle feature one stage forward from the stage the environment's database has
    /// recorded, writing it into ruin.toml and applying it (see `set`).
    Advance {
        name: String,
        /// Show what the move would do (plan, checks, approvals needed) without applying it or
        /// changing ruin.toml.
        #[arg(long, conflicts_with = "auto_approve")]
        plan_only: bool,
        /// Write the stage into ruin.local.toml (this checkout only) instead of ruin.toml.
        #[arg(long)]
        local: bool,
        #[command(flatten)]
        flags: ApplyFlags,
    },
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
    /// Names the project, so each database records which project and environment it belongs to
    /// and plans refuse a database claimed by another (see `ruin_core::identity`).
    #[serde(default)]
    project: Option<String>,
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
    /// A throwaway database (a personal dev database): destructive changes apply without
    /// `--allow-destructive`, and lifecycle features walk through the stages they are behind.
    #[serde(default)]
    disposable: bool,
    /// The engine, for commands that don't connect (`validate`) when `url` doesn't say: a URL
    /// that is all `${VAR}`, unset where validation runs. Optionally with a version
    /// (`postgres@14`). If the URL does say, the two must agree.
    #[serde(default)]
    dialect: Option<String>,
    /// Lets each checkout's `ruin.local.toml` mark this environment disposable. Without it, the
    /// local file can't, so a stray local file never makes a shared database disposable.
    #[serde(default)]
    allow_local_disposable: bool,
    /// Pause between batches (`250ms`, `2s`) when applying to this environment; `--batch-pause`
    /// overrides it.
    #[serde(default)]
    batch_pause: Option<String>,
    /// Warn instead of refusing where roles ruin's role doesn't trust could run code as it, as
    /// `--allow-untrusted-roles` does (see docs/design/security.md).
    #[serde(default)]
    allow_untrusted_roles: bool,
    /// Roles trusted with code ruin runs, as `--trust-role` (see docs/design/security.md).
    #[serde(default)]
    trusted_roles: Vec<String>,
    /// This environment's section of `ruin.local.toml`, if any.
    #[serde(skip)]
    local: Option<LocalEnv>,
}

/// `ruin.local.toml`: per-checkout settings layered over `ruin.toml`, kept out of version
/// control. Only what is safe to vary per checkout: feature values, `disposable` and
/// `batch_pause`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalConfig {
    #[serde(default)]
    env: BTreeMap<String, LocalEnv>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalEnv {
    #[serde(default)]
    features: BTreeMap<String, toml::Value>,
    #[serde(default)]
    disposable: Option<bool>,
    /// Overrides the environment's `batch_pause` for this checkout.
    #[serde(default)]
    batch_pause: Option<String>,
}

/// Which file a setting comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Committed,
    Local,
}

fn default_schema_dir() -> PathBuf {
    PathBuf::from("schema")
}

impl EnvConfig {
    /// `[env.X.features]` with this checkout's `ruin.local.toml` on top.
    fn effective_features(&self) -> BTreeMap<String, toml::Value> {
        let mut features = self.features.clone();
        if let Some(local) = &self.local {
            features.extend(local.features.clone());
        }
        features
    }

    /// Whether a feature's value comes from `ruin.local.toml` or `ruin.toml` (`None`: neither).
    fn feature_source(&self, feature: &str) -> Option<Source> {
        if self.local.as_ref().is_some_and(|l| l.features.contains_key(feature)) {
            Some(Source::Local)
        } else {
            self.features.contains_key(feature).then_some(Source::Committed)
        }
    }

    /// Whether the environment is disposable, and which file says so.
    fn disposable(&self) -> Option<Source> {
        match self.local.as_ref().and_then(|l| l.disposable) {
            Some(true) => Some(Source::Local),
            Some(false) => None,
            None => self.disposable.then_some(Source::Committed),
        }
    }

    /// The database URL with `${VAR}` references replaced from the environment, so passwords
    /// can stay out of `ruin.toml`. Resolved only when a connection is made.
    fn resolved_url(&self, env_name: &str) -> Result<String> {
        expand_env_vars(&self.url, &|name| std::env::var(name).ok())
            .with_context(|| format!("[env.{env_name}] url"))
    }
}

/// Replaces each `${NAME}` with the variable's value. `$${` writes a literal `${`. Values are
/// inserted as they are: a password placed inside a URL must already be percent-encoded, so
/// prefer putting the whole URL in one variable.
fn expand_env_vars(raw: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Result<String> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        if let Some(after) = rest.strip_prefix("$${") {
            out.push_str("${");
            rest = after;
        } else if let Some(after) = rest.strip_prefix("${") {
            let Some(end) = after.find('}') else { bail!("unterminated `${{` (missing `}}`)") };
            let name = &after[..end];
            if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                bail!("`${{{name}}}` is not a valid environment variable name");
            }
            match lookup(name) {
                Some(value) => out.push_str(&value),
                None => bail!("uses ${{{name}}}, but the environment variable {name} is not set"),
            }
            rest = &after[end + 1..];
        } else {
            out.push('$');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    Ok(out)
}

impl Cli {
    /// ruin.toml, with this checkout's ruin.local.toml (see [`Cli::local_config_path`]) attached
    /// to its environments.
    fn config(&self) -> Result<Config> {
        if !self.config.exists() {
            return Ok(Config::default());
        }
        let text = std::fs::read_to_string(&self.config)
            .with_context(|| format!("reading {}", self.config.display()))?;
        let mut config: Config =
            toml::from_str(&text).with_context(|| format!("parsing {}", self.config.display()))?;
        let local_path = self.local_config_path();
        if !local_path.exists() {
            return Ok(config);
        }
        let local = local_path.display();
        let text = std::fs::read_to_string(&local_path).with_context(|| format!("reading {local}"))?;
        let parsed: LocalConfig = toml::from_str(&text).with_context(|| {
            format!("parsing {local} (it may set only features and disposable, under [env.<name>])")
        })?;
        for (name, env) in parsed.env {
            let Some(committed) = config.env.get_mut(&name) else {
                let names: Vec<String> = config.env.keys().cloned().collect();
                bail!(
                    "{local} has [env.{name}], but {} defines no such environment (environments: {})",
                    self.config.display(),
                    names.join(", ")
                );
            };
            if env.disposable == Some(true) && !committed.allow_local_disposable && !committed.disposable {
                bail!(
                    "{local} marks [env.{name}] disposable, but {config} does not allow that for {name}: a \
                     local file must not make a shared database disposable. If {name} is a throwaway \
                     database in every checkout, set `disposable = true` in [env.{name}] of {config}; if in \
                     some, set `allow_local_disposable = true` there. Otherwise remove the line from {local}.",
                    config = self.config.display()
                );
            }
            committed.local = Some(env);
        }
        Ok(config)
    }

    /// `ruin.local.toml` next to the config (`<stem>.local.toml` for `--config <stem>.toml`).
    fn local_config_path(&self) -> PathBuf {
        let stem = self.config.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        self.config.with_file_name(format!("{stem}.local.toml"))
    }

    /// The local config file's name, for messages.
    fn local_name(&self) -> String {
        self.local_config_path().display().to_string()
    }

    /// The pause between batches: `--batch-pause`, else the environment's `batch_pause` in
    /// ruin.local.toml, else in ruin.toml.
    fn batch_pause(&self, flags: &ApplyFlags) -> Result<std::time::Duration> {
        if let Some(pause) = flags.batch_pause {
            return Ok(pause);
        }
        if !self.uses_env() {
            return Ok(std::time::Duration::ZERO);
        }
        let Some(env) = self.env_config()? else { return Ok(std::time::Duration::ZERO) };
        let local = env.local.as_ref().and_then(|l| l.batch_pause.clone());
        let file = if local.is_some() { self.local_name() } else { self.config.display().to_string() };
        match local.or(env.batch_pause) {
            Some(raw) => parse_duration(&raw)
                .map_err(|e| anyhow::anyhow!("[env.{}] batch_pause ({file}): {e}", self.env_name())),
            None => Ok(std::time::Duration::ZERO),
        }
    }

    /// Whether the environment in use is disposable, as `[env.dev] is disposable (ruin.toml)`.
    /// Never with `--url` alone: the environment's settings describe its own database.
    /// Whether untrusted roles only warn (`--allow-untrusted-roles`, or the environment's
    /// `allow_untrusted_roles`), and where that comes from.
    fn allows_untrusted_roles(&self) -> Result<Option<String>> {
        if self.allow_untrusted_roles {
            return Ok(Some("--allow-untrusted-roles".into()));
        }
        if !self.uses_env() {
            return Ok(None);
        }
        let Some(env) = self.env_config()? else { return Ok(None) };
        Ok(env
            .allow_untrusted_roles
            .then(|| format!("[env.{}] allow_untrusted_roles ({})", self.env_name(), self.config.display())))
    }

    /// The roles trusted by name: `--trust-role`, then the environment's `trusted_roles`.
    fn trusted_roles(&self) -> Result<Vec<String>> {
        let mut roles = self.trust_roles.clone();
        if self.uses_env()
            && let Some(env) = self.env_config()?
        {
            roles.extend(env.trusted_roles.iter().cloned());
        }
        Ok(roles)
    }

    /// How [`Database::untrusted_roles`] judges roles here, before any `ignore` rules.
    fn trust(&self) -> Result<ruin_core::Trust> {
        Ok(ruin_core::Trust {
            allowed: self.allows_untrusted_roles()?.is_some(),
            roles: self.trusted_roles()?,
            ignore: Default::default(),
        })
    }

    fn disposable(&self) -> Result<Option<String>> {
        if !self.uses_env() {
            return Ok(None);
        }
        let Some(env) = self.env_config()? else { return Ok(None) };
        Ok(env.disposable().map(|source| {
            let file = match source {
                Source::Committed => self.config.display().to_string(),
                Source::Local => self.local_name(),
            };
            format!("[env.{}] is disposable ({file})", self.env_name())
        }))
    }

    /// What ruin.local.toml changes for the environment in use, printed by plan and apply so a
    /// forgotten local override is never silent.
    fn print_local_overrides(&self) -> Result<()> {
        if !self.uses_env() {
            return Ok(());
        }
        let Some(env) = self.env_config()? else { return Ok(()) };
        let Some(local) = &env.local else { return Ok(()) };
        let mut items: Vec<String> = local
            .features
            .iter()
            .map(|(name, value)| match env.features.get(name) {
                Some(committed) => {
                    format!("{name} = {} ({} has {})", plain(value), self.config.display(), plain(committed))
                }
                None => format!("{name} = {}", plain(value)),
            })
            .collect();
        if let Some(p) = &local.batch_pause {
            items.push(format!("batch_pause = {p}"));
        }
        if let Some(d) = local.disposable {
            items.push(format!("disposable = {d}"));
        }
        if !items.is_empty() {
            println!("Local overrides ({}, this checkout only): {}\n", self.local_name(), items.join(", "));
        }
        Ok(())
    }

    fn env_name(&self) -> &str {
        self.env.as_deref().unwrap_or("dev")
    }

    /// ` -e <env>` when an environment was named, for commands suggested in messages.
    fn env_flag(&self) -> String {
        self.env.as_ref().map(|e| format!(" -e {e}")).unwrap_or_default()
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
        match self.env_config()? {
            Some(env) => env.resolved_url(self.env_name()),
            None => Err(self.no_env("--url", "<database url>")),
        }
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
    /// ruin.local.toml's, then `--feature` on top.
    fn feature_overrides(&self) -> Result<FeatureOverrides> {
        let configured = if self.uses_env() {
            self.env_config()?.map(|e| e.effective_features()).unwrap_or_default()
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
        if loaded.is_err() && self.uses_env() {
            // The error may come from the environment's feature settings rather than the files.
            let files: Vec<String> = match self.env_config()? {
                Some(env) => [
                    (!env.features.is_empty()).then(|| self.config.display().to_string()),
                    env.local.as_ref().filter(|l| !l.features.is_empty()).map(|_| self.local_name()),
                ]
                .into_iter()
                .flatten()
                .collect(),
                None => Vec::new(),
            };
            if !files.is_empty() {
                return loaded.with_context(|| {
                    format!(
                        "loading {} with the features set in [env.{}.features] of {}",
                        path.display(),
                        self.env_name(),
                        files.join(" and ")
                    )
                });
            }
        }
        Ok(loaded?)
    }

    /// The schema files with lifecycle features at `stages` (a step of a walk), other settings as
    /// for [`Cli::desired`].
    fn desired_at(&self, stages: &lifecycle::Stages) -> Result<Loaded> {
        let mut overrides = self.feature_overrides()?;
        overrides.extend(stages.iter().map(|(f, s)| (f.clone(), s.to_string())));
        Ok(ruin_hcl::load(&self.schema_path()?, &overrides)?)
    }

    fn desired(&self) -> Result<Loaded> {
        self.load(&self.schema_path()?)
    }

    /// Where a lifecycle feature's target stage comes from, for plan output, in order of
    /// precedence: `-F`, ruin.local.toml, the environment's `[env.X.features]` in ruin.toml, or
    /// else the schema's default.
    fn stage_source(&self, feature: &str) -> String {
        if self.features.iter().any(|f| ruin_hcl::parse_flag(f).is_ok_and(|(name, _)| name == feature)) {
            return "-F sets".to_string();
        }
        let source = if self.uses_env() {
            self.env_config().ok().flatten().and_then(|e| e.feature_source(feature))
        } else {
            None
        };
        match source {
            Some(Source::Local) => format!("{} says", self.local_name()),
            Some(Source::Committed) => format!("{} says", self.config.display()),
            None => "the schema files say".to_string(),
        }
    }
}

/// A feature value from a config file as written, without TOML's quotes.
fn plain(value: &toml::Value) -> String {
    match value {
        toml::Value::String(s) => s.clone(),
        other => other.to_string(),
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

/// Lifecycle features this plan moves, or that are mid-migration, with what to do next (unless
/// `next` is false: a step of a walk before its last). `env_flag` is the `-e <env>` to put in
/// suggested commands (empty for the default); `source` says where a feature's target stage
/// comes from (`ruin.toml says`).
fn print_migrations(plan: &Plan, env_flag: &str, source: &dyn Fn(&str) -> String, next: bool) {
    let lines: Vec<String> = plan
        .feature_stages
        .iter()
        .filter_map(|(feature, &to)| {
            let from = plan.recorded_stages.get(feature).copied().unwrap_or(Stage::Off);
            let moving = from != to;
            let in_progress = matches!(to, Stage::Expand | Stage::Migrate);
            (moving || in_progress).then(|| {
                let stage = if moving {
                    let verb = if to < from { "rolls it back" } else { "moves it" };
                    format!("{} {to}; the database recorded {from}: applying {verb} to {to}", source(feature))
                } else {
                    format!("at {to} (the database agrees)")
                };
                match next {
                    true => format!(
                        "  {feature}: {stage}\n    next: {}",
                        to.guidance_after(from, feature, env_flag)
                    ),
                    false => format!("  {feature}: {stage}"),
                }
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
             Apply with --allow-destructive={feature} to finish the move.\n"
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

/// The constraints `replaces` carries to new columns, for features this plan moves past off (to
/// expand, or further with a skip), where they are created: their names (derived from the old ones, hashed when too long) are
/// otherwise first seen at `ruin feature finish`, which writes them into the files.
fn print_carried(loaded: &Loaded, recorded: &lifecycle::Stages) {
    let entering = |f: &str| {
        loaded.stages.get(f).is_some_and(|s| *s > Stage::Off)
            && recorded.get(f).copied().unwrap_or(Stage::Off) == Stage::Off
    };
    let lines: Vec<String> = loaded
        .carried
        .iter()
        .filter(|c| entering(&c.feature))
        .map(|c| format!("  {} ({}): {} {} -> {}", c.table, c.feature, c.kind, c.source, c.name))
        .collect();
    if !lines.is_empty() {
        println!(
            "Constraints carried to the new columns (created at expand; `ruin feature finish` writes them \
             into the files under these names):\n{}\n",
            lines.join("\n")
        );
    }
}

/// Data steps that this plan does not run, and why: waiting for their stage, a gate, skipped, or
/// changed after they ran (a warning: they never run again). Steps that run are in the plan.
fn print_steps(plan: &Plan) {
    use ruin_core::steps::Status;
    let mut notes = Vec::new();
    let mut warnings = Vec::new();
    for state in &plan.steps {
        let name = match &state.when {
            Some(when) => format!("{} ({when})", state.name),
            None => state.name.clone(),
        };
        match &state.status {
            Status::Waiting(_) | Status::AwaitingGate | Status::Missed(_) => {
                notes.push(format!("  {name}: {}", state.status))
            }
            Status::Done { changed: true, at, .. } => warnings.push(format!(
                "Warning: step {} changed after it ran on this database ({}); it will not run again. Give it a \
                 new name to run the new SQL.",
                state.name,
                ruin_core::identity::display_time(at)
            )),
            Status::Restart => warnings.push(format!(
                "Warning: step {} changed since an interrupted run; it starts over from the first batch.",
                state.name
            )),
            Status::Rerun => warnings.push(format!(
                "Warning: step {} runs again: it ran before a constraint that then failed to go in, and what that \
                 run changed is still changed.",
                state.name
            )),
            _ => {}
        }
    }
    if !notes.is_empty() {
        println!("Data steps not run by this plan:\n{}\n", notes.join("\n"));
    }
    for w in &warnings {
        println!("{w}");
    }
    if !warnings.is_empty() {
        println!();
    }
}

/// The lifecycle targets to apply in turn (see `lifecycle::walk`) when walking is allowed and
/// some feature is more than one stage behind; empty when one plan does it. An empty database
/// needs no walk (it may skip stages: there is nothing to migrate), and `--allow-skip` jumps.
fn walk_steps(
    recorded: &lifecycle::Stages,
    desired: &Loaded,
    current: &Schema,
    allow_skip: bool,
    walk: bool,
) -> Vec<lifecycle::Stages> {
    if !walk || allow_skip || current.tables.is_empty() {
        return Vec::new();
    }
    lifecycle::walk(recorded, &desired.stages, &desired.requires).unwrap_or_default()
}

/// A walk through several lifecycle stages, for output.
struct Walk {
    steps: Vec<lifecycle::Stages>,
    recorded: lifecycle::Stages,
    /// Why it walks: `--walk`, or `[env.dev] is disposable (ruin.toml)`.
    why: String,
}

impl Walk {
    fn new(
        steps: &[lifecycle::Stages],
        recorded: &lifecycle::Stages,
        disposable: Option<&str>,
    ) -> Option<Walk> {
        (steps.len() > 1).then(|| Walk {
            steps: steps.to_vec(),
            recorded: recorded.clone(),
            why: disposable.map_or_else(|| "--walk".to_string(), str::to_string),
        })
    }

    fn stage(stages: &lifecycle::Stages, feature: &str) -> Stage {
        stages.get(feature).copied().unwrap_or(Stage::Off)
    }

    /// What step `i` moves: `f: off -> expand, g: migrate -> contract`.
    fn moves(&self, i: usize) -> String {
        let before = if i == 0 { &self.recorded } else { &self.steps[i - 1] };
        self.steps[i]
            .iter()
            .filter(|(f, s)| Self::stage(before, f) != **s)
            .map(|(f, s)| format!("{f}: {} -> {s}", Self::stage(before, f)))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn print_header(&self, i: usize) {
        if i == 0 {
            let last = &self.steps[self.steps.len() - 1];
            let paths: Vec<String> = last
                .keys()
                .filter_map(|f| {
                    let mut path = vec![Self::stage(&self.recorded, f)];
                    for step in &self.steps {
                        let s = Self::stage(step, f);
                        if path.last() != Some(&s) {
                            path.push(s);
                        }
                    }
                    (path.len() > 2).then(|| {
                        format!("{f} {}", path.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" -> "))
                    })
                })
                .collect();
            println!(
                "Walking {} one stage at a time, as successive applies would ({}): {} steps.\n",
                paths.join(", "),
                self.why,
                self.steps.len()
            );
        } else {
            println!();
        }
        println!("Step {} of {}: {}\n", i + 1, self.steps.len(), self.moves(i));
    }

    /// The steps after the first, for a plan that shows only the first.
    fn print_rest(&self) {
        let rest: Vec<String> =
            (1..self.steps.len()).map(|i| format!("step {}: {}", i + 1, self.moves(i))).collect();
        println!("\nThen {}. Each step is planned once the one before it is applied.", rest.join("; "));
    }
}

/// Where a feature's target stage comes from, for step `i` of a walk (see [`Cli::stage_source`]).
fn walk_source(cli: &Cli, walk: Option<&Walk>, i: usize, feature: &str) -> String {
    let source = cli.stage_source(feature);
    match walk {
        Some(w) if i + 1 < w.steps.len() => {
            let last = Walk::stage(&w.steps[w.steps.len() - 1], feature);
            if Walk::stage(&w.steps[i], feature) == last {
                source
            } else {
                format!("{source} {last}; step {} of the walk targets", i + 1)
            }
        }
        _ => source,
    }
}

/// The command that brings the database in line with the schema files, with the flags it needs.
/// `covered`: the environment is disposable and the plan raised no other-checkout hazard, so
/// data loss needs no flag.
fn fix_command(
    cli: &Cli,
    plan: &Plan,
    steps: &[lifecycle::Stages],
    recorded: &lifecycle::Stages,
    disposable: bool,
    covered: bool,
) -> String {
    let mut cmd = format!("ruin apply{}", cli.env_flag());
    let walking = steps.len() > 1;
    if walking && !disposable {
        cmd.push_str(" --walk");
    }
    if !covered {
        let mut features = destructive_features(plan);
        // A walk's contract step comes later: it needs its feature's approval too.
        if let Some(last) = steps.last().filter(|_| walking) {
            for (f, s) in last {
                if *s == Stage::Contract && recorded.get(f).copied().unwrap_or(Stage::Off) < Stage::Contract {
                    features.push(f.clone());
                }
            }
        }
        features.sort();
        features.dedup();
        if plan.destructive_changes().iter().any(|c| c.features.is_empty()) {
            cmd.push_str(" --allow-destructive");
        } else if !features.is_empty() {
            cmd.push_str(&format!(" --allow-destructive={}", features.join(",")));
        }
    }
    cmd
}

/// One line on how the database differs from the schema files: only behind them (and the
/// command that catches up), or with objects the files don't declare, named, which applying
/// would drop (from another branch, or made by hand).
fn print_divergence(plan: &Plan, steps: &[lifecycle::Stages], recorded: &lifecycle::Stages, fix: &str) {
    let d = ruin_core::divergence::divergence(plan);
    let target = steps.last().unwrap_or(&plan.feature_stages);
    let at = |stages: &lifecycle::Stages, f: &str| stages.get(f).copied().unwrap_or(Stage::Off);
    let moves: Vec<String> = target
        .iter()
        .filter(|(f, s)| at(recorded, f) != **s)
        .map(|(f, s)| format!("{f} {} -> {s}", at(recorded, f)))
        .collect();
    // Flags apps read whose value changes (rows written for the first time are not "behind").
    let flags: Vec<String> = plan
        .feature_changes
        .iter()
        .filter_map(|c| match &c.from {
            Some(from) if c.to.kind == ruin_core::features::Kind::Flag => {
                Some(format!("{} {from} -> {}", c.name, c.to))
            }
            _ => None,
        })
        .collect();
    if d.is_empty() && moves.is_empty() && flags.is_empty() {
        return;
    }
    let mut behind = Vec::new();
    let described = d.describe_behind();
    if !described.is_empty() {
        behind.push(described);
    }
    if !moves.is_empty() {
        behind.push(format!("lifecycle {}", moves.join(", ")));
    }
    if !flags.is_empty() {
        behind.push(format!("flag {}", flags.join(", ")));
    }
    if d.extra.is_empty() {
        println!("\nYour database is behind the schema files: {}. Run: {fix}", behind.join("; "));
        return;
    }
    println!(
        "\nThe database has objects the schema files don't declare: {}. They may come from another branch \
         (applying that branch's files keeps them) or have been made by hand; applying these files drops them.",
        d.describe_extra(8)
    );
    let finished: Vec<String> = recorded
        .iter()
        .filter(|(f, s)| **s != Stage::Off && !plan.feature_stages.contains_key(*f))
        .map(|(f, s)| format!("{f} (at {s})"))
        .collect();
    if !finished.is_empty() {
        println!(
            "The database recorded lifecycle feature(s) {} that the schema files no longer declare (finished?): \
             what applying drops may be the old structures left from before.",
            finished.join(", ")
        );
    }
    if !behind.is_empty() {
        println!("It is also behind the schema files: {}.", behind.join("; "));
    }
    println!("To match these files: {fix}");
}

/// Refuses to expand a lifecycle feature whose schema can't reach contract (what `ruin validate`
/// checks): the migration would start and have no way to finish. A feature already past off
/// gets a warning instead, so the fix can still be planned.
fn check_reaches_contract(cli: &Cli, recorded: &lifecycle::Stages, desired: &Loaded) -> Result<()> {
    for (feature, &to) in &desired.stages {
        if to == Stage::Off || to == Stage::Contract {
            continue;
        }
        match contract_reach(cli, feature, desired)? {
            ContractReach::Alone => {}
            ContractReach::WithOthers(others) => println!(
                "Warning: feature {feature} reaches contract only once {} reach(es) contract too: contract \
                 them first, or together.\n",
                others.join(", ")
            ),
            ContractReach::Never(e) if recorded.get(feature).copied().unwrap_or(Stage::Off) == Stage::Off => {
                bail!(
                    "feature {feature} cannot reach contract: {e}\nExpanding it would start a migration that \
                     can't finish; fix the schema first (`ruin validate` checks every lifecycle feature)."
                );
            }
            ContractReach::Never(e) => {
                println!("Warning: feature {feature} cannot reach contract until the schema is fixed: {e}\n")
            }
        }
    }
    Ok(())
}

/// Whether a lifecycle feature's schema loads at contract.
enum ContractReach {
    /// On its own, the other features at their configured stages.
    Alone,
    /// Only with these other features (every one short of contract) at contract too: a view
    /// `until` one of them reading a column `until` this one, say.
    WithOthers(Vec<String>),
    /// Not even then; the error at contract on its own.
    Never(anyhow::Error),
}

/// Loads the schema with `feature` at contract, with the features it requires (transitively),
/// which must be there first; the other features keep their configured stages (ruin.toml,
/// ruin.local.toml or `-F`). Then with every lifecycle feature short of contract at contract too.
fn contract_reach(cli: &Cli, feature: &str, desired: &Loaded) -> Result<ContractReach> {
    let mut alone = lifecycle::Stages::new();
    let mut todo = vec![feature.to_string()];
    while let Some(f) = todo.pop() {
        if alone.insert(f.clone(), Stage::Contract).is_none() {
            todo.extend(desired.requires.get(&f).into_iter().flatten().map(|(o, _)| o.clone()));
        }
    }
    let Err(e) = cli.desired_at(&alone) else { return Ok(ContractReach::Alone) };
    let others: Vec<String> = desired
        .stages
        .iter()
        .filter(|(f, s)| !alone.contains_key(*f) && **s < Stage::Contract)
        .map(|(f, _)| f.clone())
        .collect();
    if others.is_empty() {
        return Ok(ContractReach::Never(e));
    }
    let mut all = alone;
    all.extend(others.iter().map(|f| (f.clone(), Stage::Contract)));
    Ok(match cli.desired_at(&all) {
        Ok(_) => ContractReach::WithOthers(others),
        Err(_) => ContractReach::Never(e),
    })
}

/// `ruin validate` at every stage of each lifecycle feature other than the one the environment
/// sets, the other features held at theirs (not the cross product of all stages: those can't
/// occur in one environment): the schema files load, and the schema is valid, there too (views
/// derived for the stage, views over them reading columns they still have). Contract is taken
/// with the features it needs at contract too, as [`contract_reach`] does, and any stage past
/// off with what the feature `requires`. Combinations `requires` still rules out are skipped.
/// Returns the read-only warnings of derived views at those stages (see
/// docs/design/view-switching.md), which the environment's own stage doesn't show.
fn validate_stages(
    cli: &Cli,
    desired: &Loaded,
    dialect: Option<&dyn ruin_core::Dialect>,
) -> Result<Vec<String>> {
    let mut warnings = std::collections::BTreeSet::new();
    for (feature, value) in &desired.features {
        let FeatureValue::Stage(now) = value else { continue };
        for stage in [Stage::Off, Stage::Expand, Stage::Migrate, Stage::Contract] {
            if stage == *now {
                continue;
            }
            let mut stages = desired.stages.clone();
            stages.insert(feature.clone(), stage);
            if stage == Stage::Contract {
                match contract_reach(cli, feature, desired)? {
                    ContractReach::Alone => {}
                    // Reported by the caller.
                    ContractReach::Never(_) => continue,
                    ContractReach::WithOthers(others) => {
                        stages.extend(others.into_iter().map(|o| (o, Stage::Contract)));
                    }
                }
            }
            // What the feature requires to leave off, at the stage it requires at least.
            if stage > Stage::Off {
                let mut todo = vec![feature.clone()];
                while let Some(f) = todo.pop() {
                    for (other, need) in desired.requires.get(&f).into_iter().flatten() {
                        let s = stages.entry(other.clone()).or_insert(Stage::Off);
                        if *s < *need {
                            *s = *need;
                            todo.push(other.clone());
                        }
                    }
                }
            }
            if !lifecycle::unmet_requirements(&stages, &desired.requires).is_empty() {
                continue;
            }
            let at = || format!("feature {feature} at {stage}");
            let loaded = cli.desired_at(&stages).with_context(at)?;
            match dialect {
                Some(d) => ruin_core::validate::validate_for(&loaded.schema, d).with_context(at)?,
                None => loaded.schema.validate().map_err(anyhow::Error::msg).with_context(at)?,
            }
            warnings.extend(
                loaded
                    .warnings
                    .into_iter()
                    .filter(|w| w.contains("read-only through the view") && !desired.warnings.contains(w)),
            );
        }
    }
    Ok(warnings.into_iter().collect())
}

/// `--allow-skip` and `--allow-backward` as given.
#[derive(Clone, Copy, Default)]
struct StageMoves {
    /// Lifts [`lifecycle::Refusal::Skip`]: forward more than one stage.
    skip: bool,
    /// Lifts [`lifecycle::Refusal::LossyRollback`] and [`lifecycle::Refusal::FromContract`].
    backward: bool,
}

impl StageMoves {
    /// The overrides for `transitions`. `--allow-skip` used to lift backward refusals too; it
    /// still does, with a deprecation warning, when one of them is what it lifts. A
    /// `requires` refusal is never lifted.
    fn overrides(self, recorded: &lifecycle::Stages, desired: &Loaded) -> lifecycle::Overrides {
        use lifecycle::Refusal;
        let backward_refused =
            lifecycle::refusals(recorded, &desired.stages, &desired.pairs, &desired.requires)
                .iter()
                .any(|r| matches!(r.kind, Refusal::LossyRollback | Refusal::FromContract));
        let deprecated = backward_refused && self.skip && !self.backward;
        if deprecated {
            println!(
                "Warning: --allow-skip permitting a backward stage move is deprecated; pass --allow-backward \
                 instead.\n"
            );
        }
        lifecycle::Overrides { skip: self.skip, backward: self.backward || deprecated }
    }
}

/// Planning inputs for lifecycle features: enforces the one-step rule against the stages the
/// database recorded, and picks the backfills the transitions trigger.
fn plan_options(
    db: &mut dyn Database,
    current: &Schema,
    desired: &Loaded,
    defer_destructive: bool,
    moves: StageMoves,
) -> Result<PlanOptions> {
    let recorded = state::read_feature_stages(db)?;
    let empty = current.tables.is_empty();
    let overrides = if empty { lifecycle::Overrides::default() } else { moves.overrides(&recorded, desired) };
    let transitions = lifecycle::transitions(
        &recorded,
        &desired.stages,
        &desired.pairs,
        &desired.requires,
        empty,
        overrides,
    )?;
    lifecycle::refuse_star_views(&recorded, &desired.stages, &desired.star_views)?;
    let backfills = lifecycle::due_backfills(&transitions, &desired.backfills).into_iter().cloned().collect();
    let verifications = lifecycle::due_verifications(&transitions, &desired.schema, &desired.bindings);
    for warning in lifecycle::stale_copy_defaults(current, &desired.schema, &desired.backfills) {
        println!("Warning: {warning}\n");
    }
    Ok(PlanOptions {
        defer_destructive,
        backfills,
        verifications,
        bindings: desired.bindings.clone(),
        feature_stages: desired.stages.clone(),
        recorded_stages: recorded,
        existing_columns: desired.existing_columns.clone(),
        flags: desired.flags(),
        uncast_derived_views: false,
    })
}

/// Whether applying `plan` changes the stages recorded in the database or the feature values
/// apps read (`_ruin_features`), even with no DDL to run (e.g. a `tighten` whose column is
/// already relaxed, or a flag only the app reads).
fn moves_features(plan: &Plan) -> bool {
    !plan.feature_changes.is_empty()
        || plan.feature_stages.iter().any(|(feature, stage)| {
            plan.recorded_stages.get(feature).copied().unwrap_or(Stage::Off) != *stage
        })
}

/// Whether `ruin apply` would do anything: run DDL, record a stage or feature value, or (with
/// deferral) leave changes behind. Exit status 2 under `plan --detailed-exitcode`.
fn has_changes(plan: &Plan) -> bool {
    !plan.is_empty() || moves_features(plan) || !plan.deferred.is_empty() || claim_pending(plan)
}

/// The rows of `_ruin_features` the plan writes (feature values apps read), if any.
fn print_feature_changes(plan: &Plan) {
    if plan.feature_changes.is_empty() {
        return;
    }
    println!("\nFeature values for applications (_ruin_features):");
    for change in &plan.feature_changes {
        let note = if change.before_ddl() && !plan.is_empty() {
            "  (written before the schema changes)"
        } else {
            ""
        };
        println!("  {change}{note}");
    }
}

/// Whether applying would write the database's identity record: it is unclaimed, or a
/// `--reclaim` takes it over. Pipelines that apply only on changes must still claim it.
fn claim_pending(plan: &Plan) -> bool {
    plan.identity.as_ref().is_some_and(|i| match &i.recorded {
        None => true,
        Some(rec) => rec.project != i.target.project || (i.target.env.is_some() && rec.env != i.target.env),
    })
}

/// Refuses to plan schema files that describe nothing against a database that has tables, views
/// or enums ruin manages: that is almost always a wrong schema path or environment, and the plan
/// would drop everything.
fn guard_empty_schema(cli: &Cli, desired: &Schema, current: &Schema, allow: bool) -> Result<()> {
    use ruin_core::ObjectKind;
    if allow || !desired.tables.is_empty() || !desired.views.is_empty() || !desired.enums.is_empty() {
        return Ok(());
    }
    let ignored = |kind, name: &String| desired.ignore.matches(kind, name);
    let managed: Vec<&String> = current
        .tables
        .keys()
        .filter(|t| !ignored(ObjectKind::Table, t))
        .chain(current.views.keys().filter(|v| !ignored(ObjectKind::View, v)))
        .chain(current.enums.keys())
        .collect();
    if managed.is_empty() {
        return Ok(());
    }
    let mut names: Vec<String> = managed.iter().take(5).map(|n| n.to_string()).collect();
    if managed.len() > 5 {
        names.push(format!("and {} more", managed.len() - 5));
    }
    bail!(
        "the schema files ({}) describe no tables, views or enums, but the database ({}) has {}: \
         planning would drop them all. This is usually the wrong schema path or environment. Pass \
         --allow-empty-schema if you really mean to empty the database.",
        cli.schema_path()?.display(),
        cli.env_name(),
        names.join(", ")
    )
}

/// The claim this run targets: ruin.toml's `project`, with the environment unless `--url`
/// replaced the environment's database without naming it. `None` without a project.
fn target_claim(cli: &Cli) -> Result<Option<Claim>> {
    let Some(project) = cli.config()?.project else { return Ok(None) };
    Ok(Some(Claim { project, env: cli.uses_env().then(|| cli.env_name().to_string()) }))
}

/// Who is running ruin, from which checkout, now.
fn current_stamp(cli: &Cli, env: Option<String>) -> Stamp {
    let user = whoami::username().unwrap_or_else(|_| "unknown".into());
    let host = whoami::hostname().unwrap_or_else(|_| "unknown".into());
    let from = std::fs::canonicalize(&cli.config)
        .or_else(|_| std::env::current_dir())
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    Stamp { env, by: format!("{user}@{host}"), from, at: identity::rfc3339(secs) }
}

/// The database identity guard's findings for one run.
struct IdentityCheck {
    /// What this run targets; `None` when ruin.toml names no project (nothing is checked).
    target: Option<Claim>,
    /// The database's record before this run.
    recorded: Option<Identity>,
    /// This run.
    me: Stamp,
}

impl IdentityCheck {
    /// The record to write after applying, if it changes anything worth writing: always after
    /// changes ran (`applied`), else only to claim a database.
    fn after_apply(&self, applied: bool) -> Option<Identity> {
        let target = self.target.as_ref()?;
        let claiming = self.recorded.as_ref().is_none_or(|r| {
            identity::check(Some(r), target).is_some() || (r.env.is_none() && target.env.is_some())
        });
        (applied || claiming).then(|| identity::after_apply(self.recorded.as_ref(), target, &self.me))
    }

    /// Writes the record after an apply and says when it claimed the database.
    fn record(&self, db: &mut dyn Database, applied: bool) -> Result<()> {
        let Some(new) = self.after_apply(applied) else { return Ok(()) };
        identity::write(db, &new)?;
        let was = self.recorded.as_ref().map(Identity::claim);
        if was.as_ref() != Some(&new.claim()) {
            match was {
                None => println!("Claimed this database for {}.", new.claim()),
                Some(was) => println!("Recorded this database as belonging to {} (was {was}).", new.claim()),
            }
        }
        Ok(())
    }

    /// For a saved plan: what it was made for.
    fn plan_identity(&self) -> Option<PlanIdentity> {
        Some(PlanIdentity {
            target: self.target.clone()?,
            recorded: self.recorded.as_ref().map(Identity::claim),
        })
    }

    /// The hazard for a plan that drops or rebuilds objects in a database this project and
    /// environment's, but last applied by someone else or from another checkout: per-engineer
    /// databases all have the same environment name, so this is what notices a URL pointing at
    /// a teammate's (or a shared) database.
    fn other_checkout_hazard(&self, plan: &Plan) -> Option<String> {
        let target = self.target.as_ref()?;
        let recorded = self.recorded.as_ref()?;
        if identity::check(Some(recorded), target).is_some()
            || recorded.last_applied.same_checkout(&self.me)
            || !drops_or_rebuilds(plan)
        {
            return None;
        }
        let history = if recorded.claimed == recorded.last_applied {
            format!("created and last applied {}", recorded.last_applied.describe())
        } else {
            format!(
                "created {}; last applied {}",
                recorded.claimed.describe(),
                recorded.last_applied.describe()
            )
        };
        Some(format!(
            "! This plan drops or rebuilds objects in a database {history}, not from this checkout ({} as {}): \
             is this the right database?",
            self.me.from, self.me.by
        ))
    }
}

fn capitalized(s: &str) -> String {
    let mut chars = s.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// Whether the plan drops or rebuilds anything (or defers doing so).
fn drops_or_rebuilds(plan: &Plan) -> bool {
    !plan.deferred.is_empty() || plan.logical.ops().any(|op| matches!(op.symbol(), '-' | '±'))
}

/// The database identity guard: compares the database's record (project, environment) with
/// this run's, and refuses a mismatch unless `reclaim`. Prints notes about an unclaimed
/// database that already has objects, or one claimed although ruin.toml names no project.
/// `verb` is the command, for messages.
fn check_identity(
    cli: &Cli,
    db: &mut dyn Database,
    current: &Schema,
    reclaim: bool,
    verb: &str,
) -> Result<IdentityCheck> {
    let target = target_claim(cli)?;
    let recorded = identity::read(db)?;
    let me = current_stamp(cli, target.as_ref().and_then(|t| t.env.clone()));
    let config = cli.config.display();
    let Some(want) = &target else {
        if let Some(rec) = &recorded {
            println!(
                "Note: this database is claimed by {} (last applied {}), but {config} names no `project`, \
                 so ruin does not check it belongs here.\n",
                rec.claim(),
                rec.last_applied.describe()
            );
        }
        return Ok(IdentityCheck { target, recorded, me });
    };
    let url_source = if cli.url.is_some() {
        "--url".to_string()
    } else {
        format!("the url of [env.{}] in {config}", cli.env_name())
    };
    match identity::check(recorded.as_ref(), want) {
        None if recorded.is_none() => {
            let mut objects: Vec<&String> =
                current.tables.keys().chain(current.views.keys()).chain(current.enums.keys()).collect();
            if !objects.is_empty() {
                let more = objects.len().saturating_sub(5);
                objects.truncate(5);
                let names = objects.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ");
                let more = if more > 0 { format!(" and {more} more") } else { String::new() };
                println!(
                    "! claims this database: it already has objects ({names}{more}) but no record of \
                     the project it belongs to. Applying claims it for {want}. If it is not this \
                     environment's database, stop and check {url_source}.\n"
                );
            }
        }
        None => {}
        Some(mismatch) => {
            let (recorded_claim, problem) = match &mismatch {
                Mismatch::Project { recorded, .. } => (
                    recorded,
                    format!(
                        "this database belongs to project {} (claimed by {}), but {config} is project {}",
                        recorded.project,
                        recorded.env.as_deref().map_or("--url".to_string(), |e| format!("env {e}")),
                        want.project
                    ),
                ),
                Mismatch::Env { recorded, target } => (
                    recorded,
                    format!(
                        "this database was claimed by env {} of project {}, but this run uses env {}",
                        recorded.env.as_deref().unwrap_or_default(),
                        recorded.project,
                        target.env.as_deref().unwrap_or_default()
                    ),
                ),
            };
            let last = recorded.as_ref().map(|r| r.last_applied.describe()).unwrap_or_default();
            if !reclaim {
                bail!(
                    "refusing to {verb}: {problem}. It was last applied {last}.\n\n\
                     {} probably points at the wrong database. If this database really belongs to {want} \
                     now (say the environment was renamed), pass --reclaim to record that.",
                    capitalized(&url_source)
                );
            }
            println!(
                "Note: --reclaim: {problem}. Applying records it as belonging to {want} (it was {recorded_claim}).\n"
            );
        }
    }
    Ok(IdentityCheck { target, recorded, me })
}

/// What `ruin dump` left out of the schema and put in its `ignore` block, on stderr.
fn print_unmanaged(schema: &Schema) {
    let owned: Vec<String> = schema
        .extension_objects
        .iter()
        .map(|o| format!("  - {} {} (extension {})", o.kind, o.name, o.extension))
        .collect();
    if !owned.is_empty() {
        eprintln!(
            "ruin dump: {} object(s) owned by extensions are left out (the extension manages them):\n{}",
            owned.len(),
            owned.join("\n")
        );
    }
    let refused: Vec<String> =
        schema.unmanaged.iter().filter(|u| u.refused).map(|u| format!("  - {u}")).collect();
    if refused.is_empty() {
        return;
    }
    eprintln!(
        "ruin dump: {} object(s) ruin can't represent are left unmanaged, in the dump's `ignore` block:\n{}",
        refused.len(),
        refused.join("\n")
    );
    let implied: Vec<String> = schema
        .unmanaged
        .iter()
        .filter(|u| !u.refused && u.reason.is_some())
        .map(|u| format!("  - {u}"))
        .collect();
    if !implied.is_empty() {
        eprintln!("and, as a consequence:\n{}", implied.join("\n"));
    }
}

/// Engines without transactional DDL (MySQL) can't roll a failed plan back.
fn print_atomicity(dialect: &dyn Dialect, plan: &Plan) {
    if !dialect.capabilities().transactional_ddl && !plan.is_empty() {
        println!(
            "\nNote: {} commits each DDL statement on its own, so if a step fails the earlier ones stay \
             applied. Fix the cause and run `ruin apply` again: it plans from where the database is.",
            dialect.name()
        );
        let sql_steps = plan.logical.ops().any(|op| {
            matches!(op, ruin_core::LogicalOp::RunStep { step, .. } if matches!(step.action, ruin_core::steps::Action::Sql { .. }))
        });
        if sql_steps {
            println!(
                "Data steps run in a transaction with their record, but DDL inside a step's SQL commits on \
                 its own there too."
            );
        }
    }
}

/// `-v`: plans show each statement's locks (see `print_plan`).
static VERBOSE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn print_plan(plan: &Plan, dialect: &dyn Dialect) {
    if plan.is_empty() {
        if !plan.feature_changes.is_empty() {
            println!("No schema changes.");
        } else if plan.deferred.is_empty() && claim_pending(plan) {
            println!("No schema changes. Applying records this database's claim (see above).");
        } else if plan.deferred.is_empty() {
            println!("No changes. The database matches the schema.");
        } else {
            println!("No non-destructive changes.");
        }
    } else {
        let verbose = VERBOSE.load(std::sync::atomic::Ordering::Relaxed);
        println!("ruin will perform the following actions:\n");
        println!("{}\n", plan.explain(dialect.capabilities()));
        if let Some(note) =
            dialect.lock_note().filter(|_| plan.physical.steps.iter().any(|s| !s.locks.is_empty()))
        {
            println!("Note: {note}\n");
        }
        if verbose {
            println!(
                "SQL ({} {}), with the locks each statement takes:\n",
                plan.dialect, plan.dialect_version
            );
            print!("{}", plan.physical.to_sql_with_locks());
        } else {
            println!("SQL ({} {}; `-v` shows each statement's locks):\n", plan.dialect, plan.dialect_version);
            print!("{}", plan.physical.to_sql());
        }
    }
    for note in &plan.notes {
        println!("\nNote: {note}.");
    }
    if !plan.deferred.is_empty() {
        println!("\nDeferred destructive changes (not in this plan):");
        for d in &plan.deferred {
            println!("  - {d}");
        }
    }
}

/// Runs the plan's checks (e.g. "column has no NULL rows" before contract) against the
/// database now, returning the failures. Apply runs them again inside the plan. With
/// `prechecked`, the NOT NULL verifications are left to the constraint pre-checks, which report
/// them with the offending rows (and know when this plan fills the column first).
fn failed_checks(db: &mut dyn Database, plan: &Plan, prechecked: bool) -> Result<Vec<String>> {
    let mut failures = Vec::new();
    // Checks after the plan's first change describe the database the changes before them make
    // (a transform reading a lookup table the plan creates and fills): apply runs them in place.
    let first_change = plan
        .logical
        .nodes
        .iter()
        .position(|n| !checks_start_state(Some(&n.op), false))
        .unwrap_or(plan.logical.nodes.len());
    for step in &plan.physical.steps {
        let op = plan.logical.nodes.get(step.node).map(|n| &n.op);
        if step.node > first_change || !checks_start_state(op, prechecked) {
            continue;
        }
        if let StepKind::Check { expect, message } = &step.kind {
            match db.query_scalar(&step.sql) {
                Ok(got) if got.as_deref().unwrap_or_default() == expect => {}
                Ok(got) => failures.push(format!("{message} (found {})", got.unwrap_or_default())),
                // A uniqueness check that cannot run found no duplicate: say what failed instead.
                Err(e) => match op {
                    Some(ruin_core::LogicalOp::VerifyEvaluates { table, column, distinct, .. })
                        if !distinct.is_empty() =>
                    {
                        failures.push(format!("the uniqueness check of {table}.{column} could not run: {e}"))
                    }
                    _ => failures.push(format!("{message} ({e})")),
                },
            }
        }
    }
    Ok(failures)
}

/// Whether a plan's check step guards the database as it is now, and so can run before anything
/// is applied. Only the verify operations do: a check inside another operation (Postgres confirms
/// a `NOT VALID` constraint was validated) describes the state after that operation's own
/// statements and would always fail beforehand. With the pre-checks run, `VerifyFilled` is
/// already reported by them.
fn checks_start_state(op: Option<&ruin_core::LogicalOp>, prechecked: bool) -> bool {
    use ruin_core::LogicalOp;
    match op {
        Some(LogicalOp::VerifyFilled { .. }) => !prechecked,
        Some(LogicalOp::VerifyEvaluates { .. } | LogicalOp::VerifyStep { .. }) => true,
        _ => false,
    }
}

/// Counts the existing rows that would violate the constraints the plan adds or tightens (see
/// `ruin_core::prechecks`) and prints the report. Returns how many constraints are violated.
fn run_prechecks(db: &mut dyn Database, plan: &Plan, current: &Schema, skip: bool) -> Result<usize> {
    if skip {
        let n = prechecks::derive(&plan.logical, current, db.dialect(), 0).len();
        if n > 0 {
            println!(
                "\nConstraint pre-checks skipped (--skip-prechecks): {n} constraint(s) not checked against \
                 existing rows; the engine checks them when applying."
            );
        }
        return Ok(0);
    }
    let report = prechecks::run(db, &plan.logical, current, prechecks::DEFAULT_SAMPLE)?;
    if report.is_empty() {
        return Ok(0);
    }
    print!("\n{report}");
    let violated = report.violations().len();
    if violated > 0 {
        println!("\n{}", prechecks::HINT);
    }
    Ok(violated)
}

fn confirm() -> Result<bool> {
    use std::io::IsTerminal as _;
    // Without a terminal nobody can answer, and an open but silent stdin (CI, agents, editors)
    // would block forever.
    if !std::io::stdin().is_terminal() {
        bail!(
            "apply needs confirmation, but stdin is not a terminal: review the plan above and pass \
             --auto-approve to apply it without asking (or run `ruin plan -o plan.json`, then \
             `ruin apply plan.json --auto-approve`)"
        );
    }
    print!("Do you want to perform these actions? Only 'yes' will be accepted: ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim() == "yes")
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    VERBOSE.store(cli.verbose, std::sync::atomic::Ordering::Relaxed);
    match &cli.command {
        Command::Plan {
            out,
            non_destructive,
            allow_skip,
            allow_backward,
            walk,
            detailed_exitcode,
            allow_empty_schema,
            reclaim,
            skip_prechecks,
        } => {
            let desired = cli.desired()?;
            let disposable = cli.disposable()?;
            let (mut db, missing) = registry::connect_for_plan(&cli.url()?)?;
            check_trust(
                &cli,
                db.as_mut(),
                Some(&trust_relations(&desired.schema)),
                Some(&desired.schema),
                "plan",
            )?;
            let mut current = state::current_state_for(db.as_mut(), &desired.schema)?;
            let identity = check_identity(&cli, db.as_mut(), &current, *reclaim, "plan")?;
            guard_empty_schema(&cli, &desired.schema, &current, *allow_empty_schema)?;
            let recorded = state::read_feature_stages(db.as_mut())?;
            check_reaches_contract(&cli, &recorded, &desired)?;
            let steps = walk_steps(&recorded, &desired, &current, *allow_skip, *walk || disposable.is_some());
            let first = match steps.first() {
                Some(stages) if steps.len() > 1 => {
                    if out.is_some() {
                        bail!(
                            "a walk through several lifecycle stages can't be saved as one plan: each step is \
                             planned once the one before it is applied. Apply it with `ruin apply{}{}`, or move \
                             one stage at a time (`ruin feature advance`) and save each plan.",
                            cli.env_flag(),
                            if disposable.is_some() { "" } else { " --walk" }
                        );
                    }
                    let first = cli.desired_at(stages)?;
                    current.rows = ruin_core::data::read(
                        db.as_mut(),
                        &ruin_core::data::reads(&current, &first.schema)?,
                    )?;
                    first
                }
                _ => desired,
            };
            let moves = StageMoves { skip: *allow_skip, backward: *allow_backward };
            let mut options = plan_options(db.as_mut(), &current, &first, *non_destructive, moves)?;
            set_uncast_derived_views(&cli, &mut options, &first.schema, db.dialect());
            let mut plan = ruin_core::plan(&current, &first.schema, db.dialect(), &options)?;
            plan.identity = identity.plan_identity();
            if let Some(note) = missing {
                println!("Note: {note}\n");
            }
            print_features(&first.features);
            print_warnings(&first);
            print_carried(&first, &recorded);
            for note in ruin_core::enum_renames::applied_hints(&current, &first.schema, db.dialect()) {
                println!("Note: {note}\n");
            }
            cli.print_local_overrides()?;
            let walking = Walk::new(&steps, &recorded, disposable.as_deref());
            if let Some(w) = &walking {
                w.print_header(0);
            }
            print_migrations(
                &plan,
                &cli.env_flag(),
                &|f| walk_source(&cli, walking.as_ref(), 0, f),
                walking.is_none(),
            );
            print_steps(&plan);
            print_plan(&plan, db.dialect());
            print_feature_changes(&plan);
            print_atomicity(db.dialect(), &plan);
            if let Some(w) = &walking {
                w.print_rest();
            }
            let hazard = identity.other_checkout_hazard(&plan);
            if let Some(hazard) = &hazard {
                println!("\n{hazard}");
            }
            let failures = failed_checks(db.as_mut(), &plan, !*skip_prechecks)?;
            if !failures.is_empty() {
                println!(
                    "\nThese checks fail against the database now, so `ruin apply` would stop before changing anything:"
                );
                for f in &failures {
                    println!("  - {f}");
                }
            }
            let violated = run_prechecks(db.as_mut(), &plan, &current, *skip_prechecks)?;
            let covered = disposable.is_some() && hazard.is_none();
            if plan.is_destructive() {
                let features = destructive_features(&plan);
                let scoped = if features.is_empty() {
                    String::new()
                } else {
                    format!(", --allow-destructive={} (only those features' changes)", features.join(","))
                };
                if covered {
                    println!(
                        "\nThis plan {}. {}, so `ruin apply` applies it without --allow-destructive.",
                        plan.destructive_verb(),
                        disposable.as_deref().unwrap_or_default()
                    );
                } else {
                    println!(
                        "\nThis plan {}. `ruin apply` will refuse it unless given \
                         --allow-destructive (apply all){scoped} or --apply-non-destructive (skip those changes).",
                        plan.destructive_verb()
                    );
                }
            }
            let fix = fix_command(&cli, &plan, &steps, &recorded, disposable.is_some(), covered);
            print_divergence(&plan, &steps, &recorded, &fix);
            if violated > 0 {
                // Refused like an error (exit 1, with --detailed-exitcode too), and not saved:
                // applying it would fail on these rows.
                bail!(
                    "refusing the plan: existing rows violate {violated} constraint(s) it adds or tightens (see \
                     above), so applying it would fail"
                );
            }
            if let Some(out) = out {
                std::fs::write(out, serde_json::to_string_pretty(&plan)?)?;
                println!("\nSaved plan to {}. Apply it with: ruin apply {}", out.display(), out.display());
            }
            if *detailed_exitcode && (has_changes(&plan) || walking.is_some()) {
                std::process::exit(2);
            }
        }

        Command::Apply { plan: plan_file, flags, no_state } => {
            if *no_state {
                let desired = cli.desired()?;
                if let Some((name, _)) =
                    desired.features.iter().find(|(_, v)| matches!(v, FeatureValue::Stage(_)))
                {
                    bail!(
                        "--no-state: lifecycle feature {name} needs the stages ruin records in the database; \
                         apply without --no-state"
                    );
                }
                if let Some(step) = desired.schema.steps.keys().next() {
                    bail!(
                        "--no-state: data step {step} runs once, which ruin records in the database; apply \
                         without --no-state"
                    );
                }
            }
            let applied = run_apply(&cli, plan_file.as_deref(), flags, "ruin apply")?;
            if *no_state && matches!(applied, Applied::Done | Applied::NoChanges) {
                let mut db = connect(&cli.url()?)?;
                db.execute_script("DROP TABLE IF EXISTS _ruin_meta")?;
                db.execute_script("DROP TABLE IF EXISTS _ruin_features")?;
                println!(
                    "Removed ruin's own tables (--no-state): the database holds only the schema's objects."
                );
            }
        }

        Command::Dump { check, data } => {
            let mut db = connect(&cli.url()?)?;
            let desired = cli.desired().ok().map(|d| d.schema);
            check_trust(&cli, db.as_mut(), None, desired.as_ref(), "dump")?;
            if !data.is_empty() {
                let current = state::current_state(db.as_mut())?;
                for table in data {
                    print!("{}", dump_data(db.as_mut(), &current, table)?);
                }
                return Ok(());
            }
            let (schema, notes) = state::dump_state_with_notes(db.as_mut())?;
            for note in &notes {
                eprintln!("ruin dump: {note}");
            }
            print_unmanaged(&schema);
            let hcl = ruin_hcl::to_hcl(&schema);
            if !check {
                print!("{hcl}");
                return Ok(());
            }
            // The adoption check: the dump, planned against the database it came from.
            let desired =
                ruin_hcl::parse_str(&hcl).context("the dump does not parse back (a bug in ruin dump)")?;
            let current = state::current_state(db.as_mut())?;
            let plan = ruin_core::plan(&current, &desired, db.dialect(), &PlanOptions::default())?;
            if plan.is_empty() {
                println!("No changes. The dump plans clean against the database it came from.");
                return Ok(());
            }
            println!("The dump does not plan clean against the database it came from:\n");
            print_plan(&plan, db.dialect());
            std::process::exit(2);
        }

        Command::Init { from_db, dir, project, tables, exclude, split, force } => {
            init::run(
                &cli,
                &init::InitArgs {
                    from_db,
                    dir,
                    project: project.as_deref(),
                    tables,
                    exclude,
                    split: *split,
                    force: *force,
                    allow_untrusted_roles: cli.allow_untrusted_roles,
                    trusted_roles: cli.trust_roles.clone(),
                },
            )?;
        }

        Command::Validate { dialect: flag } => {
            let desired = cli.desired()?;
            // The engine's rules (name clashes, identifier lengths) need to know the engine: from
            // --dialect, else the URL's scheme, else the environment's `dialect`. No connection is
            // made. A `${VAR}` that isn't set here (no secrets on this machine) hides the scheme
            // only when the whole URL comes from the variable.
            let env = if cli.url.is_some() { None } else { cli.env_config()? };
            let url = match &cli.url {
                Some(url) => Some(url.clone()),
                None => {
                    env.as_ref().map(|e| e.resolved_url(cli.env_name()).unwrap_or_else(|_| e.url.clone()))
                }
            };
            let configured = env.as_ref().and_then(|e| e.dialect.clone());
            let from_url = match url.as_deref() {
                Some(url) if url.starts_with("${") => None,
                Some(url) => Some(registry::dialect_for_url(url)?),
                None => None,
            };
            if let (Some(u), Some(c)) = (&from_url, &configured) {
                let named = registry::dialect(c)?;
                if named.name() != u.name() {
                    bail!("the environment's dialect is {} but its url is a {} url", named.name(), u.name());
                }
            }
            let dialect = match (flag, from_url, configured) {
                (Some(spec), _, _) => Some(registry::dialect(spec)?),
                (None, Some(d), _) => Some(d),
                (None, None, Some(spec)) => Some(registry::dialect(&spec)?),
                (None, None, None) => {
                    if url.is_some() {
                        println!(
                            "Note: the url comes from an unset environment variable, so it doesn't say which \
                             engine; engine rules skipped (set `dialect = \"...\"` on the environment in \
                             ruin.toml, or pass --dialect)."
                        );
                    }
                    None
                }
            };
            match &dialect {
                Some(dialect) => ruin_core::validate::validate_for(&desired.schema, dialect.as_ref())?,
                None => desired.schema.validate().map_err(anyhow::Error::msg)?,
            }
            print_features(&desired.features);
            print_warnings(&desired);
            // Features out of the order `requires` declares (allowed to load, so that they can
            // be put right, but wrong).
            let unmet = lifecycle::unmet_requirements(&desired.stages, &desired.requires);
            if !unmet.is_empty() {
                bail!("features out of order in {}:\n  - {}", cli.env_name(), unmet.join("\n  - "));
            }
            // Every lifecycle feature must be able to reach contract (e.g. views switchable).
            // Some features only reach contract together (or in order); that is reported, not refused.
            for (feature, value) in &desired.features {
                if matches!(value, FeatureValue::Stage(s) if *s < Stage::Contract) {
                    match contract_reach(&cli, feature, &desired)? {
                        ContractReach::Alone => {}
                        ContractReach::WithOthers(others) => println!(
                            "Note: feature {feature} reaches contract only once {} reach(es) contract too: \
                             contract them first, or together.",
                            others.join(", ")
                        ),
                        ContractReach::Never(e) => bail!("feature {feature} cannot reach contract: {e}"),
                    }
                }
            }
            // Every other stage of each lifecycle feature, the others held at theirs: views are
            // derived per stage, and a view other views read must keep the columns they read.
            for warning in validate_stages(&cli, &desired, dialect.as_deref())? {
                println!("Warning: {warning}\n");
            }
            match &dialect {
                Some(d) => {
                    let virtual_tables = match desired.schema.virtual_tables.len() {
                        0 => String::new(),
                        n => format!(", {n} virtual table(s)"),
                    };
                    println!(
                        "Schema is valid for {}: {} table(s){virtual_tables}.",
                        d.name(),
                        desired.schema.tables.len()
                    )
                }
                None => println!(
                    "Schema is valid: {} table(s). Engine-specific rules (name clashes, identifier length) \
                     were not checked: pass --dialect or --url, or define an environment, to check them.",
                    desired.schema.tables.len()
                ),
            }
            let config = cli.config()?;
            if !config.env.is_empty() {
                for feature in FeatureTable::load(&config, false, None)?.ready_to_finish() {
                    println!(
                        "\n{feature} is at contract in every environment. \
                         Run `ruin feature finish {feature}` to clean up."
                    );
                }
            }
        }

        Command::Features { live, json, env_exports, prefix } => {
            let config = cli.config()?;
            if config.env.is_empty() {
                bail!("no environments defined in {}", cli.config.display());
            }
            if *env_exports && cli.env.is_none() {
                bail!(
                    "--env-exports needs the environment named with -e (there is no default, so a deploy script \
                     can't export one environment's values into another's)"
                );
            }
            if *json || *env_exports {
                let report = FeatureReport::load(&cli, &config, *live)?;
                if *json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    print!("{}", report.env_exports(prefix)?);
                }
                return Ok(());
            }
            let table = FeatureTable::load(&config, *live, cli.env.as_deref())?;
            table.print();
        }

        Command::Feature { action: FeatureAction::Set { name, value, more, plan_only, local, flags } } => {
            if more.len() % 2 != 0 {
                bail!(
                    "`ruin feature set` takes NAME VALUE pairs; `{}` has no value",
                    more.last().map(String::as_str).unwrap_or_default()
                );
            }
            let moves: Vec<(&str, Option<&str>)> = std::iter::once((name.as_str(), Some(value.as_str())))
                .chain(more.chunks(2).map(|p| (p[0].as_str(), Some(p[1].as_str()))))
                .collect();
            set_features(&cli, &moves, *local, &ApplyFlags { plan_only: *plan_only, ..flags.clone() })?;
        }

        Command::Feature { action: FeatureAction::Advance { name, plan_only, local, flags } } => {
            set_features(
                &cli,
                &[(name, None)],
                *local,
                &ApplyFlags { plan_only: *plan_only, ..flags.clone() },
            )?;
        }

        Command::Feature { action: FeatureAction::Finish { name, yes, force, check_db } } => {
            finish_feature(&cli, name, *yes, *force, *check_db)?;
        }

        Command::Diff { from, to, dialect } => {
            let from = cli.load(from)?;
            let to = cli.load(to)?;
            let dialect = registry::dialect(dialect)?;
            let options =
                PlanOptions { bindings: to.bindings.clone(), flags: to.flags(), ..PlanOptions::default() };
            // Offline, `from`'s data blocks stand for the rows already there, its steps for steps
            // that ran, and its flags for the values apps read.
            let mut current = from.schema.clone();
            ruin_core::data::assume_applied(&mut current, &to.schema)?;
            ruin_core::table_copy::assume_applied(&mut current, &*dialect);
            for step in from.schema.steps.values() {
                current.step_records.insert(step.name.clone(), ruin_core::steps::assume_ran(step));
            }
            for (name, on) in from.flags() {
                let value = ruin_core::features::Value::flag(on);
                let record = ruin_core::features::Record {
                    kind: value.kind,
                    value: value.value,
                    updated_at: String::new(),
                };
                current.feature_records.insert(name, record);
            }
            let plan = ruin_core::plan(&current, &to.schema, dialect.as_ref(), &options)?;
            print_features(&to.features);
            print_plan(&plan, dialect.as_ref());
            print_feature_changes(&plan);
        }
    }
    Ok(())
}

/// How an apply ended, when it did not fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Applied {
    /// Changes ran, or a stage move was recorded.
    Done,
    /// Nothing to do: the database already matches.
    NoChanges,
    /// The confirmation was declined.
    Cancelled,
    /// Only planned (`--plan-only`).
    Planned,
}

/// `ruin apply`: plans (or loads `plan_file`), shows the plan, enforces the checks and the
/// destructive-change gate, confirms, and applies. `rerun` is the command to suggest in
/// messages (`ruin apply`, `ruin feature advance f -e prod`). A lifecycle feature more than one
/// stage behind is walked through each stage in turn (with `--walk`, or in a disposable
/// environment): one plan per stage, each made once the one before it is applied.
fn run_apply(cli: &Cli, plan_file: Option<&Path>, flags: &ApplyFlags, rerun: &str) -> Result<Applied> {
    // A saved plan was made against an existing database, unless it was planned from nothing
    // (a SQLite file that didn't exist yet); only those and a fresh apply create one.
    let url = cli.url()?;
    let creates = match plan_file {
        None => true,
        Some(path) => registry::is_missing(&url)? && planned_from_nothing(path)?,
    };
    let mut db = if creates { connect_or_create(&url)? } else { connect(&url)? };
    db.set_lock_timeout(flags.lock_timeout());
    // Where the apply lock may be held while a person confirms (it holds only other applies),
    // it is taken before the database is read, so a second apply plans against what the first
    // left; released when the connection closes. Elsewhere `state::apply` takes it.
    if !flags.plan_only && db.dialect().apply_lock().is_some_and(|l| l.whole_apply) {
        db.lock_apply()?;
    }
    ruin_core::batching::set_pause(cli.batch_pause(flags)?);
    ruin_core::batching::set_progress(Some(progress_sink()));
    let verb = if flags.plan_only { "plan" } else { "apply" };
    match plan_file {
        None => {
            let desired = cli.desired()?.schema;
            check_trust(cli, db.as_mut(), Some(&trust_relations(&desired)), Some(&desired), verb)?
        }
        // A saved plan: every relation in the schema, and the schema files' `ignore` rules where
        // they are at hand.
        Some(_) => {
            let desired = cli.desired().ok().map(|d| d.schema);
            check_trust(cli, db.as_mut(), None, desired.as_ref(), verb)?
        }
    }
    let mut current = state::current_state(db.as_mut())?;
    let disposable = cli.disposable()?;
    if let Some(path) = plan_file {
        if flags.apply_non_destructive {
            bail!(
                "--apply-non-destructive cannot filter a saved plan; \
                 re-plan with `ruin plan --non-destructive --out <file>`"
            );
        }
        let mut plan = load_plan(path, db.dialect())?;
        current.rows = ruin_core::data::read(db.as_mut(), &plan.data_reads)?;
        plan.verify_against(&current)?;
        plan.add_schema_locks(db.dialect(), &current);
        plan.verify_stages(&state::read_feature_stages(db.as_mut())?)?;
        let identity = match &plan.identity {
            // Checked (or overridden with --reclaim) when the plan was made; it only has to
            // be the same database, with the same claim, now.
            Some(planned) => {
                let recorded = identity::read(db.as_mut())?;
                plan.verify_identity(recorded.as_ref())?;
                let me = current_stamp(cli, planned.target.env.clone());
                IdentityCheck { target: Some(planned.target.clone()), recorded, me }
            }
            None => check_identity(cli, db.as_mut(), &current, flags.reclaim, "apply")?,
        };
        let run =
            Run { flags, rerun, disposable: disposable.as_deref(), saved: true, env_flag: cli.env_flag() };
        return run.execute(
            db.as_mut(),
            &plan,
            &current,
            &identity,
            &|_| "the plan targets".to_string(),
            true,
        );
    }

    let mut identity = check_identity(cli, db.as_mut(), &current, flags.reclaim, "apply")?;
    let desired = cli.desired()?;
    guard_empty_schema(cli, &desired.schema, &current, flags.allow_empty_schema)?;
    let recorded = state::read_feature_stages(db.as_mut())?;
    check_reaches_contract(cli, &recorded, &desired)?;
    let steps =
        walk_steps(&recorded, &desired, &current, flags.allow_skip, flags.walk || disposable.is_some());
    let walking = Walk::new(&steps, &recorded, disposable.as_deref());
    let total = steps.len().max(1);
    let run = Run { flags, rerun, disposable: disposable.as_deref(), saved: false, env_flag: cli.env_flag() };
    let mut outcome = Applied::NoChanges;
    // Each step of a walk but the last targets its stages; the last, the schema files as loaded.
    let mut last = Some(desired);
    let targets = steps.iter().take(total - 1).map(Some).chain([None]);
    for (i, stages) in targets.enumerate() {
        let step = match stages {
            Some(stages) => cli.desired_at(stages)?,
            None => last.take().expect("one last step"),
        };
        if i > 0 {
            current = state::current_state(db.as_mut())?;
            identity.recorded = identity::read(db.as_mut())?;
        }
        current.rows = ruin_core::data::read(db.as_mut(), &ruin_core::data::reads(&current, &step.schema)?)?;
        if i == 0 {
            print_features(&step.features);
            print_warnings(&step);
            cli.print_local_overrides()?;
        }
        if let Some(w) = &walking {
            w.print_header(i);
        }
        let moves = StageMoves { skip: flags.allow_skip, backward: flags.allow_backward };
        let mut options = plan_options(db.as_mut(), &current, &step, flags.apply_non_destructive, moves)?;
        set_uncast_derived_views(cli, &mut options, &step.schema, db.dialect());
        print_carried(&step, &options.recorded_stages);
        let mut plan = ruin_core::plan(&current, &step.schema, db.dialect(), &options)?;
        plan.identity = identity.plan_identity();
        let source = |f: &str| walk_source(cli, walking.as_ref(), i, f);
        match run.execute(db.as_mut(), &plan, &current, &identity, &source, i + 1 == total) {
            Err(e) if i > 0 => {
                println!(
                    "\nThe walk stopped at step {} of {total}; the steps before it are applied, so the database \
                     is at a stage it can stay at. Fix the cause below and run `{rerun}` again to go on.",
                    i + 1
                );
                return Err(e);
            }
            Err(e) => return Err(e),
            Ok(Applied::Planned) => {
                if let Some(w) = &walking {
                    w.print_rest();
                }
                return Ok(Applied::Planned);
            }
            Ok(Applied::Cancelled) => return Ok(Applied::Cancelled),
            Ok(Applied::Done) => outcome = Applied::Done,
            Ok(Applied::NoChanges) => {}
        }
    }
    Ok(outcome)
}

/// How one `apply` runs its plan(s).
struct Run<'a> {
    flags: &'a ApplyFlags,
    rerun: &'a str,
    /// `[env.dev] is disposable (ruin.toml)` when it is.
    disposable: Option<&'a str>,
    /// A saved plan (already reviewed: no confirmation).
    saved: bool,
    /// ` -e <env>` for suggested commands.
    env_flag: String,
}

impl Run<'_> {
    /// Shows one plan, checks it, confirms and applies it. `source` says where a feature's
    /// target stage comes from; `last` is false for the steps of a walk before its last, whose
    /// "next:" guidance would be premature.
    fn execute(
        &self,
        db: &mut dyn Database,
        plan: &Plan,
        current: &Schema,
        identity: &IdentityCheck,
        source: &dyn Fn(&str) -> String,
        last: bool,
    ) -> Result<Applied> {
        let flags = self.flags;
        print_migrations(plan, &self.env_flag, source, last);
        print_steps(plan);
        print_plan(plan, db.dialect());
        if let Some(lock) = db.dialect().apply_lock().filter(|_| !plan.is_empty()) {
            println!("\nApply lock: {lock}.");
        }
        print_feature_changes(plan);
        print_atomicity(db.dialect(), plan);
        let hazard = identity.other_checkout_hazard(plan);
        if let Some(hazard) = &hazard {
            println!("\n{hazard}");
        }
        // A disposable environment approves data loss itself, unless the plan asked for
        // deferral, or the database looks like someone else's.
        let implied = self.disposable.is_some()
            && flags.allow_destructive.is_none()
            && !flags.apply_non_destructive
            && hazard.is_none();
        let approved: Option<Vec<String>> =
            if implied { Some(Vec::new()) } else { flags.allow_destructive.clone() };
        if plan.is_destructive()
            && flags.allow_destructive.is_none()
            && !flags.apply_non_destructive
            && let Some(disposable) = self.disposable
        {
            if implied {
                println!("\nNote: {disposable}: applying the data loss above without --allow-destructive.");
            } else {
                println!(
                    "\nNote: {disposable}, but this database was last applied from another checkout, so its \
                     data loss still needs --allow-destructive."
                );
            }
        }

        let failures = failed_checks(db, plan, !flags.skip_prechecks)?;
        if !failures.is_empty() && !flags.plan_only {
            bail!("refusing to apply: checks fail:\n  - {}", failures.join("\n  - "));
        }
        // Run again for a saved plan too (the rows may have changed since it was made), and for
        // every step of a walk, against the database as the step before left it.
        let violated = run_prechecks(db, plan, current, flags.skip_prechecks)?;
        if violated > 0 && !flags.plan_only {
            bail!(
                "refusing to apply: existing rows violate {violated} constraint(s) the plan adds or tightens (see \
                 above); nothing was changed"
            );
        }
        if flags.plan_only {
            // Report what applying would need instead of refusing.
            if violated > 0 {
                println!("\nTo apply: fix the rows the pre-checks above found first.");
            }
            if !failures.is_empty() {
                println!(
                    "\nTo apply: these checks must pass first (they fail against the database now):\n  - {}",
                    failures.join("\n  - ")
                );
            }
            if violated > 0 || !failures.is_empty() {
                return Ok(Applied::Planned);
            }
            if let Err(e) = check_destructive(plan, approved.as_deref(), self.rerun) {
                println!("\nTo apply: {e}");
            } else if plan.is_empty() && !moves_features(plan) {
                println!("\nNothing to apply.");
            }
            return Ok(Applied::Planned);
        }
        check_destructive(plan, approved.as_deref(), self.rerun)?;

        if plan.is_empty() && !moves_features(plan) {
            // Nothing to apply, but an unclaimed database is still claimed.
            identity.record(db, false)?;
            return Ok(Applied::NoChanges);
        }
        if plan.is_empty() {
            // Nothing to run, but the stage still moves or a feature value changes: record it, or
            // the next move would be checked against the old stage. A value apps read changes
            // what they do, so that is confirmed like a schema change.
            if !plan.feature_changes.is_empty() && !self.saved && !flags.auto_approve && !confirm()? {
                println!("Apply cancelled.");
                return Ok(Applied::Cancelled);
            }
            state::apply(db, plan)?;
            identity.record(db, true)?;
            let mut recorded: Vec<String> = plan
                .feature_stages
                .iter()
                .filter(|(f, s)| plan.recorded_stages.get(*f).copied().unwrap_or(Stage::Off) != **s)
                .map(|(f, s)| format!("{f} = {s}"))
                .collect();
            for change in &plan.feature_changes {
                let line = format!("{} = {}", change.name, change.to);
                if !recorded.contains(&line) {
                    recorded.push(line);
                }
            }
            println!("\nRecorded {} (no schema changes needed).", recorded.join(", "));
            return Ok(Applied::Done);
        }
        // A saved plan was already reviewed when it was written.
        if !self.saved && !flags.auto_approve && !confirm()? {
            println!("Apply cancelled.");
            return Ok(Applied::Cancelled);
        }
        let report = state::apply(db, plan)?;
        let s = plan.logical.summary();
        println!("\nApply complete! {}.", s.describe("added", "changed", "replaced", "destroyed", "run"));
        identity.record(db, true)?;
        if !plan.deferred.is_empty() {
            println!("{} destructive change(s) deferred.", plan.deferred.len());
        }
        if report.rows > 0 {
            let rewrites =
                plan.logical.ops().any(|op| matches!(op, ruin_core::LogicalOp::RewriteValues { .. }));
            let what = if rewrites { "Backfilled or rewrote" } else { "Backfilled" };
            println!("{what} {} row(s) in {} batch(es).", report.rows, report.batches);
        }
        if report.lock_retries > 0 {
            println!(
                "Waited longer than the lock timeout {} time(s), each time letting the table's queries through \
                 and trying again.",
                report.lock_retries
            );
        }
        if report.deadlock_retries > 0 {
            println!(
                "Rolled back as the victim of a deadlock with another transaction {} time(s), and tried again.",
                report.deadlock_retries
            );
        }
        for step in &report.steps {
            let batches =
                if step.batches > 1 { format!(" in {} batches", step.batches) } else { String::new() };
            let resumed = match step.resumed_after {
                Some(n) => format!(", resuming after batch {n}"),
                None => String::new(),
            };
            println!("Ran step {}: {} row(s){batches}{resumed}.", step.name, step.rows);
        }
        Ok(Applied::Done)
    }
}

/// The schema files' tables and views and their former names: what [`check_trust`] covers.
fn trust_relations(desired: &Schema) -> Vec<String> {
    let mut relations: Vec<String> = desired.tables.keys().chain(desired.views.keys()).cloned().collect();
    relations.extend(desired.tables.values().flat_map(|t| t.renamed_from.iter().cloned()));
    relations
}

/// For read-only commands that run only ruin's own statements on a database (`features --live`,
/// reading a recorded stage): says on stderr what `plan` and `apply` would refuse there.
fn warn_untrusted(db: &mut dyn Database, env: &str, roles: Vec<String>) -> Result<()> {
    db.set_trust(ruin_core::Trust { allowed: false, roles, ignore: Default::default() });
    let findings = db.untrusted_roles(None)?;
    if !findings.is_empty() {
        eprintln!(
            "Warning: in {env}'s database, roles ruin's role doesn't trust could run code as it (`ruin plan` and `ruin \
             apply` refuse there; see docs/design/security.md):"
        );
        for f in &findings {
            eprintln!("  - {}", f.message);
        }
    }
    Ok(())
}

/// Before anything but ruin's own catalog queries has run, refuses to go on where a role ruin's
/// role doesn't trust could run code as it (see `Database::untrusted_roles` and
/// docs/design/security.md); warns instead where the user allowed it (`--allow-untrusted-roles`,
/// `allow_untrusted_roles`). A trigger ruin didn't make is the user's
/// when an `ignore` rule of `desired` covers it. The policy also goes to the database, which
/// checks again inside each transaction of the plan (#89). `relations`: `None` for every table
/// and view in the schema.
fn check_trust(
    cli: &Cli,
    db: &mut dyn Database,
    relations: Option<&[String]>,
    desired: Option<&Schema>,
    what: &str,
) -> Result<()> {
    let allowed = cli.allows_untrusted_roles()?;
    let trust =
        ruin_core::Trust { ignore: desired.map(|d| d.ignore.clone()).unwrap_or_default(), ..cli.trust()? };
    db.set_trust(trust.clone());
    let findings = db.untrusted_roles(relations)?;
    let open = trust.unresolved(&findings);
    if open.is_empty() {
        return Ok(());
    }
    let list = open.iter().map(|i| format!("  - {}", i.message)).collect::<Vec<_>>().join("\n");
    match allowed {
        None => bail!(
            "refusing to {what}: roles ruin's role doesn't trust could run code as it here:\n{list}\nFix these (see \
             docs/design/security.md); trust roles that are yours by name with --trust-role (or trusted_roles = [...] \
             for the environment in ruin.toml); or, as a last resort, pass --allow-untrusted-roles (or set \
             allow_untrusted_roles = true) to go ahead anyway"
        ),
        Some(source) => {
            eprintln!(
                "Warning: roles ruin's role doesn't trust could run code as it here, and {source} lets ruin go on \
                 anyway:\n{list}\nruin's own statements stay hardened (its search path holds only pg_catalog and \
                 the managed schema, and it names every catalog function and operator it uses), but the code these \
                 roles control (triggers, checks, defaults, policies, their functions) runs as ruin's role when ruin \
                 writes their tables. Prefer fixing these, or trusting roles that are yours by name (--trust-role, \
                 trusted_roles), to this override.\n"
            );
            Ok(())
        }
    }
}

/// The lifecycle features the plan's destructive changes belong to, sorted.
fn destructive_features(plan: &Plan) -> Vec<String> {
    let mut features: Vec<String> = plan.destructive_changes().into_iter().flat_map(|c| c.features).collect();
    features.sort_unstable();
    features.dedup();
    features
}

/// The destructive-change gate. `approved` is `--allow-destructive`: `None` when not given,
/// empty when given bare (approves everything), or the features whose changes it approves.
fn check_destructive(plan: &Plan, approved: Option<&[String]>, rerun: &str) -> Result<()> {
    let changes = plan.destructive_changes();
    if changes.is_empty() {
        return Ok(());
    }
    let list = |changes: &[DestructiveChange]| {
        changes.iter().map(|c| format!("  - {c}")).collect::<Vec<_>>().join("\n")
    };
    match approved {
        Some([]) => Ok(()),
        None => {
            // Changes that belong to lifecycle features can be approved feature by feature.
            let features = destructive_features(plan);
            let scoped = if features.is_empty() {
                String::new()
            } else if changes.iter().all(|c| !c.features.is_empty()) {
                format!(
                    "\n\nThese belong to {}: `{rerun} --allow-destructive={}` approves exactly those.",
                    features.join(", "),
                    features.join(",")
                )
            } else {
                format!(
                    "\n\nThe ones marked [{}] can be approved on their own with `{rerun} \
                     --allow-destructive={}`; the others only with --allow-destructive.",
                    features.join(", "),
                    features.join(",")
                )
            };
            bail!(
                "refusing to apply: the plan {}:\n{}\n\n\
                 Re-run with --apply-non-destructive to apply everything else, \
                 or --allow-destructive to apply all of it.{scoped}",
                plan.destructive_verb(),
                list(&changes)
            )
        }
        Some(features) => {
            // Features the schema files have, and those the plan finishes (recorded, no longer
            // declared): their leftovers (a rebuild's old table) go with them.
            let known: std::collections::BTreeSet<&String> =
                plan.feature_stages.keys().chain(plan.recorded_stages.keys()).collect();
            if let Some(unknown) = features.iter().find(|f| !known.contains(f)) {
                bail!(
                    "--allow-destructive={unknown}: no lifecycle feature `{unknown}` in this plan (known: {})",
                    known.into_iter().cloned().collect::<Vec<_>>().join(", ")
                );
            }
            let unapproved = plan.unapproved_destructive(features);
            if unapproved.is_empty() {
                return Ok(());
            }
            bail!(
                "refusing to apply: --allow-destructive={} approves only changes belonging to {}, but the \
                 plan also has destructive changes that do not (it {}):\n{}\n\n\
                 Approve these too with --allow-destructive (everything), or take them out of the schema \
                 files and apply them separately.",
                features.join(","),
                features.join(", "),
                plan.destructive_verb(),
                list(&unapproved)
            )
        }
    }
}

/// `ruin dump --data TABLE`: a data block holding the table's rows, keyed by its primary key or
/// else its first unique key.
fn dump_data(db: &mut dyn Database, current: &Schema, name: &str) -> Result<String> {
    use ruin_core::data::{DataRead, ReadColumn};
    let Some(table) = current.tables.get(name) else {
        bail!("dump --data {name}: no table {name} in the database");
    };
    let key = table
        .primary_key
        .as_ref()
        .map(|pk| pk.columns.clone())
        .or_else(|| table.uniques.values().next().map(|u| u.columns.clone()))
        .or_else(|| table.indexes.values().find(|i| i.is_unique_key()).map(|i| i.columns()))
        .with_context(|| {
            format!("dump --data {name}: the table has no primary or unique key to identify rows by")
        })?;
    let skipped: Vec<&str> = table
        .columns
        .values()
        .filter(|c| c.ty == ruin_core::LogicalType::Bytes)
        .map(|c| c.name.as_str())
        .collect();
    if !skipped.is_empty() {
        eprintln!(
            "ruin dump: {name}: left out bytes column(s) {}, which data blocks do not support",
            skipped.join(", ")
        );
    }
    let mut names: Vec<&String> = key.iter().collect();
    names.extend(table.columns.keys().filter(|c| !key.contains(c) && !skipped.contains(&c.as_str())));
    let read = DataRead {
        table: name.to_string(),
        source: name.to_string(),
        key: key.clone(),
        columns: names
            .into_iter()
            .map(|c| ReadColumn {
                name: c.clone(),
                source: c.clone(),
                ty: table.columns[c].ty.clone(),
                reference: None,
            })
            .collect(),
        keys: None,
    };
    let rows = ruin_core::data::read(db, std::slice::from_ref(&read))?.remove(name).unwrap_or_default();
    Ok(ruin_hcl::data_to_hcl(name, &key, &rows))
}

/// Whether a saved plan was made against a database with nothing in it.
fn planned_from_nothing(path: &Path) -> Result<bool> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let plan: Plan = serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    Ok(plan.fingerprint == ruin_core::planner::fingerprint(&Schema::default()))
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
/// destructive-change gate can't be bypassed by editing them (nor by marking a check change a
/// widening), and its SQL must be exactly what the operations lower to, so edited SQL (or steps
/// pointing at the wrong operation) is refused.
fn rederive(plan: &mut Plan, dialect: &dyn Dialect) -> Result<()> {
    for node in &mut plan.logical.nodes {
        ruin_core::checks::refresh_widening(&mut node.op, dialect);
        node.hazards = dialect.hazards(&node.op);
    }
    // Statements must match; their locks and the linked steps are worked out again.
    plan.rederive(dialect)?;
    Ok(())
}

/// Every feature's value per environment, for `ruin features` and finish checks.
struct FeatureTable {
    envs: Vec<String>,
    /// feature -> (lifecycle?, value per env)
    rows: BTreeMap<String, (bool, Vec<FeatureValue>)>,
    /// Recorded stage per env, with --live (None when the env could not be reached).
    recorded: Option<Vec<Option<lifecycle::Stages>>>,
    /// With --live, each env's `_ruin_features` rows (empty when it could not be reached).
    published: Vec<BTreeMap<String, ruin_core::features::Record>>,
    /// With --live, each env's database record of whom it belongs to (or why it couldn't be read).
    claims: Vec<std::result::Result<Option<Identity>, String>>,
    /// ruin.toml's `project`.
    project: Option<String>,
    /// Data steps: name -> (when, state per env).
    steps: BTreeMap<String, (Option<String>, Vec<String>)>,
    /// (feature, env index) whose value comes from ruin.local.toml.
    local: std::collections::BTreeSet<(String, usize)>,
    /// Disposable environments, with the file that says so.
    disposable: Vec<(String, Source)>,
    /// Only some environments are shown (`-e`): no "ready to finish" verdicts.
    partial: bool,
    /// (feature, env index) -> its stage there and its unmet requirements (`f.contract`): what
    /// keeps it at off, or, past off, what it is out of order with.
    blocked: BTreeMap<(String, usize), (Stage, Vec<String>)>,
    /// With --live, (feature, env index) -> why applying the setting to the database would be
    /// refused, by the transition rules.
    refused: BTreeMap<(String, usize), lifecycle::Refusal>,
}

/// Rows of cells, left-aligned in columns.
fn print_grid(grid: Vec<Vec<String>>) {
    let widths: Vec<usize> = (0..grid[0].len())
        .map(|c| grid.iter().map(|r| r.get(c).map_or(0, String::len)).max().unwrap_or(0))
        .collect();
    for row in grid {
        let line: Vec<String> =
            row.iter().enumerate().map(|(c, cell)| format!("{cell:<w$}", w = widths[c])).collect();
        println!("{}", line.join("  ").trim_end());
    }
}

impl FeatureTable {
    /// Every environment, or only `only` (`ruin features -e`).
    fn load(config: &Config, live: bool, only: Option<&str>) -> Result<Self> {
        if let Some(env) = only
            && !config.env.contains_key(env)
        {
            bail!("environment `{env}` is not defined in ruin.toml");
        }
        let selected = || config.env.iter().filter(|(name, _)| only.is_none_or(|o| o == name.as_str()));
        let envs: Vec<String> = selected().map(|(name, _)| name.clone()).collect();
        let mut rows: BTreeMap<String, (bool, Vec<FeatureValue>)> = BTreeMap::new();
        let mut recorded = live.then(Vec::new);
        let mut claims = Vec::new();
        let mut published = Vec::new();
        let mut steps: BTreeMap<String, (Option<String>, Vec<String>)> = BTreeMap::new();
        let mut local = std::collections::BTreeSet::new();
        let mut disposable = Vec::new();
        let mut blocked = BTreeMap::new();
        let mut refused = BTreeMap::new();
        for (i, (env_name, env)) in selected().enumerate() {
            let overrides = config_feature_values(&env.effective_features(), env_name)?;
            for feature in overrides.keys() {
                if env.feature_source(feature) == Some(Source::Local) {
                    local.insert((feature.clone(), i));
                }
            }
            if let Some(source) = env.disposable() {
                disposable.push((env_name.clone(), source));
            }
            let loaded =
                ruin_hcl::load(&env.schema, &overrides).with_context(|| format!("environment {env_name}"))?;
            for (feature, value) in &loaded.features {
                let lifecycle = matches!(value, FeatureValue::Stage(_));
                let row = rows.entry(feature.clone()).or_insert_with(|| (lifecycle, Vec::new()));
                row.1.resize(i, *value);
                row.1.push(*value);
                if let FeatureValue::Stage(stage) = value {
                    let waits = lifecycle::blocked_by(feature, &loaded.stages, &loaded.requires);
                    if !waits.is_empty() {
                        blocked.insert((feature.clone(), i), (*stage, waits));
                    }
                }
            }
            let cells = if let Some(recorded) = &mut recorded {
                let read = env.resolved_url(env_name).and_then(|url| connect(&url)).and_then(|mut db| {
                    warn_untrusted(db.as_mut(), env_name, env.trusted_roles.clone())?;
                    let stages = state::read_feature_stages(db.as_mut())?;
                    let claim = identity::read(db.as_mut())?;
                    let rows = ruin_core::features::read(db.as_mut())?;
                    let cells = Self::step_cells(Some(db.as_mut()), &loaded, &stages)?;
                    Ok((stages, claim, rows, cells))
                });
                match read {
                    Ok((stages, claim, rows, cells)) => {
                        for r in lifecycle::refusals(&stages, &loaded.stages, &loaded.pairs, &loaded.requires)
                        {
                            refused.entry((r.feature, i)).or_insert(r.kind);
                        }
                        recorded.push(Some(stages));
                        claims.push(Ok(claim));
                        published.push(rows);
                        cells
                    }
                    Err(e) => {
                        recorded.push(None);
                        published.push(BTreeMap::new());
                        claims.push(Err(format!("{e:#}").lines().next().unwrap_or_default().to_string()));
                        let names = loaded.schema.steps.values();
                        names
                            .map(|s| (s.name.clone(), s.when.as_ref().map(ToString::to_string), "?".into()))
                            .collect()
                    }
                }
            } else {
                Self::step_cells(None, &loaded, &loaded.stages)?
            };
            for (name, when, cell) in cells {
                let row = steps.entry(name).or_insert_with(|| (when, Vec::new()));
                row.1.resize(i, String::new());
                row.1.push(cell);
            }
        }
        Ok(FeatureTable {
            envs,
            rows,
            recorded,
            published,
            claims,
            project: config.project.clone(),
            steps,
            local,
            disposable,
            partial: only.is_some(),
            blocked,
            refused,
        })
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
        if stages.is_empty() || self.partial {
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
                if self.local.contains(&(feature.clone(), i)) {
                    cell.push_str(" (local)");
                }
                match self.blocked.get(&(feature.clone(), i)) {
                    Some((Stage::Off, waits)) => {
                        cell.push_str(&format!(" (blocked: requires {})", waits.join(", ")))
                    }
                    Some((_, waits)) => {
                        cell.push_str(&format!(" (out of order: requires {})", waits.join(", ")))
                    }
                    None => {}
                }
                match (&self.recorded, value) {
                    (Some(recorded), _) if recorded[i].is_none() => cell.push_str(" (db unreachable)"),
                    (Some(recorded), FeatureValue::Stage(want)) => {
                        let stages = recorded[i].as_ref().expect("reachable");
                        let have = stages.get(feature).copied().unwrap_or(Stage::Off);
                        cell.push_str(&stage_gap(
                            *want,
                            have,
                            self.refused.get(&(feature.clone(), i)).copied(),
                        ));
                    }
                    (Some(_), FeatureValue::Flag(_)) => match self.published[i].get(feature) {
                        None => cell.push_str(" (db: no row yet: apply pending)"),
                        Some(row) if row.value != value.to_string() => {
                            cell.push_str(&format!(" (db says {}: apply pending)", row.value))
                        }
                        Some(_) => {}
                    },
                    (None, _) => {}
                }
                row.push(cell);
            }
            row.push(match self.status(feature, values) {
                "" => String::new(),
                status => format!("<- {status}"),
            });
            grid.push(row);
        }
        print_grid(grid);
        if !self.local.is_empty() {
            println!("(local): set in ruin.local.toml, for this checkout only");
        }
        if !self.disposable.is_empty() {
            let envs: Vec<String> = self
                .disposable
                .iter()
                .map(|(env, source)| match source {
                    Source::Committed => env.clone(),
                    Source::Local => format!("{env} (local)"),
                })
                .collect();
            println!(
                "Disposable: {} (destructive changes apply without --allow-destructive; lifecycle features walk \
                 through stages)",
                envs.join(", ")
            );
        }
        if !self.steps.is_empty() {
            let note = if self.recorded.is_some() { "" } else { " (--live reads each database's record)" };
            println!("\nData steps{note}:");
            let mut grid = vec![{
                let mut header = vec!["STEP".to_string(), "WHEN".to_string()];
                header.extend(self.envs.iter().cloned());
                header
            }];
            for (name, (when, cells)) in &self.steps {
                let mut row = vec![name.clone(), when.clone().unwrap_or_else(|| "next apply".into())];
                row.extend(cells.iter().cloned());
                grid.push(row);
            }
            print_grid(grid);
        }
        for (feature, envs) in self.undeclared() {
            println!(
                "\n{feature} is recorded in a database ({}) but not declared in the schema files. If it was \
                 finished, the next apply there clears the record; otherwise declare it again.",
                envs.join(", ")
            );
        }
        self.print_claims();
    }

    /// Each step's state in one environment: from its database's records with `db` (`--live`),
    /// else only whether the configured stage has it due.
    fn step_cells(
        db: Option<&mut dyn Database>,
        loaded: &Loaded,
        recorded: &lifecycle::Stages,
    ) -> Result<Vec<(String, Option<String>, String)>> {
        use ruin_core::steps::{self, Status};
        let live = db.is_some();
        let (records, mut db) = match db {
            Some(db) => (steps::read_records(db)?, Some(db)),
            None => (BTreeMap::new(), None),
        };
        let states = steps::statuses(&loaded.schema.steps, &records, &loaded.stages, recorded)
            .map_err(anyhow::Error::msg)?;
        let mut out = Vec::new();
        for state in states {
            let verify = loaded.schema.steps[&state.name].verify.clone();
            let cell = match &state.status {
                Status::Waiting(_) => "waiting".to_string(),
                Status::Pending if live => "pending".to_string(),
                Status::Pending => "due".to_string(),
                Status::Resume { batches, .. } => format!("interrupted after batch {batches}"),
                Status::Restart => "pending (restarts)".to_string(),
                Status::Rerun => "pending (runs again)".to_string(),
                Status::Check | Status::AwaitingGate => match (db.as_deref_mut(), verify) {
                    (Some(db), Some(v)) => match db.query_scalar(&steps::verify_query(&v)) {
                        Ok(Some(one)) if one == "1" => "verify holds".to_string(),
                        Ok(_) => "blocked by verify".to_string(),
                        Err(e) => {
                            format!("verify fails: {}", e.to_string().lines().next().unwrap_or_default())
                        }
                    },
                    _ => "gate".to_string(),
                },
                Status::Done { at, changed, .. } => format!(
                    "done {}{}",
                    ruin_core::identity::display_time(at),
                    if *changed { " (changed since)" } else { "" }
                ),
                Status::Missed(_) => "skipped".to_string(),
                Status::Blocked(_) => "blocked: not run".to_string(),
            };
            out.push((state.name, state.when, cell));
        }
        Ok(out)
    }

    /// With --live, whom each environment's database belongs to (see `project` in ruin.toml).
    fn print_claims(&self) {
        let any_claim = self.claims.iter().any(|c| matches!(c, Ok(Some(_))));
        if self.claims.is_empty() || (self.project.is_none() && !any_claim) {
            return;
        }
        println!("\nDatabases:");
        let width = self.envs.iter().map(String::len).max().unwrap_or(0);
        for (env, claim) in self.envs.iter().zip(&self.claims) {
            let target = self.project.clone().map(|project| Claim { project, env: Some(env.clone()) });
            let line = match (claim, &target) {
                (Err(e), _) => format!("unreachable ({e})"),
                (Ok(None), Some(target)) => format!("unclaimed: the next apply claims it for {target}"),
                (Ok(None), None) => "unclaimed".to_string(),
                (Ok(Some(rec)), target) => {
                    let last = format!("last applied {}", rec.last_applied.describe());
                    match target {
                        None => {
                            format!("claimed by {} ({last}); ruin.toml names no project", rec.claim().short())
                        }
                        Some(t) if identity::check(Some(rec), t).is_some() => format!(
                            "MISMATCH: claimed by {}, not {} ({last}); [env.{env}]'s url points at \
                             another database, and plan/apply there refuse",
                            rec.claim().short(),
                            t.short()
                        ),
                        Some(_) => format!("{} ({last})", rec.claim().short()),
                    }
                }
            };
            println!("  {env:<width$}  {line}");
        }
    }
}

/// `ruin features --json`, format 1 (documented in docs/design/feature-flags.md). Fields are
/// only ever added; a breaking change gets a new `format`.
#[derive(Debug, serde::Serialize)]
struct FeatureReport {
    format: u32,
    project: Option<String>,
    /// In ruin.toml's order; only `-e`'s when given.
    environments: indexmap::IndexMap<String, EnvFeatures>,
}

#[derive(Debug, serde::Serialize)]
struct EnvFeatures {
    features: BTreeMap<String, FeatureEntry>,
    /// With --live, why the database could not be read (its entries then have no `database`).
    #[serde(skip_serializing_if = "Option::is_none")]
    database_error: Option<String>,
}

#[derive(Debug, serde::Serialize)]
struct FeatureEntry {
    /// `flag` or `lifecycle`.
    kind: ruin_core::features::Kind,
    /// What this environment is set to: `on`/`off`, or a stage. Applying writes it to the
    /// database.
    value: String,
    /// Where the value comes from: `schema` (the declared default), `ruin.toml` or
    /// `ruin.local.toml` (the actual file names).
    source: String,
    description: Option<String>,
    /// With --live: the database's `_ruin_features` row (`null` when it has none yet); absent
    /// without --live.
    #[serde(skip_serializing_if = "Option::is_none")]
    database: Option<Option<ruin_core::features::Record>>,
}

impl FeatureReport {
    fn load(cli: &Cli, config: &Config, live: bool) -> Result<Self> {
        let mut environments = indexmap::IndexMap::new();
        if let Some(env) = &cli.env
            && !config.env.contains_key(env)
        {
            bail!("environment `{env}` is not defined in {}", cli.config.display());
        }
        for (env_name, env) in &config.env {
            if cli.env.as_ref().is_some_and(|e| e != env_name) {
                continue;
            }
            let overrides = config_feature_values(&env.effective_features(), env_name)?;
            let loaded =
                ruin_hcl::load(&env.schema, &overrides).with_context(|| format!("environment {env_name}"))?;
            let (rows, database_error) = if live {
                let read = env.resolved_url(env_name).and_then(|url| connect(&url)).and_then(|mut db| {
                    warn_untrusted(
                        db.as_mut(),
                        env_name,
                        cli.trust_roles.iter().chain(&env.trusted_roles).cloned().collect(),
                    )?;
                    Ok(ruin_core::features::read(db.as_mut())?)
                });
                match read {
                    Ok(rows) => (Some(rows), None),
                    Err(e) => (None, Some(format!("{e:#}").lines().next().unwrap_or_default().to_string())),
                }
            } else {
                (None, None)
            };
            let features = loaded
                .features
                .iter()
                .map(|(name, value)| {
                    let kind = match value {
                        FeatureValue::Flag(_) => ruin_core::features::Kind::Flag,
                        FeatureValue::Stage(_) => ruin_core::features::Kind::Lifecycle,
                    };
                    let source = match env.feature_source(name) {
                        Some(Source::Local) => file_name(&cli.local_config_path()),
                        Some(Source::Committed) => file_name(&cli.config),
                        None => "schema".to_string(),
                    };
                    let entry = FeatureEntry {
                        kind,
                        value: value.to_string(),
                        source,
                        description: loaded.feature_decls.get(name).and_then(|d| d.description.clone()),
                        database: rows.as_ref().map(|rows| rows.get(name).cloned()),
                    };
                    (name.clone(), entry)
                })
                .collect();
            environments.insert(env_name.clone(), EnvFeatures { features, database_error });
        }
        Ok(FeatureReport { format: 1, project: config.project.clone(), environments })
    }

    /// `export PREFIX_NAME=value` per feature of the one environment `-e` named: flags as
    /// `true`/`false`, stages by name. Read with --live, the database's values (every feature
    /// must have a row: apply first).
    fn env_exports(&self, prefix: &str) -> Result<String> {
        let mut envs = self.environments.iter();
        let (Some((env, features)), None) = (envs.next(), envs.next()) else {
            bail!("--env-exports needs one environment, named with -e");
        };
        if let Some(e) = &features.database_error {
            bail!("environment {env}: cannot read the database: {e}");
        }
        let mut out = String::new();
        let mut names: BTreeMap<String, &str> = BTreeMap::new();
        for (name, entry) in &features.features {
            let value = match &entry.database {
                Some(Some(row)) => row.value.clone(),
                Some(None) => bail!(
                    "environment {env}: the database has no value for feature {name} yet; run `ruin apply -e {env}` \
                     first (or leave out --live for the configured values)"
                ),
                None => entry.value.clone(),
            };
            let value = match (entry.kind, value.as_str()) {
                (ruin_core::features::Kind::Flag, "on") => "true".to_string(),
                (ruin_core::features::Kind::Flag, "off") => "false".to_string(),
                (_, v) if v.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') => v.to_string(),
                (_, v) => format!("'{}'", v.replace('\'', r"'\''")),
            };
            let var: String = format!("{prefix}{name}")
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' })
                .collect();
            if var.is_empty() || var.starts_with(|c: char| c.is_ascii_digit()) {
                bail!("feature {name}: `{var}` is not a valid variable name; pass --prefix");
            }
            if let Some(other) = names.insert(var.clone(), name) {
                bail!("features {other} and {name} both export as {var}");
            }
            out.push_str(&format!("export {var}={value}\n"));
        }
        Ok(out)
    }
}

/// A path's file name, for messages (`ruin.toml`).
fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())
}

/// How a database's recorded stage differs from the configured one, for `ruin features --live`
/// (empty when they agree).
fn stage_gap(want: Stage, have: Stage, refused: Option<lifecycle::Refusal>) -> String {
    use lifecycle::Refusal;
    use std::cmp::Ordering;
    match (have.cmp(&want), refused) {
        (Ordering::Equal, _) => String::new(),
        (_, Some(Refusal::Requirement)) => {
            format!(" (db at {have}: apply refused: a feature it requires is behind)")
        }
        (_, Some(Refusal::Unsupported)) => {
            format!(" (db at {have}: apply refused: it splits columns into an existing table)")
        }
        (Ordering::Less, Some(Refusal::Skip)) => format!(" (db at {have}: more than one stage behind)"),
        (Ordering::Less, _) => format!(" (db at {have}: apply pending)"),
        (Ordering::Greater, None) => format!(" (db at {have}: apply rolls back)"),
        (Ordering::Greater, Some(Refusal::LossyRollback)) => {
            format!(" (db at {have}: rollback refused: it would lose writes)")
        }
        (Ordering::Greater, Some(_)) => format!(" (db at {have}: ahead of this setting)"),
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

/// `ruin feature set` (each value given) and `ruin feature advance` (one feature, value `None`:
/// the stage after the one the database recorded): writes the values into ruin.toml (or
/// ruin.local.toml) and applies them together, restoring the file if the apply fails or is
/// declined.
fn set_features(cli: &Cli, moves: &[(&str, Option<&str>)], local: bool, flags: &ApplyFlags) -> Result<()> {
    let env = cli.env_name().to_string();
    let committed = cli.config.display();
    if !cli.config.exists() {
        bail!(
            "no {committed} found; `ruin feature set/advance` records the stage in [env.{env}.features] there"
        );
    }
    if !cli.config()?.env.contains_key(&env) {
        let names: Vec<String> = cli.config()?.env.keys().cloned().collect();
        bail!("{committed} has no [env.{env}] (environments: {}); choose one with -e", names.join(", "));
    }
    if !cli.uses_env() {
        bail!(
            "--url points at another database than [env.{env}], whose stage this would record; \
             name the environment with -e, or drop --url"
        );
    }
    let target = if local { cli.local_config_path() } else { cli.config.clone() };
    let config_path = target.display().to_string();
    let desired = cli.desired()?;
    let rerun_env = cli.env_flag();
    let local_flag = if local { " --local" } else { "" };

    // Each feature's new value, checked.
    let mut values: Vec<(&str, toml_edit::Value, String)> = Vec::new();
    let mut stages = desired.stages.clone();
    let mut versions = Vec::new();
    for (i, &(name, value)) in moves.iter().enumerate() {
        if moves[..i].iter().any(|(n, _)| *n == name) {
            bail!("{name} is given twice");
        }
        for flag in &cli.features {
            if ruin_hcl::parse_flag(flag).is_ok_and(|(f, _)| f == name) {
                bail!("-F {flag} would override the value being set; drop it");
            }
        }
        if !local && cli.env_config()?.is_some_and(|e| e.feature_source(name) == Some(Source::Local)) {
            bail!(
                "{} sets {name} for {env}, which overrides {config_path}: pass --local to change it there, \
                 or remove it from {0} to follow {config_path}",
                cli.local_name()
            );
        }
        let Some(decl) = desired.feature_decls.get(name) else {
            bail!("unknown feature `{name}` (not declared in any schema file)");
        };
        let (new_value, describe): (toml_edit::Value, String) = match value {
            Some(raw) if decl.is_lifecycle() => {
                let stage: Stage = raw.parse().map_err(anyhow::Error::msg)?;
                (stage.as_str().into(), format!("\"{stage}\""))
            }
            Some(raw) => match raw.to_ascii_lowercase().as_str() {
                "on" | "true" => (true.into(), "true".into()),
                "off" | "false" => (false.into(), "false".into()),
                other => bail!("`{name}` is an on/off feature: expected on or off, got `{other}`"),
            },
            None => {
                if !decl.is_lifecycle() {
                    bail!("`{name}` is an on/off feature; use `ruin feature set {name} on|off`");
                }
                let mut db = connect(&cli.url()?)
                    .with_context(|| format!("reading the stage {env}'s database has recorded for {name}"))?;
                warn_untrusted(db.as_mut(), &env, cli.trusted_roles()?)?;
                let recorded =
                    state::read_feature_stages(db.as_mut())?.get(name).copied().unwrap_or(Stage::Off);
                let Some(next) = recorded.next() else {
                    bail!(
                        "{name} is already at contract in {env}'s database. Once every environment is there, \
                         `ruin feature finish {name}` cleans up the schema files"
                    );
                };
                println!("{name}: {env}'s database is at {recorded}; advancing to {next}.\n");
                (next.as_str().into(), format!("\"{next}\""))
            }
        };
        if let Some(stage) =
            new_value.as_str().and_then(|s| s.parse::<Stage>().ok()).filter(|_| decl.is_lifecycle())
        {
            stages.insert(name.to_string(), stage);
            versions.push((name, stage));
        }
        values.push((name, new_value, describe));
    }
    // Only what these moves break, taken together: moves that leave features out of order as they
    // were, or put them right, go ahead.
    if let Some(unmet) = lifecycle::requirement_violations(&desired.stages, &stages, &desired.requires, true)
        .into_iter()
        .next()
    {
        // A single move another feature blocks: suggest moving both, naming it and the stage
        // that meets the requirement (off for one requiring this feature).
        let hint = match moves {
            [(name, Some(value))] => {
                let at = |f: &str| stages.get(f).copied().unwrap_or(Stage::Off);
                let mut also = Vec::new();
                for (feature, needs) in &desired.requires {
                    for (other, needed) in needs {
                        if other == name && at(feature) > Stage::Off && at(name) < *needed {
                            also.push(format!("{feature} off"));
                        } else if feature == name && at(name) > Stage::Off && at(other) < *needed {
                            also.push(format!("{other} {needed}"));
                        }
                    }
                }
                if also.is_empty() {
                    String::new()
                } else {
                    format!(
                        " (to move them together in one apply: `ruin feature set {name} {value} {}{rerun_env}{local_flag}`)",
                        also.join(" ")
                    )
                }
            }
            _ => String::new(),
        };
        bail!("{unmet} (in {env}){hint}");
    }
    for (name, stage) in &versions {
        if versions.len() == 1 {
            println!("App versions at {stage}: {}.\n", stage.app_versions());
        } else {
            println!("App versions with {name} at {stage}: {}.\n", stage.app_versions());
        }
    }

    let created = !target.exists();
    let old = if created {
        String::new()
    } else {
        std::fs::read_to_string(&target).with_context(|| format!("reading {config_path}"))?
    };
    let mut doc: toml_edit::DocumentMut = old.parse().with_context(|| config_path.clone())?;
    if local {
        // ruin.local.toml may not have the environment's section yet.
        let implicit = || {
            let mut t = toml_edit::Table::new();
            t.set_implicit(true);
            toml_edit::Item::Table(t)
        };
        if doc.get("env").is_none() {
            doc.insert("env", implicit());
        }
        if let Some(envs) = doc.get_mut("env").and_then(|e| e.as_table_like_mut())
            && envs.get(&env).is_none()
        {
            envs.insert(&env, implicit());
        }
    }
    let Some(env_table) =
        doc.get_mut("env").and_then(|e| e.get_mut(&env)).and_then(|e| e.as_table_like_mut())
    else {
        bail!("{config_path}: [env.{env}] is not a table");
    };
    if env_table.get("features").is_none() {
        let mut features = toml_edit::Table::new();
        features.set_implicit(false);
        env_table.insert("features", toml_edit::Item::Table(features));
    }
    let Some(features) = env_table.get_mut("features").and_then(|f| f.as_table_like_mut()) else {
        bail!("{config_path}: [env.{env}.features] is not a table");
    };
    let verb = if flags.plan_only { "Planning" } else { "Set" };
    let mut said = Vec::new();
    for (name, new_value, describe) in values {
        let previous =
            features.get(name).and_then(|v| v.as_value()).map(|v| v.to_string().trim().to_string());
        let before = features.get(name).map(|i| i.to_string());
        features.insert(name, toml_edit::Item::Value(new_value));
        if before != features.get(name).map(|i| i.to_string()) {
            said.push(match previous {
                Some(prev) => format!(
                    "{verb} {name} = {describe} in [env.{env}.features] of {config_path} (was {prev})."
                ),
                None => format!("{verb} {name} = {describe} in [env.{env}.features] of {config_path}."),
            });
        }
    }
    let new = doc.to_string();
    if new != old {
        std::fs::write(&target, &new).with_context(|| format!("writing {config_path}"))?;
        println!("{}\n", said.join("\n"));
        if created && !flags.plan_only {
            println!("Created {config_path}: keep it out of version control (add it to .gitignore).\n");
        }
    }

    let names: Vec<&str> = moves.iter().map(|(n, _)| *n).collect();
    let rerun = match moves {
        [(name, None)] => format!("ruin feature advance {name}{rerun_env}{local_flag}"),
        _ => {
            let pairs: Vec<String> =
                moves.iter().map(|(n, v)| format!("{n} {}", v.unwrap_or_default())).collect();
            format!("ruin feature set {}{rerun_env}{local_flag}", pairs.join(" "))
        }
    };
    let back = if names.len() == 1 {
        format!("{} is back as it was", names[0])
    } else {
        format!("{} are back as they were", names.join(", "))
    };
    let restore = || -> Result<()> {
        if new != old {
            if created {
                std::fs::remove_file(&target).with_context(|| format!("removing {config_path}"))?;
            } else {
                std::fs::write(&target, &old).with_context(|| format!("restoring {config_path}"))?;
            }
            if !flags.plan_only && created {
                println!("\n{config_path} removed again: {back}.");
            } else if !flags.plan_only {
                println!("\n{config_path} restored: {back}.");
            }
        }
        Ok(())
    };
    match run_apply(cli, None, flags, &rerun) {
        Ok(Applied::Planned) => {
            restore()?;
            println!("\nPlan only: nothing applied, {config_path} unchanged. Run `{rerun}` to apply.");
            Ok(())
        }
        Ok(Applied::Cancelled) => restore(),
        Ok(Applied::Done | Applied::NoChanges) => Ok(()),
        Err(e) => {
            restore()?;
            Err(e)
        }
    }
}

/// The engines the project's environments use (each one's `dialect`, else its URL's scheme;
/// `None` for one whose URL is all `${VAR}`), for SQL written into the schema files that
/// depends on the engine. With `--url`, its engine, which every environment that says one must
/// match.
fn project_engines(cli: &Cli, config: &Config) -> Result<Vec<Option<Box<dyn ruin_core::Dialect>>>> {
    let mut engines = Vec::new();
    for (name, env) in &config.env {
        let engine = match (&env.dialect, env.url.starts_with("${")) {
            (Some(spec), _) => Some(registry::dialect(spec)?),
            (None, false) => Some(registry::dialect_for_url(&env.url)?),
            // A URL that is all `${VAR}`: the engine of the variable's value, where it is set.
            (None, true) => expand_env_vars(&env.url, &|name| std::env::var(name).ok())
                .ok()
                .and_then(|url| registry::dialect_for_url(&url).ok()),
        };
        if let (Some(url), Some(engine)) = (&cli.url, &engine) {
            let given = registry::dialect_for_url(url)?;
            if given.name() != engine.name() {
                bail!(
                    "--url is a {} url, but environment {name} is {}: the schema files serve both, so finish \
                     without --url",
                    given.name(),
                    engine.name()
                );
            }
        }
        engines.push(engine);
    }
    if engines.is_empty()
        && let Some(url) = &cli.url
    {
        engines.push(Some(registry::dialect_for_url(url)?));
    }
    Ok(engines)
}

/// The one engine every environment says, if they all say the same one.
fn single_engine(engines: &[Option<Box<dyn ruin_core::Dialect>>]) -> Option<&dyn ruin_core::Dialect> {
    match engines {
        [Some(first), rest @ ..]
            if rest.iter().all(|e| e.as_ref().is_some_and(|e| e.name() == first.name())) =>
        {
            Some(first.as_ref())
        }
        _ => None,
    }
}

/// Whether the project's environments don't all say one engine (`Some`), and if so whether
/// because one's engine isn't known (`Some(true)`): `feature finish` then writes derived views
/// uncast, so planning reads them uncast wherever the engine allows
/// (`PlanOptions::uncast_derived_views`), and finishing changes nothing readers see. A project
/// without a config, or one `--url` alone, has one engine.
fn mixed_engines(cli: &Cli) -> Option<bool> {
    if !cli.config.exists() {
        return None;
    }
    let config = cli.config().ok()?;
    let engines = project_engines(cli, &config).ok()?;
    (!engines.is_empty() && single_engine(&engines).is_none()).then(|| engines.iter().any(Option::is_none))
}

/// Sets `options.uncast_derived_views` for the project (see [`mixed_engines`]), saying so where
/// it is only because an environment's engine isn't known and it changes this plan's views.
fn set_uncast_derived_views(
    cli: &Cli,
    options: &mut PlanOptions,
    desired: &Schema,
    dialect: &dyn ruin_core::Dialect,
) {
    let mixed = mixed_engines(cli);
    options.uncast_derived_views = mixed.is_some();
    if mixed == Some(true)
        && !dialect.view_cast_required()
        && desired.views.values().any(|v| !v.casts.is_empty())
    {
        println!(
            "Note: derived views uncast: environments don't all name one engine; set `dialect` on each in \
             ruin.toml (see \"As built: casts on every engine\" in docs/design/view-switching.md).\n"
        );
    }
}

/// The schema every environment's database is in (SQLite `main`, the MySQL database its url
/// names, Postgres's `current_schema()`, read by connecting), or `--url`'s: `None` where one
/// can't be told (a url from the environment, a server not reachable) or they differ.
fn project_namespace(cli: &Cli, config: &Config) -> Option<String> {
    let urls: Vec<String> = match &cli.url {
        Some(url) => vec![url.clone()],
        None => config.env.values().map(|e| e.url.clone()).collect(),
    };
    let mut found: Option<String> = None;
    for url in urls {
        if url.starts_with("${") {
            return None;
        }
        let ns = match registry::dialect_for_url(&url).ok()?.name() {
            "sqlite" => "main".to_string(),
            "mysql" => {
                let rest = &url[url.find("://")? + 3..];
                let path = &rest[rest.find('/')? + 1..];
                path.split('?').next().filter(|d| !d.is_empty())?.to_string()
            }
            _ => registry::connect(&url).ok()?.query_scalar("SELECT current_schema()").ok()??,
        };
        match &found {
            Some(f) if *f != ns => return None,
            _ => found = Some(ns),
        }
    }
    found
}

fn finish_feature(cli: &Cli, name: &str, yes: bool, force: bool, check_db: bool) -> Result<()> {
    let config = cli.config()?;
    let table = FeatureTable::load(&config, check_db, None)?;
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

    // What ruin derives at contract (switched views, carried constraints, moved foreign keys)
    // is written into the files, since afterwards there is no feature left to derive it from.
    let mut overrides = cli.feature_overrides()?;
    overrides.insert(name.to_string(), Stage::Contract.to_string());
    let at_contract = ruin_hcl::load(&cli.schema_path()?, &overrides)?;
    // Derived views are written with the casts their engine has them with, where every
    // environment says the same engine. Otherwise uncast, which every engine accepts: an engine
    // that casts then replaces the view on its next apply.
    let engines = project_engines(cli, &config)?;
    let one = single_engine(&engines);
    let inputs = match one {
        Some(d) => ruin_hcl::finish_inputs(&at_contract, name, &|e, ty, c| d.view_cast(e, ty, c)),
        None => ruin_hcl::finish_inputs(&at_contract, name, &|_, _, _| None),
    }
    .map_err(anyhow::Error::msg)?;
    let mut inputs = inputs;
    // Views qualifying a renamed table's old name with the databases' schema (`main.users`).
    let namespace = project_namespace(cli, &config);
    let in_schema = match (&namespace, one) {
        (Some(ns), Some(d)) => ruin_core::views::InSchema::Named(ns, ruin_core::views::Fold::of(d.name())),
        _ => ruin_core::views::InSchema::Unknown,
    };
    ruin_hcl::finish_qualified_views(&at_contract, name, &mut inputs, in_schema)
        .map_err(anyhow::Error::msg)?;
    // In such a project MySQL and SQLite read derived views uncast all along
    // (`PlanOptions::uncast_derived_views`), so only an engine that must cast them (postgres), or
    // one not known, sees the uncast SQL as a change, and values read through the view may then
    // show differently.
    let recast = one.is_none() && !inputs.cast_views.is_empty();
    let casting = engines.iter().any(|e| e.as_ref().is_none_or(|e| e.view_cast_required()));
    if recast && casting {
        let mut named: Vec<&str> = engines.iter().flatten().map(|e| e.name()).collect();
        named.sort_unstable();
        named.dedup();
        let why = if engines.iter().any(Option::is_none) {
            "not every environment says its engine (set `dialect` on it in ruin.toml)".to_string()
        } else {
            format!("the environments use different engines ({})", named.join(", "))
        };
        println!(
            "Warning: {} written without casts, since {why}; on postgres the next apply drops and creates {}, \
             and values read through {} lose the derived cast's form (a numeric(10,2) column derived from \
             `cents / 100.0` shows 2.5000 instead of 2.50). Write the cast into the view to keep it; see \
             \"As built: casts on every engine\" in docs/design/view-switching.md.\n",
            inputs.cast_views.iter().map(|v| format!("view {v}")).collect::<Vec<_>>().join(", "),
            if inputs.cast_views.len() == 1 { "it" } else { "them" },
            if inputs.cast_views.len() == 1 { "it" } else { "them" }
        );
    }

    let mut edits: Vec<(PathBuf, String, String)> = Vec::new();
    let mut removed = 0;
    let mut permanent = 0;
    let mut switched = 0;
    let mut befores = 0;
    let mut carried = 0;
    let mut retargeted = 0;
    let mut steps = 0;
    for file in schema_files(&cli.schema_path()?)? {
        let old = std::fs::read_to_string(&file)?;
        let (new, report) =
            ruin_hcl::finish_feature(&old, name, &inputs).with_context(|| file.display().to_string())?;
        removed += report.removed.len();
        permanent += report.made_permanent.len();
        switched += report.switched_views.len();
        befores += report.removed_befores.len();
        carried += report.carried.len();
        retargeted += report.retargeted.len();
        steps += report.removed_steps.len();
        if new != old {
            edits.push((file, old, new));
        }
    }
    for config in [cli.config.clone(), cli.local_config_path()] {
        if !config.exists() {
            continue;
        }
        let old = std::fs::read_to_string(&config)?;
        let mut doc: toml_edit::DocumentMut = old.parse().with_context(|| config.display().to_string())?;
        if let Some(envs) = doc.get_mut("env").and_then(|e| e.as_table_like_mut()) {
            for (_, env) in envs.iter_mut() {
                let Some(env) = env.as_table_like_mut() else { continue };
                let emptied = env
                    .get_mut("features")
                    .and_then(|f| f.as_table_like_mut())
                    .is_some_and(|features| features.remove(name).is_some() && features.is_empty());
                // Nothing left to set there: no empty `[env.X.features]` table behind.
                if emptied {
                    env.remove("features");
                }
            }
        }
        let new = doc.to_string();
        if new != old {
            edits.push((config, old, new));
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
         switches {switched} view(s) to the new columns, removes {befores} view `before` block(s), writes out \
         {carried} carried constraint(s), moves {retargeted} foreign key(s) to the new columns, removes {steps} data \
         step(s)."
    );
    if !inputs.cross_table_views.is_empty() {
        println!(
            "{} now read{} the moved columns from the other table by a subquery on the key: consider rewriting \
             {} as a LEFT JOIN, which engines plan better (filtering on a moved column through the subquery scans \
             every row).",
            inputs.cross_table_views.iter().map(|v| format!("view {v}")).collect::<Vec<_>>().join(", "),
            if inputs.cross_table_views.len() == 1 { "s" } else { "" },
            if inputs.cross_table_views.len() == 1 { "it" } else { "them" }
        );
    }
    if !yes {
        use std::io::IsTerminal as _;
        if !std::io::stdin().is_terminal() {
            bail!(
                "finish needs confirmation, but stdin is not a terminal: review the changes above and pass --yes"
            );
        }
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
    if recast && casting {
        println!(
            "Done. `ruin plan` in each environment should now show no changes, except on postgres, where it drops \
             and creates {} once (see the warning above).",
            inputs.cast_views.iter().map(|v| format!("view {v}")).collect::<Vec<_>>().join(", ")
        );
    } else {
        println!("Done. `ruin plan` in each environment should now show no changes.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruin_core::{Hazard, LogicalOp};

    #[test]
    fn batch_pause_durations() {
        use std::time::Duration;
        assert_eq!(parse_duration("250ms"), Ok(Duration::from_millis(250)));
        assert_eq!(parse_duration("2s"), Ok(Duration::from_secs(2)));
        assert_eq!(parse_duration("1m"), Ok(Duration::from_secs(60)));
        assert!(parse_duration("2").unwrap_err().contains("unit"));
        assert!(parse_duration("fast").is_err());
    }

    #[test]
    fn config_urls_expand_environment_variables() {
        let vars = |name: &str| match name {
            "DB_URL" => Some("postgres://u:p%40ss@h/d".to_string()),
            "PW" => Some("s3cret".to_string()),
            _ => None,
        };
        assert_eq!(expand_env_vars("${DB_URL}", &vars).unwrap(), "postgres://u:p%40ss@h/d");
        assert_eq!(
            expand_env_vars("postgres://u:${PW}@h:5432/d", &vars).unwrap(),
            "postgres://u:s3cret@h:5432/d"
        );
        assert_eq!(expand_env_vars("sqlite://a$b.db", &vars).unwrap(), "sqlite://a$b.db");
        assert_eq!(expand_env_vars("x$${PW}", &vars).unwrap(), "x${PW}");
        let err = expand_env_vars("postgres://u:${MISSING}@h/d", &vars).unwrap_err().to_string();
        assert!(err.contains("MISSING is not set"), "{err}");
        assert!(expand_env_vars("${PW", &vars).is_err());
        assert!(expand_env_vars("${not-a-name}", &vars).is_err());
    }

    /// Postgres adds a foreign key or check on an existing table `NOT VALID`, validates it, then
    /// confirms it with a check step. That confirmation only holds after the plan ran, so it must
    /// not be run before applying (it used to refuse every such plan with "found 0").
    #[cfg(feature = "postgres")]
    #[test]
    fn post_validation_checks_are_not_run_before_applying() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/precheck_violations");
        let from = ruin_hcl::parse_path(&dir.join("from.hcl")).unwrap();
        let to = ruin_hcl::parse_path(&dir.join("to.hcl")).unwrap();
        let dialect = ruin_postgres::PostgresDialect::default();
        let plan = ruin_core::plan(&from, &to, &dialect, &ruin_core::PlanOptions::default()).unwrap();
        let mut confirmations = 0;
        for step in &plan.physical.steps {
            let op = plan.logical.nodes.get(step.node).map(|n| &n.op);
            if matches!(step.kind, StepKind::Check { .. })
                && matches!(op, Some(LogicalOp::AddForeignKey { .. } | LogicalOp::AddCheck { .. }))
            {
                confirmations += 1;
                assert!(!checks_start_state(op, false) && !checks_start_state(op, true));
            }
        }
        assert!(confirmations > 0, "the fixture should add a NOT VALID foreign key or check");
    }

    fn cli(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("ruin").chain(args.iter().copied())).unwrap()
    }

    #[test]
    fn the_local_config_sits_next_to_the_config() {
        assert_eq!(cli(&["plan"]).local_config_path(), PathBuf::from("ruin.local.toml"));
        assert_eq!(
            cli(&["--config", "deploy/app.toml", "plan"]).local_config_path(),
            PathBuf::from("deploy/app.local.toml")
        );
        let err = Cli::try_parse_from(["ruin", "apply", "--walk", "--allow-skip"]).err().expect("conflict");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn local_settings_override_and_disposable_follows_the_closest_file() {
        let mut env: EnvConfig =
            toml::from_str("url = \"sqlite://x\"\nfeatures = { f = \"off\", g = true }").unwrap();
        assert_eq!(env.disposable(), None);
        env.local = Some(toml::from_str("disposable = true\nfeatures = { f = \"expand\" }").unwrap());
        assert_eq!(env.feature_source("f"), Some(Source::Local));
        assert_eq!(env.feature_source("g"), Some(Source::Committed));
        assert_eq!(env.feature_source("h"), None);
        assert_eq!(env.effective_features()["f"].as_str(), Some("expand"));
        assert_eq!(env.disposable(), Some(Source::Local));
        // A local `disposable = false` opts this checkout out of a committed `true`.
        env.disposable = true;
        env.local = Some(toml::from_str("disposable = false").unwrap());
        assert_eq!(env.disposable(), None);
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
    fn allow_destructive_optionally_names_features() {
        let parse = |args: &[&str]| match cli(args).command {
            Command::Apply { plan, flags, .. } => (plan, flags.allow_destructive),
            _ => unreachable!(),
        };
        assert_eq!(parse(&["apply"]), (None, None));
        assert_eq!(parse(&["apply", "--allow-destructive"]), (None, Some(vec![])));
        let names = parse(&["apply", "--allow-destructive=a,b", "--allow-destructive=c"]).1.unwrap();
        assert_eq!(names, ["a", "b", "c"]);
        // A value needs `=`, so a plan file after the bare flag stays the plan file.
        assert_eq!(
            parse(&["apply", "--allow-destructive", "plan.json"]),
            (Some(PathBuf::from("plan.json")), Some(vec![]))
        );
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

    /// Whether a check change is a widening (no hazard) is worked out again too.
    #[test]
    fn saved_plans_recheck_widening() {
        let dialect = registry::dialect("postgres").unwrap();
        let schema = |values: &str| {
            ruin_hcl::parse_str(&format!(
                "table \"t\" {{\n  column \"k\" {{ type = text }}\n  check \"k_known\" {{ expr = sql(\"k IN ({values})\") }}\n}}\n"
            ))
            .unwrap()
        };
        let plan =
            ruin_core::plan(&schema("'a', 'b'"), &schema("'a'"), dialect.as_ref(), &PlanOptions::default())
                .unwrap();
        assert!(plan.hazards().iter().any(|h| matches!(h, Hazard::MayFail(_))), "{}", plan.logical.explain());

        let mut edited: Plan = serde_json::from_str(&serde_json::to_string(&plan).unwrap()).unwrap();
        for node in &mut edited.logical.nodes {
            if let LogicalOp::ReplaceCheck { widening, .. } = &mut node.op {
                *widening = true;
            }
            node.hazards.clear();
        }
        rederive(&mut edited, dialect.as_ref()).unwrap();
        assert_eq!(edited, plan);
    }
}
