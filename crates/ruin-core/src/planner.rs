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
    /// `replaces` derives without declaring them (see [`ExistingColumn`]). A missing one is
    /// almost certainly a typo, and planning on would add an empty column and drop the real one.
    pub existing_columns: Vec<ExistingColumn>,
    /// Value of each on/off feature, published to `_ruin_features` on apply with the lifecycle
    /// stages (see [`crate::features`]).
    pub flags: std::collections::BTreeMap<String, bool>,
    /// Read derived view stand-ins bare on engines that don't need their casts
    /// (`Dialect::view_cast_required`): for a project whose environments don't all say one
    /// engine, where `feature finish` can only write the SQL uncast, so the finished files keep
    /// what readers saw (see docs/design/view-switching.md).
    pub uncast_derived_views: bool,
}

/// An old column a `replaces` derives without declaring it, which must already exist in the
/// database (see [`PlanOptions::existing_columns`]), with the column replacing it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingColumn {
    pub feature: String,
    pub table: String,
    pub column: String,
    /// The replacing column's table: `table`, or another one for a column moving there.
    pub new_table: String,
    pub new_column: String,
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
    /// A compatibility view a lifecycle feature's contract drops (see `table_replaces`).
    DropView {
        view: String,
    },
    /// A rebuild's swap held back because it rewrites child tables (MySQL, see `table_copy`).
    Swap {
        table: String,
        feature: String,
        children: Vec<String>,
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
            Deferred::DropView { view } => write!(f, "drop compatibility view {view}"),
            Deferred::Swap { table, children, .. } => {
                write!(f, "swap the rebuilt {table} in (it rewrites {})", children.join(", "))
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
    let data_reads = crate::data::reads(current, desired)?;
    if let Some(r) = data_reads.iter().find(|r| !current.rows.contains_key(&r.table)) {
        return Err(Error::Schema(format!(
            "internal: the rows of data block table {} were not read (read the database with \
             state::current_state_for)",
            r.table
        )));
    }

    let declared = desired.declared_extension_objects(current);
    if !declared.is_empty() {
        return Err(Error::Schema(declared.join("\n")));
    }
    let mut current_n = current.clone();
    crate::ignore::isolate_or_err(&mut current_n, &desired.ignore)?;
    current_n.normalize();
    let mut desired_n = desired.clone();
    // Rebuilds' shadow tables, normalised as any table (see `table_copy`).
    crate::table_copy::add_shadows(&mut desired_n, dialect)?;
    // Derived view stand-ins are cast as this engine spells it (see docs/design/view-switching.md).
    let uncast = options.uncast_derived_views && !dialect.view_cast_required();
    crate::views::render_casts(&mut desired_n, current, &|e, ty, c| {
        if uncast { None } else { dialect.view_cast(e, ty, c) }
    })
    .map_err(Error::Schema)?;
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
    // A view the database has keeps its attributes (MySQL's ALGORITHM, SQL SECURITY and DEFINER)
    // when a change replaces or recreates it (#73).
    for view in desired_n.views.values_mut().filter(|v| v.compat.is_none() && v.attributes.is_none()) {
        view.attributes = current_n.views.get(&view.name).and_then(|v| v.attributes.clone());
    }
    // Tables a table-level `replaces` renames, with their compatibility views (see
    // `table_replaces`), then `renamed_from`. From here on, "current" means current with renames
    // applied.
    let replaced = crate::table_replaces::resolve(&mut current_n, &mut desired_n, dialect)?;
    // Tables a `rebuild` copies: their shadows' triggers and copies, and the swaps (see
    // `table_copy`).
    let rebuilt = crate::table_copy::resolve(&mut current_n, &mut desired_n, dialect, options)?;
    let (mut current_n, renames) = resolve_renames(&current_n, &desired_n)?;
    let renames: Vec<LogicalOp> = replaced.ops.into_iter().chain(rebuilt.first).chain(renames).collect();
    // Enum values renamed in place, likewise (see `enum_renames`).
    let value_renames = crate::enum_renames::rename_in_place(&mut current_n, &desired_n, dialect)?;
    // Sync triggers are matched by table, column and hash, not by the table their name shows.
    crate::lifecycle::adopt_sync_names(&mut current_n, &mut desired_n, dialect.name());
    for ExistingColumn { feature, table, column, new_table, new_column } in &options.existing_columns {
        // Past contract the old column was dropped, so a forced move back (`--allow-backward`,
        // which `lifecycle::transitions` has already checked) recreates it empty. Only where the
        // replacing column is there, as contract left it: a stale record (a finished feature's
        // name reused) must not let a typo through.
        let has = |t: &str, c: &str| current_n.tables.get(t).is_some_and(|t| t.columns.contains_key(c));
        let dropped = options.recorded_stages.get(feature) == Some(&crate::lifecycle::Stage::Contract)
            && has(new_table, new_column);
        if !dropped
            && let Some(have) = current_n.tables.get(table)
            && !have.columns.contains_key(column)
        {
            return Err(Error::Schema(format!(
                "feature {feature}: {table}.{column} is the column a `replaces` replaces, but the database has \
                 no such column. Check `replaces {{ column = column.<name> }}` names the existing column"
            )));
        }
    }

    refuse_generated_sources(&current_n, &desired_n, options)?;

    let mut deferred = if options.defer_destructive {
        retain_destructive(&current_n, &mut desired_n, dialect)
    } else {
        Vec::new()
    };
    deferred.extend(rebuilt.deferred);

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
        crate::steps::walk_key(dialect, current_n.tables.get(table), desired_n.tables.get(table), filled)
    };
    logical.nodes.extend(
        LogicalPlan::from_ops(options.backfills.iter().map(|b| match &b.across {
            Some(link) => LogicalOp::CopyAcross {
                link: link.clone(),
                // Each table is walked by its primary key: the link's columns on its side.
                from_key: if link.to_child { key_of(&link.from, &[]) } else { Vec::new() },
                to_key: key_of(&link.to, &[]),
                batch_size: b.batch_size.unwrap_or(DEFAULT_BATCH_SIZE),
            },
            None => LogicalOp::Backfill {
                table: b.table.clone(),
                column: b.column.clone(),
                source: b.source.clone(),
                key: key_of(&b.table, &b.members().iter().map(|(c, _)| c.as_str()).collect::<Vec<_>>()),
                batch_size: b.batch_size.unwrap_or(DEFAULT_BATCH_SIZE),
                group: b.group.clone(),
            },
        }))
        .nodes,
    );
    // A transform reading another table (a lookup) needs it to exist by now: created in this
    // plan (the optimizer orders the transform after it) or already there, managed or not. A
    // name found nowhere (a typo, a table from a later stage, or something ruin can't see: a
    // catalog table, `dual`) is pointed out, not refused.
    let mut notes = replaced.notes;
    for (b, (column, source)) in
        options.backfills.iter().flat_map(|b| b.members().into_iter().map(move |m| (b, m)))
    {
        let crate::lifecycle::BackfillSource::Sql(expr) = &source else { continue };
        let known = |s: &Schema, t: &str| {
            s.tables.keys().chain(s.views.keys()).any(|name| name.eq_ignore_ascii_case(t))
                || s.unmanaged.iter().any(|u| u.table.is_none() && u.name.eq_ignore_ascii_case(t))
                || s.ignore.matches(crate::ignore::ObjectKind::Table, t)
                || s.ignore.matches(crate::ignore::ObjectKind::View, t)
        };
        for missing in crate::views::expression_tables(expr)
            .into_iter()
            .filter(|t| !known(&desired_n, t) && !known(&current_n, t) && !known(current, t))
        {
            notes.push(format!(
                "feature {}: {}.{}'s transform reads table {missing}, which does not exist at this stage and \
                 this plan does not create it; unless the database has it outside ruin's view, its check fails \
                 at apply. Declare {missing} so it exists by the stage that runs the transform (e.g. `from {{ \
                 feature = {} }}` on table {missing})",
                b.feature, b.table, column, b.feature
            ));
        }
    }
    // A transform a sync trigger computes is tried on every existing row first: if it fails on
    // some value, the plan stops before the trigger exists (which would fail the old app's
    // writes of such values).
    // So is, where the column it fills is unique, whether it gives two existing rows the same
    // value (the backfill would fail on them; and the old app's write of such a value, through
    // the trigger).
    logical.nodes.extend(
        LogicalPlan::from_ops(options.backfills.iter().flat_map(|b| {
            let mut ops = Vec::new();
            // Transforms checked to run, with the columns they fill.
            let mut checked: Vec<(String, String)> = Vec::new();
            for (column, source) in b.members() {
                let crate::lifecycle::BackfillSource::Sql(expr) = &source else { continue };
                let synced = desired_n.syncs.values().any(|s| {
                    s.table == b.table
                        && (s.column == column
                            || s.group.as_ref().is_some_and(|g| g.forward.iter().any(|(c, _)| *c == column)))
                });
                let (Some(have), Some(want)) =
                    (current_n.tables.get(&b.table), desired_n.tables.get(&b.table))
                else {
                    continue;
                };
                // The row's columns only: a lookup's own columns (`s.code`) are not this table's.
                let reads = crate::row_scope::row_columns(expr, &b.table, &desired_n)
                    .unwrap_or_else(|_| crate::views::referenced_columns(expr));
                let reads_existing = reads
                    .iter()
                    .filter(|c| want.columns.keys().any(|w| w.eq_ignore_ascii_case(c)))
                    .all(|c| have.columns.keys().any(|h| h.eq_ignore_ascii_case(c)));
                if !(synced && reads_existing) {
                    continue;
                }
                ops.push(LogicalOp::VerifyEvaluates {
                    table: b.table.clone(),
                    column: column.clone(),
                    expr: expr.clone(),
                    distinct: Vec::new(),
                });
                checked.push((column, expr.clone()));
            }
            // Each unique key over the filled columns alone: one column, or several of a group.
            let Some(want) = desired_n.tables.get(&b.table) else { return ops };
            for key in unique_keys(want) {
                let parts: Option<Vec<(String, crate::schema::Column)>> = key
                    .iter()
                    .map(|c| {
                        let expr = checked.iter().find(|(k, _)| k == c).map(|(_, e)| e.clone())?;
                        Some((expr, want.columns.get(c)?.clone()))
                    })
                    .collect();
                let Some(parts) = parts else { continue };
                ops.push(LogicalOp::VerifyEvaluates {
                    table: b.table.clone(),
                    column: key.join(", "),
                    expr: parts.iter().map(|(e, _)| e.as_str()).collect::<Vec<_>>().join(", "),
                    distinct: parts,
                });
            }
            ops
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
    // A rebuild's checks go first (before anything is installed), its copies and clean-ups
    // after the schema changes (the shadow and its triggers in place).
    if !rebuilt.checks.is_empty() {
        let shift = rebuilt.checks.len();
        for node in &mut logical.nodes {
            node.deps.iter_mut().for_each(|d| *d += shift);
        }
        logical.nodes.splice(0..0, LogicalPlan::from_ops(rebuilt.checks).nodes);
    }
    logical.nodes.extend(LogicalPlan::from_ops(rebuilt.tail).nodes);
    let namespace = match current.namespace.as_deref() {
        Some(ns) => crate::views::InSchema::Named(ns, crate::views::Fold::of(dialect.name())),
        None => crate::views::InSchema::Unknown,
    };
    crate::table_replaces::refuse_stranded_views(&logical, &desired_n, namespace)?;
    crate::ignore::check_plan(&logical, &current_n.unmanaged)?;
    // A sync trigger runs a lookup on writes to its own table only.
    for node in &logical.nodes {
        let LogicalOp::CreateSync { sync } = &node.op else { continue };
        let sql = |s: &crate::lifecycle::BackfillSource| match s {
            crate::lifecycle::BackfillSource::Sql(e) => crate::row_scope::has_subquery(e),
            crate::lifecycle::BackfillSource::Column(_) => false,
        };
        let looked_up = sync.source.as_ref().is_some_and(sql)
            || sync.reverse.as_ref().is_some_and(|r| sql(&r.value))
            || sync.group.as_ref().is_some_and(|g| g.forward.iter().chain(&g.reverse).any(|(_, v)| sql(v)));
        // A transform filling a unique column: the old app's future writes can still collide,
        // failing inside the trigger.
        let transforms: Vec<&String> = match (&sync.group, &sync.source) {
            (Some(g), _) => g
                .forward
                .iter()
                .filter(|(_, v)| matches!(v, crate::lifecycle::BackfillSource::Sql(_)))
                .map(|(c, _)| c)
                .collect(),
            (None, Some(crate::lifecycle::BackfillSource::Sql(_))) => vec![&sync.column],
            _ => Vec::new(),
        };
        for column in transforms {
            if desired_n.tables.get(&sync.table).is_some_and(|t| unique_alone(t, column)) {
                notes.push(format!(
                    "{}.{column} is unique and its sync trigger computes it with a transform: an old app version's \
                     write that gives a value another row already has fails inside the trigger",
                    sync.table
                ));
            }
        }
        if looked_up {
            notes.push(format!(
                "{}.{}: its transform looks values up in another table; the triggers rerun it when this row \
                 changes, not when the looked-up table does, so keep that table's matched values stable while the \
                 feature runs",
                sync.table, sync.column
            ));
        }
    }
    // Roles and privileges once the tables and views are in place.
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
    // Rows go in once the schema is in its final shape (see `data::diff` for their own order),
    // or, those a transform reads (a lookup table's), just before it.
    let (row_ops, row_deferred) = crate::data::diff(&current.rows, desired, options.defer_destructive)?;
    place_rows(&mut logical, row_ops, desired)?;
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
        &added_to_existing_tables(&logical, &current_n).into_keys().collect(),
        &constraint_names(&desired_n),
    )?;
    // A step ahead of the schema changes goes just before the first operation adding a
    // constraint it prepares for (after the columns that constraint needs), in step order.
    let (early, late): (Vec<LogicalOp>, Vec<LogicalOp>) =
        steps.runs.into_iter().partition(|op| matches!(op, LogicalOp::RunStep { before_ddl: true, .. }));
    for op in early {
        let LogicalOp::RunStep { step, .. } = &op else { continue };
        let added = added_to_existing_tables(&logical, &current_n);
        let Some(at) = step.before.iter().filter_map(|b| added.get(b)).copied().min() else {
            return Err(Error::Schema(format!(
                "internal: step {} has no constraint to run before",
                step.name
            )));
        };
        // Only what that operation needs (and the checks guarding the plan, and the steps this
        // one runs after) stays ahead of the step; everything else moves after the operation, so
        // the part of the plan before the step, which commits on its own, is as small as it can be.
        let at = keep_only_prerequisites(&mut logical, at, |n| match &n.op {
            LogicalOp::RunStep { step: s, .. } => step.after.contains(&s.name),
            op => is_check(op),
        });
        // The step must still come after the steps its `after` names.
        if let Some(late_dep) = logical.nodes[at..].iter().find_map(|n| match &n.op {
            LogicalOp::RunStep { step: s, .. } if step.after.contains(&s.name) => Some(s.name.clone()),
            _ => None,
        }) {
            return Err(Error::Schema(format!(
                "step {}: runs before `{}`, but it runs after step {late_dep}, which comes later in this plan. \
                 Give step {late_dep} the same `before`, or apply them separately",
                step.name,
                logical.nodes[at].op.headline()
            )));
        }
        notes.extend(check_step_before(step, &logical, at, &current_n)?);
        notes.push(format!(
            "step {} runs just before `{}`: what the plan does before it commits first, so the plan \
             commits in parts there",
            step.name,
            logical.nodes[at].op.headline()
        ));
        let mut deps: Vec<usize> = logical.nodes[..at]
            .iter()
            .enumerate()
            .filter(
                |(_, n)| matches!(&n.op, LogicalOp::RunStep { step: s, .. } if step.after.contains(&s.name)),
            )
            .map(|(i, _)| i)
            .collect();
        // And after what the operation it precedes waits for (the columns of its constraint).
        deps.extend(logical.nodes[at].deps.iter().copied());
        deps.sort_unstable();
        deps.dedup();
        for node in &mut logical.nodes {
            node.deps.iter_mut().filter(|d| **d >= at).for_each(|d| *d += 1);
        }
        logical.nodes.insert(at, crate::logical::Node { op, deps, hazards: Vec::new(), feature: None });
        logical.nodes[at + 1].deps.push(at);
        logical.nodes[at + 1].deps.sort_unstable();
    }
    // A step ahead of a constraint keeps the constraint, and what follows the step, in one
    // transaction.
    logical.keep_transactions_whole();
    for op in late {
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
    // Finished rebuilds (no longer declared): the old table and its triggers go with the feature
    // that made them.
    let finished_rebuilds: std::collections::BTreeMap<String, String> = logical
        .ops()
        .filter_map(|op| match op {
            LogicalOp::ForgetCopy { table, feature: Some(f) }
                if !desired_n.table_rebuilds.iter().any(|r| r.table == *table) =>
            {
                Some((crate::table_copy::old_name(table), f.clone()))
            }
            _ => None,
        })
        .collect();
    for node in &mut logical.nodes {
        node.hazards = dialect.hazards(&node.op);
        if let LogicalOp::RunStep { rerun: true, .. } = &node.op {
            node.hazards.push(Hazard::WritesData(
                "runs again: it ran before a constraint that then failed to go in, and that run's changes \
                 were kept"
                    .into(),
            ));
        }
        if let LogicalOp::RenameToView { view, .. } = &node.op {
            node.hazards
                .extend(crate::table_replaces::limits(dialect.name(), view).into_iter().map(Hazard::Note));
        }
        if let LogicalOp::SwapTables { swap } = &node.op {
            node.hazards.extend(crate::table_copy::swap_hazards(swap, dialect.name(), &current.table_sizes));
        }
        if let LogicalOp::CopyRows { copy, resume: None } = &node.op
            && let Some(size) = current.table_sizes.get(&copy.table)
        {
            node.hazards.push(Hazard::Note(format!(
                "~ {} to copy: the shadow takes as much disk again, plus WAL or binlog for every row",
                crate::table_copy::human_size(*size)
            )));
        }
        // A rebuild's shadow is derived: dropping it (a rollback to off) loses nothing.
        if let LogicalOp::DropTable { table } = &node.op
            && table.name.starts_with("_ruin_copy_")
        {
            node.hazards.retain(|h| !matches!(h, Hazard::DataLoss(_)));
            node.hazards.push(Hazard::Note(
                "the rebuild's shadow copy: derived from the table, so nothing is lost".into(),
            ));
        }
        node.feature = label(&node.op, &options.bindings)
            .or_else(|| crate::enum_renames::label_dropped_sync(&node.op, &desired_n))
            .or_else(|| {
                // A rebuild's shadow, old table and copy triggers belong to its feature.
                if let LogicalOp::CreateSync { sync } | LogicalOp::DropSync { sync } = &node.op
                    && let Some(link) = &sync.copy
                {
                    return Some(link.feature.clone());
                }
                let table = match &node.op {
                    LogicalOp::CreateTable { table } | LogicalOp::DropTable { table } => table.name.as_str(),
                    LogicalOp::CreateSync { sync } | LogicalOp::DropSync { sync } => sync.table.as_str(),
                    LogicalOp::CreateIndex { table, .. } | LogicalOp::DropIndex { table, .. } => {
                        table.as_str()
                    }
                    _ => return None,
                };
                desired_n
                    .table_rebuilds
                    .iter()
                    .find(|r| r.shadow() == table || r.retired() == table)
                    .map(|r| r.feature.clone())
                    .or_else(|| finished_rebuilds.get(table).cloned())
            });
    }
    // Privileges on the names a table-level `replaces` moves this plan go with its feature (the
    // leftovers a MySQL rollback revokes, say): part of the stage move, not drift.
    let renamed_by: std::collections::BTreeMap<String, String> = logical
        .ops()
        .filter_map(|op| match op {
            LogicalOp::RenameToView { from, to, view, .. }
            | LogicalOp::RenameFromView { from, to, view, .. } => view
                .compat
                .as_ref()
                .map(|c| [(from.clone(), c.feature.clone()), (to.clone(), c.feature.clone())]),
            _ => None,
        })
        .flatten()
        .collect();
    for node in logical.nodes.iter_mut().filter(|n| n.feature.is_none()) {
        if let LogicalOp::GrantPrivileges { object, .. } | LogicalOp::RevokePrivileges { object, .. } =
            &node.op
        {
            node.feature = renamed_by.get(object).cloned();
        }
    }
    // A sync trigger replaced under another name (its definition's rules changed, as an upgrade
    // does) was read back by name alone: its drop goes with the feature of the trigger that takes
    // its place on the table, where there is one (round 5 of the #95 review: the copy triggers'
    // drop lines carried no feature).
    let replacing: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> = logical
        .nodes
        .iter()
        .filter_map(|n| match (&n.op, &n.feature) {
            (LogicalOp::CreateSync { sync }, Some(f)) => Some((sync.table.clone(), f.clone())),
            _ => None,
        })
        .fold(Default::default(), |mut m, (t, f)| {
            m.entry(t).or_default().insert(f);
            m
        });
    for node in logical.nodes.iter_mut().filter(|n| n.feature.is_none()) {
        if let LogicalOp::DropSync { sync } = &node.op
            && let Some(features) = replacing.get(&sync.table)
            && features.len() == 1
        {
            node.feature = features.iter().next().cloned();
        }
    }
    // A compatibility view dropped and created again (its columns changed) breaks nobody.
    let recreated: std::collections::BTreeSet<String> = logical
        .ops()
        .filter_map(|op| match op {
            LogicalOp::CreateView { view } => Some(view.name.clone()),
            _ => None,
        })
        .collect();
    for node in &mut logical.nodes {
        if let LogicalOp::DropView { view } = &node.op
            && recreated.contains(&view.name)
        {
            node.hazards.retain(|h| !matches!(h, Hazard::BreaksReaders(_)));
        }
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
        bindings: options
            .bindings
            .iter()
            .cloned()
            .chain(finished_rebuilds.iter().map(|(t, f)| crate::lifecycle::Binding {
                feature: f.clone(),
                element: crate::lifecycle::Element::Table { table: t.clone() },
            }))
            .collect(),
        identity: None,
        data_reads,
        steps: steps.states,
        notes,
    })
}

/// Whether an operation only checks the database.
fn is_check(op: &LogicalOp) -> bool {
    matches!(
        op,
        LogicalOp::VerifyFilled { .. } | LogicalOp::VerifyEvaluates { .. } | LogicalOp::VerifyStep { .. }
    )
}

/// Moves every node before `at` that the node at `at` does not (transitively) depend on, and
/// that `root` does not pick (with what those depend on), to just after it, keeping the order
/// within each group and renumbering dependencies. Returns the node's new index.
fn keep_only_prerequisites(
    logical: &mut LogicalPlan,
    at: usize,
    root: impl Fn(&crate::logical::Node) -> bool,
) -> usize {
    let mut keep = vec![false; logical.nodes.len()];
    let mut stack: Vec<usize> = (0..at).filter(|&i| root(&logical.nodes[i])).collect();
    stack.push(at);
    while let Some(i) = stack.pop() {
        if keep[i] {
            continue;
        }
        keep[i] = true;
        stack.extend(logical.nodes[i].deps.iter().copied().filter(|&d| !keep[d]));
    }
    let order: Vec<usize> = (0..=at)
        .filter(|&i| keep[i])
        .chain((0..at).filter(|&i| !keep[i]))
        .chain(at + 1..logical.nodes.len())
        .collect();
    let new_at = order.iter().position(|&i| i == at).expect("the node stays");
    let position: Vec<usize> = {
        let mut p = vec![0; order.len()];
        for (new, &old) in order.iter().enumerate() {
            p[old] = new;
        }
        p
    };
    let mut slots: Vec<Option<crate::logical::Node>> =
        std::mem::take(&mut logical.nodes).into_iter().map(Some).collect();
    logical.nodes = order
        .iter()
        .map(|&i| {
            let mut node = slots[i].take().expect("each node once");
            node.deps = node.deps.iter().map(|&d| position[d]).collect();
            node.deps.sort_unstable();
            node
        })
        .collect();
    new_at
}

/// Every constraint and index name a schema declares, for steps' `before`.
fn constraint_names(schema: &Schema) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    for t in schema.tables.values() {
        out.extend(t.uniques.keys().cloned());
        out.extend(t.indexes.keys().cloned());
        out.extend(t.checks.keys().cloned());
        out.extend(t.foreign_keys.iter().map(|f| f.display_name(&t.name)));
    }
    out
}

/// Refuses a step placed at `at` (ahead of the operation adding the constraint it prepares
/// for) whose `set` updates a column that does not exist yet there: one neither in the database
/// nor added by an earlier operation (on SQLite, a table rebuild adds the column and the
/// constraint in one go).
fn check_step_before(
    step: &crate::steps::DataStep,
    logical: &LogicalPlan,
    at: usize,
    current: &Schema,
) -> Result<Option<String>> {
    // SQL is not parsed: a column it mentions that only that operation or a later one adds is
    // pointed out.
    if let crate::steps::Action::Sql { sql } = &step.action {
        let later: Vec<String> = logical.nodes[at..]
            .iter()
            .flat_map(|n| match &n.op {
                LogicalOp::AddColumn { table, column } => vec![format!("{table}.{}", column.name)],
                LogicalOp::RebuildTable { from, to } => to
                    .columns
                    .keys()
                    .filter(|c| !from.columns.contains_key(*c))
                    .map(|c| format!("{}.{c}", to.name))
                    .collect(),
                _ => Vec::new(),
            })
            .filter(|tc| {
                crate::optimizer::mentions_identifier(sql, tc.split_once('.').map_or(tc, |(_, c)| c))
            })
            .collect();
        return Ok((!later.is_empty()).then(|| {
            format!(
                "step {}: its SQL mentions {}, which the plan adds only with or after `{}`, where the step runs; \
                 if it reads that column it fails. Apply the column first, then the constraint with the step",
                step.name,
                later.join(", "),
                logical.nodes[at].op.headline()
            )
        }));
    }
    let crate::steps::Action::Set { table, set, .. } = &step.action else { return Ok(None) };
    let added_before = |column: &str| {
        logical.nodes[..at].iter().any(|n| match &n.op {
            LogicalOp::AddColumn { table: t, column: c } => t == table && c.name == column,
            LogicalOp::RenameColumn { table: t, to, .. } => t == table && to == column,
            LogicalOp::RebuildTable { to, .. } => to.name == *table && to.columns.contains_key(column),
            _ => false,
        })
    };
    let exists = |column: &str| current.tables.get(table).is_some_and(|t| t.columns.contains_key(column));
    if let Some((column, _)) = set.iter().find(|(c, _)| !exists(c) && !added_before(c)) {
        return Err(Error::Schema(format!(
            "step {}: runs before `{}`, where {table}.{column} does not exist yet (the same change adds it). \
             Apply the column first, then the constraint with the step",
            step.name,
            logical.nodes[at].op.headline()
        )));
    }
    Ok(None)
}

/// The constraints and indexes the plan adds to tables that already exist, as a step's `before`
/// names them (`unique.<name>`, `index.<name>`, `check.<name>`, `foreign_key.<name>`), each with
/// the first operation adding it.
fn added_to_existing_tables(
    logical: &LogicalPlan,
    current: &Schema,
) -> std::collections::BTreeMap<String, usize> {
    use std::collections::BTreeSet;
    let mut out = std::collections::BTreeMap::new();
    for (i, op) in logical.ops().enumerate() {
        if !current.tables.contains_key(op.table_name()) {
            continue;
        }
        let mut names: Vec<String> = Vec::new();
        // A unique key may be lowered as a unique constraint or a unique index (MySQL adds a
        // unique `index` as a constraint): a step may name it either way.
        let unique = |n: &str| [format!("unique.{n}"), format!("index.{n}")];
        match op {
            LogicalOp::AddUnique { unique: u, .. } => names.extend(unique(&u.name)),
            LogicalOp::CreateIndex { index, .. } if index.unique => names.extend(unique(&index.name)),
            LogicalOp::CreateIndex { index, .. } => names.push(format!("index.{}", index.name)),
            LogicalOp::AddCheck { check, .. } | LogicalOp::ReplaceCheck { to: check, .. } => {
                names.push(format!("check.{}", check.name))
            }
            LogicalOp::AddForeignKey { table, fk, .. } => {
                names.push(format!("foreign_key.{}", fk.display_name(table)))
            }
            LogicalOp::RebuildTable { from, to } => {
                let new = |kind: &str, names: BTreeSet<String>, old: BTreeSet<String>| -> Vec<String> {
                    names.difference(&old).map(|n| format!("{kind}.{n}")).collect()
                };
                let new_uniques = new(
                    "unique",
                    to.uniques.keys().cloned().collect(),
                    from.uniques.keys().cloned().collect(),
                );
                let new_indexes = new(
                    "index",
                    to.indexes.keys().cloned().collect(),
                    from.indexes.keys().cloned().collect(),
                );
                for n in &new_uniques {
                    names.push(n.replacen("unique.", "index.", 1));
                }
                for n in &new_indexes {
                    let name = n.trim_start_matches("index.");
                    if to.indexes.get(name).is_some_and(|i| i.unique) {
                        names.push(format!("unique.{name}"));
                    }
                }
                names.extend(new_uniques);
                names.extend(new_indexes);
                names.extend(new(
                    "check",
                    to.checks
                        .iter()
                        .filter(|(n, c)| from.checks.get(*n) != Some(c))
                        .map(|(n, _)| n.clone())
                        .collect(),
                    BTreeSet::new(),
                ));
                let fks = |t: &crate::schema::Table| -> BTreeSet<String> {
                    t.foreign_keys.iter().map(|f| f.display_name(&t.name)).collect()
                };
                names.extend(new("foreign_key", fks(to), fks(from)));
            }
            _ => {}
        }
        for name in names {
            out.entry(name).or_insert(i);
        }
    }
    out
}

/// Places the plan's reference row operations (in `data::diff` order): after everything else,
/// except the rows a transform reads (a lookup table's, and the rows of the tables those rows
/// need first), which go just before the first operation reading them, the check that tries
/// the transform on every row or the backfill that runs it. The optimizer already put that
/// operation after every change to the tables it reads; the parents' tables are checked here.
fn place_rows(logical: &mut LogicalPlan, mut rows: Vec<LogicalOp>, desired: &Schema) -> Result<()> {
    let mut i = 0;
    while i < logical.nodes.len() && !rows.is_empty() {
        let read = crate::optimizer::tables_read(&logical.nodes[i].op);
        // The data tables read, and the data tables their rows need first.
        let mut needed: Vec<String> =
            desired.data.keys().filter(|t| read.iter().any(|r| r.eq_ignore_ascii_case(t))).cloned().collect();
        let mut k = 0;
        while k < needed.len() {
            for parent in crate::data::parents(desired, &desired.data[&needed[k]]) {
                if !needed.contains(&parent) {
                    needed.push(parent);
                }
            }
            k += 1;
        }
        let (early, rest): (Vec<LogicalOp>, Vec<LogicalOp>) = rows.into_iter().partition(|op| {
            matches!(op, LogicalOp::InsertRow { .. } | LogicalOp::UpdateRow { .. })
                && needed.iter().any(|t| t == op.table_name())
        });
        rows = rest;
        if early.is_empty() {
            i += 1;
            continue;
        }
        // The rows' tables must not change after them in a way the rows depend on: renamed, or
        // a column they write added, renamed, retyped or rebuilt.
        let reader = logical.nodes[i].op.headline();
        let writes = |table: &str, column: &str| {
            early.iter().any(|r| {
                r.table_name() == table
                    && match r {
                        LogicalOp::InsertRow { key, values, .. } => {
                            key.iter().chain(values).any(|(c, _)| c == column)
                        }
                        LogicalOp::UpdateRow { key, set, .. } => {
                            key.iter().chain(set).any(|(c, _)| c == column)
                        }
                        _ => false,
                    }
            })
        };
        for later in &logical.nodes[i..] {
            let table = later.op.table_name();
            if !early.iter().any(|r| r.table_name() == table) {
                continue;
            }
            let conflict = match &later.op {
                LogicalOp::CreateTable { .. } | LogicalOp::RenameTable { .. } => true,
                LogicalOp::AddColumn { column, .. } => writes(table, &column.name),
                LogicalOp::AlterColumn { to, .. } => writes(table, &to.name),
                LogicalOp::RenameColumn { to, .. } => writes(table, to),
                LogicalOp::RebuildTable { from, to } => to
                    .columns
                    .values()
                    .any(|c| writes(table, &c.name) && from.columns.get(&c.name) != Some(c)),
                _ => false,
            };
            if conflict {
                return Err(Error::Schema(format!(
                    "cannot order this plan: `{reader}` reads the reference rows of {table}, which must be written \
                     first, but `{}` changes that table after it. Apply the change to {table} on its own first",
                    later.op.headline(),
                )));
            }
        }
        let count = early.len();
        for node in &mut logical.nodes {
            node.deps.iter_mut().filter(|d| **d >= i).for_each(|d| *d += count);
        }
        logical.nodes.splice(i..i, LogicalPlan::from_ops(early).nodes);
        logical.nodes[i + count].deps.extend(i..i + count);
        logical.nodes[i + count].deps.sort_unstable();
        i += count + 1;
    }
    logical.nodes.extend(LogicalPlan::from_ops(rows).nodes);
    Ok(())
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
                (Deferred::DropView { view }, Element::View { view: v }) => v == view,
                (Deferred::Swap { feature, .. }, _) => *feature == b.feature,
                (Deferred::DropColumn { table, column, .. }, Element::Column { table: t, column: c }) => {
                    t == table && c == column
                }
                _ => false,
            })
        })
        .map(|b| b.feature.clone())
        .collect();
    // A rebuild's swap held back (MySQL, rewriting child tables).
    held.extend(deferred.iter().filter_map(|d| match d {
        Deferred::Swap { feature, .. } => Some(feature.clone()),
        _ => None,
    }));
    held.sort();
    held.dedup();
    held
}

