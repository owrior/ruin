//! ruin's own bookkeeping, stored in the target database's `_ruin_meta` key/value table.
//!
//! **Expression tracking.** Engines rewrite expressions when storing them: Postgres turns
//! `'a' || 'b'` into `('a'::text || 'b'::text)`. Rather than teach ruin every engine's rewrite
//! rules (or spin up a shadow database), apply records each default twice: the *source* written
//! in HCL and the *rendered* form the engine reported back. When the live schema is read, a
//! default still matching its recorded rendering is replaced by its source, so desired and
//! current compare source to source. A default that no longer matches was changed outside ruin
//! and is left as-is, so it shows up as drift.
//!
//! Always read the database through [`current_state`] and apply plans through [`apply`] so this
//! stays consistent.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::dialect::{Database, Dialect};
use crate::error::{Error, Result};
use crate::lifecycle::Stages;
use crate::physical::ExecReport;
use crate::planner::Plan;
use crate::schema::Schema;
use crate::types::LogicalType;

pub const META_TABLE: &str = "_ruin_meta";

/// Portable DDL for the metadata table (SQLite, Postgres and MySQL all accept it).
pub const META_DDL: &str =
    "CREATE TABLE IF NOT EXISTS _ruin_meta (key VARCHAR(255) PRIMARY KEY, value TEXT NOT NULL)";

const EXPRESSIONS_KEY: &str = "expressions";
/// One-shot enum value renames an apply has started (see [`apply`]).
const VALUE_RENAMES_KEY: &str = "value_renames";
pub(crate) const FEATURES_KEY: &str = "features";

/// Expressions as written in HCL: column defaults and generation expressions keyed by
/// `table.column`, checks keyed by `table.check_name`, view queries keyed by view name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpressionSources {
    #[serde(default)]
    pub defaults: BTreeMap<String, String>,
    #[serde(default)]
    pub checks: BTreeMap<String, String>,
    /// Keyed by view name.
    #[serde(default)]
    pub views: BTreeMap<String, String>,
    /// Enum type of each enum column, keyed `table.column`: on engines without enum types the
    /// column is text plus a check, and this is how `dump` names the enum again.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub enum_columns: BTreeMap<String, String>,
    /// Expression keys and predicate of each index that has them (`Index::expressions`),
    /// keyed `table.index`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub indexes: BTreeMap<String, Vec<String>>,
    /// Generation expressions of generated columns, keyed `table.column`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub generated: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recorded {
    pub source: String,
    pub rendered: String,
}

/// Keyed like [`ExpressionSources`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpressionMeta {
    #[serde(default)]
    pub defaults: BTreeMap<String, Recorded>,
    #[serde(default)]
    pub checks: BTreeMap<String, Recorded>,
    #[serde(default)]
    pub views: BTreeMap<String, Recorded>,
    /// As in [`ExpressionSources`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub enum_columns: BTreeMap<String, String>,
    /// Index expressions as written and as rendered, keyed `table.index`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub indexes: BTreeMap<String, RecordedList>,
    /// Generation expressions as written and as rendered, keyed `table.column`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub generated: BTreeMap<String, Recorded>,
}

/// Like [`Recorded`], for an index's list of expressions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedList {
    pub source: Vec<String>,
    pub rendered: Vec<String>,
}

fn key(table: &str, item: &str) -> String {
    format!("{table}.{item}")
}

/// Every default and check expression in `schema`, as written.
pub fn expression_sources(schema: &Schema) -> ExpressionSources {
    let mut sources = ExpressionSources::default();
    for t in schema.tables.values() {
        for c in t.columns.values() {
            if let Some(d) = &c.default {
                sources.defaults.insert(key(&t.name, &c.name), d.clone());
            }
            if let LogicalType::Enum { name } = &c.ty {
                sources.enum_columns.insert(key(&t.name, &c.name), name.clone());
            }
            if let Some(g) = &c.generated {
                sources.generated.insert(key(&t.name, &c.name), g.expr.clone());
            }
        }
        for check in t.checks.values() {
            sources.checks.insert(key(&t.name, &check.name), check.expr.clone());
        }
        for index in t.indexes.values().filter(|i| i.has_expressions()) {
            sources.indexes.insert(key(&t.name, &index.name), index.expressions());
        }
    }
    for v in schema.views.values() {
        sources.views.insert(v.name.clone(), v.sql.clone());
    }
    sources
}

