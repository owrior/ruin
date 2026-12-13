//! Rule-based rewrites of the logical plan, followed by dependency ordering.

use std::collections::{BTreeMap, BTreeSet};

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::logical::{LogicalOp, LogicalPlan, Node};
use crate::schema::{Schema, SyncTrigger, Table};

pub struct OptContext<'a> {
    pub current: &'a Schema,
    pub desired: &'a Schema,
    pub dialect: &'a dyn Dialect,
}

pub trait OptimizerRule {
    fn name(&self) -> &'static str;
    fn apply(&self, plan: LogicalPlan, ctx: &OptContext<'_>) -> Result<LogicalPlan>;
}

pub fn default_rules() -> Vec<Box<dyn OptimizerRule>> {
    vec![
        Box::new(FoldIntoRebuild),
        Box::new(RestoreTriggersAfterRebuild),
        Box::new(RecreateDependentViews),
        Box::new(ConcurrentIndexes),
        Box::new(RecreateChecksAroundRenames),
        Box::new(RecreateForeignKeysAroundKeyChanges),
        Box::new(ValidateConstraintsSeparately),
        Box::new(BreakForeignKeyCycles),
        Box::new(DependencyOrder),
        Box::new(KeepTransactionsWhole),
    ]
}

/// Drops the foreign keys that depend on a key being changed, and adds them back afterwards.
///
/// Engines refuse to drop a primary key, unique constraint or index a foreign key relies on
/// (Postgres: `constraint ... depends on index`; MySQL: `Cannot drop index 'PRIMARY'`), and
/// MySQL refuses to change the type of a column on either side of a foreign key. Where the
/// dialect changes keys in place, every foreign key touching such a key is recreated around the
/// change. (Table rebuilds recreate their keys anyway, and are left alone.)
///
/// Where a foreign key needs an index over its own columns (`Dialect::foreign_keys_need_an_index`,
/// MySQL: `Cannot drop index ...: needed in a foreign key constraint`), dropping the last index
/// covering a key's columns recreates that key too.
pub struct RecreateForeignKeysAroundKeyChanges;

impl OptimizerRule for RecreateForeignKeysAroundKeyChanges {
    fn name(&self) -> &'static str {
        "recreate_foreign_keys_around_key_changes"
    }

    fn apply(&self, plan: LogicalPlan, ctx: &OptContext<'_>) -> Result<LogicalPlan> {
        let mut ops: Vec<LogicalOp> = plan.nodes.into_iter().map(|n| n.op).collect();
        // (table, column) pairs: keys being dropped or replaced, which referencing foreign keys
        // depend on, and columns whose type changes where that needs the keys out of the way.
        let mut keys: BTreeSet<(String, String)> = BTreeSet::new();
        let mut retyped: BTreeSet<(String, String)> = BTreeSet::new();
        let pairs = |table: &str, cols: &[String]| -> Vec<(String, String)> {
            cols.iter().map(|c| (table.to_string(), c.clone())).collect()
        };
        for op in &ops {
            match op {
                LogicalOp::SetPrimaryKey { table, from: Some(pk), .. } => {
                    keys.extend(pairs(table, &pk.columns))
                }
                LogicalOp::DropUnique { table, unique } => keys.extend(pairs(table, &unique.columns)),
                LogicalOp::DropIndex { table, index, .. } => keys.extend(pairs(table, &index.columns())),
                LogicalOp::AlterColumn { table, from, to }
                    if !ctx.dialect.alter_type_keeps_foreign_keys()
                        && !ctx.dialect.types_equivalent(&from.ty, &to.ty) =>
                {
                    retyped.insert((table.clone(), to.name.clone()));
                }
                _ => {}
            }
        }
        // Indexes dropped, by table: on engines where a foreign key needs one, the referencing
        // side depends on them too.
        let mut dropped_indexes: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        if ctx.dialect.foreign_keys_need_an_index() {
            for op in &ops {
                if let LogicalOp::DropIndex { table, index, .. } = op {
                    dropped_indexes.entry(table.clone()).or_default().insert(index.name.clone());
                }
            }
        }
        if keys.is_empty() && retyped.is_empty() && dropped_indexes.is_empty() {
            return Ok(LogicalPlan::from_ops(ops));
        }
        // Tables whose foreign keys are handled wholesale: created, dropped or rebuilt.
        let reshaped: BTreeSet<String> = ops
            .iter()
            .filter(|op| {
                matches!(
                    op,
                    LogicalOp::CreateTable { .. }
                        | LogicalOp::DropTable { .. }
                        | LogicalOp::RebuildTable { .. }
                )
            })
            .map(|op| op.table_name().to_string())
            .collect();

        for (name, table) in &ctx.current.tables {
            if reshaped.contains(name) {
                continue;
            }
            for fk in &table.foreign_keys {
                let touches = |set: &BTreeSet<(String, String)>, t: &str, cols: &[String]| {
                    cols.iter().any(|c| set.contains(&(t.to_string(), c.clone())))
                };
                // The last index over the key's own columns is dropped: none of the table's other
                // indexes, unique constraints or primary key starts with them.
                let loses_its_index = dropped_indexes.get(name).is_some_and(|dropped| {
                    let covers = |cols: &[String]| cols.starts_with(&fk.columns);
                    let any_dropped_covers =
                        table.indexes.values().any(|i| dropped.contains(&i.name) && covers(&i.columns()));
                    let others_cover = table
                        .indexes
                        .values()
                        .filter(|i| !dropped.contains(&i.name) && i.using.is_btree())
                        .any(|i| covers(&i.columns()))
                        || table.uniques.values().any(|u| covers(&u.columns))
                        || table.primary_key.as_ref().is_some_and(|pk| covers(&pk.columns));
                    any_dropped_covers && !others_cover
                });
                let depends = touches(&keys, &fk.ref_table, &fk.ref_columns)
                    || touches(&retyped, &fk.ref_table, &fk.ref_columns)
                    || touches(&retyped, name, &fk.columns)
                    || loses_its_index;
                let drop = LogicalOp::DropForeignKey { table: name.clone(), fk: fk.clone() };
                if !depends || !ctx.dialect.supports_in_place(&drop, ctx.current) {
                    continue;
                }
                let dropped = ops.iter().any(
                    |op| matches!(op, LogicalOp::DropForeignKey { table: t, fk: f } if t == name && f.same_shape(fk)),
                );
                if dropped {
                    continue;
                }
                // Dropped and added again below, under the new name if it is being renamed.
                let old_name = fk.display_name(name);
                ops.retain(|op| {
                    !matches!(op, LogicalOp::RenameForeignKey { table: t, from, .. } if t == name && *from == old_name)
                });
                ops.push(drop);
                let wanted = ctx
                    .desired
                    .tables
                    .get(name)
                    .and_then(|t| t.foreign_keys.iter().find(|f| f.same_shape(fk)));
                if let Some(want) = wanted {
                    let added = ops.iter().any(|op| {
                        matches!(op, LogicalOp::AddForeignKey { table: t, fk: f, .. } if t == name && f.same_shape(want))
                    });
                    if !added {
                        ops.push(LogicalOp::AddForeignKey {
                            table: name.clone(),
                            fk: want.clone(),
                            validate_separately: false,
                        });
                    }
                }
            }
        }
        Ok(LogicalPlan::from_ops(ops))
    }
}

pub fn optimize(mut plan: LogicalPlan, ctx: &OptContext<'_>) -> Result<LogicalPlan> {
    for rule in default_rules() {
        plan = rule.apply(plan, ctx)?;
    }
    Ok(plan)
}

/// Replaces every operation on a table with a single `RebuildTable` when the dialect cannot
/// perform at least one of them in place (e.g. SQLite cannot change a column type).
pub struct FoldIntoRebuild;

impl OptimizerRule for FoldIntoRebuild {
    fn name(&self) -> &'static str {
        "fold_into_rebuild"
    }

    fn apply(&self, plan: LogicalPlan, ctx: &OptContext<'_>) -> Result<LogicalPlan> {
        let needs_rebuild: BTreeSet<String> = plan
            .ops()
            .filter(|op| !is_kept_by_rebuild_fold(op))
            .filter(|op| !ctx.dialect.supports_in_place(op, ctx.current))
            .map(|op| op.table_name().to_string())
            .collect();
        if needs_rebuild.is_empty() {
            return Ok(plan);
        }

        // Tables renamed, or with a column renamed, in this plan.
        let renamed: BTreeSet<String> = plan
            .ops()
            .filter_map(|op| match op {
                LogicalOp::RenameTable { to, .. }
                | LogicalOp::RenameToView { to, .. }
                | LogicalOp::RenameFromView { to, .. } => Some(to.clone()),
                LogicalOp::RenameColumn { table, .. } => Some(table.clone()),
                _ => None,
            })
            .collect();
        let mut ops = Vec::new();
        let mut emitted = BTreeSet::new();
        for op in plan.nodes.into_iter().map(|n| n.op) {
            let table = op.table_name().to_string();
            if is_kept_by_rebuild_fold(&op) || !needs_rebuild.contains(&table) {
                ops.push(op);
            } else if emitted.insert(table.clone()) {
                let (Some(from), Some(to)) = (ctx.current.tables.get(&table), ctx.desired.tables.get(&table))
                else {
                    return Err(Error::Schema(format!("rebuild of unknown table {table}")));
                };
                // Keep declared types the dialect considers equivalent, so a rebuild only
                // changes what actually needs changing.
                let mut to = to.clone();
                for col in to.columns.values_mut() {
                    if let Some(old) = from.columns.get(&col.name)
                        && ctx.dialect.types_equivalent(&old.ty, &col.ty)
                    {
                        col.ty = old.ty.clone();
                    }
                }
                check_triggers_survive(from, &to, &renamed)?;
                ops.push(LogicalOp::RebuildTable { from: from.clone(), to });
            }
        }
        Ok(LogicalPlan::from_ops(ops))
    }
}

/// A rebuild drops the old table, and with it the user's own triggers, which the rebuild then
/// re-creates from their stored SQL. That SQL predates this plan, so refuse when it may no longer
/// fit: the table or a column was renamed, or the trigger mentions a column the rebuild removes.
fn check_triggers_survive(from: &Table, to: &Table, renamed: &BTreeSet<String>) -> Result<()> {
    let is_renamed = renamed.contains(&to.name);
    let uses_removed = |sql: &str| {
        from.columns.keys().filter(|c| !to.columns.contains_key(*c)).any(|c| mentions_identifier(sql, c))
    };
    let Some(name) =
        from.triggers.iter().find_map(|(name, sql)| (is_renamed || uses_removed(sql)).then_some(name))
    else {
        return Ok(());
    };
    let (why, fix) = if is_renamed {
        (
            "the table or one of its columns is renamed in the same plan",
            "Apply the rename on its own first, then the rest",
        )
    } else {
        ("it uses a column the rebuild removes", "Drop or change the trigger first, then apply")
    };
    Err(Error::Schema(format!(
        "{}: this change rebuilds the table, which drops its trigger {name}; ruin does not model \
         triggers and re-creates them from their stored SQL, which is unsafe here because {why}. \
         {fix}",
        to.name
    )))
}

/// Whether `sql` mentions `ident` as an identifier (bare, `"quoted"`, `` `quoted` `` or
/// `[quoted]`; case-insensitive), outside string literals. Errs towards yes.
pub(crate) fn mentions_identifier(sql: &str, ident: &str) -> bool {
    let mut chars = sql.char_indices().peekable();
    while let Some((start, c)) = chars.next() {
        let token = match c {
            '\'' => {
                // A string literal; '' is an escaped quote.
                while let Some((_, n)) = chars.next() {
                    if n == '\'' && chars.next_if(|(_, n)| *n == '\'').is_none() {
                        break;
                    }
                }
                continue;
            }
            '"' | '`' | '[' => {
                let close = if c == '[' { ']' } else { c };
                chars.by_ref().map(|(_, n)| n).take_while(|n| *n != close).collect::<String>()
            }
            c if c.is_alphanumeric() || c == '_' || c == '$' => {
                let mut end = start + c.len_utf8();
                while let Some((i, n)) = chars.next_if(|(_, n)| n.is_alphanumeric() || *n == '_' || *n == '$')
                {
                    end = i + n.len_utf8();
                }
                sql[start..end].to_string()
            }
            _ => continue,
        };
        if token.eq_ignore_ascii_case(ident) {
            return true;
        }
    }
    false
}

