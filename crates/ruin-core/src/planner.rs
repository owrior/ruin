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
use crate::schema::{Column, Schema};
use crate::state::{ExpressionSources, expression_sources};
use crate::version::Version;

pub const PLAN_FORMAT_VERSION: u32 = 4;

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
    /// Features whose move to contract this plan does not record, because their drops were
    /// deferred (`--apply-non-destructive`): they stay at their previous stage until the old
    /// structures are actually gone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held_back: Vec<String>,
    /// Which lifecycle feature controls which elements, to tell which feature each destructive
    /// change belongs to (see [`Plan::destructive_changes`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bindings: Vec<Binding>,
    /// The project and environment the plan was made for, and the database's claim then (see
    /// `identity`). Set by the front end; `None` when the configuration names no project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<crate::identity::PlanIdentity>,
    /// The reference rows the plan was made from (see `data`): `apply` reads them again to
    /// check the fingerprint.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub data_reads: Vec<crate::data::DataRead>,
    /// Every declared data step and where it stands on this database (see `steps`), for plan
    /// output; those that run are `RunStep` operations.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<crate::steps::StepState>,
    /// Rows of `_ruin_features` (the feature values apps read) this plan writes: flags whose
    /// value changes, lifecycle features whose stage moves, and features without a row yet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub feature_changes: Vec<crate::features::Change>,
    /// What the plan leaves out of the schema files and why (role and grant blocks on an engine
    /// without roles).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// A change that deletes data, with the lifecycle features it belongs to (none for a change no
/// feature controls, say a column deleted from the schema files).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DestructiveChange {
    pub hazard: Hazard,
    pub features: Vec<String>,
}