/// Replaces rendered expressions that still match their recording with the recorded source.
pub fn reconcile(schema: &mut Schema, meta: &ExpressionMeta) {
    let restore = |recorded: Option<&Recorded>, live: &mut String| {
        if let Some(rec) = recorded
            && *live == rec.rendered
        {
            *live = rec.source.clone();
        }
    };
    for table in schema.tables.values_mut() {
        for col in table.columns.values_mut() {
            if let Some(default) = &mut col.default {
                let recorded = meta.defaults.get(&key(&table.name, &col.name));
                // Engines do not rewrite a plain string literal into a different plain string
                // literal: if they disagree, the stored value is not the one written (as with
                // backslashes MySQL once read as escapes), and that must show.
                let corrupted = recorded.is_some_and(|rec| {
                    plain_string(&rec.source) && plain_string(&rec.rendered) && rec.source != rec.rendered
                });
                if !corrupted {
                    restore(recorded, default);
                }
            }
            if let Some(generated) = &mut col.generated {
                restore(meta.generated.get(&key(&table.name, &col.name)), &mut generated.expr);
            }
        }
        for check in table.checks.values_mut() {
            restore(meta.checks.get(&key(&table.name, &check.name)), &mut check.expr);
        }
        for index in table.indexes.values_mut() {
            if let Some(rec) = meta.indexes.get(&key(&table.name, &index.name))
                && index.expressions() == rec.rendered
            {
                index.set_expressions(&rec.source);
            }
        }
    }
    for view in schema.views.values_mut() {
        restore(meta.views.get(&view.name), &mut view.sql);
    }
}

/// `'...'` with quotes doubled inside, and nothing else.
fn plain_string(expr: &str) -> bool {
    expr.strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .is_some_and(|inner| !inner.replace("''", "").contains('\''))
}

/// Pairs each source with how the engine rendered it in `introspected` (the raw, unreconciled
/// schema read right after applying).
pub fn record(sources: &ExpressionSources, introspected: &Schema) -> ExpressionMeta {
    let mut meta = ExpressionMeta::default();
    let pair =
        |source: &String, rendered: &String| Recorded { source: source.clone(), rendered: rendered.clone() };
    for table in introspected.tables.values() {
        for col in table.columns.values() {
            let k = key(&table.name, &col.name);
            if let Some(name) = sources.enum_columns.get(&k) {
                meta.enum_columns.insert(k.clone(), name.clone());
            }
            if let (Some(source), Some(generated)) = (sources.generated.get(&k), &col.generated) {
                meta.generated.insert(k.clone(), pair(source, &generated.expr));
            }
            if let (Some(source), Some(rendered)) = (sources.defaults.get(&k), &col.default) {
                meta.defaults.insert(k, pair(source, rendered));
            }
        }
        for check in table.checks.values() {
            let k = key(&table.name, &check.name);
            if let Some(source) = sources.checks.get(&k) {
                meta.checks.insert(k, pair(source, &check.expr));
            }
        }
        for index in table.indexes.values() {
            let k = key(&table.name, &index.name);
            let rendered = index.expressions();
            if let Some(source) = sources.indexes.get(&k)
                && source.len() == rendered.len()
            {
                meta.indexes.insert(k, RecordedList { source: source.clone(), rendered });
            }
        }
    }
    for view in introspected.views.values() {
        if let Some(source) = sources.views.get(&view.name) {
            meta.views.insert(view.name.clone(), pair(source, &view.sql));
        }
    }
    meta
}

pub fn read_expression_meta(db: &mut dyn Database) -> Result<ExpressionMeta> {
    match db.read_meta(EXPRESSIONS_KEY)? {
        None => Ok(ExpressionMeta::default()),
        Some(json) => serde_json::from_str(&json)
            .map_err(|e| Error::Database(format!("corrupt {META_TABLE}.{EXPRESSIONS_KEY}: {e}"))),
    }
}

/// The lifecycle stage each feature has reached in this database (absent means `off`).
pub fn read_feature_stages(db: &mut dyn Database) -> Result<Stages> {
    match db.read_meta(FEATURES_KEY)? {
        None => Ok(Stages::new()),
        Some(json) => serde_json::from_str(&json)
            .map_err(|e| Error::Database(format!("corrupt {META_TABLE}.{FEATURES_KEY}: {e}"))),
    }
}

