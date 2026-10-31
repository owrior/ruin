use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::dialect::Dialect;
use crate::diff::diff;
use crate::error::{Error, Result};
use crate::lifecycle::{Backfill, Binding, DEFAULT_BATCH_SIZE, Stages, Verification, label};
use crate::logical::LogicalOp;
use crate::logical::{Hazard, LogicalPlan};
use crate::optimizer::{OptContext, optimize};
use crate::physical::PhysicalPlan;
use crate::renames::resolve_renames;
use crate::schema::Schema;
use crate::state::{ExpressionSources, expression_sources};
use crate::version::Version;

pub const PLAN_FORMAT_VERSION: u32 = 3;

/// A saved plan: what to run, and the exact database state it was computed against.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub version: u32,
    pub dialect: String,
    /// Server version the plan was lowered for; SQL and hazards can differ between versions.
    pub dialect_version: Version,
    /// Fingerprint of the introspected schema the plan was made from. `apply` refuses to run a
    /// plan whose fingerprint no longer matches the live database.
    pub fingerprint: String,
    pub logical: LogicalPlan,
    pub physical: PhysicalPlan,
    /// Destructive changes left out of this plan because they were not allowed.
    #[serde(default)]
    pub deferred: Vec<Deferred>,
    /// Default and check expressions as written in the schema files, recorded after apply so
    /// later reads can recognise the engine's rewritten form (see `state`).
    #[serde(default)]
    pub expression_sources: ExpressionSources,
    /// Lifecycle stages this plan moves the database to.
    #[serde(default)]
    pub feature_stages: Stages,
    /// Lifecycle stages the database had when the plan was made.
    #[serde(default)]
    pub recorded_stages: Stages,
}

#[derive(Debug, Clone, Default)]
pub struct PlanOptions {
    /// Leave out operations that delete data: the plan keeps the doomed tables and columns and
    /// does everything else. Whether a destructive plan may *run* is the caller's policy.
    pub defer_destructive: bool,
    /// Backfills to run in this plan: those of lifecycle features crossing into `migrate`
    /// (see `lifecycle::due_backfills`).
    pub backfills: Vec<Backfill>,
    /// Columns to check are filled before contract tightens them (see
    /// `lifecycle::due_verifications`).
    pub verifications: Vec<Verification>,
    /// Which lifecycle feature controls which elements, for labelling operations.
    pub bindings: Vec<Binding>,
    /// Target stage of each lifecycle feature, recorded in the database on apply.
    pub feature_stages: Stages,
    /// Stages the database had recorded when planning; a saved plan is stale if they change.
    pub recorded_stages: Stages,
}

impl PlanOptions {
    pub fn non_destructive() -> Self {
        PlanOptions { defer_destructive: true, ..PlanOptions::default() }
    }
}

/// A destructive change held back from a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Deferred {
    DropTable { table: String },
    DropColumn { table: String, column: String, warning: Option<String> },
}

impl fmt::Display for Deferred {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Deferred::DropTable { table } => write!(f, "drop table {table}"),
            Deferred::DropColumn { table, column, warning } => {
                write!(f, "drop column {table}.{column}")?;
                if let Some(w) = warning {
                    write!(f, " (warning: {w})")?;
                }
                Ok(())
            }
        }
    }
}

/// Runs the full pipeline: normalize, (retain), diff, optimize, lower.
pub fn plan(
    current: &Schema,
    desired: &Schema,
    dialect: &dyn Dialect,
    options: &PlanOptions,
) -> Result<Plan> {
    desired.validate().map_err(Error::Schema)?;
    crate::validate::check_rules(desired, dialect)?;

    let mut current_n = current.clone();
    current_n.normalize();
    let mut desired_n = desired.clone();
    desired_n.normalize();
    dialect.normalize_schema(&mut current_n);
    dialect.normalize_schema(&mut desired_n);
    dialect.validate_schema(&desired_n)?;
    if !dialect.capabilities().native_enums {
        add_enum_checks(&mut desired_n, &current_n, dialect);
    }
    crate::views::resolve_dependencies(&mut current_n);
    crate::views::resolve_dependencies(&mut desired_n);
    // From here on, "current" means current with renames applied.
    let (current_n, renames) = resolve_renames(&current_n, &desired_n)?;

    let deferred =
        if options.defer_destructive { retain_destructive(&current_n, &mut desired_n) } else { Vec::new() };

    let mut logical = diff(&current_n, &desired_n, dialect);
    logical.nodes.splice(0..0, LogicalPlan::from_ops(renames).nodes);
    let key_of = |table: &str| {
        desired_n
            .tables
            .get(table)
            .and_then(|t| t.primary_key.as_ref())
            .map(|pk| pk.columns.clone())
            .unwrap_or_default()
    };
    logical.nodes.extend(
        LogicalPlan::from_ops(options.backfills.iter().map(|b| LogicalOp::Backfill {
            table: b.table.clone(),
            column: b.column.clone(),
            source: b.source.clone(),
            key: key_of(&b.table),
            batch_size: b.batch_size.unwrap_or(DEFAULT_BATCH_SIZE),
        }))
        .nodes,
    );
    logical.nodes.extend(
        LogicalPlan::from_ops(
            options
                .verifications
                .iter()
                .map(|v| LogicalOp::VerifyFilled { table: v.table.clone(), column: v.column.clone() }),
        )
        .nodes,
    );
    let ctx = OptContext { current: &current_n, desired: &desired_n, dialect };
    let mut logical = optimize(logical, &ctx)?;
    for node in &mut logical.nodes {
        node.hazards = dialect.hazards(&node.op);
        node.feature = label(&node.op, &options.bindings);
    }
    if options.defer_destructive && logical.hazards().iter().any(Hazard::is_destructive) {
        return Err(Error::Schema("internal: destructive operation survived retention".into()));
    }
    let physical = dialect.lower(&logical)?;

    Ok(Plan {
        version: PLAN_FORMAT_VERSION,
        dialect: dialect.name().to_string(),
        dialect_version: dialect.version(),
        fingerprint: fingerprint(current),
        logical,
        physical,
        deferred,
        expression_sources: expression_sources(&desired_n),
        feature_stages: options.feature_stages.clone(),
        recorded_stages: options.recorded_stages.clone(),
    })
}