impl fmt::Display for DestructiveChange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.hazard)?;
        if !self.features.is_empty() {
            write!(f, "  [{}]", self.features.join(", "))?;
        }
        Ok(())
    }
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
    /// Columns that must already exist in the database when their table does: the old columns a
    /// `replaces` derives without declaring them, as `(feature, table, column)`. A missing one is
    /// almost certainly a typo, and planning on would add an empty column and drop the real one.
    pub existing_columns: Vec<(String, String, String)>,
    /// Value of each on/off feature, published to `_ruin_features` on apply with the lifecycle
    /// stages (see [`crate::features`]).
    pub flags: std::collections::BTreeMap<String, bool>,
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
    DropTable {
        table: String,
    },
    DropColumn {
        table: String,
        column: String,
        warning: Option<String>,
    },
    /// A type change that would truncate or round existing values.
    ChangeType {
        table: String,
        column: String,
        from: String,
        to: String,
    },
    /// A row a `prune = true` data block would delete.
    DeleteRow {
        table: String,
        row: String,
    },
    /// A data step held back: its SQL deletes data, its lifecycle feature's move is held back
    /// (its drops deferred), or it runs after such a step. `reason` says which.
    Step {
        name: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        reason: String,
    },
    /// A managed role the schema files no longer declare.
    DropRole {
        role: String,
    },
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
            Deferred::ChangeType { table, column, from, to } => {
                write!(f, "change {table}.{column} from {from} to {to}")
            }
            Deferred::DeleteRow { row, .. } => write!(f, "delete row {row}"),
            Deferred::Step { name, reason } if reason.is_empty() => write!(f, "run step {name}"),
            Deferred::Step { name, reason } => write!(f, "run step {name} ({reason})"),
            Deferred::DropRole { role } => write!(f, "drop role {role}"),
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
    let data_reads = crate::data::reads(current, desired)?;
    if let Some(r) = data_reads.iter().find(|r| !current.rows.contains_key(&r.table)) {
        return Err(Error::Schema(format!(
            "internal: the rows of data block table {} were not read (read the database with \
             state::current_state_for)",
            r.table
        )));
    }

    let mut current_n = current.clone();
    crate::ignore::isolate_or_err(&mut current_n, &desired.ignore)?;
    current_n.normalize();
    let mut desired_n = desired.clone();
    desired_n.normalize();
    dialect.normalize_schema(&mut current_n);
    dialect.normalize_schema(&mut desired_n);
    crate::indexes::validate(&desired_n, dialect.name(), &dialect.index_support())?;
    dialect.validate_schema(&desired_n)?;
    if !dialect.capabilities().native_enums {
        add_enum_checks(&mut desired_n, &current_n, dialect);
    }
    crate::views::resolve_dependencies(&mut current_n);
    crate::views::resolve_dependencies(&mut desired_n);
    // From here on, "current" means current with renames applied.
    let (mut current_n, renames) = resolve_renames(&current_n, &desired_n)?;
    // Enum values renamed in place, likewise (see `enum_renames`).
    let value_renames = crate::enum_renames::rename_in_place(&mut current_n, &desired_n, dialect)?;
    for (feature, table, column) in &options.existing_columns {
        if let Some(have) = current_n.tables.get(table)
            && !have.columns.contains_key(column)
        {
            return Err(Error::Schema(format!(
                "feature {feature}: {table}.{column} is the column a `replaces` replaces, but the database has \
                 no such column. Check `replaces {{ column = column.<name> }}` names the existing column"
            )));
        }
    }

    let mut deferred = if options.defer_destructive {
        retain_destructive(&current_n, &mut desired_n, dialect)
    } else {
        Vec::new()
    };

    let held_back = held_back_features(&deferred, options);
    let mut logical = diff(&current_n, &desired_n, dialect);
    let rewrites = crate::enum_renames::rewrites(
        &current_n,
        &desired_n,
        dialect,
        &options.recorded_stages,
        &options.feature_stages,
        &mut logical,
    )?;
    // Renames first; then rows rewritten for renamed enum values, which go ahead of the rest of
    // the plan where nothing orders them (see `optimizer::change_phase`).
    logical
        .nodes
        .splice(0..0, LogicalPlan::from_ops(renames.into_iter().chain(value_renames).chain(rewrites)).nodes);
    let key_of = |table: &str, filled: &[&str]| {
        crate::steps::walk_key(current_n.tables.get(table), desired_n.tables.get(table), filled)
    };
    logical.nodes.extend(
        LogicalPlan::from_ops(options.backfills.iter().map(|b| match &b.across {
            Some(link) => LogicalOp::CopyAcross {
                link: link.clone(),
                key: {
                    // The parent's key, as the link names it: the copy walks the parent.
                    let (parent, columns): (&str, Vec<String>) = if link.to_child {
                        (&link.from, link.key.iter().map(|(f, _)| f.clone()).collect())
                    } else {
                        (&link.to, link.key.iter().map(|(_, t)| t.clone()).collect())
                    };
                    current_n
                        .tables
                        .get(parent)
                        .or_else(|| desired_n.tables.get(parent))
                        .map(|t| crate::steps::key_columns(t, &columns))
                        .unwrap_or_default()
                },
                batch_size: b.batch_size.unwrap_or(DEFAULT_BATCH_SIZE),
            },
            None => LogicalOp::Backfill {
                table: b.table.clone(),
                column: b.column.clone(),
                source: b.source.clone(),
                key: key_of(&b.table, &[b.column.as_str()]),
                batch_size: b.batch_size.unwrap_or(DEFAULT_BATCH_SIZE),
            },
        }))
        .nodes,
    );
    // A transform a sync trigger computes is tried on every existing row first: if it fails on
    // some value, the plan stops before the trigger exists (which would fail the old app's
    // writes of such values).
    logical.nodes.extend(
        LogicalPlan::from_ops(options.backfills.iter().filter_map(|b| {
            let crate::lifecycle::BackfillSource::Sql(expr) = &b.source else { return None };
            let synced = desired_n.syncs.values().any(|s| s.table == b.table && s.column == b.column);
            let have = current_n.tables.get(&b.table)?;
            let want = desired_n.tables.get(&b.table)?;
            let reads_existing = crate::views::referenced_columns(expr)
                .iter()
                .filter(|c| want.columns.keys().any(|w| w.eq_ignore_ascii_case(c)))
                .all(|c| have.columns.keys().any(|h| h.eq_ignore_ascii_case(c)));
            (synced && reads_existing).then(|| LogicalOp::VerifyEvaluates {
                table: b.table.clone(),
                column: b.column.clone(),
                expr: expr.clone(),
            })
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
    crate::ignore::check_plan(&logical, &current_n.unmanaged)?;
    // Roles and privileges once the tables and views are in place.
    let mut notes = Vec::new();
    if dialect.capabilities().roles {
        let roles = crate::roles::plan(
            &current_n,
            &desired_n,
            desired,
            &logical,
            dialect,
            options.defer_destructive,
        )?;
        deferred.extend(roles.deferred);
        for op in roles.ops {
            logical.nodes.push(crate::logical::Node {
                op,
                deps: Vec::new(),
                hazards: Vec::new(),
                feature: None,
            });
            let i = logical.nodes.len() - 1;
            logical.nodes[i].deps = crate::roles::deps(&logical.nodes, i);
        }
    } else if !desired.roles.is_empty() || !desired.grants.is_empty() {
        notes.push(format!(
            "role and grant blocks are left out: {} has no roles or privileges",
            dialect.name()
        ));
    }
    // Rows go in once the schema is in its final shape (see `data::diff` for their own order).
    let (row_ops, row_deferred) = crate::data::diff(&current.rows, desired, options.defer_destructive)?;
    logical.nodes.extend(LogicalPlan::from_ops(row_ops).nodes);
    deferred.extend(row_deferred);
    // Data steps run last, once everything else is in place; their gates are checked first.
    let steps = crate::steps::plan(
        current,
        desired,
        dialect,
        &options.feature_stages,
        &options.recorded_stages,
        options.defer_destructive,
        &held_back,
    )?;
    for op in steps.runs {
        // A step runs after the steps its `after` names that run in this plan too.
        let deps = match &op {
            LogicalOp::RunStep { step, .. } => logical
                .nodes
                .iter()
                .enumerate()
                .filter(|(_, n)| matches!(&n.op, LogicalOp::RunStep { step: s, .. } if step.after.contains(&s.name)))
                .map(|(i, _)| i)
                .collect(),
            _ => Vec::new(),
        };
        logical.nodes.push(crate::logical::Node { op, deps, hazards: Vec::new(), feature: None });
    }
    deferred.extend(steps.deferred);
    if !steps.checks.is_empty() {
        let shift = steps.checks.len();
        for node in &mut logical.nodes {
            node.deps.iter_mut().for_each(|d| *d += shift);
        }
        logical.nodes.splice(0..0, LogicalPlan::from_ops(steps.checks).nodes);
    }
    for node in &mut logical.nodes {
        node.hazards = dialect.hazards(&node.op);
        node.feature = label(&node.op, &options.bindings)
            .or_else(|| crate::enum_renames::label_dropped_sync(&node.op, &desired_n));
    }
    if options.defer_destructive && logical.hazards().iter().any(Hazard::is_destructive) {
        return Err(Error::Schema("internal: destructive operation survived retention".into()));
    }
    let feature_stages: Stages = options
        .feature_stages
        .iter()
        .map(|(f, s)| match held_back.contains(f) {
            true => {
                (f.clone(), options.recorded_stages.get(f).copied().unwrap_or(crate::lifecycle::Stage::Off))
            }
            false => (f.clone(), *s),
        })
        .collect();
    logical.groups = crate::linked::find(&logical, dialect, &options.recorded_stages, &feature_stages);
    let mut physical = dialect.lower(&logical)?;
    crate::locks::add_schema_locks(&mut physical, &logical, dialect, &current_n);

    let feature_stages: crate::lifecycle::Stages = options
        .feature_stages
        .iter()
        .map(|(f, s)| match held_back.contains(f) {
            true => {
                (f.clone(), options.recorded_stages.get(f).copied().unwrap_or(crate::lifecycle::Stage::Off))
            }
            false => (f.clone(), *s),
        })
        .collect();
    let feature_changes = crate::features::changes(
        &crate::features::desired(&options.flags, &feature_stages),
        &current.feature_records,
    );

    Ok(Plan {
        version: PLAN_FORMAT_VERSION,
        dialect: dialect.name().to_string(),
        dialect_version: dialect.version(),
        fingerprint: fingerprint(current),
        logical,
        physical,
        deferred,
        expression_sources: expression_sources(&desired_n),
        feature_stages,
        feature_changes,
        recorded_stages: options.recorded_stages.clone(),
        held_back,
        bindings: options.bindings.clone(),
        identity: None,
        data_reads,
        steps: steps.states,
        notes,
    })
}

/// Lifecycle features moving to contract whose drops (the old structures) were deferred.
fn held_back_features(deferred: &[Deferred], options: &PlanOptions) -> Vec<String> {
    use crate::lifecycle::{Element, Stage};
    let mut held: Vec<String> = options
        .bindings
        .iter()
        .filter(|b| {
            let to = options.feature_stages.get(&b.feature).copied().unwrap_or(Stage::Off);
            let from = options.recorded_stages.get(&b.feature).copied().unwrap_or(Stage::Off);
            to == Stage::Contract && from < Stage::Contract
        })
        .filter(|b| {
            deferred.iter().any(|d| match (d, &b.element) {
                (Deferred::DropTable { table }, Element::Table { table: t }) => t == table,
                (Deferred::DropColumn { table, column, .. }, Element::Column { table: t, column: c }) => {
                    t == table && c == column
                }
                _ => false,
            })
        })
        .map(|b| b.feature.clone())
        .collect();
    held.sort();
    held.dedup();
    held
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
fn retain_destructive(current: &Schema, desired: &mut Schema, dialect: &dyn Dialect) -> Vec<Deferred> {
    let mut deferred = Vec::new();
    for (name, have) in &current.tables {
        match desired.tables.get_mut(name) {
            None => {
                desired.tables.insert(name.clone(), have.clone());
                deferred.push(Deferred::DropTable { table: name.clone() });
            }
            Some(want) => {
                for col in have.columns.values() {
                    if let Some(wanted) = want.columns.get_mut(&col.name) {
                        // A type change that truncates or rounds values in place keeps the old
                        // type (and the default written for it). Rebuilds copy values unchanged.
                        let op = LogicalOp::AlterColumn {
                            table: name.clone(),
                            from: col.clone(),
                            to: Column { ty: wanted.ty.clone(), ..col.clone() },
                        };
                        if !dialect.types_equivalent(&col.ty, &wanted.ty)
                            && dialect.supports_in_place(&op, current)
                            && dialect.hazards(&op).iter().any(Hazard::is_destructive)
                        {
                            deferred.push(Deferred::ChangeType {
                                table: name.clone(),
                                column: col.name.clone(),
                                from: col.ty.to_string(),
                                to: wanted.ty.to_string(),
                            });
                            wanted.ty = col.ty.clone();
                            wanted.default = col.default.clone();
                        }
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

/// What a saved plan checks has not changed. Roles this database does not manage (the server's
/// others, which come and go with other databases) and their privileges are left out: a plan
/// that adopts or creates one fails at apply if it changed, without harm.
pub fn fingerprint(schema: &Schema) -> String {
    let mut schema = std::borrow::Cow::Borrowed(schema);
    if schema.roles.values().any(|r| !r.managed) {
        let s = schema.to_mut();
        s.roles.retain(|_, r| r.managed);
        let roles = std::mem::take(&mut s.roles);
        s.grants.retain(|g| roles.contains_key(&g.role));
        s.roles = roles;
    }
    let json = serde_json::to_vec(&*schema).expect("schema serializes");
    Sha256::digest(&json).iter().map(|b| format!("{b:02x}")).collect()
}

impl Plan {
    /// The operations as `ruin plan` shows them: each with what its statements lock, then the
    /// linked steps and the summary, then (`transactional_ddl` engines) where a transaction holds
    /// locks through a later long statement.
    pub fn explain(&self, transactional_ddl: bool) -> String {
        let mut out = self.logical.explain_with(Some(&self.physical));
        let held = crate::locks::held_through(&self.physical, transactional_ddl);
        if !held.is_empty() {
            out.push_str("\n\nLocks held until their transaction commits:");
            for line in held {
                out.push_str(&format!("\n  {line}"));
            }
        }
        out
    }

    /// Works out the plan's derived data again for `dialect` (a saved plan's statements' locks
    /// and its linked steps), refusing a plan whose statements are not what its operations lower
    /// to (an edited file).
    pub fn rederive(&mut self, dialect: &dyn Dialect) -> Result<()> {
        let lowered = dialect.lower(&self.logical)?;
        if !lowered.same_statements(&self.physical) {
            return Err(Error::Schema(
                "the plan's SQL does not match its operations (was the file edited?); re-plan with `ruin plan --out`"
                    .into(),
            ));
        }
        self.physical = lowered;
        self.logical.groups =
            crate::linked::find(&self.logical, dialect, &self.recorded_stages, &self.feature_stages);
        Ok(())
    }

    /// Adds the locks that depend on the schema the plan runs against (see
    /// `Dialect::schema_locks`), for a saved plan whose derived data [`Plan::rederive`] worked
    /// out again. `current` is the database the plan was made from.
    pub fn add_schema_locks(&mut self, dialect: &dyn Dialect, current: &Schema) {
        crate::locks::add_schema_locks(&mut self.physical, &self.logical, dialect, current);
    }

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

    /// Every change that deletes data, each with the lifecycle features it belongs to: a dropped
    /// table to the features bound to the table, a dropped or truncated column to those bound to
    /// the column. Attributed per change, not per operation, so a table rebuild that drops one
    /// feature's old column and an unrelated column reports them separately.
    pub fn destructive_changes(&self) -> Vec<DestructiveChange> {
        use crate::lifecycle::Element;
        let owners = |table: &str, column: Option<&str>| -> Vec<String> {
            let mut features: Vec<String> = self
                .bindings
                .iter()
                .filter(|b| match (&b.element, column) {
                    (Element::Table { table: t }, None) => t == table,
                    (Element::Column { table: t, column: c }, Some(col)) => t == table && c == col,
                    _ => false,
                })
                .map(|b| b.feature.clone())
                .collect();
            features.sort();
            features.dedup();
            features
        };
        let mut out = Vec::new();
        for node in &self.logical.nodes {
            let hazards: Vec<&Hazard> = node.hazards.iter().filter(|h| h.is_destructive()).collect();
            // A data step that deletes data belongs to the lifecycle feature it is attached to.
            if let LogicalOp::RunStep { step, .. } = &node.op {
                let features: Vec<String> = match &step.when {
                    Some(crate::steps::Trigger::Stage { feature, .. }) => vec![feature.clone()],
                    _ => Vec::new(),
                };
                out.extend(
                    hazards
                        .into_iter()
                        .map(|h| DestructiveChange { hazard: h.clone(), features: features.clone() }),
                );
                continue;
            }
            let subjects = node.op.data_loss_subjects();
            // Hazards and subjects line up unless a dialect added data-loss hazards of its own;
            // then none is attributed, and only a blanket approval covers them.
            let aligned = subjects.len() == hazards.len();
            for (hazard, i) in hazards.into_iter().zip(0..) {
                let features = match subjects.get(i) {
                    Some((table, column)) if aligned => owners(table, column.as_deref()),
                    _ => Vec::new(),
                };
                out.push(DestructiveChange { hazard: hazard.clone(), features });
            }
        }
        out
    }

    /// The destructive changes that approving `features` (`--allow-destructive=<feature>`) does
    /// not cover: those belonging to none of them.
    pub fn unapproved_destructive(&self, features: &[String]) -> Vec<DestructiveChange> {
        self.destructive_changes()
            .into_iter()
            .filter(|c| !c.features.iter().any(|f| features.contains(f)))
            .collect()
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

    /// Fails if the database's claim (see `identity`) changed since this plan was made: someone
    /// else claimed it, or the plan is being applied to another database.
    pub fn verify_identity(&self, live: Option<&crate::identity::Identity>) -> Result<()> {
        let Some(planned) = &self.identity else { return Ok(()) };
        let now = live.map(crate::identity::Identity::claim);
        if now == planned.recorded {
            return Ok(());
        }
        let show = |c: &Option<crate::identity::Claim>| match c {
            Some(c) => c.to_string(),
            None => "unclaimed".to_string(),
        };
        Err(Error::Schema(format!(
            "plan is stale: the database's claim changed since the plan was made (was {}, now {}); \
             re-plan against this database",
            show(&planned.recorded),
            show(&now)
        )))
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