fn read_value_renames(db: &mut dyn Database) -> Result<Vec<crate::schema::StartedValueRename>> {
    match db.read_meta(VALUE_RENAMES_KEY)? {
        None => Ok(Vec::new()),
        Some(json) => serde_json::from_str(&json)
            .map_err(|e| Error::Database(format!("corrupt {META_TABLE}.{VALUE_RENAMES_KEY}: {e}"))),
    }
}

/// The one-shot enum value renames `plan` runs.
fn value_renames(plan: &Plan) -> Vec<crate::schema::StartedValueRename> {
    use crate::logical::LogicalOp;
    plan.logical
        .nodes
        .iter()
        .flat_map(|node| match &node.op {
            LogicalOp::RewriteValues { table, column, values, feature: None, .. } => values
                .iter()
                .map(|(from, to)| crate::schema::StartedValueRename {
                    table: table.clone(),
                    column: column.clone(),
                    from: from.clone(),
                    to: to.clone(),
                })
                .collect(),
            _ => Vec::new(),
        })
        .collect()
}

/// The live schema as ruin compares it: introspected, then reconciled with recorded expressions.
pub fn current_state(db: &mut dyn Database) -> Result<Schema> {
    let mut schema = db.introspect()?;
    let mut meta = read_expression_meta(db)?;
    for rec in meta.views.values_mut() {
        rec.rendered = db.normalize_recorded_view(&rec.rendered)?;
    }
    reconcile(&mut schema, &meta);
    schema.step_records = crate::steps::read_records(db)?;
    schema.feature_records = crate::features::read(db)?;
    schema.value_renames_started = read_value_renames(db)?;
    schema.table_replaces_started = crate::table_replaces::read_started(db)?;
    schema.table_copies = crate::table_copy::read_states(db)?;
    crate::roles::read(db, &mut schema)?;
    Ok(schema)
}

/// [`current_state`], plus the rows `desired`'s data blocks manage (see [`crate::data`]): what
/// planning `desired` needs.
pub fn current_state_for(db: &mut dyn Database, desired: &Schema) -> Result<Schema> {
    let mut schema = current_state(db)?;
    let reads = crate::data::reads(&schema, desired)?;
    schema.rows = crate::data::read(db, &reads)?;
    // What a rebuild copies, and the tables whose key column it widens, for plan output.
    let mut sized: Vec<String> = Vec::new();
    for r in &desired.table_rebuilds {
        sized.extend([r.table.clone(), r.retired()]);
        sized.extend(
            desired
                .tables
                .values()
                .filter(|t| t.foreign_keys.iter().any(|fk| fk.ref_table == r.table))
                .map(|t| t.name.clone()),
        );
    }
    if !sized.is_empty() {
        schema.table_sizes = db.table_sizes(&sized)?;
    }
    Ok(schema)
}

/// The live schema as `ruin dump` writes it: [`current_state`], with enums put back together
/// on engines that store them as text plus a generated check, so the dump is portable, and an
/// `ignore` rule for every object ruin cannot model (those objects and what depends on them are
/// in `unmanaged`, not in the tables).
pub fn dump_state(db: &mut dyn Database) -> Result<Schema> {
    Ok(dump_state_with_notes(db)?.0)
}

/// [`dump_state`], with what the dump changes from the database to say to the user.
pub fn dump_state_with_notes(db: &mut dyn Database) -> Result<(Schema, Vec<String>)> {
    let mut schema = current_state(db)?;
    // A rebuild's shadow and old table are ruin's (see `table_copy`), not the schema's.
    schema.tables.retain(|name, _| !crate::table_copy::is_reserved_table(name));
    let meta = read_expression_meta(db)?;
    restore_enums(&mut schema, &meta, db.dialect());
    // The roles this database manages, with their privileges; the server's others are not its.
    schema.roles.retain(|_, r| r.managed);
    let roles = std::mem::take(&mut schema.roles);
    schema.grants.retain(|g| roles.contains_key(&g.role));
    schema.roles =
        roles.into_iter().map(|(name, r)| (name, crate::schema::Role::new(r.name, r.login))).collect();
    // A check the engine hasn't validated (which ruin never leaves behind) is dumped as declared:
    // the first apply then validates it, or fails on the rows that break it. Said in `notes`.
    let mut notes = Vec::new();
    for table in schema.tables.values_mut() {
        for check in table.checks.values_mut() {
            if let Some(expr) = check.expr.strip_suffix(crate::checks::NOT_VALID) {
                notes.push(format!(
                    "check {}.{} is NOT VALID in the database (rows written before it was added aren't checked); \
                     it is declared, so the first apply validates it, and fails if rows break it. Drop it from the \
                     schema files to have it dropped instead",
                    table.name, check.name
                ));
                check.expr = expr.to_string();
            }
        }
    }
    // What ruin can't model goes into the dump's `ignore` block, and out of the schema along with
    // what depends on it, so the dump plans clean against the database it came from.
    let rules = crate::ignore::Ignore::for_refused(&schema.unmanaged);
    let uncovered = crate::ignore::isolate(&mut schema, &rules);
    debug_assert!(uncovered.is_empty(), "rules cover every refusal");
    schema.ignore = rules;
    Ok((schema, notes))
}