/// Engines without enum types enforce enum columns with a generated check instead:
/// `column IN ('a', 'b')`, named by [`enum_check_name`]. Changing the values changes the check.
/// A check created under the older name, `<table>_<column>_enum`, keeps that name.
fn add_enum_checks(schema: &mut Schema, current: &Schema, dialect: &dyn Dialect) {
    let enums = schema.enums.clone();
    let replaced: Vec<(String, String)> =
        schema.table_replaces.iter().map(|r| (r.new.clone(), r.old.clone())).collect();
    struct Wanted {
        table: String,
        column: String,
        /// The name it has in the database, under this table name or an earlier one.
        kept: Option<String>,
        generated: String,
        values: Vec<String>,
    }
    let mut wanted: Vec<Wanted> = Vec::new();
    for table in schema.tables.values() {
        // A renamed table keeps the check it has under an earlier name: renaming it would drop and
        // add it again (on MySQL, copying the table), for nothing.
        let mut earlier: Vec<&str> = table.renamed_from.iter().map(String::as_str).collect();
        earlier.extend(replaced.iter().filter(|(new, _)| *new == table.name).map(|(_, old)| old.as_str()));
        for col in table.columns.values() {
            let crate::types::LogicalType::Enum { name } = &col.ty else { continue };
            let Some(e) = enums.get(name) else { continue };
            // The check it has under this name or an earlier one (before the plan's renames).
            let kept = std::iter::once(table.name.as_str())
                .chain(earlier.iter().copied())
                .find_map(|t| current.tables.get(t).and_then(|have| existing_enum_check(have, &col.name)))
                // Never one the files declare themselves.
                .filter(|n| !table.checks.contains_key(n));
            let generated = enum_check_name(&table.name, &col.name);
            wanted.push(Wanted {
                table: table.name.clone(),
                column: col.name.clone(),
                kept,
                generated,
                values: e.values.clone(),
            });
        }
    }
    // Check names are database-wide on MySQL: a name kept from an earlier table name that another
    // check wants (a new table under that old name, say) gives way to the generated one.
    let mut uses: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for w in &wanted {
        *uses.entry(w.kept.clone().unwrap_or_else(|| w.generated.clone())).or_default() += 1;
    }
    let generated_names: std::collections::BTreeSet<&String> = wanted.iter().map(|w| &w.generated).collect();
    for Wanted { table, column, kept, generated, values } in &wanted {
        let name = match kept {
            Some(k) if k == generated => k.clone(),
            Some(k) if uses.get(k).copied().unwrap_or(0) > 1 || generated_names.contains(k) => {
                generated.clone()
            }
            Some(k) => k.clone(),
            None => generated.clone(),
        };
        let expr = enum_check_expr(dialect, column, values);
        if let Some(t) = schema.tables.get_mut(table) {
            t.checks.insert(name.clone(), crate::schema::Check { name, expr });
        }
    }
}