/// On engines that can, builds and drops indexes on existing tables without blocking writes,
/// and builds the indexes of unique constraints and primary keys added there the same way before
/// making them the constraint. Tables created, rebuilt or dropped in the same plan gain nothing
/// from it.
pub struct ConcurrentIndexes;

impl OptimizerRule for ConcurrentIndexes {
    fn name(&self) -> &'static str {
        "concurrent_indexes"
    }

    fn apply(&self, plan: LogicalPlan, ctx: &OptContext<'_>) -> Result<LogicalPlan> {
        if !ctx.dialect.capabilities().concurrent_index {
            return Ok(plan);
        }
        let mut ops: Vec<LogicalOp> = plan.nodes.into_iter().map(|n| n.op).collect();
        let reshaped: BTreeSet<String> = ops
            .iter()
            .filter(|op| {
                matches!(
                    op,
                    LogicalOp::CreateTable { .. }
                        | LogicalOp::RebuildTable { .. }
                        | LogicalOp::DropTable { .. }
                )
            })
            .map(|op| op.table_name().to_string())
            .collect();
        for op in &mut ops {
            if let LogicalOp::CreateIndex { table, concurrently, .. }
            | LogicalOp::DropIndex { table, concurrently, .. }
            | LogicalOp::AddUnique { table, concurrently, .. }
            | LogicalOp::SetPrimaryKey { table, concurrently, to: Some(_), .. } = op
                && ctx.current.tables.contains_key(table.as_str())
                && !reshaped.contains(table.as_str())
            {
                *concurrently = true;
            }
        }
        Ok(LogicalPlan::from_ops(ops))
    }
}

/// Indexes, unique constraints and primary keys stay in the plan's transaction (no concurrent
/// build or drop) when the plan takes something away for a while (see
/// [`LogicalPlan::keeps_transactions_whole`]): a foreign key dropped
/// around a key change, say, would otherwise be committed gone before the build, and stay gone if
/// it failed. Index builds and drops stay in it where they would run while something is taken
/// away. Runs after the rules that add such removals, on the ordered plan; the planner applies it
/// again once
/// data steps that run ahead of the schema changes are placed (see
/// [`LogicalPlan::keeps_transactions_whole`]).
pub struct KeepTransactionsWhole;

impl OptimizerRule for KeepTransactionsWhole {
    fn name(&self) -> &'static str {
        "keep_transactions_whole"
    }

    fn apply(&self, mut plan: LogicalPlan, _ctx: &OptContext<'_>) -> Result<LogicalPlan> {
        plan.keep_transactions_whole();
        Ok(plan)
    }
}

/// On engines that can, adds checks and foreign keys to existing tables without checking the
/// existing rows under the lock the addition takes, and checks them in a later step that doesn't
/// block writes (Postgres: `ADD ... NOT VALID`, then `VALIDATE CONSTRAINT` outside the plan's
/// transaction, which would otherwise hold the `ADD`'s lock through the scan). Tables created,
/// rebuilt or dropped in the same plan have nothing to scan.
pub struct ValidateConstraintsSeparately;

impl OptimizerRule for ValidateConstraintsSeparately {
    fn name(&self) -> &'static str {
        "validate_constraints_separately"
    }

    fn apply(&self, plan: LogicalPlan, ctx: &OptContext<'_>) -> Result<LogicalPlan> {
        if !ctx.dialect.capabilities().validate_constraints_separately {
            return Ok(plan);
        }
        let mut ops: Vec<LogicalOp> = plan.nodes.into_iter().map(|n| n.op).collect();
        let reshaped: BTreeSet<String> = ops
            .iter()
            .filter(|op| {
                matches!(
                    op,
                    LogicalOp::CreateTable { .. }
                        | LogicalOp::RebuildTable { .. }
                        | LogicalOp::DropTable { .. }
                )
            })
            .map(|op| op.table_name().to_string())
            .collect();
        for op in &mut ops {
            if let LogicalOp::AddCheck { table, validate_separately, .. }
            | LogicalOp::ReplaceCheck { table, validate_separately, .. }
            | LogicalOp::AddForeignKey { table, validate_separately, .. } = op
                && ctx.current.tables.contains_key(table.as_str())
                && !reshaped.contains(table.as_str())
            {
                *validate_separately = true;
            }
        }
        Ok(LogicalPlan::from_ops(ops))
    }
}

/// Where `RENAME COLUMN` does not rewrite check constraints (MySQL refuses the rename), drops
/// the checks that mention a renamed column before the rename and recreates them after. Indexes
/// whose expression keys or predicate read the column are handled the same way (MySQL refuses
/// to rename a column a functional index reads).
pub struct RecreateChecksAroundRenames;

impl OptimizerRule for RecreateChecksAroundRenames {
    fn name(&self) -> &'static str {
        "recreate_checks_around_renames"
    }

    fn apply(&self, plan: LogicalPlan, ctx: &OptContext<'_>) -> Result<LogicalPlan> {
        if ctx.dialect.capabilities().rename_rewrites_checks {
            return Ok(plan);
        }
        let mut ops: Vec<LogicalOp> = plan.nodes.into_iter().map(|n| n.op).collect();
        let renames: Vec<(String, String, String)> = ops
            .iter()
            .filter_map(|op| match op {
                LogicalOp::RenameColumn { table, from, to } => {
                    Some((table.clone(), from.clone(), to.clone()))
                }
                _ => None,
            })
            .collect();
        for (table, old, column) in renames {
            // `ctx.current` already has renames applied, checks included.
            let Some(have) = ctx.current.tables.get(&table) else { continue };
            for check in have.checks.values() {
                let mentions = crate::views::referenced_columns(&check.expr)
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(&column));
                let handled = ops.iter().any(|op| {
                    matches!(op, LogicalOp::DropCheck { table: t, check: c } if *t == table && c.name == check.name)
                });
                if !mentions || handled {
                    continue;
                }
                // A replacement can't wait for the rename: the old check has to go first.
                ops.retain(|op| {
                    !matches!(op, LogicalOp::ReplaceCheck { table: t, from, .. } if *t == table && from.name == check.name)
                });
                ops.push(LogicalOp::DropCheck { table: table.clone(), check: check.clone() });
                if let Some(want) = ctx.desired.tables.get(&table).and_then(|t| t.checks.get(&check.name))
                    && !ops.iter().any(|op| matches!(op, LogicalOp::AddCheck { table: t, check: c, .. } if *t == table && c.name == want.name))
                {
                    ops.push(LogicalOp::AddCheck {
                        table: table.clone(),
                        check: want.clone(),
                        validate_separately: false,
                    });
                }
            }
            // MySQL refuses to rename a column a generated column reads, too.
            for col in have.columns.values().filter(|c| c.is_generated()) {
                let g = col.generated.as_ref().expect("filtered");
                let mentions = crate::views::may_read_column(&g.expr, &column)
                    || crate::views::may_read_column(&g.expr, &old);
                let handled = ops.iter().any(|op| {
                    matches!(op, LogicalOp::DropColumn { table: t, column: c } if *t == table && c.name == col.name)
                });
                if col.name == column || !mentions || handled {
                    continue;
                }
                ops.push(LogicalOp::DropColumn { table: table.clone(), column: col.clone() });
                let want = ctx.desired.tables.get(&table);
                if let Some(want) = want.and_then(|t| t.columns.get(&col.name)) {
                    ops.push(LogicalOp::AddColumn { table: table.clone(), column: want.clone() });
                }
                // What uses the column goes with it, and comes back after.
                let on_col = |cols: &[String]| cols.iter().any(|c| c.eq_ignore_ascii_case(&col.name));
                for index in have.indexes.values().filter(|i| on_col(&i.referenced_columns())) {
                    if !ops.iter().any(|op| matches!(op, LogicalOp::DropIndex { table: t, index: i, .. } if *t == table && i.name == index.name)) {
                        ops.push(LogicalOp::DropIndex { table: table.clone(), index: index.clone(), concurrently: false });
                        if let Some(w) = want.and_then(|t| t.indexes.get(&index.name)) {
                            ops.push(LogicalOp::CreateIndex { table: table.clone(), index: w.clone(), concurrently: false });
                        }
                    }
                }
                for check in have.checks.values() {
                    let reads: Vec<String> =
                        crate::views::referenced_columns(&check.expr).into_iter().collect();
                    if !on_col(&reads)
                        || ops.iter().any(|op| matches!(op, LogicalOp::DropCheck { table: t, check: c } if *t == table && c.name == check.name))
                    {
                        continue;
                    }
                    ops.retain(|op| !matches!(op, LogicalOp::ReplaceCheck { table: t, from, .. } if *t == table && from.name == check.name));
                    ops.push(LogicalOp::DropCheck { table: table.clone(), check: check.clone() });
                    if let Some(w) = want.and_then(|t| t.checks.get(&check.name))
                        && !ops.iter().any(|op| matches!(op, LogicalOp::AddCheck { table: t, check: c, .. } if *t == table && c.name == w.name))
                    {
                        ops.push(LogicalOp::AddCheck { table: table.clone(), check: w.clone(), validate_separately: false });
                    }
                }
                for unique in have.uniques.values().filter(|u| on_col(&u.columns)) {
                    if !ops.iter().any(|op| matches!(op, LogicalOp::DropUnique { table: t, unique: u } if *t == table && u.name == unique.name)) {
                        ops.push(LogicalOp::DropUnique { table: table.clone(), unique: unique.clone() });
                        if let Some(w) = want.and_then(|t| t.uniques.get(&unique.name)) {
                            ops.push(LogicalOp::AddUnique { table: table.clone(), unique: w.clone(), concurrently: false });
                        }
                    }
                }
            }
            for index in have.indexes.values().filter(|i| i.has_expressions()) {
                // The expression may still name the old column, if ruin couldn't rewrite it.
                let mentions = index.expressions().iter().any(|e| {
                    crate::views::may_read_column(e, &column) || crate::views::may_read_column(e, &old)
                });
                let handled = ops.iter().any(|op| {
                    matches!(op, LogicalOp::DropIndex { table: t, index: i, .. } if *t == table && i.name == index.name)
                });
                if !mentions || handled {
                    continue;
                }
                ops.push(LogicalOp::DropIndex {
                    table: table.clone(),
                    index: index.clone(),
                    concurrently: false,
                });
                if let Some(want) = ctx.desired.tables.get(&table).and_then(|t| t.indexes.get(&index.name))
                    && !ops.iter().any(|op| matches!(op, LogicalOp::CreateIndex { table: t, index: i, .. } if *t == table && i.name == want.name))
                {
                    ops.push(LogicalOp::CreateIndex {
                        table: table.clone(),
                        index: want.clone(),
                        concurrently: false,
                    });
                }
            }
        }
        Ok(LogicalPlan::from_ops(ops))
    }
}

/// A table rebuild drops the table and with it its triggers. Re-creates the sync triggers the
/// desired schema has on each rebuilt table (dropping such a trigger first is unnecessary; drops
/// of sync triggers use IF EXISTS).
pub struct RestoreTriggersAfterRebuild;

impl OptimizerRule for RestoreTriggersAfterRebuild {
    fn name(&self) -> &'static str {
        "restore_triggers_after_rebuild"
    }

    fn apply(&self, plan: LogicalPlan, ctx: &OptContext<'_>) -> Result<LogicalPlan> {
        let mut ops: Vec<LogicalOp> = plan.nodes.into_iter().map(|n| n.op).collect();
        let rebuilt: BTreeSet<String> = ops
            .iter()
            .filter_map(|op| match op {
                LogicalOp::RebuildTable { to, .. } => Some(to.name.clone()),
                _ => None,
            })
            .collect();
        let created: BTreeSet<String> = ops
            .iter()
            .filter_map(|op| match op {
                LogicalOp::CreateSync { sync } => Some(sync.name.clone()),
                _ => None,
            })
            .collect();
        for sync in ctx.desired.syncs.values() {
            if rebuilt.contains(&sync.table) && !created.contains(&sync.name) {
                ops.push(LogicalOp::CreateSync { sync: sync.clone() });
            }
        }
        // A cross-table trigger (a table move) names the other table in its body: when that
        // table is rebuilt, the trigger is dropped before and created again after, so it never
        // names a table that was dropped (whatever checks a SQLite version makes when the new
        // table is renamed into place).
        for sync in ctx.desired.syncs.values() {
            let Some(link) = &sync.link else { continue };
            if rebuilt.contains(&link.to) && !rebuilt.contains(&sync.table) && !created.contains(&sync.name) {
                // Under the name it has in the database (see `lifecycle::adopt_sync_names`).
                if let Some(have) = ctx.current.syncs.get(&sync.name) {
                    ops.push(LogicalOp::DropSync {
                        sync: SyncTrigger { name: have.name.clone(), ..sync.clone() },
                    });
                }
                ops.push(LogicalOp::CreateSync { sync: sync.clone() });
            }
        }
        Ok(LogicalPlan::from_ops(ops))
    }
}