/// Turns each column enforced by a generated enum check (see `planner::enum_check_name`) back
/// into an enum column, and drops the check, which planning generates again. The enum is named
/// as recorded in `_ruin_meta`, else `<table>_<column>`. A check that is not exactly what ruin
/// would generate, or columns of one enum that disagree on its values, are left as they are.
pub fn restore_enums(schema: &mut Schema, meta: &ExpressionMeta, dialect: &dyn Dialect) {
    use crate::planner::enum_check_expr;

    if dialect.capabilities().native_enums {
        return;
    }
    // (table, column, check name, enum name, values)
    let mut found: Vec<(String, String, String, String, Vec<String>)> = Vec::new();
    for table in schema.tables.values() {
        for col in table.columns.values() {
            let Some(check) =
                crate::planner::existing_enum_check(table, &col.name).and_then(|n| table.checks.get(&n))
            else {
                continue;
            };
            let backslash_escapes = dialect.quote_literal("\\").len() > 3;
            let Some(values) = enum_values(&check.expr, backslash_escapes) else { continue };
            let generated = enum_check_expr(dialect, &col.name, &values);
            if values.is_empty()
                || dialect.normalize_check(&generated) != dialect.normalize_check(&check.expr)
            {
                continue;
            }
            let k = key(&table.name, &col.name);
            let name =
                meta.enum_columns.get(&k).cloned().unwrap_or_else(|| format!("{}_{}", table.name, col.name));
            let ty = LogicalType::Enum { name: name.clone() };
            if !dialect.types_equivalent(&col.ty, &ty) {
                continue;
            }
            found.push((table.name.clone(), col.name.clone(), check.name.clone(), name, values));
        }
    }
    let mut enums: BTreeMap<String, Option<Vec<String>>> = BTreeMap::new();
    for (_, _, _, name, values) in &found {
        let entry = enums.entry(name.clone()).or_insert_with(|| Some(values.clone()));
        if entry.as_ref() != Some(values) {
            *entry = None;
        }
    }
    for (table, column, check, name, _) in found {
        let Some(Some(values)) = enums.get(&name) else { continue };
        if schema.tables.contains_key(&name) || schema.views.contains_key(&name) {
            continue;
        }
        let t = schema.tables.get_mut(&table).expect("found above");
        t.checks.remove(&check);
        t.columns.get_mut(&column).expect("found above").ty = LogicalType::Enum { name: name.clone() };
        schema.enums.insert(name.clone(), crate::schema::Enum::new(name, values.clone()));
    }
}

/// The values of `column IN ('a', 'b')` (any wrapping parentheses), or `None` for anything else.
pub(crate) fn enum_values(expr: &str, backslash_escapes: bool) -> Option<Vec<String>> {
    let s = crate::sql::strip_wrapping_parens(expr.trim());
    let lower = s.to_ascii_lowercase();
    let at = lower.find(" in ")?;
    let list = s[at + 4..].trim().strip_prefix('(')?.strip_suffix(')')?;
    let mut values = Vec::new();
    let mut chars = list.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        if chars.next()? != '\'' {
            return None;
        }
        let mut value = String::new();
        loop {
            match chars.next()? {
                '\'' if chars.peek() == Some(&'\'') => {
                    chars.next();
                    value.push('\'');
                }
                '\'' => break,
                '\\' if backslash_escapes => value.push(chars.next()?),
                c => value.push(c),
            }
        }
        values.push(value);
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        match chars.next() {
            None => return Some(values),
            Some(',') => {}
            Some(_) => return None,
        }
    }
}

