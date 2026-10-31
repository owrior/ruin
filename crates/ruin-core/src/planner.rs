use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::dialect::Dialect;
use crate::diff::diff;
use crate::error::{Error, Result};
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
}

#[derive(Debug, Clone, Default)]
pub struct PlanOptions {
    /// Leave out operations that delete data: the plan keeps the doomed tables and columns and
    /// does everything else. Whether a destructive plan may *run* is the caller's policy.
    pub defer_destructive: bool,
}

impl PlanOptions {
    pub fn non_destructive() -> Self {
        PlanOptions { defer_destructive: true }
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

    let mut current_n = current.clone();
    current_n.normalize();
    let mut desired_n = desired.clone();
    desired_n.normalize();
    crate::views::resolve_dependencies(&mut current_n);
    crate::views::resolve_dependencies(&mut desired_n);
    // From here on, "current" means current with renames applied.
    let (current_n, renames) = resolve_renames(&current_n, &desired_n)?;

    let deferred =
        if options.defer_destructive { retain_destructive(&current_n, &mut desired_n) } else { Vec::new() };

    let mut logical = diff(&current_n, &desired_n, dialect);
    logical.nodes.splice(0..0, LogicalPlan::from_ops(renames).nodes);
    let ctx = OptContext { current: &current_n, desired: &desired_n, dialect };
    let mut logical = optimize(logical, &ctx)?;
    for node in &mut logical.nodes {
        node.hazards = dialect.hazards(&node.op);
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
        expression_sources: expression_sources(desired),
    })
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