/// Drops and recreates every view that reads something being reshaped (a column's type changed,
/// a column dropped or renamed, a table rebuilt, renamed or dropped, or another view recreated),
/// or casts to an enum type being recreated. Postgres refuses to alter columns a view uses, or to
/// drop a type one casts to, and SQLite's rebuild fails while a view references the table.
/// Follows chains of views.
pub struct RecreateDependentViews;

impl OptimizerRule for RecreateDependentViews {
    fn name(&self) -> &'static str {
        "recreate_dependent_views"
    }

    fn apply(&self, plan: LogicalPlan, ctx: &OptContext<'_>) -> Result<LogicalPlan> {
        let mut ops: Vec<LogicalOp> = plan.nodes.into_iter().map(|n| n.op).collect();
        // Columns retyped or dropped in place: only views that read them need recreating.
        let mut touched_columns: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut dropped_columns: BTreeSet<(String, String)> = BTreeSet::new();
        let mut dropped_tables: BTreeSet<String> = BTreeSet::new();
        for op in &ops {
            match op {
                // Views care about a column's type, not its nullability or default.
                LogicalOp::AlterColumn { table, from, to }
                    if !ctx.dialect.types_equivalent(&from.ty, &to.ty) =>
                {
                    touched_columns.entry(table.clone()).or_default().insert(to.name.clone());
                }
                LogicalOp::DropColumn { table, column } => {
                    touched_columns.entry(table.clone()).or_default().insert(column.name.clone());
                    dropped_columns.insert((table.clone(), column.name.clone()));
                }
                LogicalOp::DropTable { table } => {
                    dropped_tables.insert(table.name.clone());
                }
                _ => {}
            }
        }
        let mut touched: BTreeSet<String> = ops
            .iter()
            .filter_map(|op| match op {
                LogicalOp::RenameColumn { table, .. } => Some(table.clone()),
                LogicalOp::RebuildTable { to, .. } => Some(to.name.clone()),
                LogicalOp::RenameTable { to, .. } => Some(to.clone()),
                LogicalOp::DropTable { table } => Some(table.name.clone()),
                LogicalOp::DropView { view } => Some(view.name.clone()),
                _ => None,
            })
            .chain(ops.iter().flat_map(|op| match op {
                LogicalOp::RecreateEnum { columns, .. } => columns.iter().map(|c| c.table.clone()).collect(),
                _ => Vec::new(),
            }))
            .collect();
        let view_names = |ops: &[LogicalOp], create: bool| -> BTreeSet<String> {
            ops.iter()
                .filter_map(|op| match op {
                    LogicalOp::CreateView { view } if create => Some(view.name.clone()),
                    LogicalOp::DropView { view } if !create => Some(view.name.clone()),
                    _ => None,
                })
                .collect()
        };
        let mut dropped = view_names(&ops, false);
        let mut created = view_names(&ops, true);
        // Enum types recreated: Postgres won't drop the old type while a view casts to it, so
        // those views are recreated around it, whatever tables they read.
        let recreated_enums: Vec<String> = ops
            .iter()
            .filter_map(|op| match op {
                LogicalOp::RecreateEnum { to, .. } => Some(to.name.clone()),
                _ => None,
            })
            .collect();

        loop {
            let mut changed = false;
            for view in ctx.current.views.values() {
                // Of that table: a join's `p.bio` doesn't read `users.bio` (#68: a split's view
                // joining the child isn't recreated when the parent's copy goes).
                let reads_touched_column = view.depends_on.iter().any(|d| {
                    touched_columns.get(d).is_some_and(|cols| {
                        cols.iter().any(|c| crate::views::may_read_column_of(&view.sql, d, c))
                    })
                });
                let casts_to_recreated =
                    recreated_enums.iter().any(|e| crate::views::names_type(&view.sql, e));
                if dropped.contains(&view.name)
                    || !(reads_touched_column
                        || casts_to_recreated
                        || view.depends_on.iter().any(|d| touched.contains(d)))
                {
                    continue;
                }
                // A view replaced in place stays so where all that touches it is the removal of
                // something its new query doesn't read: it is replaced before that goes (see
                // `view_replace_first`). Anything else (a column it reads retyped or renamed, a
                // table it reads rebuilt) needs it dropped and created around the change, where
                // the engine can't replace any view.
                let replace = ops
                    .iter()
                    .position(|op| matches!(op, LogicalOp::ReplaceView { to, .. } if to.name == view.name));
                if let Some(at) = replace {
                    let LogicalOp::ReplaceView { to, .. } = &ops[at] else { unreachable!() };
                    let new_reads = |table: &str, column: &str| {
                        to.depends_on.iter().any(|d| d == table)
                            && crate::views::may_read_column_of(&to.sql, table, column)
                    };
                    let only_removals = view.depends_on.iter().all(|d| {
                        let columns_ok = touched_columns.get(d).is_none_or(|cols| {
                            cols.iter().all(|c| {
                                !crate::views::may_read_column_of(&view.sql, d, c)
                                    || dropped_columns.contains(&(d.clone(), c.clone())) && !new_reads(d, c)
                            })
                        });
                        let table_ok = !touched.contains(d)
                            || (dropped.contains(d) || dropped_tables.contains(d))
                                && !to.depends_on.contains(d);
                        columns_ok && table_ok
                    });
                    if (only_removals && !casts_to_recreated) || ctx.dialect.replaces_any_view() {
                        continue;
                    }
                    let LogicalOp::ReplaceView { from, to } = ops.remove(at) else { unreachable!() };
                    ops.push(LogicalOp::DropView { view: from });
                    ops.push(LogicalOp::CreateView { view: to });
                    dropped.insert(view.name.clone());
                    created.insert(view.name.clone());
                    touched.insert(view.name.clone());
                    changed = true;
                    continue;
                }
                ops.push(LogicalOp::DropView { view: view.clone() });
                dropped.insert(view.name.clone());
                touched.insert(view.name.clone());
                if let Some(want) = ctx.desired.views.get(&view.name)
                    && created.insert(view.name.clone())
                {
                    ops.push(LogicalOp::CreateView { view: want.clone() });
                }
                changed = true;
            }
            if !changed {
                break;
            }
        }
        Ok(LogicalPlan::from_ops(ops))
    }
}

/// Operations a rebuild does not absorb: table creation and removal, and renames, which run
/// before the rebuild (its `from` side already uses the new names).
fn is_kept_by_rebuild_fold(op: &LogicalOp) -> bool {
    matches!(
        op,
        LogicalOp::CreateTable { .. }
            | LogicalOp::DropTable { .. }
            | LogicalOp::RenameTable { .. }
            | LogicalOp::RenameToView { .. }
            | LogicalOp::RenameFromView { .. }
            | LogicalOp::FinishSwap { .. }
            | LogicalOp::RenameColumn { .. }
            | LogicalOp::CreateView { .. }
            | LogicalOp::DropView { .. }
            | LogicalOp::ReplaceView { .. }
            | LogicalOp::CreateEnum { .. }
            | LogicalOp::DropEnum { .. }
            | LogicalOp::AddEnumValue { .. }
            | LogicalOp::RecreateEnum { .. }
            | LogicalOp::RenameEnumValue { .. }
            | LogicalOp::Backfill { .. }
            | LogicalOp::CopyAcross { .. }
            | LogicalOp::RewriteValues { .. }
            | LogicalOp::VerifyFilled { .. }
            | LogicalOp::VerifyEvaluates { .. }
            | LogicalOp::CreateSync { .. }
            | LogicalOp::DropSync { .. }
    )
}

/// Tables the plan creates (or drops) whose foreign keys form a cycle can't each be created after
/// the tables they reference (or dropped after the tables referencing them). Where the engine
/// adds and drops foreign keys in place, the fewest keys needed to break each cycle come out of
/// `CREATE TABLE` and are added once all the tables exist (or are dropped before the tables
/// are); every other key stays inline. Where it doesn't (SQLite, which checks foreign keys as
/// rows change, and not at all while a plan applies), the keys stay inline and
/// [`DependencyOrder`] leaves them out of the ordering instead. See
/// `docs/design/foreign-key-cycles.md`.
pub struct BreakForeignKeyCycles;

impl OptimizerRule for BreakForeignKeyCycles {
    fn name(&self) -> &'static str {
        "break_foreign_key_cycles"
    }

    fn apply(&self, plan: LogicalPlan, ctx: &OptContext<'_>) -> Result<LogicalPlan> {
        let mut ops: Vec<LogicalOp> = plan.nodes.into_iter().map(|n| n.op).collect();
        let (created, dropped) = cycle_keys(&ops);
        if (created.is_empty() && dropped.is_empty()) || !ctx.dialect.supports_in_place(&probe(), ctx.current)
        {
            return Ok(LogicalPlan::from_ops(ops));
        }
        let mut split = Vec::new();
        for op in &mut ops {
            let (table, keys, add) = match op {
                LogicalOp::CreateTable { table } => (table, &created, true),
                LogicalOp::DropTable { table } => (table, &dropped, false),
                _ => continue,
            };
            let name = table.name.clone();
            let mut i = 0;
            table.foreign_keys.retain(|fk| {
                let cut = keys.contains(&(name.clone(), i));
                i += 1;
                if cut {
                    split.push(match add {
                        true => LogicalOp::AddForeignKey {
                            table: name.clone(),
                            fk: fk.clone(),
                            validate_separately: false,
                        },
                        false => LogicalOp::DropForeignKey { table: name.clone(), fk: fk.clone() },
                    });
                }
                !cut
            });
        }
        ops.extend(split);
        Ok(LogicalPlan::from_ops(ops))
    }
}

/// A foreign key added to a table the plan creates: whether the dialect runs that in place says
/// whether it adds (and drops) foreign keys with `ALTER TABLE` at all.
fn probe() -> LogicalOp {
    let fk = crate::schema::ForeignKey {
        name: None,
        columns: Vec::new(),
        ref_table: String::new(),
        ref_columns: Vec::new(),
        on_delete: Default::default(),
        on_update: Default::default(),
    };
    LogicalOp::AddForeignKey { table: String::new(), fk, validate_separately: false }
}

/// The foreign keys, as (table, index among its keys), that break the cycles among the tables the
/// plan creates (or rebuilds), and among those it drops.
type CycleKeys = BTreeSet<(String, usize)>;

fn cycle_keys(ops: &[LogicalOp]) -> (CycleKeys, CycleKeys) {
    let created: Vec<&Table> = ops
        .iter()
        .filter_map(|op| match op {
            LogicalOp::CreateTable { table } | LogicalOp::RebuildTable { to: table, .. } => Some(table),
            _ => None,
        })
        .collect();
    let dropped: Vec<&Table> = ops
        .iter()
        .filter_map(|op| match op {
            LogicalOp::DropTable { table } => Some(table),
            _ => None,
        })
        .collect();
    (break_cycles(&created), break_cycles(&dropped))
}