/// Executes a plan, then records how the engine rendered the plan's expressions, runs its data
/// steps (each recorded as it completes), and records the lifecycle stages it moved to, together
/// with the feature values apps read (`_ruin_features`, see [`crate::features`]; flags turning
/// off and lifecycle features moving back are written first, before the DDL).
///
/// The record is written after the DDL commits. If writing it fails, the schema change has still
/// happened; the next plan may show cosmetic default changes, and applying them re-records. A
/// failing data step leaves the stages unrecorded, so the next apply makes the same move again
/// (re-running its backfills, which only fill what is still missing) and resumes the step.
///
/// All of it under the apply lock (see [`Database::lock_apply`]), so two applies never
/// interleave, and only once the database is checked to be still as the plan was made from
/// (`Error::StalePlan` otherwise): another apply may have run between planning and taking the
/// lock, where the lock is not held from before planning (SQLite), or for plans made elsewhere.
pub fn apply(db: &mut dyn Database, plan: &Plan) -> Result<ExecReport> {
    // Where the lock holds the application's writes (SQLite), data steps after the schema
    // changes run once it is released, unit by unit as always, letting writes in between and
    // keeping what they finished through a crash.
    let whole = db.dialect().apply_lock().is_none_or(|l| l.whole_apply);
    db.lock_apply()?;
    let mut result = verify_unchanged(db, plan).and_then(|()| apply_schema(db, plan, whole));
    if whole {
        result = result.and_then(|report| apply_steps(db, plan, report));
    }
    let unlocked = db.unlock_apply();
    let mut report = result?;
    unlocked?;
    if !whole {
        report = apply_steps(db, plan, report)?;
    }
    Ok(report)
}

/// Adds a data step's outcome to `report`, its retries included.
fn add_step(report: &mut ExecReport, outcome: crate::steps::StepOutcome) {
    report.lock_retries += outcome.retried.lock_timeouts;
    report.deadlock_retries += outcome.retried.deadlocks;
    report.steps.push(outcome);
}

/// Fails if the database is not the one `plan` was made from (see [`Plan::verify_against`]).
fn verify_unchanged(db: &mut dyn Database, plan: &Plan) -> Result<()> {
    let mut current = current_state(db)?;
    current.rows = crate::data::read(db, &plan.data_reads)?;
    plan.verify_against(&current)
}