/// The generated enum check `table` has for `column`: under the name [`enum_check_name`] or
/// [`legacy_enum_check_name`] gives it, or, for a table renamed since, a name of that form made
/// for an earlier name (`..._enum_<hash>` over that column alone).
pub fn existing_enum_check(table: &crate::schema::Table, column: &str) -> Option<String> {
    let names = [legacy_enum_check_name(&table.name, column), enum_check_name(&table.name, column)];
    if let Some(n) = names.into_iter().find(|n| table.checks.contains_key(n)) {
        return Some(n);
    }
    table.checks.values().find(|c| is_enum_check(&table.name, c, column)).map(|c| c.name.clone())
}

/// Whether `check` on `table` is the generated enum check of `column` (see
/// [`existing_enum_check`]).
pub fn is_enum_check(table: &str, check: &crate::schema::Check, column: &str) -> bool {
    if check.name == enum_check_name(table, column) || check.name == legacy_enum_check_name(table, column) {
        return true;
    }
    let hashed = check.name.rsplit_once("_enum_").is_some_and(|(_, h)| {
        h.len() == 8 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    });
    let reads: Vec<String> = crate::views::referenced_columns(&check.expr).into_iter().collect();
    let listed = crate::state::enum_values(&check.expr, false).is_some()
        || crate::state::enum_values(&check.expr, true).is_some();
    hashed && listed && reads.len() == 1 && reads[0].eq_ignore_ascii_case(column)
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

/// The column lists `table` keeps unique for every row (a primary key, unique constraints,
/// unique indexes over plain columns without a predicate), each once.
fn unique_keys(table: &crate::schema::Table) -> Vec<Vec<String>> {
    let mut keys: Vec<Vec<String>> = table.primary_key.iter().map(|pk| pk.columns.clone()).collect();
    keys.extend(table.uniques.values().map(|u| u.columns.clone()));
    keys.extend(
        table.indexes.values().filter(|i| i.is_unique_key() && i.nulls_distinct).map(|i| i.columns()),
    );
    let mut out: Vec<Vec<String>> = Vec::new();
    for k in keys {
        let mut sorted = k.clone();
        sorted.sort();
        if !out.iter().any(|o| {
            let mut s = o.clone();
            s.sort();
            s == sorted
        }) {
            out.push(k);
        }
    }
    out
}

/// Whether a unique key of `table` is exactly `column` (a primary key, unique constraint or
/// unique index): the values a transform gives it must then be distinct.
fn unique_alone(table: &crate::schema::Table, column: &str) -> bool {
    let alone = |cols: &[String]| matches!(cols, [c] if c == column);
    table.primary_key.as_ref().is_some_and(|pk| alone(&pk.columns))
        || table.uniques.values().any(|u| alone(&u.columns))
        || table.indexes.values().any(|i| i.is_unique_key() && i.predicate.is_none() && alone(&i.columns()))
}

/// The name generated enum checks had before [`enum_check_name`].
pub fn legacy_enum_check_name(table: &str, column: &str) -> String {
    format!("{table}_{column}_enum")
}

/// Adds every table and column that `desired` would drop back into it, so the diff contains no
/// data loss. Working on the target schema (rather than filtering operations afterwards) keeps
/// ordering and table rebuilds coherent: a SQLite rebuild simply carries the kept column along.
/// A sync trigger (a `replaces`, a table move, or a `from` backfill with `sync`) that reads or
/// writes a generated column can't work: a `BEFORE` trigger sees a generated column as NULL (the
/// engine computes it later), and engines refuse or silently ignore writes to one. Refused,
/// naming the column, whether the schema files or only the database say it is generated. A
/// one-off backfill without a sync is a plain `UPDATE`, and may read one.
fn refuse_generated_sources(current: &Schema, desired: &Schema, options: &PlanOptions) -> Result<()> {
    for sync in desired.syncs.values() {
        let feature = sync
            .link
            .as_ref()
            .map(|l| l.feature.clone())
            .or_else(|| sync.group.as_ref().map(|g| g.feature.clone()))
            .or_else(|| {
                options
                    .backfills
                    .iter()
                    .find(|b| b.table == sync.table && b.column == sync.column)
                    .map(|b| b.feature.clone())
            })
            .unwrap_or_default();
        // (table, column, what the trigger does with it)
        let mut touched: Vec<(String, String, &str)> = Vec::new();
        touched.extend(sync.source_columns().into_iter().map(|c| (sync.table.clone(), c, "read")));
        if let Some(r) = &sync.reverse {
            touched.push((sync.table.clone(), r.column.clone(), "write"));
        }
        if !sync.column.is_empty() {
            touched.push((sync.table.clone(), sync.column.clone(), "write"));
        }
        if let Some(group) = &sync.group {
            let scope = crate::row_scope::RowScope::stored(&sync.table, &sync.columns);
            for (column, value) in group.forward.iter().chain(&group.reverse) {
                touched.push((sync.table.clone(), column.clone(), "write"));
                let reads = match value {
                    crate::lifecycle::BackfillSource::Column(c) => vec![c.clone()],
                    crate::lifecycle::BackfillSource::Sql(e) => crate::row_scope::row_columns_in(e, &scope)
                        .map(|c| c.into_iter().collect())
                        .unwrap_or_default(),
                };
                touched.extend(reads.into_iter().map(|c| (sync.table.clone(), c, "read")));
            }
        }
        if let Some(link) = &sync.link {
            for (from, to) in &link.columns {
                touched.push((link.from.clone(), from.clone(), "read"));
                touched.push((link.to.clone(), to.clone(), "write"));
            }
        }
        for (table, column, verb) in touched {
            let generated = |s: &Schema| {
                s.tables.get(&table).and_then(|t| t.columns.get(&column)).is_some_and(|c| c.is_generated())
            };
            if generated(current) || generated(desired) {
                let feature = if feature.is_empty() { String::new() } else { format!("feature {feature}: ") };
                return Err(Error::Schema(format!(
                    "{feature}{table}.{column} is a generated column, which the sync trigger keeping {}.{} in step \
                     would {verb}: a trigger sees a generated column as NULL before the engine computes it, and \
                     engines refuse or ignore writes to one. A `backfill` without `sync` may read it (a one-off \
                     update); otherwise change or drop the generated column directly",
                    sync.table, sync.column
                )));
            }
        }
    }
    Ok(())
}

fn retain_destructive(current: &Schema, desired: &mut Schema, dialect: &dyn Dialect) -> Vec<Deferred> {
    let mut deferred = Vec::new();
    // Dropping a compatibility view loses no rows, but breaks whatever reads the old name.
    for (name, have) in current.views.iter().filter(|(_, v)| v.compat.is_some()) {
        if !desired.views.contains_key(name) && !desired.tables.contains_key(name) {
            desired.views.insert(name.clone(), have.clone());
            deferred.push(Deferred::DropView { view: name.clone() });
        }
    }
    for (name, have) in &current.tables {
        match desired.tables.get_mut(name) {
            // A rebuild's shadow is derived from its table: dropping it loses nothing (and kept,
            // it would hold rows the triggers no longer keep in step).
            None if name.starts_with("_ruin_copy_") => {}
            None => {
                desired.tables.insert(name.clone(), have.clone());
                deferred.push(Deferred::DropTable { table: name.clone() });
            }
            Some(want) => {
                for col in have.columns.values() {
                    // A generated column loses nothing: it is dropped (or replaced) as planned. A
                    // plain column turning generated loses its values, and is kept as it is.
                    let wanted_generated = want.columns.get(&col.name).is_some_and(Column::is_generated);
                    if col.is_generated() {
                        // Turning plain where the engine can't keep the values drops them: it
                        // stays generated.
                        if want.columns.contains_key(&col.name)
                            && !wanted_generated
                            && !dialect.keeps_values_turning_plain(col)
                        {
                            want.columns.insert(col.name.clone(), col.clone());
                            deferred.push(Deferred::DropColumn {
                                table: name.clone(),
                                column: col.name.clone(),
                                warning: Some(
                                    "kept generated; it becomes a plain column (empty: its computed values are not \
                                     kept) once applied with --allow-destructive"
                                        .into(),
                                ),
                            });
                        }
                        continue;
                    }
                    if wanted_generated {
                        want.columns.insert(col.name.clone(), col.clone());
                        deferred.push(Deferred::DropColumn {
                            table: name.clone(),
                            column: col.name.clone(),
                            warning: Some("kept as a plain column; it becomes generated once applied with --allow-destructive".into()),
                        });
                        continue;
                    }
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
    // Where the database is, not what is in it (and unknown for one not created yet); and how
    // big its tables are, which changes with every write.
    if schema.namespace.is_some() {
        schema.to_mut().namespace = None;
    }
    if !schema.table_sizes.is_empty() {
        schema.to_mut().table_sizes.clear();
    }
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
    /// linked steps and the summary, then (engines with transactional DDL) where a transaction
    /// holds locks through a long statement of another operation.
    pub fn explain(&self, caps: crate::dialect::Capabilities) -> String {
        let mut out = self.logical.explain_with(Some(&self.physical));
        let held = crate::locks::held_through(&self.physical, caps.transactional_ddl, caps.locks_up_front);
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

    /// What the plan's destructive changes do, for messages: `deletes data`, `breaks readers of
    /// names it drops` (only compatibility views dropped), or both.
    pub fn destructive_verb(&self) -> &'static str {
        let hazards = self.hazards();
        let loses = hazards.iter().any(|h| matches!(h, Hazard::DataLoss(_) | Hazard::RewritesTables(_)));
        let breaks = hazards.iter().any(|h| matches!(h, Hazard::BreaksReaders(_)));
        match (loses, breaks) {
            (false, true) => "breaks readers of names it drops",
            (true, true) => "deletes data and breaks readers of names it drops",
            _ => "deletes data",
        }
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
                    (Element::View { view }, None) => view == table,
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
            // A rebuild's swap belongs to its feature (rewriting child tables, or on SQLite
            // losing the writes since contract).
            if let LogicalOp::SwapTables { swap } = &node.op {
                out.extend(
                    hazards.into_iter().map(|h| DestructiveChange {
                        hazard: h.clone(),
                        features: vec![swap.feature.clone()],
                    }),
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