/// Orders `tables` so each comes after the tables it references, and returns the keys that order
/// has to leave out. Whenever no table is ready, one goes next from a cycle that references
/// nothing outside itself (so no key leaving the cycle is cut): the one with the fewest
/// references to tables not yet placed, then by name. Its keys to those tables are cut.
fn break_cycles(tables: &[&Table]) -> CycleKeys {
    let by_name: BTreeMap<&str, &Table> = tables.iter().map(|t| (t.name.as_str(), *t)).collect();
    let refs = |t: &str, placed: &BTreeSet<&str>| -> BTreeSet<&str> {
        by_name[t]
            .foreign_keys
            .iter()
            .map(|fk| fk.ref_table.as_str())
            .filter(|r| *r != t && by_name.contains_key(r) && !placed.contains(r))
            .collect()
    };
    let mut placed: BTreeSet<&str> = BTreeSet::new();
    let mut cut = BTreeSet::new();
    while placed.len() < by_name.len() {
        let unplaced: Vec<&str> = by_name.keys().copied().filter(|t| !placed.contains(t)).collect();
        let ready: Vec<&str> = unplaced.iter().copied().filter(|t| refs(t, &placed).is_empty()).collect();
        if !ready.is_empty() {
            placed.extend(ready);
            continue;
        }
        let reach = |from: &str| {
            let mut seen: BTreeSet<&str> = BTreeSet::new();
            let mut todo = vec![from];
            while let Some(t) = todo.pop() {
                for r in refs(t, &placed) {
                    if seen.insert(r) {
                        todo.push(r);
                    }
                }
            }
            seen
        };
        // Every table left references another one left, so some cycle references nothing
        // outside itself: a table in it reaches only tables that reach it back.
        let pick = unplaced
            .iter()
            .copied()
            .filter(|t| reach(t).iter().all(|u| reach(u).contains(t)))
            .min_by_key(|t| (refs(t, &placed).len(), *t))
            .expect("a cycle referencing nothing outside itself");
        for (i, fk) in by_name[pick].foreign_keys.iter().enumerate() {
            let r = fk.ref_table.as_str();
            if r != pick && by_name.contains_key(r) && !placed.contains(r) {
                cut.insert((pick.to_string(), i));
            }
        }
        placed.insert(pick);
    }
    cut
}

/// `op` without the foreign keys in `created` (a table it creates or rebuilds) or `dropped` (a
/// table it drops), for ordering only.
fn without_cycle_keys(op: &LogicalOp, created: &CycleKeys, dropped: &CycleKeys) -> Option<LogicalOp> {
    let (table, keys) = match op {
        LogicalOp::CreateTable { table } | LogicalOp::RebuildTable { to: table, .. } => (table, created),
        LogicalOp::DropTable { table } => (table, dropped),
        _ => return None,
    };
    if !keys.iter().any(|(t, _)| *t == table.name) {
        return None;
    }
    let mut kept = table.clone();
    kept.foreign_keys = table
        .foreign_keys
        .iter()
        .enumerate()
        .filter(|(i, _)| !keys.contains(&(table.name.clone(), *i)))
        .map(|(_, fk)| fk.clone())
        .collect();
    Some(match op {
        LogicalOp::CreateTable { .. } => LogicalOp::CreateTable { table: kept },
        LogicalOp::RebuildTable { from, .. } => LogicalOp::RebuildTable { from: from.clone(), to: kept },
        _ => LogicalOp::DropTable { table: kept },
    })
}

/// Views waiting for fills (see [`late_views`]), with the `(table, column)` fills each waits for.
type Late = BTreeMap<String, BTreeSet<(String, String)>>;

/// Orders the plan so every operation runs after the ones it depends on.
///
/// Ties are broken by phase (drops of constraints first, table drops last), then by the order the
/// differ produced, so output is deterministic and reads naturally.
pub struct DependencyOrder;

impl OptimizerRule for DependencyOrder {
    fn name(&self) -> &'static str {
        "dependency_order"
    }

    fn apply(&self, plan: LogicalPlan, ctx: &OptContext<'_>) -> Result<LogicalPlan> {
        let ops: Vec<LogicalOp> = plan.nodes.into_iter().map(|n| n.op).collect();
        let n = ops.len();

        // Where foreign keys are not added in place, those closing a cycle stay inline and are
        // left out of the ordering (see `BreakForeignKeyCycles`).
        let views: Vec<Option<LogicalOp>> = if ctx.dialect.supports_in_place(&probe(), ctx.current) {
            vec![None; n]
        } else {
            let (created, dropped) = cycle_keys(&ops);
            ops.iter().map(|op| without_cycle_keys(op, &created, &dropped)).collect()
        };
        let view = |i: usize| views[i].as_ref().unwrap_or(&ops[i]);

        // Other tables each operation reads, and the column names it mentions (parsed once: see
        // `tables_read`).
        let reads: Vec<(BTreeSet<String>, BTreeSet<String>)> = ops
            .iter()
            .map(|op| {
                let tables = tables_read(op);
                let mut columns = match (tables.is_empty(), op) {
                    (false, LogicalOp::VerifyEvaluates { expr, .. }) => {
                        crate::views::referenced_columns(expr)
                    }
                    (false, LogicalOp::Backfill { source, group, .. }) => std::iter::once(source)
                        .chain(group.iter().map(|(_, v)| v))
                        .filter_map(|v| match v {
                            crate::lifecycle::BackfillSource::Sql(expr) => {
                                Some(crate::views::referenced_columns(expr))
                            }
                            crate::lifecycle::BackfillSource::Column(_) => None,
                        })
                        .flatten()
                        .collect(),
                    _ => BTreeSet::new(),
                };
                // The read tables' reference rows are written just before it (see
                // `planner::place_rows`): the columns they write must be there too.
                for set in ctx.desired.data.values() {
                    if tables.iter().any(|t| t.eq_ignore_ascii_case(&set.table)) {
                        columns.extend(set.key.iter().cloned());
                        columns.extend(set.rows.iter().flat_map(|r| r.keys().cloned()));
                    }
                }
                (tables, columns)
            })
            .collect();

        // Kahn's algorithm with a (phase, original index) priority queue.
        // Index pairs not tied to a replaced column order like ops that aren't put back.
        let refs: Vec<&LogicalOp> = ops.iter().collect();
        let tied = LogicalPlan::tied_indexes(&refs);
        let put_back: Vec<_> =
            LogicalPlan::put_back(&ops).into_iter().filter(|k| k.0 != "index" || tied.contains(k)).collect();
        let phases: Vec<u8> = ops.iter().map(|op| phase(op, &put_back)).collect();
        let indirect = indirect_view_reads(&ops, ctx.desired);
        let attempt = |late: &Late| {
            // edges[b] = set of a such that a must run before b.
            let mut before: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); n];
            for (b, edges) in before.iter_mut().enumerate() {
                for (a, op) in ops.iter().enumerate() {
                    let edge = late_view_edge(&ops[a], &ops[b], late).unwrap_or_else(|| {
                        must_precede(view(a), view(b))
                            || reads_after(op, &reads[b].0, &reads[b].1)
                            || reads_through_views(&ops[a], &ops[b], &indirect)
                    });
                    if a != b && edge {
                        edges.insert(a);
                    }
                }
            }
            let mut remaining: Vec<usize> = before.iter().map(BTreeSet::len).collect();
            let mut ready: BTreeSet<(u8, usize)> =
                (0..n).filter(|&i| remaining[i] == 0).map(|i| (phases[i], i)).collect();
            let mut order = Vec::with_capacity(n);
            while let Some((_, i)) = ready.pop_first() {
                order.push(i);
                for b in 0..n {
                    if before[b].contains(&i) {
                        remaining[b] -= 1;
                        if remaining[b] == 0 {
                            ready.insert((phases[b], b));
                        }
                    }
                }
            }
            (before, order)
        };
        // Views waiting for a fill (`late_views`) can't where something the fill needs first
        // needs them dropped first (a table rebuilt around them, a type recreated under them):
        // then they keep the usual order, drop and create both back before the fill. Such a view
        // reads the new column while it fills, but never goes missing for the length of it: the
        // fill may run outside the plan's transaction, and a view dropped before it and created
        // after would be gone for both app versions meanwhile. Only views whose drop or create
        // is on the loop itself go back; those merely waiting behind it keep their place (#85:
        // one view's loop used to send every view back before the fill).
        let mut late = late_views(&ops);
        let (mut before, mut order) = attempt(&late);
        while order.len() != n && !late.is_empty() {
            let looped: BTreeSet<String> = cycles(&before, &order)
                .into_iter()
                .filter_map(|i| match &ops[i] {
                    LogicalOp::DropView { view } | LogicalOp::CreateView { view } => Some(view.name.clone()),
                    _ => None,
                })
                .collect();
            let before_len = late.len();
            late.retain(|name, _| !looped.contains(name));
            if late.len() == before_len {
                late.clear();
            }
            (before, order) = attempt(&late);
        }
        if order.len() != n {
            let stuck: Vec<_> = (0..n)
                .filter(|i| !order.contains(i))
                .map(|i| ops[i].table_name().to_string())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            // Name one loop of steps, each of which has to come before the next: that is the bug
            // to report.
            let mut path = vec![(0..n).find(|i| !order.contains(i)).expect("something is stuck")];
            while let Some(&next) =
                before[*path.last().expect("not empty")].iter().find(|a| !order.contains(a))
            {
                if let Some(start) = path.iter().position(|&p| p == next) {
                    path.drain(..start);
                    break;
                }
                path.push(next);
            }
            path.reverse();
            let loop_text: Vec<String> = path.iter().map(|&i| ops[i].headline()).collect();
            return Err(Error::Cycle(format!(
                "{} (each must run before the next: {} -> back to the first)",
                stuck.join(", "),
                loop_text.join(" -> ")
            )));
        }

        let position: BTreeMap<usize, usize> = order.iter().enumerate().map(|(pos, &i)| (i, pos)).collect();
        let mut slots: Vec<Option<LogicalOp>> = ops.into_iter().map(Some).collect();
        let nodes = order
            .iter()
            .map(|&i| Node {
                op: slots[i].take().expect("each op placed once"),
                deps: before[i].iter().map(|a| position[a]).collect(),
                hazards: Vec::new(),
                feature: None,
            })
            .collect();
        Ok(LogicalPlan { nodes, groups: Vec::new() })
    }
}

/// The steps on a loop among those not yet placed (`order`): members of a strongly connected
/// component of `before` (each step's predecessors) with more than one step, or a step that must
/// run before itself. Steps merely waiting behind a loop aren't. Tarjan's algorithm, iterative.
fn cycles(before: &[BTreeSet<usize>], order: &[usize]) -> BTreeSet<usize> {
    let n = before.len();
    let placed: BTreeSet<usize> = order.iter().copied().collect();
    let edges = |v: usize| before[v].iter().copied().filter(|w| !placed.contains(w)).collect::<Vec<_>>();
    let (mut index, mut low) = (vec![usize::MAX; n], vec![0; n]);
    let (mut on_stack, mut stack, mut next) = (vec![false; n], Vec::new(), 0);
    let mut out = BTreeSet::new();
    for root in (0..n).filter(|v| !placed.contains(v)) {
        if index[root] != usize::MAX {
            continue;
        }
        // (step, its successors, how many visited)
        let mut call: Vec<(usize, Vec<usize>, usize)> = vec![(root, edges(root), 0)];
        index[root] = next;
        low[root] = next;
        next += 1;
        stack.push(root);
        on_stack[root] = true;
        while let Some((v, succ, at)) = call.last_mut() {
            let v = *v;
            if let Some(&w) = succ.get(*at) {
                *at += 1;
                if index[w] == usize::MAX {
                    index[w] = next;
                    low[w] = next;
                    next += 1;
                    stack.push(w);
                    on_stack[w] = true;
                    call.push((w, edges(w), 0));
                } else if on_stack[w] {
                    low[v] = low[v].min(index[w]);
                }
                continue;
            }
            call.pop();
            if let Some((parent, ..)) = call.last() {
                low[*parent] = low[*parent].min(low[v]);
            }
            if low[v] == index[v] {
                let mut component = Vec::new();
                loop {
                    let w = stack.pop().expect("v is on the stack");
                    on_stack[w] = false;
                    component.push(w);
                    if w == v {
                        break;
                    }
                }
                if component.len() > 1 || before[v].contains(&v) {
                    out.extend(component);
                }
            }
        }
    }
    out
}