/// The schema changes, with the data steps that run ahead of them, and what records them. Where
/// the apply lock isn't held for the whole apply (`whole`: SQLite, whose lock holds the
/// application's writes, and whose `foreign_keys` is off while it is held, as table rebuilds
/// need), it is released around each such step, so the step runs as any data step does: foreign
/// keys enforced, their `ON DELETE` actions firing. The parts before it have committed (each
/// checked for foreign key violations), as they do on every engine.
fn apply_schema(db: &mut dyn Database, plan: &Plan, whole: bool) -> Result<ExecReport> {
    use crate::logical::LogicalOp;
    // The plan's statements, cut where a data step runs ahead of the schema changes (see
    // `steps`): each part is executed, then the step that follows it.
    let mut parts: Vec<(crate::physical::PhysicalPlan, Option<&LogicalOp>)> = Vec::new();
    let mut part =
        crate::physical::PhysicalPlan { dialect: plan.physical.dialect.clone(), steps: Vec::new() };
    let mut last_node = None;
    for step in &plan.physical.steps {
        let op = plan.logical.nodes.get(step.node).map(|n| &n.op);
        if let Some(op @ LogicalOp::RunStep { before_ddl: true, .. }) = op {
            if last_node != Some(step.node) {
                let done = std::mem::replace(
                    &mut part,
                    crate::physical::PhysicalPlan {
                        dialect: plan.physical.dialect.clone(),
                        steps: Vec::new(),
                    },
                );
                parts.push((done, Some(op)));
            }
        } else if !matches!(step.kind, crate::physical::StepKind::Data { .. }) {
            part.steps.push(step.clone());
        }
        last_node = Some(step.node);
    }
    parts.push((part, None));
    // Flags turning off and lifecycle features moving back are published first: apps stop using
    // what the DDL removes before it goes.
    let early: Vec<_> = plan.feature_changes.iter().filter(|c| c.before_ddl()).collect();
    if !early.is_empty() {
        // The stage record is rewritten as it is: the stages move only at the end.
        let stages = serde_json::to_string(&read_feature_stages(db)?).expect("stages serialize");
        crate::features::write(db, &early, &stages)?;
    }
    // Where DDL commits statement by statement, a one-shot enum rename stopped part-way leaves
    // the check admitting both values, which planning would otherwise refuse as a merge: the
    // renames are recorded first, so the next plan can finish them, and cleared once done.
    let renames =
        if db.dialect().capabilities().transactional_ddl { Vec::new() } else { value_renames(plan) };
    let started = !renames.is_empty() || !read_value_renames(db)?.is_empty();
    if !renames.is_empty() {
        let json = serde_json::to_string(&renames).expect("renames serialize");
        db.write_meta(VALUE_RENAMES_KEY, &json)?;
    }
    let mut report = ExecReport::default();
    // Steps run ahead of the schema changes so far: if a later part fails on the constraint a
    // step prepares, the step is reopened, so the next apply runs it again before it. A failure
    // anywhere else leaves it done: it did its job, and running it twice may not be harmless.
    let mut ran_early: Vec<&crate::steps::DataStep> = Vec::new();
    for (part, then) in &parts {
        // The schema changed while the lock was released around a step (see below).
        let mut changed_meanwhile: Option<String> = None;
        let result = (|| -> Result<()> {
            if !part.steps.is_empty() {
                let done = db.execute(part)?;
                report.rows += done.rows;
                report.batches += done.batches;
                report.lock_retries += done.lock_retries;
                report.deadlock_retries += done.deadlock_retries;
                report.steps.extend(done.steps);
            }
            if let Some(LogicalOp::RunStep { step, key, batch_size, .. }) = then {
                // While the lock is released, another apply can take it and change the schema
                // the rest of this plan was made for: checked again once it is retaken.
                let before = if whole { None } else { Some(schema_state(db)?) };
                if !whole {
                    db.unlock_apply()?;
                }
                let ran = crate::steps::run(db, step, key, *batch_size);
                if !whole {
                    db.lock_apply()?;
                }
                add_step(&mut report, ran?);
                if let Some(before) = before {
                    let after = schema_state(db)?;
                    if crate::planner::fingerprint(&after) != crate::planner::fingerprint(&before) {
                        changed_meanwhile = Some(format!(
                            "the schema changed while the apply lock was released for step {} (another \
                             apply?): {}. What ran before the step is applied; the rest was planned for the \
                             schema as it was, so it is not applied, and the step runs again next time. \
                             Re-plan against the database as it is now",
                            step.name,
                            schema_changes(&before, &after).join(", ")
                        ));
                    }
                }
            }
            Ok(())
        })();
        if let (Ok(()), Some(message), Some(LogicalOp::RunStep { step, .. })) =
            (&result, changed_meanwhile, then)
        {
            // Not through the filter below, which could match a constraint the message names to
            // an earlier step. The step that just ran is reopened: what it prepares did not go in,
            // so the next apply runs it again before it.
            let _ = crate::steps::reopen(db, &step.name);
            return Err(Error::Schema(message));
        }
        if let Err(e) = result {
            let message = e.to_string();
            // A step with a `verify` says itself whether its work still holds; otherwise the
            // error has to name the constraint it prepares.
            let reopen: Vec<&&crate::steps::DataStep> = ran_early
                .iter()
                .filter(|s| match &s.verify {
                    Some(v) => match db.query_scalar(&crate::steps::verify_query(v)) {
                        Ok(got) => got.as_deref() != Some("1"),
                        Err(_) => fails_on_prepared(&message, s, plan),
                    },
                    None => fails_on_prepared(&message, s, plan),
                })
                .collect();
            for step in reopen {
                // The original error is what matters; a reopen that fails too (the connection is
                // gone) leaves the step done, as without this.
                let _ = crate::steps::reopen(db, &step.name);
            }
            return Err(e);
        }
        if let Some(LogicalOp::RunStep { step, .. }) = then {
            ran_early.push(step);
        }
    }
    if started {
        db.write_meta(VALUE_RENAMES_KEY, "[]")?;
    }
    let introspected = db.introspect()?;
    let meta = record(&plan.expression_sources, &introspected);
    let json = serde_json::to_string(&meta).expect("meta serializes");
    db.write_meta(EXPRESSIONS_KEY, &json)?;
    crate::roles::record(db, &plan.logical)?;
    Ok(report)
}

/// The database as planning sees it, less what a data step changes as it runs (its record and
/// the rows of tables with data blocks, which [`current_state`] leaves out anyway): what the rest
/// of a plan was made for.
fn schema_state(db: &mut dyn Database) -> Result<Schema> {
    let mut schema = current_state(db)?;
    schema.step_records.clear();
    schema.rows.clear();
    Ok(schema)
}