/// Engines without enum types enforce enum columns with a generated check instead:
/// `column IN ('a', 'b')`, named by [`enum_check_name`]. Changing the values changes the check.
/// A check created under the older name, `<table>_<column>_enum`, keeps that name.
fn add_enum_checks(schema: &mut Schema, current: &Schema, dialect: &dyn Dialect) {
    let enums = schema.enums.clone();
    for table in schema.tables.values_mut() {
        for col in table.columns.values() {
            let crate::types::LogicalType::Enum { name } = &col.ty else { continue };
            let Some(e) = enums.get(name) else { continue };
            let legacy = legacy_enum_check_name(&table.name, &col.name);
            let existing = current.tables.get(&table.name).is_some_and(|t| t.checks.contains_key(&legacy));
            let check_name = if existing { legacy } else { enum_check_name(&table.name, &col.name) };
            let expr = enum_check_expr(dialect, &col.name, &e.values);
            table.checks.insert(check_name.clone(), crate::schema::Check { name: check_name, expr });
        }
    }
}

/// The check enforcing an enum column where there are no enum types.
pub fn enum_check_expr(dialect: &dyn Dialect, column: &str, values: &[String]) -> String {
    let values: Vec<String> = values.iter().map(|v| dialect.quote_literal(v)).collect();
    format!("{} IN ({})", dialect.quote_ident(column), values.join(", "))
}

/// Name of the generated enum check on `table.column`: readable, unique per database (MySQL
/// check names are database-wide, and `a_b`.`c` and `a`.`b_c` must not collide), and at most 64
/// bytes (MySQL's identifier limit): `<table>_<column>` cut to fit, then `_enum_` and a hash of
/// the exact table and column names.
pub fn enum_check_name(table: &str, column: &str) -> String {
    const MAX: usize = 64;
    let hash: String =
        Sha256::digest(format!("{table}\0{column}")).iter().take(4).map(|b| format!("{b:02x}")).collect();
    let suffix = format!("_enum_{hash}");
    let mut prefix = format!("{table}_{column}");
    let mut cut = MAX - suffix.len();
    if prefix.len() > cut {
        while !prefix.is_char_boundary(cut) {
            cut -= 1;
        }
        prefix.truncate(cut);
    }
    prefix + &suffix
}

/// The name generated enum checks had before [`enum_check_name`].
pub fn legacy_enum_check_name(table: &str, column: &str) -> String {
    format!("{table}_{column}_enum")
}

/// Adds every table and column that `desired` would drop back into it, so the diff contains no
/// data loss. Working on the target schema (rather than filtering operations afterwards) keeps
/// ordering and table rebuilds coherent: a SQLite rebuild simply carries the kept column along.
fn retain_destructive(current: &Schema, desired: &mut Schema) -> Vec<Deferred> {
    let mut deferred = Vec::new();
    for (name, have) in &current.tables {
        match desired.tables.get_mut(name) {
            None => {
                desired.tables.insert(name.clone(), have.clone());
                deferred.push(Deferred::DropTable { table: name.clone() });
            }
            Some(want) => {
                for col in have.columns.values() {
                    if want.columns.contains_key(&col.name) {
                        continue;
                    }
                    let warning = (!col.nullable && col.default.is_none()).then(|| {
                        "kept as NOT NULL without a default; inserts that omit it will fail".to_string()
                    });
                    want.columns.insert(col.name.clone(), col.clone());
                    deferred.push(Deferred::DropColumn {
                        table: name.clone(),
                        column: col.name.clone(),
                        warning,
                    });
                }
            }
        }
    }
    deferred
}

pub fn fingerprint(schema: &Schema) -> String {
    let json = serde_json::to_vec(schema).expect("schema serializes");
    Sha256::digest(&json).iter().map(|b| format!("{b:02x}")).collect()
}

impl Plan {
    /// True when there is nothing to run (there may still be deferred changes).
    pub fn is_empty(&self) -> bool {
        self.logical.is_empty()
    }

    pub fn hazards(&self) -> Vec<Hazard> {
        self.logical.hazards()
    }

    pub fn is_destructive(&self) -> bool {
        self.hazards().iter().any(Hazard::is_destructive)
    }

    /// Fails if the database's recorded lifecycle stages changed since this plan was made.
    pub fn verify_stages(&self, recorded: &Stages) -> Result<()> {
        if *recorded == self.recorded_stages {
            Ok(())
        } else {
            Err(Error::Schema(
                "plan is stale: lifecycle stages recorded in the database changed since the plan was made"
                    .into(),
            ))
        }
    }

    /// Fails if the database has changed since this plan was made.
    pub fn verify_against(&self, current: &Schema) -> Result<()> {
        let found = fingerprint(current);
        if found == self.fingerprint {
            Ok(())
        } else {
            Err(Error::StalePlan { expected: self.fingerprint.clone(), found })
        }
    }
}