/// `put_back`: what the plan drops and puts back under the same name (see
/// [`LogicalPlan::put_back`]).
fn phase(op: &LogicalOp, put_back: &[(&'static str, &str, String)]) -> u8 {
    let returns = |op: &LogicalOp| op.dropped().or(op.added()).is_some_and(|k| put_back.contains(&k));
    match op {
        // Checks first where nothing forces otherwise, so a failing one stops the plan before
        // anything changes (MySQL commits each DDL statement on its own).
        LogicalOp::VerifyFilled { .. } | LogicalOp::VerifyEvaluates { .. } | LogicalOp::VerifyStep { .. } => {
            0
        }
        // Indexes dropped and built concurrently, outside the transaction, where they commit
        // nothing taken away for a while (see `LogicalPlan::keep_transactions_whole`): drops not
        // put back before anything else, new builds after everything is back. An index dropped
        // and built again counts as neither unless it reads a replaced column
        // (`LogicalPlan::tied_indexes`), so it is never positioned inside another window.
        LogicalOp::DropIndex { concurrently: true, .. } if !returns(op) => 1,
        // After the views come back (7), before the backfills (8): an index replacing one
        // dropped under another name isn't missing through a long backfill.
        LogicalOp::CreateIndex { concurrently: true, .. } if !returns(op) => 2 + 2 * 7 + 1,
        _ => 2 + 2 * change_phase(op),
    }
}

fn change_phase(op: &LogicalOp) -> u8 {
    match op {
        LogicalOp::VerifyFilled { .. }
        | LogicalOp::VerifyEvaluates { .. }
        | LogicalOp::VerifyStep { .. }
        | LogicalOp::VerifyCopied { .. }
        | LogicalOp::CheckRebuild { .. } => 0,
        // Placed by the planner, around the optimized plan (see `table_copy`).
        LogicalOp::CopyRows { .. }
        | LogicalOp::CopyGaps { .. }
        | LogicalOp::ValidateForeignKeys { .. }
        | LogicalOp::ForgetCopy { .. }
        | LogicalOp::ForgetSwap { .. } => 8,
        LogicalOp::RenameTable { .. }
        | LogicalOp::RenameToView { .. }
        | LogicalOp::RenameFromView { .. }
        | LogicalOp::FinishSwap { .. }
        | LogicalOp::SwapTables { .. }
        | LogicalOp::RenameColumn { .. }
        | LogicalOp::RenameForeignKey { .. }
        | LogicalOp::DropView { .. }
        | LogicalOp::DropVirtualTable { .. }
        | LogicalOp::DropSync { .. } => 0,
        // Rows rewritten for an enum value rename go first where nothing forces otherwise: on
        // Postgres and MySQL they commit batch by batch, and the DDL around them (views dropped
        // for a type recreated afterwards, say) should not be half done for that long.
        LogicalOp::RewriteValues { .. } => 0,
        LogicalOp::RenameEnumValue { .. } => 1,
        LogicalOp::DropForeignKey { .. }
        | LogicalOp::DropIndex { .. }
        | LogicalOp::DropCheck { .. }
        | LogicalOp::DropUnique { .. } => 0,
        LogicalOp::CreateTable { .. }
        | LogicalOp::CreateEnum { .. }
        | LogicalOp::AddEnumValue { .. }
        | LogicalOp::RecreateEnum { .. } => 1,
        LogicalOp::RebuildTable { .. } => 2,
        LogicalOp::AddColumn { .. } | LogicalOp::AlterColumn { .. } | LogicalOp::SetPrimaryKey { .. } => 3,
        LogicalOp::DropColumn { .. } => 4,
        LogicalOp::CreateIndex { .. }
        | LogicalOp::AddForeignKey { .. }
        | LogicalOp::AddCheck { .. }
        | LogicalOp::ReplaceCheck { .. }
        | LogicalOp::AddUnique { .. } => 5,
        LogicalOp::DropTable { .. } => 6,
        LogicalOp::CreateSync { .. } => 5,
        LogicalOp::CreateView { .. }
        | LogicalOp::ReplaceView { .. }
        | LogicalOp::CreateVirtualTable { .. } => 7,
        // Backfills come last unless something must follow them (tightening, dropping the
        // source): they may run outside the transaction, batch by batch, and views recreated
        // around the plan's DDL should be back before that starts rather than missing until the
        // backfill ends.
        LogicalOp::Backfill { .. } | LogicalOp::CopyAcross { .. } => 8,
        LogicalOp::DropEnum { .. } => 9,
        // Never ordered here: the planner appends row operations after the optimized plan.
        LogicalOp::InsertRow { .. } | LogicalOp::UpdateRow { .. } | LogicalOp::DeleteRow { .. } => 10,
        // Likewise data steps, after the rows.
        LogicalOp::RunStep { .. } => 11,
        // And roles and privileges, after the schema changes.
        LogicalOp::CreateRole { .. }
        | LogicalOp::AdoptRole { .. }
        | LogicalOp::AlterRole { .. }
        | LogicalOp::DropRole { .. }
        | LogicalOp::ReleaseRole { .. }
        | LogicalOp::GrantPrivileges { .. }
        | LogicalOp::RevokePrivileges { .. } => 10,
    }
}

/// Whether a rebuilt table's enum check on `column` still admits every value a rewrite replaces
/// (it widens the check, as at expand): then the rebuild goes first, and the triggers it restores
/// are in place before the rows are rewritten. Otherwise (the check drops the old values: a
/// one-shot rename, contract, a rollback) the rows are rewritten first and the rebuild copies
/// them (see `enum_renames`).
fn rebuilt_admits(to: &Table, column: &str, values: &[(String, String)]) -> bool {
    let Some(check) = crate::planner::existing_enum_check(to, column).and_then(|n| to.checks.get(&n)) else {
        return true;
    };
    match crate::state::enum_values(&check.expr, false) {
        Some(admitted) => values.iter().all(|(old, _)| admitted.contains(old)),
        None => false,
    }
}

/// Tables an operation needs to exist (other than its own).
fn referenced_tables(op: &LogicalOp) -> Vec<&str> {
    match op {
        LogicalOp::CreateTable { table } => table.foreign_keys.iter().map(|f| f.ref_table.as_str()).collect(),
        LogicalOp::RebuildTable { to, .. } => to.foreign_keys.iter().map(|f| f.ref_table.as_str()).collect(),
        LogicalOp::AddForeignKey { fk, .. } => vec![fk.ref_table.as_str()],
        _ => Vec::new(),
    }
    .into_iter()
    .filter(|t| *t != op.table_name())
    .collect()
}

/// The columns of `table` that foreign keys `op` adds reference, one list per key.
fn referenced_columns_of<'a>(op: &'a LogicalOp, table: &str) -> Vec<&'a [String]> {
    let keys: Vec<&crate::schema::ForeignKey> = match op {
        LogicalOp::CreateTable { table: t } => t.foreign_keys.iter().collect(),
        LogicalOp::RebuildTable { to, .. } => to.foreign_keys.iter().collect(),
        LogicalOp::AddForeignKey { fk, .. } => vec![fk],
        _ => Vec::new(),
    };
    keys.into_iter().filter(|fk| fk.ref_table == table).map(|fk| fk.ref_columns.as_slice()).collect()
}

/// Whether `index` can back a foreign key referencing `columns`: its leading keys are those
/// columns, in any order. That covers Postgres (a unique index on exactly them) and MySQL (any
/// index leading with them).
fn index_leads_with(index: &crate::schema::Index, columns: &[String]) -> bool {
    !columns.is_empty()
        && index.keys.len() >= columns.len()
        && index.keys[..columns.len()]
            .iter()
            .all(|k| k.column().is_some_and(|c| columns.iter().any(|r| r.eq_ignore_ascii_case(c))))
}

/// The SQL transforms an operation evaluates: a check's expression, a backfill's values, a sync
/// trigger's `using` and `reverse` (a column group's too).
fn transforms(op: &LogicalOp) -> Vec<&str> {
    use crate::lifecycle::BackfillSource;
    fn sql(v: &BackfillSource) -> Option<&str> {
        match v {
            BackfillSource::Sql(e) => Some(e),
            BackfillSource::Column(_) => None,
        }
    }
    match op {
        LogicalOp::VerifyEvaluates { expr, .. } => vec![expr.as_str()],
        LogicalOp::Backfill { source, group, .. } => {
            std::iter::once(source).chain(group.iter().map(|(_, v)| v)).filter_map(sql).collect()
        }
        LogicalOp::CreateSync { sync } => sync
            .source
            .iter()
            .chain(sync.reverse.iter().map(|r| &r.value))
            .chain(sync.group.iter().flat_map(|g| g.forward.iter().chain(&g.reverse).map(|(_, v)| v)))
            .filter_map(sql)
            .collect(),
        _ => Vec::new(),
    }
}

/// Other tables an operation reads rows of: those a transform's subqueries read (a lookup,
/// `(SELECT s.id FROM statuses s WHERE s.code = orders.status)`), for the check that tries it on
/// every row and the backfill that runs it. They must be in their final shape first, and hold
/// their reference rows (see `planner::place_rows`).
pub(crate) fn tables_read(op: &LogicalOp) -> BTreeSet<String> {
    let exprs: Vec<&String> = match op {
        LogicalOp::VerifyEvaluates { expr, .. } => vec![expr],
        LogicalOp::Backfill { group, .. } if !group.is_empty() => group
            .iter()
            .filter_map(|(_, v)| match v {
                crate::lifecycle::BackfillSource::Sql(expr) => Some(expr),
                crate::lifecycle::BackfillSource::Column(_) => None,
            })
            .collect(),
        LogicalOp::Backfill { source: crate::lifecycle::BackfillSource::Sql(expr), .. } => vec![expr],
        _ => return BTreeSet::new(),
    };
    let own = op.table_name();
    exprs
        .into_iter()
        .flat_map(|e| crate::views::expression_tables(e))
        .filter(|t| !t.eq_ignore_ascii_case(own))
        .collect()
}

/// Whether `a` changes what an operation reading the tables `reads` (and mentioning the column
/// names `columns`) reads from another table (a lookup), which must be in place first: the
/// table created or renamed into place, or a column it mentions added, renamed, retyped or
/// rebuilt. Other changes to the table (an index, an unrelated column) don't matter to it, and
/// ordering after them could close a loop (two transforms each reading the other's table).
fn reads_after(a: &LogicalOp, reads: &BTreeSet<String>, columns: &BTreeSet<String>) -> bool {
    use LogicalOp::*;
    if reads.is_empty() || !reads.iter().any(|t| t.eq_ignore_ascii_case(a.table_name())) {
        return false;
    }
    let mentioned = |c: &str| columns.iter().any(|m| m.eq_ignore_ascii_case(c));
    match a {
        CreateTable { .. } | RenameTable { .. } | RenameToView { .. } | RenameFromView { .. } => true,
        AddColumn { column, .. } => mentioned(&column.name),
        AlterColumn { to, .. } => mentioned(&to.name),
        RenameColumn { to, .. } => mentioned(to),
        RebuildTable { from, to } => {
            to.columns.values().any(|c| mentioned(&c.name) && from.columns.get(&c.name) != Some(c))
        }
        _ => false,
    }
}

/// Tables whose references an operation removes.
fn released_references(op: &LogicalOp) -> Vec<&str> {
    match op {
        LogicalOp::DropTable { table } => table.foreign_keys.iter().map(|f| f.ref_table.as_str()).collect(),
        LogicalOp::DropForeignKey { fk, .. } => vec![fk.ref_table.as_str()],
        LogicalOp::RebuildTable { from, to } => from
            .foreign_keys
            .iter()
            .filter(|f| !to.foreign_keys.iter().any(|t| t.same_shape(f)))
            .map(|f| f.ref_table.as_str())
            .collect(),
        _ => Vec::new(),
    }
}

/// Whether `child` has a foreign key to `parent` (other than to itself).
fn references(child: &crate::schema::Table, parent: &str) -> bool {
    child.name != parent && child.foreign_keys.iter().any(|fk| fk.ref_table == parent)
}

/// Whether `column` is in the primary key `old` and not in `new`.
fn leaves_key(
    old: &crate::schema::PrimaryKey,
    new: Option<&crate::schema::PrimaryKey>,
    column: &str,
) -> bool {
    old.columns.iter().any(|c| c == column) && !new.is_some_and(|n| n.columns.iter().any(|c| c == column))
}

/// Whether an index's expressions (keys or predicate) read a column named `from` or `to`.
fn index_reads(index: &crate::schema::Index, from: &str, to: &str) -> bool {
    index.has_expressions()
        && index
            .referenced_columns()
            .iter()
            .any(|c| c.eq_ignore_ascii_case(from) || c.eq_ignore_ascii_case(to))
}

/// Whether `column` is generated and its expression reads `other` (another column).
fn generated_reads(column: &crate::schema::Column, other: &str) -> bool {
    !column.name.eq_ignore_ascii_case(other)
        && column.generated.as_ref().is_some_and(|g| {
            crate::views::referenced_columns(&g.expr).iter().any(|c| c.eq_ignore_ascii_case(other))
        })
}