/// What differs between two states, as paths to the objects that differ, at most three levels
/// down (`tables.users.indexes.users_email_idx added`, `tables.users changed`).
fn schema_changes(before: &Schema, after: &Schema) -> Vec<String> {
    fn walk(
        path: &str,
        a: Option<&serde_json::Value>,
        b: Option<&serde_json::Value>,
        depth: usize,
        out: &mut Vec<String>,
    ) {
        use serde_json::Value;
        match (a, b) {
            (None, Some(_)) => out.push(format!("{path} added")),
            (Some(_), None) => out.push(format!("{path} removed")),
            (Some(Value::Object(a)), Some(Value::Object(b))) if depth > 0 => {
                let keys: std::collections::BTreeSet<&String> = a.keys().chain(b.keys()).collect();
                for k in keys {
                    let (x, y) = (a.get(k), b.get(k));
                    if x != y {
                        let p = if path.is_empty() { k.clone() } else { format!("{path}.{k}") };
                        walk(&p, x, y, depth - 1, out);
                    }
                }
            }
            (Some(x), Some(y)) if x != y => out.push(format!("{path} changed")),
            _ => {}
        }
    }
    let a = serde_json::to_value(before).expect("schema serializes");
    let b = serde_json::to_value(after).expect("schema serializes");
    let mut out = Vec::new();
    walk("", Some(&a), Some(&b), 4, &mut out);
    out
}

/// Data steps after the schema changes, then the stages reached and the feature values apps read.
fn apply_steps(db: &mut dyn Database, plan: &Plan, mut report: ExecReport) -> Result<ExecReport> {
    use crate::logical::LogicalOp;
    let late: Vec<_> = plan.feature_changes.iter().filter(|c| !c.before_ddl()).collect();
    for node in &plan.logical.nodes {
        match &node.op {
            // Its check ran (and held) with the rest of the plan.
            LogicalOp::VerifyStep { name, verify, completes: true, .. } => {
                crate::steps::record_checked(db, name, verify)?
            }
            LogicalOp::RunStep { step, key, batch_size, before_ddl: false, .. } => {
                add_step(&mut report, crate::steps::run(db, step, key, *batch_size)?)
            }
            _ => {}
        }
    }
    // The stages and the rows apps read, in one transaction.
    let stages = serde_json::to_string(&plan.feature_stages).expect("stages serialize");
    crate::features::write(db, &late, &stages)?;
    Ok(report)
}

/// Whether an apply error is the failure of a constraint `step` prepares (its `before`): the
/// engine's message names it as a whole word (`check constraint "p_cents_min"`, `Duplicate
/// entry ... for key 'users.users_email_key'`), or lists exactly its columns (a SQLite unique
/// key: `UNIQUE constraint failed: users.a, users.b`, also under a rebuild's temporary
/// `_ruin_new_` name), or names its foreign key as `table(columns) -> parent` (SQLite's check
/// at commit).
fn fails_on_prepared(message: &str, step: &crate::steps::DataStep, plan: &Plan) -> bool {
    use crate::logical::LogicalOp;
    // The engine's own words, not the statement the drivers append (which may name every
    // constraint of a rebuilt table).
    let engine = message.split("\n  while running").next().unwrap_or(message).to_lowercase();
    // Every `table.column` the message mentions, the table without a rebuild's prefix.
    let pairs: std::collections::BTreeSet<(String, String)> = engine
        .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
        .filter_map(|word| word.split_once('.'))
        .filter(|(t, c)| !t.is_empty() && !c.is_empty() && !c.contains('.'))
        .map(|(t, c)| (t.trim_start_matches("_ruin_new_").to_string(), c.to_string()))
        .collect();
    step.before.iter().any(|target| {
        let name = crate::steps::target_name(target);
        if contains_word(&engine, &name.to_lowercase()) {
            return true;
        }
        plan.logical.ops().any(|op| {
            // A unique key by that name: its columns, all of them and nothing else, on its table.
            let unique = |table: &str, columns: Vec<String>| {
                let ours: std::collections::BTreeSet<(String, String)> =
                    columns.iter().map(|c| (table.to_lowercase(), c.to_lowercase())).collect();
                let theirs: std::collections::BTreeSet<(String, String)> =
                    pairs.iter().filter(|(t, _)| *t == table.to_lowercase()).cloned().collect();
                !ours.is_empty() && ours == theirs
            };
            // A foreign key by that name, as SQLite's commit check names it.
            let foreign_key = |table: &str, fk: &crate::schema::ForeignKey| {
                fk.display_name(table) == name
                    && engine.contains(
                        &format!("{table}({}) -> {}", fk.columns.join(", "), fk.ref_table).to_lowercase(),
                    )
            };
            match op {
                LogicalOp::AddUnique { table, unique: u, .. } if u.name == name => {
                    unique(table, u.columns.clone())
                }
                LogicalOp::CreateIndex { table, index, .. } if index.name == name => {
                    unique(table, index.columns())
                }
                LogicalOp::AddForeignKey { table, fk, .. } => foreign_key(table, fk),
                LogicalOp::RebuildTable { to, .. } => {
                    let by_key = match (to.uniques.get(name), to.indexes.get(name)) {
                        (Some(u), _) => unique(&to.name, u.columns.clone()),
                        (None, Some(i)) => unique(&to.name, i.columns()),
                        _ => false,
                    };
                    by_key || to.foreign_keys.iter().any(|fk| foreign_key(&to.name, fk))
                }
                _ => false,
            }
        })
    })
}

/// Whether `word` occurs in `text` on its own: not inside a longer identifier (`users_email`
/// in `users_email_lower_key`).
fn contains_word(text: &str, word: &str) -> bool {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(word).any(|(i, _)| {
        let before = text[..i].chars().next_back();
        let after = text[i + word.len()..].chars().next();
        !before.is_some_and(is_ident) && !after.is_some_and(is_ident)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{Column, Table};
    use crate::types::LogicalType;

    fn schema_with_default(default: &str) -> Schema {
        let col = Column { default: Some(default.into()), ..Column::new("code", LogicalType::Text) };
        let mut table = Table::new("t");
        table.columns.insert("code".to_string(), col);
        Schema { tables: BTreeMap::from([("t".to_string(), table)]), ..Default::default() }
    }

    #[test]
    fn words_are_whole_identifiers() {
        assert!(contains_word("key 'users.users_email_key'", "users_email_key"));
        assert!(!contains_word("key 'users.users_email_lower_key'", "users_email"));
        assert!(contains_word("check constraint \"c\" of relation", "c"));
    }

    #[test]
    fn recorded_rendering_maps_back_to_source() {
        let desired = schema_with_default("'a' || 'b'");
        let introspected = schema_with_default("('a'::text || 'b'::text)");
        let meta = record(&expression_sources(&desired), &introspected);

        let mut live = introspected.clone();
        reconcile(&mut live, &meta);
        assert_eq!(live, desired);
    }

    #[test]
    fn a_literal_stored_differently_is_not_papered_over() {
        let desired = schema_with_default(r"'C:\temp'");
        let meta = record(&expression_sources(&desired), &schema_with_default("'C:\temp'"));

        let mut live = schema_with_default("'C:\temp'");
        reconcile(&mut live, &meta);
        assert_eq!(live.tables["t"].columns["code"].default.as_deref(), Some("'C:\temp'"));
    }

    #[test]
    fn generation_expressions_map_back_to_source() {
        let with = |expr: &str| {
            let mut s = schema_with_default("0");
            let col = s.tables.get_mut("t").unwrap().columns.get_mut("code").unwrap();
            col.default = None;
            col.generated = Some(crate::schema::Generated { expr: expr.into(), stored: true });
            s
        };
        let desired = with("lower(name) || 'x'");
        let introspected = with("(lower(name) || 'x'::text)");
        let meta = record(&expression_sources(&desired), &introspected);
        assert_eq!(meta.generated["t.code"].rendered, "(lower(name) || 'x'::text)");

        let mut live = introspected.clone();
        reconcile(&mut live, &meta);
        assert_eq!(live, desired);
        // Changed outside ruin: left as read, so it shows.
        let mut live = with("upper(name)");
        reconcile(&mut live, &meta);
        assert_eq!(live.tables["t"].columns["code"].generated.as_ref().unwrap().expr, "upper(name)");
    }

    #[test]
    fn changed_rendering_is_left_alone() {
        let desired = schema_with_default("'a' || 'b'");
        let meta = record(&expression_sources(&desired), &schema_with_default("('a'::text || 'b'::text)"));

        let mut live = schema_with_default("'zz'::text");
        reconcile(&mut live, &meta);
        assert_eq!(live.tables["t"].columns["code"].default.as_deref(), Some("'zz'::text"));
    }
}