/// For each view the plan creates or replaces, what it reads through views the plan leaves
/// alone: the tables and views those read, and so on down the chain (#80). MySQL checks the
/// whole chain when a view is created or replaced, so a view on top of an unchanged view goes
/// after what that one reads is in place (a view under it replaced, a table renamed). Views the
/// plan creates or replaces themselves stop the walk: they are ordered by their own reads.
fn indirect_view_reads(ops: &[LogicalOp], desired: &Schema) -> BTreeMap<String, BTreeSet<String>> {
    let changed: BTreeSet<&str> = ops
        .iter()
        .filter_map(|op| match op {
            LogicalOp::CreateView { view } | LogicalOp::DropView { view } => Some(view.name.as_str()),
            LogicalOp::ReplaceView { to, .. } => Some(to.name.as_str()),
            _ => None,
        })
        .collect();
    let kept = |name: &str| desired.views.get(name).filter(|_| !changed.contains(name));
    let mut out = BTreeMap::new();
    for op in ops {
        let (LogicalOp::CreateView { view } | LogicalOp::ReplaceView { to: view, .. }) = op else { continue };
        let mut reads = BTreeSet::new();
        let mut walk: Vec<&crate::schema::View> = view.depends_on.iter().filter_map(|d| kept(d)).collect();
        let mut seen: BTreeSet<&str> = walk.iter().map(|v| v.name.as_str()).collect();
        while let Some(through) = walk.pop() {
            for d in &through.depends_on {
                if !view.depends_on.contains(d) && *d != view.name {
                    reads.insert(d.clone());
                }
                if let Some(next) = kept(d)
                    && seen.insert(next.name.as_str())
                {
                    walk.push(next);
                }
            }
        }
        if !reads.is_empty() {
            out.insert(view.name.clone(), reads);
        }
    }
    out
}

/// Whether a view created or replaced (`b`) goes after `a` because of what it reads through
/// views the plan leaves alone ([`indirect_view_reads`]): `a` puts in place a table or view down
/// that chain, as the direct rules of [`must_precede`] would order it were the view reading it
/// directly. Removals aren't: the view in between would be broken by them either way.
fn reads_through_views(a: &LogicalOp, b: &LogicalOp, indirect: &BTreeMap<String, BTreeSet<String>>) -> bool {
    use LogicalOp::*;
    let (CreateView { view } | ReplaceView { to: view, .. }) = b else { return false };
    let Some(reads) = indirect.get(&view.name) else { return false };
    if let ReplaceView { from, to } = b
        && view_replace_first(from, to, a)
    {
        return false;
    }
    match a {
        DropView { .. }
        | DropTable { .. }
        | DropColumn { .. }
        | Backfill { .. }
        | CopyAcross { .. }
        | CreateIndex { .. }
        | DropIndex { .. }
        | CreateSync { .. }
        | DropSync { .. }
        | VerifyFilled { .. }
        | VerifyEvaluates { .. } => false,
        AlterColumn { from, to, .. } if from.ty == to.ty => false,
        _ => reads.contains(a.table_name()),
    }
}

/// Views the plan drops and creates whose new query reads a column the plan backfills or copies
/// (directly, or through another such view), with the `(table, column)` fills each waits for.
/// Both the drop and the create go after those fills: the old view, which doesn't read the new
/// column, stays in place meanwhile, rather than the new one reading it half filled. A view
/// replaced in place is ordered the same way by [`must_precede`].
fn late_views(ops: &[LogicalOp]) -> BTreeMap<String, BTreeSet<(String, String)>> {
    let fills: Vec<(String, String)> = ops
        .iter()
        .flat_map(|op| match op {
            LogicalOp::Backfill { table, .. } => {
                op.backfilled().into_iter().map(|c| (table.clone(), c.to_string())).collect()
            }
            LogicalOp::CopyAcross { link, .. } => {
                link.columns.iter().map(|(_, c)| (link.to.clone(), c.clone())).collect()
            }
            _ => Vec::new(),
        })
        .collect();
    let recreated: Vec<&crate::schema::View> = ops
        .iter()
        .filter_map(|op| match op {
            LogicalOp::CreateView { view }
                if ops
                    .iter()
                    .any(|o| matches!(o, LogicalOp::DropView { view: v } if v.name == view.name)) =>
            {
                Some(view)
            }
            _ => None,
        })
        .collect();
    let mut late: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
    for view in &recreated {
        let waits: BTreeSet<(String, String)> = fills
            .iter()
            .filter(|(t, c)| view.depends_on.contains(t) && crate::views::may_read_column_of(&view.sql, t, c))
            .cloned()
            .collect();
        if !waits.is_empty() {
            late.insert(view.name.clone(), waits);
        }
    }
    loop {
        let mut changed = false;
        for view in &recreated {
            let inherited: BTreeSet<(String, String)> =
                view.depends_on.iter().filter_map(|d| late.get(d)).flatten().cloned().collect();
            let entry = late.entry(view.name.clone()).or_default();
            let before = entry.len();
            entry.extend(inherited);
            changed |= entry.len() != before;
        }
        late.retain(|_, waits| !waits.is_empty());
        if !changed {
            break;
        }
    }
    late
}

/// The order between `a` and `b` where a view of [`late_views`] decides it: its drop and create
/// after the fills it waits for, and its drop before only what changes a column the old query
/// may read (or the table itself), not the rest of the plan's work on that table (the new
/// column added, a sync trigger made). `None`: [`must_precede`] decides.
fn late_view_edge(a: &LogicalOp, b: &LogicalOp, late: &Late) -> Option<bool> {
    use LogicalOp::*;
    let filled = |op: &LogicalOp, waits: &BTreeSet<(String, String)>| match op {
        Backfill { table, .. } => {
            op.backfilled().iter().any(|c| waits.contains(&(table.clone(), c.to_string())))
        }
        CopyAcross { link, .. } => {
            link.columns.iter().any(|(_, c)| waits.contains(&(link.to.clone(), c.clone())))
        }
        _ => false,
    };
    if let DropView { view } | CreateView { view } = b
        && let Some(waits) = late.get(&view.name)
        && filled(a, waits)
    {
        return Some(true);
    }
    // An enum recreated converts the columns using it: the view reading one is dropped first,
    // late or not (`b.table_name()` is the enum's, so the check below wouldn't see it).
    if let (DropView { view: old }, RecreateEnum { to, columns, .. }) = (a, b)
        && late.contains_key(&old.name)
    {
        return Some(view_uses_enum(old, &to.name, columns));
    }
    if let DropView { view: old } = a
        && late.contains_key(&old.name)
        && old.depends_on.iter().any(|d| d == b.table_name())
    {
        let reads = |table: &str, column: &str| crate::views::may_read_column_of(&old.sql, table, column);
        return match b {
            DropView { .. }
            | CreateView { .. }
            | ReplaceView { .. }
            | CreateIndex { .. }
            | DropIndex { .. } => None,
            // A column added isn't in the table yet: only a query naming it outright (one dropped
            // and added back) can read it, not a `*` or a NATURAL JOIN, which stand for the
            // columns the table had when the view was made (#85: that drop before the add, with
            // the create after the fill, made a loop).
            AddColumn { table, column } => Some(crate::views::names_column_of(&old.sql, table, &column.name)),
            DropColumn { table, column } => Some(reads(table, &column.name)),
            // Only a type change needs the view gone (Postgres); nullability or a default doesn't.
            AlterColumn { table, from, to } => {
                Some(from.ty != to.ty && (reads(table, &from.name) || reads(table, &to.name)))
            }
            RenameColumn { table, from, .. } => Some(reads(table, from)),
            Backfill { .. }
            | CopyAcross { .. }
            | CreateSync { .. }
            | DropSync { .. }
            | AddCheck { .. }
            | DropCheck { .. }
            | ReplaceCheck { .. }
            | AddUnique { .. }
            | DropUnique { .. }
            | AddForeignKey { .. }
            | DropForeignKey { .. }
            | VerifyFilled { .. }
            | VerifyEvaluates { .. } => Some(false),
            _ => None,
        };
    }
    None
}

/// Whether `view` uses an enum recreated (`name`): it may read one of the `columns` it
/// converts, or casts to the type (as a derived old-form query does): Postgres won't drop the
/// old type while a view casts to it.
fn view_uses_enum(view: &crate::schema::View, name: &str, columns: &[crate::logical::EnumColumn]) -> bool {
    crate::views::names_type(&view.sql, name)
        || columns.iter().any(|c| {
            view.depends_on.contains(&c.table)
                && crate::views::may_read_column_of(&view.sql, &c.table, &c.column)
        })
}

/// Whether a view replaced in place (`from` to `to`) must be replaced before `op`: `op` removes
/// a table, view or column the view reads now and won't once replaced. Postgres refuses to drop
/// what a view reads, and MySQL lets the drop through and fails every read of the view after.
fn view_replace_first(from: &crate::schema::View, to: &crate::schema::View, op: &LogicalOp) -> bool {
    match op {
        LogicalOp::DropTable { table } => {
            from.depends_on.contains(&table.name) && !to.depends_on.contains(&table.name)
        }
        LogicalOp::DropView { view } => {
            from.depends_on.contains(&view.name) && !to.depends_on.contains(&view.name)
        }
        LogicalOp::DropColumn { table, column } => {
            from.depends_on.contains(table)
                && crate::views::may_read_column_of(&from.sql, table, &column.name)
                && !(to.depends_on.contains(table)
                    && crate::views::may_read_column_of(&to.sql, table, &column.name))
        }
        _ => false,
    }
}

/// Whether `a` must run before `b`.
fn must_precede(a: &LogicalOp, b: &LogicalOp) -> bool {
    use LogicalOp::*;

    // A table-level `replaces` (see `table_replaces`): what an interrupted apply left is cleared
    // before the rename runs again, and where views name tables by name (MySQL), views reading
    // the old name are pointed back at it before a rollback swaps the table in (until then the
    // old name is the compatibility view, so they keep working).
    if let FinishSwap { started, .. } = a
        && matches!(b, RenameToView { from, .. } | RenameFromView { to: from, .. } if *from == started.old)
    {
        return true;
    }
    if let FinishSwap { started, .. } = b
        && matches!(a, RenameToView { from, .. } | RenameFromView { to: from, .. } if *from == started.old)
    {
        return false;
    }
    let reads_old = |op: &LogicalOp, old: &str| match op {
        ReplaceView { to: v, .. } | CreateView { view: v } => v.depends_on.iter().any(|d| d == old),
        _ => false,
    };
    if let RenameFromView { to: old, views_first: true, .. } = b
        && reads_old(a, old)
    {
        return true;
    }
    if let RenameFromView { to: old, views_first: true, .. } = a
        && reads_old(b, old)
    {
        return false;
    }
    // The compatibility view a rename makes is changed (columns added) after it.
    let on_view = |op: &LogicalOp, name: &str| matches!(op, DropView { view } | CreateView { view } | ReplaceView { to: view, .. } if view.name == name);
    if let RenameToView { from, .. } = a
        && on_view(b, from)
    {
        return true;
    }
    if let RenameToView { from, .. } = b
        && on_view(a, from)
    {
        return false;
    }
    // Otherwise they order as the table rename they make.
    let as_rename = |op: &LogicalOp| match op {
        RenameToView { from, to, .. } | RenameFromView { from, to, .. } => {
            Some(RenameTable { from: from.clone(), to: to.clone() })
        }
        _ => None,
    };
    match (as_rename(a), as_rename(b)) {
        (None, None) => {}
        (ra, rb) => return must_precede(ra.as_ref().unwrap_or(a), rb.as_ref().unwrap_or(b)),
    }

    // A virtual table reading a table (FTS5 external content) is created once the table has its
    // shape, and dropped before the table goes or changes shape; one replaced is dropped first.
    if let CreateVirtualTable { vt } = b {
        if let DropVirtualTable { vt: old } = a {
            return old.name == vt.name;
        }
        if let Some(content) = vt.content_table()
            && a.table_name() == content
            && !matches!(a, DropVirtualTable { .. } | CreateVirtualTable { .. })
        {
            return true;
        }
    }
    if let DropVirtualTable { vt } = a
        && let Some(content) = vt.content_table()
        && b.table_name() == content
        && matches!(b, DropTable { .. } | RenameTable { .. } | RenameColumn { .. } | DropColumn { .. })
    {
        return true;
    }

    // Enum types exist before columns use them and are dropped after the last use goes.
    if let CreateEnum { r#enum: e } = a
        && b.enums_used().contains(&e.name.as_str())
    {
        return true;
    }
    if let AddEnumValue { name, .. }
    | RecreateEnum { to: crate::schema::Enum { name, .. }, .. }
    | RenameEnumValue { name, .. } = a
        && b.enums_used().contains(&name.as_str())
    {
        return true;
    }
    // A transform (its check on every row, its sync trigger, its backfill) runs once the types it
    // names are in place (#83: `level::tier` checked before `CREATE TYPE tier`): created, given
    // the values it casts to, or recreated.
    if let CreateEnum { r#enum: crate::schema::Enum { name, .. } }
    | AddEnumValue { name, .. }
    | RecreateEnum { to: crate::schema::Enum { name, .. }, .. }
    | RenameEnumValue { name, .. } = a
        && transforms(b).iter().any(|e| crate::views::names_type(e, name))
    {
        return true;
    }
    // A value is renamed before the type changes further (values placed after the new name, a
    // recreation that starts from it).
    if let RenameEnumValue { name, .. } = a
        && matches!(b, AddEnumValue { name: n, .. } | RecreateEnum { to: crate::schema::Enum { name: n, .. }, .. } if n == name)
    {
        return true;
    }
    // Rows holding a renamed value are rewritten once the type has the new value, and before a
    // recreation drops the old one (see `enum_renames`).
    if let RewriteValues { r#enum, .. } = b
        && matches!(a, AddEnumValue { name, .. } | RenameEnumValue { name, .. } if name == r#enum)
    {
        return true;
    }
    if let (RewriteValues { r#enum, .. }, RecreateEnum { to, .. }) = (a, b)
        && to.name == *r#enum
    {
        return true;
    }
    if let DropEnum { r#enum: e } = b
        && a.enums_released().contains(&e.name.as_str())
    {
        return true;
    }
    // Values are inserted in order: each one may be placed after the previous.
    if let (AddEnumValue { name: n1, value, .. }, AddEnumValue { name: n2, after: Some(prev), .. }) = (a, b)
        && n1 == n2
        && value == prev
    {
        return true;
    }

    // A view replaced in place (see docs/design/view-switching.md) stops reading what it no
    // longer reads before that goes (contract, rollback), and reads what it newly reads once
    // that is in place and filled: after the backfill or copy of a column it reads, so a view
    // switched to a new column never reads it half filled.
    if let ReplaceView { from, to } = a
        && view_replace_first(from, to, b)
    {
        return true;
    }
    if let ReplaceView { from, to } = b {
        if view_replace_first(from, to, a) {
            return false;
        }
        let after = match a {
            ReplaceView { to: other, .. } => to.depends_on.contains(&other.name),
            Backfill { table, .. } => {
                to.depends_on.contains(table)
                    && a.backfilled().iter().any(|c| crate::views::may_read_column_of(&to.sql, table, c))
            }
            CopyAcross { link, .. } => {
                to.depends_on.contains(&link.to)
                    && link
                        .columns
                        .iter()
                        .any(|(_, c)| crate::views::may_read_column_of(&to.sql, &link.to, c))
            }
            // A column the new query doesn't read can go before or after: no order forced.
            DropColumn { table, column } => {
                to.depends_on.contains(table)
                    && crate::views::may_read_column_of(&to.sql, table, &column.name)
            }
            // Triggers and indexes never change what a view reads.
            DropView { .. } | CreateIndex { .. } | DropIndex { .. } | CreateSync { .. } | DropSync { .. } => {
                false
            }
            // Nor a column's nullability or default (views care about its type), nor a check.
            AlterColumn { from, to: col, .. } if from.ty == col.ty => false,
            VerifyFilled { .. } | VerifyEvaluates { .. } => false,
            _ => to.depends_on.iter().any(|d| d == a.table_name()),
        };
        if after {
            return true;
        }
    }

    // A view reading a column an enum recreation converts is dropped before it (Postgres can't
    // retype a column a view reads) and created after it, not by phase alone.
    if let (DropView { view }, RecreateEnum { to, columns, .. }) = (a, b)
        && view_uses_enum(view, &to.name, columns)
    {
        return true;
    }
    if let (RecreateEnum { to, columns, .. }, CreateView { view }) = (a, b)
        && view_uses_enum(view, &to.name, columns)
    {
        return true;
    }

    // A view is dropped before anything it reads changes (and before views it reads are
    // dropped), and created after everything it reads is in place.
    if let DropView { view } = a {
        let first = match b {
            DropView { view: other } => view.depends_on.contains(&other.name),
            CreateView { view: other } => other.name == view.name,
            // An index never changes what a view reads.
            CreateIndex { .. } | DropIndex { .. } => false,
            _ => view.depends_on.iter().any(|d| d == b.table_name()),
        };
        if first {
            return true;
        }
    }
    if let CreateView { view } = b {
        let after = match a {
            // Backfills change rows, not shape: the view can be back before they start; an index
            // never changes what a view reads.
            DropView { .. } | Backfill { .. } | CopyAcross { .. } | CreateIndex { .. } | DropIndex { .. } => {
                false
            }
            _ => view.depends_on.iter().any(|d| d == a.table_name()),
        };
        if after {
            return true;
        }
    }

    let same_table = a.table_name() == b.table_name();

    // Anything that references a table runs after that table is created or reshaped.
    let a_shapes_table = matches!(
        a,
        CreateTable { .. }
            | RebuildTable { .. }
            | RenameTable { .. }
            | RenameToView { .. }
            | RenameFromView { .. }
            | RenameColumn { .. }
            | AddColumn { .. }
            | AlterColumn { .. }
            | SetPrimaryKey { .. }
            | AddUnique { .. }
    );
    if a_shapes_table && referenced_tables(b).contains(&a.table_name()) {
        return true;
    }
    // A foreign key is added after an index its referenced columns need (Postgres: a unique one
    // on exactly them; MySQL: any one leading with them), not after every index on that table.
    if let CreateIndex { table, index, .. } = a
        && referenced_tables(b).contains(&table.as_str())
        && referenced_columns_of(b, table).iter().any(|cols| index_leads_with(index, cols))
    {
        return true;
    }

    // A table is dropped only after everything referencing it lets go.
    if let DropTable { table } = b
        && released_references(a).contains(&table.name.as_str())
    {
        return true;
    }

    // Constraint and key changes on a referenced table wait for referencing FKs to be dropped.
    if let DropForeignKey { fk, .. } = a
        && matches!(b, SetPrimaryKey { .. } | DropColumn { .. } | AlterColumn { .. } | DropUnique { .. })
        && fk.ref_table == b.table_name()
    {
        return true;
    }
    // An index is dropped after the keys it backs on its table (see `index_leads_with`).
    if let (DropForeignKey { fk, .. }, DropIndex { table, index, .. }) = (a, b)
        && fk.ref_table == *table
        && index_leads_with(index, &fk.ref_columns)
    {
        return true;
    }

    // A table move (see `table_moves`) works across two tables: its triggers write the other
    // table and its copy reads it.
    let shapes = |op: &LogicalOp, table: &str| {
        matches!(op, CreateTable { .. } | RebuildTable { .. } | AddColumn { .. } | RenameColumn { .. })
            && op.table_name() == table
    };
    if let CreateSync { sync: crate::schema::SyncTrigger { link: Some(link), .. } } = b
        && shapes(a, &link.to)
    {
        return true;
    }
    if let CopyAcross { link, .. } = b {
        if shapes(a, &link.from) || shapes(a, &link.to) {
            return true;
        }
        if let CreateSync { sync } = a
            && (sync.table == link.from || sync.table == link.to)
        {
            return true;
        }
    }
    if let CopyAcross { link, .. } = a {
        match b {
            AlterColumn { table, to, .. }
                if *table == link.to && link.columns.iter().any(|(_, c)| *c == to.name) =>
            {
                return true;
            }
            DropColumn { table, .. } if *table == link.from => return true,
            // Not one that only relaxes NOT NULL (expand does that to a moved column): the copy
            // reads the values either way, and the new table it fills may wait for the change.
            AlterColumn { table, from, to }
                if *table == link.from
                    && (from.ty != to.ty || !to.nullable || from.default != to.default) =>
            {
                return true;
            }
            DropTable { table } if table.name == link.from => return true,
            // Only a rebuild that removes a moved column: one at expand that relaxes the
            // source's NOT NULL (SQLite) keeps it, and the copy reads the rebuilt table.
            RebuildTable { to: table, .. }
                if table.name == link.from
                    && link.columns.iter().any(|(c, _)| !table.columns.contains_key(c)) =>
            {
                return true;
            }
            _ => {}
        }
    }
    // A sync trigger comes out before columns or tables change anywhere: one read back from the
    // database cannot say which other table a cross-table trigger writes.
    if matches!(a, DropSync { .. })
        && matches!(b, DropColumn { .. } | AlterColumn { .. } | RenameColumn { .. } | DropTable { .. })
    {
        return true;
    }
    if matches!(a, DropSync { .. }) && matches!(b, RebuildTable { .. }) && !same_table {
        return true;
    }

    // A dropped table's foreign keys hold its parents' keys: it goes before a parent's primary
    // key changes (engines refuse to drop a key a foreign key uses).
    if let (DropTable { table: child }, SetPrimaryKey { table: parent, .. }) = (a, b)
        && references(child, parent)
    {
        return true;
    }

    if !same_table {
        return false;
    }

    match (a, b) {
        // A verification runs before anything else on its table (so a failure aborts before any
        // change), except renames, which it must see.
        (
            VerifyFilled { .. } | VerifyEvaluates { .. },
            RenameTable { .. } | RenameColumn { .. } | VerifyFilled { .. } | VerifyEvaluates { .. },
        ) => false,
        (VerifyFilled { .. } | VerifyEvaluates { .. }, _) => true,
        (RenameTable { .. } | RenameColumn { .. }, VerifyFilled { .. } | VerifyEvaluates { .. }) => true,
        (_, VerifyFilled { .. } | VerifyEvaluates { .. }) => false,
        // Sync triggers go in once the columns exist (and before backfilling, so rows written
        // meanwhile are covered), and come out before columns they read change or go.
        (AddColumn { .. } | RebuildTable { .. } | CreateTable { .. }, CreateSync { .. }) => true,
        (CreateSync { .. }, Backfill { .. }) => true,
        // Enum value rewrites (see `enum_renames`): after the trigger translating the old value
        // is in place and the check admits the new value; before the check stops admitting the
        // old value. On SQLite the rebuild that changes the check copies the rewritten rows.
        // (A dropped trigger comes out after the rewrite by phase alone: an introspected one
        // can't say which column it served.)
        (CreateSync { sync }, RewriteValues { column, .. }) => {
            sync.rewrite.is_some() && sync.column == *column
        }
        // Rolling back, rows move to the old value, which the rename's trigger would turn back
        // into the new one: the table's triggers come out first. (At off it has none left.)
        (DropSync { sync }, RewriteValues { table, back: true, .. }) => sync.table == *table,
        (ReplaceCheck { widening: true, .. } | DropCheck { .. }, RewriteValues { .. }) => true,
        (RewriteValues { .. }, ReplaceCheck { widening: false, .. } | AddCheck { .. }) => true,
        (RewriteValues { column, values, .. }, RebuildTable { to, .. }) => {
            !rebuilt_admits(to, column, values)
        }
        (RebuildTable { to, .. }, RewriteValues { column, values, .. }) => rebuilt_admits(to, column, values),
        // Dropping a sync trigger precedes even a rebuild of its table (an exception to "a
        // rebuild comes first"): the trigger reads columns the rebuild may remove.
        (RebuildTable { .. }, DropSync { .. }) => false,
        (
            DropSync { .. },
            DropColumn { .. } | AlterColumn { .. } | RebuildTable { .. } | RenameColumn { .. },
        ) => true,
        // A backfill runs once its column exists, before the column is tightened and before
        // its source column is dropped.
        (AddColumn { .. } | RebuildTable { .. } | CreateTable { .. }, Backfill { .. }) => true,
        // A column group's backfill copies the old side first; a fill of one of its new columns
        // (`tighten`) only covers the rows it leaves NULL.
        (Backfill { table: t, group, .. }, Backfill { table, column, group: other, .. }) => {
            t == table && !group.is_empty() && other.is_empty() && group.iter().any(|(c, _)| c == column)
        }
        (Backfill { .. }, AlterColumn { to, .. }) => a.backfilled().contains(&to.name.as_str()),
        (Backfill { .. }, DropColumn { .. }) => true,
        // A generated column replaced (see `diff::replaced_columns`) is dropped before it is
        // added again; one is added once the columns its expression reads are in final shape,
        // and dropped before they change or go.
        (DropColumn { column: old, .. }, AddColumn { column: new, .. }) if old.name == new.name => true,
        (AddColumn { column: c, .. } | AlterColumn { to: c, .. }, AddColumn { column: g, .. })
            if generated_reads(g, &c.name) =>
        {
            true
        }
        (DropColumn { column: g, .. }, DropColumn { column: c, .. } | AlterColumn { to: c, .. })
            if generated_reads(g, &c.name) =>
        {
            true
        }
        // A generated column that blocks a rename is dropped first (see
        // RecreateChecksAroundRenames).
        (DropColumn { column: g, .. }, RenameColumn { from, to, .. })
            if generated_reads(g, from) || generated_reads(g, to) =>
        {
            true
        }
        (RenameColumn { from, to, .. }, DropColumn { column: g, .. })
            if generated_reads(g, from) || generated_reads(g, to) =>
        {
            false
        }
        // A check that blocks a rename is dropped first (see RecreateChecksAroundRenames).
        (DropCheck { .. }, RenameColumn { .. }) => true,
        (RenameColumn { .. }, DropCheck { .. }) => false,
        // Likewise an index whose expressions read the column (under either name). Only that
        // column: an index on the same table that doesn't read it waits like anything else, or a
        // foreign key dropped before the index but after the rename closes a loop.
        (DropIndex { index, .. }, RenameColumn { from, to, .. }) if index_reads(index, from, to) => true,
        (RenameColumn { from, to, .. }, DropIndex { index, .. }) if index_reads(index, from, to) => false,
        // Indexes, unique constraints and named foreign keys are dropped by name: a rename need
        // not come first (and one on a generated column dropped before a rename can't wait for
        // it). An unnamed foreign key is named after its columns, as renamed.
        (RenameColumn { .. }, DropIndex { .. } | DropUnique { .. }) => false,
        (RenameColumn { .. }, DropForeignKey { fk, .. }) if fk.name.is_some() => false,
        // Renames come first: everything else already uses the new names. A table rename
        // precedes column renames on it; column renames are independent of each other.
        (RenameTable { .. }, _) => true,
        (RenameColumn { .. }, RenameTable { .. } | RenameColumn { .. }) => false,
        (RenameColumn { .. }, _) => true,
        // A rebuild's `from` side already uses the new names, so it runs after the renames.
        (RebuildTable { .. }, RenameTable { .. } | RenameColumn { .. }) => false,
        // A table exists before anything else touches it, and is dropped after.
        (CreateTable { .. } | RebuildTable { .. }, _) | (_, DropTable { .. }) => true,
        // Free up columns before changing or removing them.
        (
            DropIndex { .. } | DropForeignKey { .. } | DropCheck { .. } | DropUnique { .. },
            DropColumn { .. } | AlterColumn { .. } | SetPrimaryKey { .. },
        ) => true,
        // A foreign key may rely on an index of its table over its columns (MySQL refuses to drop
        // that index while the key exists): drop the key first.
        (DropForeignKey { .. }, DropIndex { .. } | DropUnique { .. }) => true,
        // ...and adds it back once the index is gone (the engine makes its own).
        (DropIndex { table: a, .. }, AddForeignKey { table: b, .. }) => a == b,
        // Replacing a unique constraint with the same name.
        (DropUnique { unique: old, .. }, AddUnique { unique: new, .. }) => old.name == new.name,
        (AddColumn { .. } | AlterColumn { .. }, AddUnique { .. }) => true,
        // Replacing a check with the same name.
        (DropCheck { check: old, .. }, AddCheck { check: new, .. }) => old.name == new.name,
        // New checks need their columns in final shape.
        (AddColumn { .. } | AlterColumn { .. }, AddCheck { .. } | ReplaceCheck { .. }) => true,
        // Replacing an index with the same name.
        (DropIndex { index: old, .. }, CreateIndex { index: new, .. }) => old.name == new.name,
        // A column leaving the primary key changes once it has left: engines refuse NULLs in a
        // key column, and MySQL a TEXT one.
        (SetPrimaryKey { table: a, from: Some(old), to: new, .. }, AlterColumn { table: b, to: col, .. })
            if a == b && leaves_key(old, new.as_ref(), &col.name) =>
        {
            true
        }
        (AlterColumn { table: b, to: col, .. }, SetPrimaryKey { table: a, from: Some(old), to: new, .. })
            if a == b && leaves_key(old, new.as_ref(), &col.name) =>
        {
            false
        }
        // A generated column is never part of a key: re-adding one (replaced around a change of
        // a column it reads, which may wait for the key) doesn't hold the key back.
        (AddColumn { column, .. }, SetPrimaryKey { .. }) if column.is_generated() => false,
        // New indexes and keys need their columns in final shape.
        (
            AddColumn { .. } | AlterColumn { .. },
            CreateIndex { .. } | AddForeignKey { .. } | SetPrimaryKey { .. },
        ) => true,
        // (Not a generated column, which is never part of a key: dropping one, to replace it
        // around a change of a column it reads, can't wait for the key.)
        (SetPrimaryKey { .. }, DropColumn { column, .. }) => !column.is_generated(),
        (SetPrimaryKey { .. }, AddForeignKey { .. }) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialect::Capabilities;
    use crate::lifecycle::BackfillSource;
    use crate::schema::{Column, Enum, View};
    use crate::sql::SqlWriter;
    use crate::types::LogicalType;
    use crate::version::Version;

    /// Standard SQL, everything in place.
    struct Plain;

    impl SqlWriter for Plain {
        fn render_type(&self, ty: &LogicalType) -> String {
            ty.to_string()
        }
    }

    impl Dialect for Plain {
        fn name(&self) -> &'static str {
            "plain"
        }
        fn version(&self) -> Version {
            Version::new(1, 0, 0)
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                transactional_ddl: true,
                concurrent_index: false,
                native_enums: true,
                rename_rewrites_checks: true,
                rename_constraint: true,
                validate_constraints_separately: false,
                roles: false,
                grants_follow_objects: true,
                locks_up_front: false,
            }
        }
        fn parse_native_type(&self, native: &str) -> LogicalType {
            LogicalType::Native(native.into())
        }
        fn supports_in_place(&self, _: &LogicalOp, _: &Schema) -> bool {
            true
        }
    }

    /// The headlines of `ops` once ordered, against `desired`.
    fn ordered(ops: Vec<LogicalOp>, desired: &Schema) -> Vec<String> {
        let current = Schema::default();
        let ctx = OptContext { current: &current, desired, dialect: &Plain };
        let plan = DependencyOrder.apply(LogicalPlan::from_ops(ops), &ctx).unwrap();
        plan.ops().map(LogicalOp::headline).collect()
    }

    fn at(order: &[String], headline: &str) -> usize {
        order.iter().position(|h| h == headline).unwrap_or_else(|| panic!("{headline} not in {order:#?}"))
    }

    fn view(name: &str, sql: &str, reads: &[&str]) -> View {
        View::new(name, sql, reads.iter().map(|r| r.to_string()).collect())
    }

    fn backfill(table: &str, column: &str, source: BackfillSource) -> LogicalOp {
        LogicalOp::Backfill {
            table: table.into(),
            column: column.into(),
            source,
            key: Vec::new(),
            batch_size: 1000,
            group: Vec::new(),
        }
    }

    /// #80: a view created on an unchanged view goes after the view under that one is replaced
    /// (and so after the table rename that replacement follows).
    #[test]
    fn views_follow_their_whole_chain() {
        let mut desired = Schema::default();
        for v in [
            view("vz", "SELECT id FROM t2", &["t2"]),
            view("vm", "SELECT id FROM vz", &["vz"]),
            view("va", "SELECT id FROM vm", &["vm"]),
        ] {
            desired.views.insert(v.name.clone(), v);
        }
        let ops = vec![
            LogicalOp::RenameTable { from: "t1".into(), to: "t2".into() },
            LogicalOp::CreateView { view: desired.views["va"].clone() },
            LogicalOp::ReplaceView {
                from: view("vz", "SELECT id FROM t1", &["t1"]),
                to: desired.views["vz"].clone(),
            },
        ];
        let order = ordered(ops, &desired);
        assert!(at(&order, "replace view vz") < at(&order, "create view va"), "{order:#?}");
        assert!(at(&order, "rename table t1 -> t2") < at(&order, "create view va"), "{order:#?}");
    }

    /// #83: a transform's check, sync trigger and backfill go after the type it casts to is
    /// created, or given the value it casts to.
    #[test]
    fn transforms_follow_the_types_they_name() {
        let cast = "(CASE WHEN level > 5 THEN 'high' ELSE 'low' END)::tier";
        let sync = SyncTrigger {
            column: "tier".into(),
            source: Some(BackfillSource::Sql(cast.into())),
            ..SyncTrigger::named("_ruin_sync_t_tier_0", "t")
        };
        let ops = vec![
            LogicalOp::VerifyEvaluates {
                table: "t".into(),
                column: "tier".into(),
                expr: cast.into(),
                distinct: Vec::new(),
            },
            LogicalOp::CreateSync { sync },
            backfill("t", "tier", BackfillSource::Sql(cast.into())),
            LogicalOp::CreateEnum { r#enum: Enum::new("tier", vec!["low".into(), "high".into()]) },
        ];
        let order = ordered(ops, &Schema::default());
        let created = at(&order, "create enum tier");
        for h in &order {
            if h.starts_with("verify") || h.starts_with("create sync") || h.starts_with("backfill") {
                assert!(created < at(&order, h), "{h} before the type: {order:#?}");
            }
        }

        let ops = vec![
            backfill("t", "rank", BackfillSource::Sql("'top'::tier".into())),
            LogicalOp::AddEnumValue { name: "tier".into(), value: "top".into(), after: None, before: None },
        ];
        let order = ordered(ops, &Schema::default());
        assert!(order[0].contains("tier") && !order[0].starts_with("backfill"), "{order:#?}");
    }

    /// #85: a NATURAL JOIN view recreated around a column's fill doesn't have to go before the
    /// column is added (its join stands for the columns there when it was made); with that loop
    /// gone, it and the other views reading the column are switched after the backfill.
    #[test]
    fn natural_join_views_wait_for_fills() {
        let natural_old =
            view("v_nat", "SELECT u.id, o.total FROM users u NATURAL JOIN orders o", &["users", "orders"]);
        let natural_new = view(
            "v_nat",
            "SELECT u.id, u.email_address, o.total FROM users u NATURAL JOIN orders o",
            &["users", "orders"],
        );
        let plain_old =
            view("v_new", "SELECT id, CAST(email AS varchar(255)) AS email_address FROM users", &["users"]);
        let plain_new = view("v_new", "SELECT id, email_address FROM users", &["users"]);
        let ops = vec![
            LogicalOp::DropView { view: natural_old },
            LogicalOp::DropView { view: plain_old },
            LogicalOp::AddColumn {
                table: "users".into(),
                column: Column::new("email_address", LogicalType::Varchar { len: Some(255) }),
            },
            backfill("users", "email_address", BackfillSource::Column("email".into())),
            LogicalOp::CreateView { view: natural_new },
            LogicalOp::CreateView { view: plain_new },
        ];
        let order = ordered(ops, &Schema::default());
        let filled = at(&order, "backfill users.email_address");
        for h in ["drop view v_nat", "create view v_nat", "drop view v_new", "create view v_new"] {
            assert!(filled < at(&order, h), "{h} before the backfill: {order:#?}");
        }
    }

    /// Only steps on a loop are on a cycle, not those waiting behind it (#85 review).
    #[test]
    fn cycles_hold_only_their_own_steps() {
        // 0 <-> 1 is a loop; 2 waits for 1; 3 is placed.
        let before: Vec<BTreeSet<usize>> = vec![[1].into(), [0, 3].into(), [1].into(), BTreeSet::new()];
        assert_eq!(cycles(&before, &[3]), [0, 1].into());
        // Two loops, one behind the other: 4 <-> 5 waits for 0.
        let mut before = before;
        before.push([0, 5].into());
        before.push([4].into());
        assert_eq!(cycles(&before, &[3]), [0, 1, 4, 5].into());
        assert!(cycles(&before[..4], &[0, 1, 2, 3]).is_empty());
    }
}
