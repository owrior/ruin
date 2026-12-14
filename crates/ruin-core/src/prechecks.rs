//! Constraint pre-checks: before a plan adds or tightens a constraint on a table that has rows,
//! count the rows that would violate it, so the plan is refused with a report (the constraint,
//! how many rows, a few of them by primary key) instead of failing halfway through an apply, or,
//! for a SQLite rebuild, after copying the table.
//!
//! Everything here is read-only and derived from a plan's operations and the current schema, so
//! a saved plan is checked again at apply time without storing anything (data may have changed
//! since it was made). Each constraint is one of:
//!
//! - checked now: aggregate queries over the rows as they are (`unique`: duplicate groups;
//!   foreign key: child rows with every key column set and no parent; check: rows where
//!   `NOT (expr)` is true, so NULL passes as it does for the constraint; NOT NULL: NULL rows; a
//!   type change: values the dialect can test without converting them (see
//!   [`Dialect::cast_fails`]); a removed enum value: rows using it);
//! - checked at apply: the plan itself changes the rows the constraint reads first (a column it
//!   adds, backfills or converts), so today's rows say nothing. The engine checks those when
//!   the constraint is added; a NOT NULL after a backfill is also verified in the plan
//!   (`VerifyFilled`);
//! - not checked: no safe test on this engine (a conversion that would have to run to tell).
//!
//! Names in a plan are the new ones; queries use the names the database has now (renames in the
//! plan are mapped back).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::casts::CastSafety;
use crate::dialect::{Database, Dialect};
use crate::error::Result;
use crate::logical::{Hazard, LogicalOp, LogicalPlan};
use crate::schema::{Check, Column, ForeignKey, Schema, Table};
use crate::types::LogicalType;

/// Offending rows (or duplicate groups) shown per violated constraint.
pub const DEFAULT_SAMPLE: u32 = 5;

/// One constraint a plan adds or tightens on a table that exists.
#[derive(Debug, Clone, PartialEq)]
pub struct Precheck {
    /// The table, as the plan names it.
    pub table: String,
    /// What is checked, e.g. `unique users_email_key (email)`.
    pub constraint: String,
    pub kind: Kind,
    pub how: How,
}

/// What a violation is, for the report's wording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Unique,
    /// Rows referencing a missing row of `parent` (the plan's name for it).
    ForeignKey {
        parent: String,
    },
    Check,
    NotNull,
    /// A new NOT NULL column without a default: any row at all violates it.
    NewNotNull,
    Converts,
    EnumValues,
}

#[derive(Debug, Clone, PartialEq)]
pub enum How {
    /// Checked against the rows as they are. `count` returns the violating rows (for
    /// `groups`, the number of duplicate groups and then the rows in them); `sample` returns
    /// up to the sample size of them, as `columns`.
    Query { count: String, sample: String, columns: Vec<SampleColumn>, groups: bool },
    /// Not checkable beforehand: this plan changes the rows first (the reason says how).
    AtApply(String),
    /// No safe way to test it on this engine (the reason says what happens instead).
    Unchecked(String),
}

/// A column of a sample row.
#[derive(Debug, Clone, PartialEq)]
pub struct SampleColumn {
    pub name: String,
    /// Identifies the row (primary key) rather than showing the offending value.
    pub key: bool,
    /// Shown quoted (text-like values).
    pub quoted: bool,
}

/// What a checked constraint found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// Violating rows.
    pub rows: u64,
    /// Duplicate groups, for a unique constraint.
    pub groups: Option<u64>,
    pub sample: Vec<Vec<Option<String>>>,
}

/// The result of pre-checking a plan.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    /// Constraints checked now, with what they found (an error: the query itself failed, which
    /// is reported but does not refuse the plan; the engine checks the constraint anyway).
    pub checked: Vec<(Precheck, std::result::Result<Found, String>)>,
    pub at_apply: Vec<Precheck>,
    pub unchecked: Vec<Precheck>,
}

impl Report {
    pub fn is_empty(&self) -> bool {
        self.checked.is_empty() && self.at_apply.is_empty() && self.unchecked.is_empty()
    }

    /// The checked constraints that existing rows violate.
    pub fn violations(&self) -> Vec<(&Precheck, &Found)> {
        self.checked
            .iter()
            .filter_map(|(c, r)| match r {
                Ok(found) if found.rows > 0 => Some((c, found)),
                _ => None,
            })
            .collect()
    }

    pub fn has_violations(&self) -> bool {
        !self.violations().is_empty()
    }
}

/// The advice printed under a report with violations.
pub const HINT: &str = "Fix these rows first, then plan again: by hand, or with a data step (`step` with `set` \
    and `where`)\napplied before this change (steps run after the schema changes of the same apply). For NOT \
    NULL,\n`tighten` with a `fill` does both as a lifecycle change. Or change the constraint.";

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.checked.is_empty() {
            writeln!(f, "Constraint pre-checks against existing rows:")?;
            for (check, result) in &self.checked {
                let subject = format!("{}: {}", check.table, check.constraint);
                match result {
                    Ok(found) if found.rows == 0 => writeln!(f, "  ok     {subject}")?,
                    Ok(found) => {
                        writeln!(f, "  FAILS  {subject}: {}", violation_summary(check, found))?;
                        let How::Query { columns, groups, .. } = &check.how else { continue };
                        for row in &found.sample {
                            writeln!(f, "           {}", sample_line(columns, row, *groups))?;
                        }
                        let shown = found.sample.len() as u64;
                        let total = found.groups.unwrap_or(found.rows);
                        if total > shown && shown > 0 {
                            writeln!(f, "           ... and {} more", total - shown)?;
                        }
                    }
                    Err(e) => writeln!(f, "  ?      {subject}: could not check ({e})")?,
                }
            }
        }
        if !self.at_apply.is_empty() {
            writeln!(f, "Checked when applied (this plan changes the rows first):")?;
            for check in &self.at_apply {
                let How::AtApply(why) = &check.how else { continue };
                writeln!(f, "  -      {}: {}: {why}", check.table, check.constraint)?;
            }
        }
        if !self.unchecked.is_empty() {
            writeln!(f, "Not pre-checked:")?;
            for check in &self.unchecked {
                let How::Unchecked(why) = &check.how else { continue };
                writeln!(f, "  -      {}: {}: {why}", check.table, check.constraint)?;
            }
        }
        Ok(())
    }
}

fn violation_summary(check: &Precheck, found: &Found) -> String {
    let rows = |n: u64| if n == 1 { "1 row".to_string() } else { format!("{n} rows") };
    let n = found.rows;
    match &check.kind {
        Kind::Unique => {
            let groups = found.groups.unwrap_or(0);
            let values = if groups == 1 { "1 duplicated value" } else { "duplicated values" };
            let values = if groups == 1 { values.to_string() } else { format!("{groups} {values}") };
            format!("{values} across {}", rows(n))
        }
        Kind::ForeignKey { parent } => format!("{} with no matching {parent} row", rows(n)),
        Kind::Check if n == 1 => "1 row violates it".to_string(),
        Kind::Check => format!("{n} rows violate it"),
        Kind::NotNull => format!("{} NULL", if n == 1 { "1 row is".into() } else { format!("{n} rows are") }),
        Kind::NewNotNull => format!("the table has {} and no value to give them", rows(n)),
        Kind::Converts => {
            format!("{} not convert", if n == 1 { "1 value does".into() } else { format!("{n} values do") })
        }
        Kind::EnumValues if n == 1 => "1 row still uses them".to_string(),
        Kind::EnumValues => format!("{n} rows still use them"),
    }
}

fn sample_line(columns: &[SampleColumn], row: &[Option<String>], groups: bool) -> String {
    let show = |c: &SampleColumn, v: &Option<String>| match v {
        None => format!("{} = NULL", c.name),
        Some(v) if c.quoted => format!("{} = '{}'", c.name, v.replace('\'', "''")),
        Some(v) => format!("{} = {v}", c.name),
    };
    if groups {
        let (count, values) = row.split_last().unwrap_or((&None, &[]));
        let values: Vec<String> = columns.iter().zip(values).map(|(c, v)| show(c, v)).collect();
        return format!("{} ({} rows)", values.join(", "), count.as_deref().unwrap_or("?"));
    }
    let part = |key: bool| {
        columns.iter().zip(row).filter(|(c, _)| c.key == key).map(|(c, v)| show(c, v)).collect::<Vec<_>>()
    };
    let (key, values) = (part(true), part(false));
    match (key.is_empty(), values.is_empty()) {
        (false, false) => format!("{}: {}", key.join(", "), values.join(", ")),
        (false, true) => key.join(", "),
        (true, _) => values.join(", "),
    }
}

/// Derives and runs the pre-checks of `plan` against the database, whose schema is `current`
/// (as introspected, before the plan). Read-only.
pub fn run(db: &mut dyn Database, logical: &LogicalPlan, current: &Schema, sample: u32) -> Result<Report> {
    let checks = derive(logical, current, db.dialect(), sample);
    let mut report = Report::default();
    for check in checks {
        match &check.how {
            How::Query { count, sample, groups, .. } => {
                let found = query(db, count, sample, *groups);
                report.checked.push((check, found));
            }
            How::AtApply(_) => report.at_apply.push(check),
            How::Unchecked(_) => report.unchecked.push(check),
        }
    }
    Ok(report)
}

fn query(
    db: &mut dyn Database,
    count: &str,
    sample: &str,
    groups: bool,
) -> std::result::Result<Found, String> {
    let number = |v: Option<&Option<String>>| -> u64 {
        // Sums come back as decimals on some engines (`5`, `5.0`).
        v.and_then(|v| v.as_deref())
            .and_then(|s| s.split('.').next())
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    };
    let first =
        db.query_rows(count).map_err(|e| first_line(&e.to_string()))?.into_iter().next().unwrap_or_default();
    let (rows, groups) = if groups {
        (number(first.get(1)), Some(number(first.first())))
    } else {
        (number(first.first()), None)
    };
    let sample =
        if rows > 0 { db.query_rows(sample).map_err(|e| first_line(&e.to_string()))? } else { Vec::new() };
    Ok(Found { rows, groups, sample })
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or_default().to_string()
}

/// The names the database has now for the plan's (new) names.
#[derive(Default)]
struct Names {
    /// New table name to old.
    tables: BTreeMap<String, String>,
    /// (new table name, new column name) to old column name.
    columns: BTreeMap<(String, String), String>,
}

impl Names {
    fn table<'a>(&'a self, t: &'a str) -> &'a str {
        self.tables.get(t).map(String::as_str).unwrap_or(t)
    }

    fn column<'a>(&'a self, t: &str, c: &'a str) -> &'a str {
        self.columns.get(&(t.to_string(), c.to_string())).map(String::as_str).unwrap_or(c)
    }

    fn columns(&self, t: &str, cs: &[String]) -> Vec<String> {
        cs.iter().map(|c| self.column(t, c).to_string()).collect()
    }

    /// `expr` (a check on table `t`, in new names) with renamed columns put back; `None` if a
    /// renamed column is mentioned and the expression can't be rewritten.
    fn expr(&self, t: &str, expr: &str) -> Option<String> {
        let mut out = expr.to_string();
        for ((table, new), old) in &self.columns {
            if table == t
                && crate::views::referenced_columns(&out).iter().any(|c| c.eq_ignore_ascii_case(new))
            {
                out = crate::views::rename_column_in_expr(&out, new, old)?;
            }
        }
        Some(out)
    }
}

/// The constraint a plan adds, before deciding how to check it.
enum Candidate {
    /// `shape` is set for a unique index with expression keys, a predicate or
    /// `NULLS NOT DISTINCT`; `columns` then lists every column it reads.
    Unique {
        label: String,
        columns: Vec<String>,
        shape: Option<UniqueShape>,
    },
    ForeignKey(ForeignKey),
    Check(Check),
    NotNull(String),
    NewNotNull(String),
    Converts {
        column: String,
        from: LogicalType,
        to: LogicalType,
    },
    EnumValues {
        column: String,
        name: String,
        removed: Vec<String>,
    },
}

#[derive(Debug, Clone)]
struct UniqueShape {
    keys: Vec<crate::schema::KeyPart>,
    predicate: Option<String>,
    nulls_distinct: bool,
}

/// The pre-check candidate for a unique index.
fn unique_index(index: &crate::schema::Index) -> Candidate {
    let label = format!("unique {} ({}){}", index.name, index.key_text(), index.options_text());
    if index.has_expressions() || !index.nulls_distinct {
        Candidate::Unique {
            label,
            columns: index.referenced_columns(),
            shape: Some(UniqueShape {
                keys: index.keys.iter().map(|k| k.part.clone()).collect(),
                predicate: index.predicate.clone(),
                nulls_distinct: index.nulls_distinct,
            }),
        }
    } else {
        Candidate::Unique { label, columns: index.columns(), shape: None }
    }
}

/// The pre-checks for a plan's operations, one per constraint, by table. Constraints on
/// tables the plan creates are skipped (no rows), as are those the table already has (re-added
/// around another change, e.g. a key dropped for a type change).
pub fn derive(logical: &LogicalPlan, current: &Schema, dialect: &dyn Dialect, sample: u32) -> Vec<Precheck> {
    let mut names = Names::default();
    // Columns whose values this plan changes before constraints are added, and how.
    let mut changed: BTreeMap<(String, String), String> = BTreeMap::new();
    // Enums whose values this plan changes (a conversion to them can't be tested against the
    // type as it is).
    let mut enums_changed: BTreeSet<String> = BTreeSet::new();
    // Generated columns this plan adds or replaces (table, column, expression in the plan's
    // names): constraints on them are checked by computing the expression from today's rows.
    let mut generated: Vec<(String, String, String)> = Vec::new();
    for op in logical.ops() {
        match op {
            LogicalOp::RenameTable { from, to } => {
                names.tables.insert(to.clone(), from.clone());
            }
            LogicalOp::RenameColumn { table, from, to } => {
                names.columns.insert((table.clone(), to.clone()), from.clone());
            }
            LogicalOp::AddColumn { table, column } => {
                changed.insert(
                    (table.clone(), column.name.clone()),
                    format!("{} is added by this plan", column.name),
                );
                if let Some(g) = &column.generated {
                    generated.push((table.clone(), column.name.clone(), g.expr.clone()));
                }
            }
            LogicalOp::RebuildTable { from, to } => {
                for c in to.columns.values() {
                    let old = from.columns.get(&c.name);
                    if old.is_none() || (c.is_generated() && old.is_some_and(|o| o.generated != c.generated))
                    {
                        changed.insert(
                            (to.name.clone(), c.name.clone()),
                            format!("{} is added by this plan", c.name),
                        );
                    }
                    if let Some(g) = &c.generated
                        && old.is_none_or(|o| o.generated != c.generated)
                    {
                        generated.push((to.name.clone(), c.name.clone(), g.expr.clone()));
                    }
                }
            }
            LogicalOp::Backfill { table, .. } => {
                for column in op.backfilled() {
                    changed.insert(
                        (table.clone(), column.to_string()),
                        format!("{column} is backfilled by this plan"),
                    );
                }
            }
            LogicalOp::CopyAcross { link, .. } => {
                for (_, column) in &link.columns {
                    changed.insert(
                        (link.to.clone(), column.clone()),
                        format!("{column} is copied from {} by this plan", link.from),
                    );
                }
            }
            LogicalOp::AlterColumn { table, from, to }
                if !dialect.types_equivalent(&from.ty, &to.ty)
                    && dialect.classify_cast(&from.ty, &to.ty) != CastSafety::Safe =>
            {
                changed.insert(
                    (table.clone(), to.name.clone()),
                    format!("{} is converted to {} by this plan", to.name, to.ty),
                );
            }
            LogicalOp::CreateEnum { r#enum } => {
                enums_changed.insert(r#enum.name.clone());
            }
            LogicalOp::AddEnumValue { name, .. } => {
                enums_changed.insert(name.clone());
            }
            LogicalOp::RecreateEnum { to, .. } => {
                enums_changed.insert(to.name.clone());
            }
            _ => {}
        }
    }

    // Values of a column this plan rewrites (renamed enum values), by (table, column): rows
    // holding them now are not violations, they are rewritten first.
    let mut rewritten: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for op in logical.ops() {
        if let LogicalOp::RewriteValues { table, column, values, .. } = op {
            rewritten
                .entry((table.clone(), column.clone()))
                .or_default()
                .extend(values.iter().map(|(old, _)| old.clone()));
        }
    }

    // Constraints a data step running ahead of the schema changes prepares the rows for (a
    // dedupe before a unique key), by name: checked when applied, after the step.
    let mut prepared: BTreeMap<&str, &str> = BTreeMap::new();
    for op in logical.ops() {
        if let LogicalOp::RunStep { step, before_ddl: true, .. } = op {
            for target in &step.before {
                prepared.insert(target.as_str(), step.name.as_str());
            }
        }
    }

    // Those whose expression reads only columns the table has now, unchanged by the plan: their
    // values are known before the plan runs, as the expression over today's rows.
    let mut computed: BTreeMap<(String, String), String> = BTreeMap::new();
    for (table, column, expr) in generated {
        let Some(have) = current.tables.get(names.table(&table)) else { continue };
        let reads: Vec<String> = crate::views::referenced_columns(&expr).into_iter().collect();
        let known = !reads.is_empty()
            && reads.iter().all(|r| {
                have.columns.keys().any(|c| c.eq_ignore_ascii_case(names.column(&table, r)))
                    && !changed.keys().any(|(t, c)| *t == table && c.eq_ignore_ascii_case(r))
            });
        if let Some(expr) = names.expr(&table, &expr).filter(|_| known) {
            computed.insert((table, column), expr);
        }
    }

    let mut out: Vec<Precheck> = Vec::new();
    let ctx = Ctx { dialect, names: &names, changed: &changed, computed: &computed, current, sample };
    for op in logical.ops() {
        for (table, candidate) in candidates(op, dialect) {
            let Some(have) = current.tables.get(names.table(&table)) else { continue };
            // A constraint on a generated column the plan replaces doesn't hold just because
            // the table has it today: the values change.
            let on_computed = candidate_columns(&candidate).iter().any(|c| {
                changed.contains_key(&(table.clone(), c.clone()))
                    && have.columns.contains_key(names.column(&table, c))
            });
            if !on_computed && already_holds(&candidate, &table, have, &names, dialect) {
                continue;
            }
            let Some(candidate) = past_rewrites(candidate, &table, &rewritten, dialect) else { continue };
            // As a step's `before` names it: a unique key may be a constraint or a unique index.
            let targets: Vec<String> = match &candidate {
                Candidate::Unique { label, .. } => match label.split_whitespace().nth(1) {
                    Some(n) => vec![format!("unique.{n}"), format!("index.{n}")],
                    None => Vec::new(),
                },
                Candidate::Check(check) => vec![format!("check.{}", check.name)],
                Candidate::ForeignKey(fk) => vec![format!("foreign_key.{}", fk.display_name(&table))],
                _ => Vec::new(),
            };
            let mut check = ctx.precheck(&table, have, candidate, &enums_changed);
            if let Some(step) = targets.iter().find_map(|t| prepared.get(t.as_str())) {
                check.how = How::AtApply(format!("step {step} prepares the rows first"));
            }
            if !out.iter().any(|c| c.table == check.table && c.constraint == check.constraint) {
                out.push(check);
            }
        }
    }
    // Table by table (in plan order), columns before constraints: the same report on every
    // engine, whatever operations it plans.
    let tables: Vec<String> = out.iter().map(|c| c.table.clone()).fold(Vec::new(), |mut seen, t| {
        if !seen.contains(&t) {
            seen.push(t);
        }
        seen
    });
    out.sort_by_key(|c| (tables.iter().position(|t| *t == c.table), c.kind.rank(), c.constraint.clone()));
    out
}

impl Kind {
    fn rank(&self) -> u8 {
        match self {
            Kind::NewNotNull => 0,
            Kind::NotNull => 1,
            Kind::Converts => 2,
            Kind::EnumValues => 3,
            Kind::Unique => 4,
            Kind::Check => 5,
            Kind::ForeignKey { .. } => 6,
        }
    }
}

/// The constraints `op` adds or tightens, each with its table.
fn candidates(op: &LogicalOp, dialect: &dyn Dialect) -> Vec<(String, Candidate)> {
    let unique = |kind: &str, name: &str, columns: &[String]| Candidate::Unique {
        label: format!("{kind} {name} ({})", columns.join(", ")),
        columns: columns.to_vec(),
        shape: None,
    };
    let primary_key = |columns: &[String]| Candidate::Unique {
        label: format!("primary key ({})", columns.join(", ")),
        columns: columns.to_vec(),
        shape: None,
    };
    let (table, found): (&str, Vec<Candidate>) = match op {
        LogicalOp::AddUnique { table, unique: u, .. } => (table, vec![unique("unique", &u.name, &u.columns)]),
        LogicalOp::CreateIndex { table, index, .. } if index.unique => (table, vec![unique_index(index)]),
        LogicalOp::SetPrimaryKey { table, to: Some(pk), .. } => (table, vec![primary_key(&pk.columns)]),
        LogicalOp::AddForeignKey { table, fk, .. } => (table, vec![Candidate::ForeignKey(fk.clone())]),
        LogicalOp::AddCheck { table, check, .. } => (table, vec![Candidate::Check(check.clone())]),
        LogicalOp::ReplaceCheck { table, to, widening: false, .. } => {
            (table, vec![Candidate::Check(to.clone())])
        }
        LogicalOp::VerifyFilled { table, column } => (table, vec![Candidate::NotNull(column.clone())]),
        LogicalOp::AlterColumn { table, from, to } => {
            let mut out = Vec::new();
            if !dialect.types_equivalent(&from.ty, &to.ty)
                && matches!(dialect.classify_cast(&from.ty, &to.ty), CastSafety::MayFail(_))
            {
                out.push(Candidate::Converts {
                    column: to.name.clone(),
                    from: from.ty.clone(),
                    to: to.ty.clone(),
                });
            }
            if from.nullable && !to.nullable {
                out.push(Candidate::NotNull(to.name.clone()));
            }
            (table, out)
        }
        // NOT NULL: rows whose expression is NULL fail it.
        LogicalOp::AddColumn { table, column } if column.is_generated() && !column.nullable => {
            (table, vec![Candidate::NotNull(column.name.clone())])
        }
        LogicalOp::AddColumn { table, column } if new_not_null(column) => {
            // Engines that fill such a column instead of failing (MySQL) say so as a hazard.
            let fills = dialect.hazards(op).iter().any(|h| matches!(h, Hazard::Fills(_)));
            (table, if fills { Vec::new() } else { vec![Candidate::NewNotNull(column.name.clone())] })
        }
        // One operation over several tables: each converted column is checked on its own.
        LogicalOp::RecreateEnum { from, to, columns } => {
            let removed: Vec<String> =
                from.values.iter().filter(|v| !to.values.contains(v)).cloned().collect();
            if removed.is_empty() {
                return Vec::new();
            }
            return columns
                .iter()
                .map(|c| {
                    let candidate = Candidate::EnumValues {
                        column: c.column.clone(),
                        name: to.name.clone(),
                        removed: removed.clone(),
                    };
                    (c.table.clone(), candidate)
                })
                .collect();
        }
        LogicalOp::RebuildTable { from, to } => {
            let mut out = Vec::new();
            out.extend(to.uniques.values().map(|u| unique("unique", &u.name, &u.columns)));
            out.extend(to.indexes.values().filter(|i| i.unique).map(unique_index));
            out.extend(to.primary_key.iter().map(|pk| primary_key(&pk.columns)));
            out.extend(to.foreign_keys.iter().cloned().map(Candidate::ForeignKey));
            out.extend(to.checks.values().cloned().map(Candidate::Check));
            for col in to.columns.values() {
                match from.columns.get(&col.name) {
                    _ if col.is_generated()
                        && !col.nullable
                        && from.columns.get(&col.name).is_none_or(|o| o.generated != col.generated) =>
                    {
                        out.push(Candidate::NotNull(col.name.clone()))
                    }
                    None if new_not_null(col) => out.push(Candidate::NewNotNull(col.name.clone())),
                    None => {}
                    Some(old) => {
                        // The copy converts each value, as an in-place type change would.
                        if !dialect.types_equivalent(&old.ty, &col.ty)
                            && matches!(dialect.classify_cast(&old.ty, &col.ty), CastSafety::MayFail(_))
                        {
                            out.push(Candidate::Converts {
                                column: col.name.clone(),
                                from: old.ty.clone(),
                                to: col.ty.clone(),
                            });
                        }
                        if old.nullable && !col.nullable {
                            out.push(Candidate::NotNull(col.name.clone()));
                        }
                    }
                }
            }
            (&to.name, out)
        }
        _ => return Vec::new(),
    };
    found.into_iter().map(|c| (table.to_string(), c)).collect()
}

/// A candidate as it applies once the plan has rewritten renamed enum values (see
/// `enum_renames`): a removed value the rows move off is no violation, and a column's enum check
/// counts rows holding a value rewritten into an admitted one as passing. `None`: nothing left
/// to check.
fn past_rewrites(
    candidate: Candidate,
    table: &str,
    rewritten: &BTreeMap<(String, String), Vec<String>>,
    dialect: &dyn Dialect,
) -> Option<Candidate> {
    let moved = |column: &str| rewritten.get(&(table.to_string(), column.to_string()));
    match candidate {
        Candidate::EnumValues { column, name, removed } => {
            let gone = moved(&column).cloned().unwrap_or_default();
            let removed: Vec<String> = removed.into_iter().filter(|v| !gone.contains(v)).collect();
            (!removed.is_empty()).then_some(Candidate::EnumValues { column, name, removed })
        }
        Candidate::Check(check) => {
            let column = rewritten
                .keys()
                .filter(|(t, _)| t == table)
                .map(|(_, c)| c)
                .find(|c| crate::planner::is_enum_check(table, &check, c));
            let Some(column) = column else { return Some(Candidate::Check(check)) };
            let old: Vec<String> =
                moved(column).into_iter().flatten().map(|v| dialect.quote_literal(v)).collect();
            let expr = format!("({}) OR {} IN ({})", check.expr, dialect.quote_ident(column), old.join(", "));
            Some(Candidate::Check(Check { name: check.name, expr }))
        }
        other => Some(other),
    }
}

fn new_not_null(column: &Column) -> bool {
    !column.nullable && column.default.is_none() && !column.identity && !column.is_generated()
}

/// The columns a candidate reads (new names).
fn candidate_columns(candidate: &Candidate) -> Vec<String> {
    match candidate {
        Candidate::Unique { columns, .. } => columns.clone(),
        Candidate::ForeignKey(fk) => fk.columns.clone(),
        Candidate::Check(check) => crate::views::referenced_columns(&check.expr).into_iter().collect(),
        Candidate::NotNull(c) | Candidate::NewNotNull(c) => vec![c.clone()],
        Candidate::Converts { column, .. } | Candidate::EnumValues { column, .. } => vec![column.clone()],
    }
}

/// Whether the table already has the constraint (so its rows satisfy it).
fn already_holds(
    candidate: &Candidate,
    table: &str,
    have: &Table,
    names: &Names,
    dialect: &dyn Dialect,
) -> bool {
    match candidate {
        // A shaped unique index holds only if the same index is already there.
        Candidate::Unique { shape: Some(_), label, .. } => have.indexes.values().any(|i| {
            i.unique && format!("unique {} ({}){}", i.name, i.key_text(), i.options_text()) == *label
        }),
        Candidate::Unique { columns, .. } => {
            let cols = names.columns(table, columns);
            have.uniques.values().any(|u| u.columns == cols)
                || have.indexes.values().any(|i| i.is_unique_key() && i.columns() == cols)
                || have.primary_key.as_ref().is_some_and(|pk| pk.columns == cols)
        }
        Candidate::ForeignKey(fk) => {
            let cols = names.columns(table, &fk.columns);
            let ref_cols = names.columns(&fk.ref_table, &fk.ref_columns);
            let ref_table = names.table(&fk.ref_table);
            have.foreign_keys
                .iter()
                .any(|f| f.columns == cols && f.ref_table == ref_table && f.ref_columns == ref_cols)
        }
        Candidate::Check(check) => {
            let Some(expr) = names.expr(table, &check.expr) else { return false };
            let expr = dialect.normalize_check(&expr);
            have.checks.values().any(|c| dialect.normalize_check(&c.expr) == expr)
        }
        Candidate::NotNull(column) => {
            have.columns.get(names.column(table, column)).is_some_and(|c| !c.nullable)
        }
        Candidate::NewNotNull(_) | Candidate::Converts { .. } | Candidate::EnumValues { .. } => false,
    }
}

struct Ctx<'a> {
    dialect: &'a dyn Dialect,
    names: &'a Names,
    changed: &'a BTreeMap<(String, String), String>,
    /// Generated columns the plan adds or replaces whose values today's rows give: (table,
    /// column) to the expression, in the database's current names.
    computed: &'a BTreeMap<(String, String), String>,
    current: &'a Schema,
    sample: u32,
}

impl Ctx<'_> {
    fn q(&self, ident: &str) -> String {
        self.dialect.quote_ident(ident)
    }

    /// The expression computing generated column `column` of `table`, if known from today's rows.
    fn computed(&self, table: &str, column: &str) -> Option<&String> {
        self.computed.get(&(table.to_string(), column.to_string()))
    }

    /// Why a constraint reading `columns` of `table` (new names) can't be checked now.
    fn changed_by_plan(&self, table: &str, columns: &[String]) -> Option<String> {
        columns.iter().find_map(|c| {
            self.changed
                .iter()
                .find(|((t, col), _)| t == table && col.eq_ignore_ascii_case(c))
                .map(|(_, why)| why.clone())
        })
    }

    fn precheck(
        &self,
        table: &str,
        have: &Table,
        candidate: Candidate,
        enums_changed: &BTreeSet<String>,
    ) -> Precheck {
        let t = self.names.table(table).to_string();
        let column_type = |c: &str| have.columns.get(c).map(|c| c.ty.clone());
        let sample_col = |name: &str, key: bool| SampleColumn {
            name: name.to_string(),
            key,
            quoted: column_type(name).is_some_and(|ty| text_like(&ty)),
        };
        let key: Vec<String> = have.primary_key.as_ref().map(|pk| pk.columns.clone()).unwrap_or_default();
        // Rows violating `cond` (on the current table, aliased `alias` if given), shown by key
        // plus `shown`.
        let rows = |cond: &str, shown: &[String], alias: Option<&str>| -> How {
            let from = match alias {
                Some(a) => format!("{} AS {a}", self.q(&t)),
                None => self.q(&t),
            };
            let col = |c: &str| match alias {
                Some(a) => format!("{a}.{}", self.q(c)),
                None => self.q(c),
            };
            let mut columns: Vec<SampleColumn> = key.iter().map(|k| sample_col(k, true)).collect();
            for s in shown {
                if !key.contains(s) && !columns.iter().any(|c| &c.name == s) {
                    columns.push(sample_col(s, false));
                }
            }
            let order: Vec<String> = if key.is_empty() {
                columns.iter().map(|c| col(&c.name)).collect()
            } else {
                key.iter().map(|k| col(k)).collect()
            };
            let select: Vec<String> = columns.iter().map(|c| col(&c.name)).collect();
            let sample = if columns.is_empty() {
                // Nothing to show a row by (no key, no value): the count says it all.
                format!("SELECT 1 FROM {from} WHERE 1 = 0")
            } else {
                format!(
                    "SELECT {} FROM {from} WHERE {cond} ORDER BY {} LIMIT {}",
                    select.join(", "),
                    order.join(", "),
                    self.sample
                )
            };
            How::Query {
                count: format!("SELECT count(*) FROM {from} WHERE {cond}"),
                sample,
                columns,
                groups: false,
            }
        };
        let make = |constraint: String, kind: Kind, how: How| Precheck {
            table: table.to_string(),
            constraint,
            kind,
            how,
        };

        // A unique over a computed column is a unique over its expression.
        let candidate = match candidate {
            Candidate::Unique { label, columns, shape: None }
                if columns.iter().any(|c| self.computed(table, c).is_some()) =>
            {
                let keys = columns.iter().map(|c| crate::schema::KeyPart::Column(c.clone())).collect();
                Candidate::Unique {
                    label,
                    columns,
                    shape: Some(UniqueShape { keys, predicate: None, nulls_distinct: true }),
                }
            }
            other => other,
        };
        match candidate {
            Candidate::Unique { label, columns, shape: Some(shape) } => {
                // Computed columns named as keys are checked through their expression; one read
                // inside an expression key or the predicate can't be.
                let mut inside: BTreeSet<String> = BTreeSet::new();
                for k in &shape.keys {
                    if let crate::schema::KeyPart::Expr(e) = k {
                        inside.extend(crate::views::referenced_columns(e));
                    }
                }
                if let Some(p) = &shape.predicate {
                    inside.extend(crate::views::referenced_columns(p));
                }
                let substituted = |c: &String| self.computed(table, c).is_some() && !inside.contains(c);
                let columns: Vec<String> = columns.into_iter().filter(|c| !substituted(c)).collect();
                if let Some(why) = self.changed_by_plan(table, &columns) {
                    return make(label, Kind::Unique, How::AtApply(why));
                }
                // Expressions are written against the desired column names; a renamed column
                // can only be checked once the rename has run.
                if self.names.columns(table, &columns) != columns {
                    return make(
                        label,
                        Kind::Unique,
                        How::AtApply("it reads a column the plan renames".into()),
                    );
                }
                let terms: Vec<String> = shape
                    .keys
                    .iter()
                    .map(|k| match k {
                        crate::schema::KeyPart::Column(c) => match self.computed(table, c) {
                            Some(e) => format!("({e})"),
                            None => self.q(c),
                        },
                        crate::schema::KeyPart::Expr(e) => format!("({e})"),
                    })
                    .collect();
                let list = terms.join(", ");
                let mut conds: Vec<String> = Vec::new();
                // NULLs are distinct unless NULLS NOT DISTINCT: a row with any NULL key never
                // duplicates another.
                if shape.nulls_distinct {
                    conds.extend(terms.iter().map(|t| format!("{t} IS NOT NULL")));
                }
                if let Some(p) = &shape.predicate {
                    conds.push(format!("({p})"));
                }
                let filter =
                    if conds.is_empty() { String::new() } else { format!(" WHERE {}", conds.join(" AND ")) };
                let dups = format!("FROM {}{filter} GROUP BY {list} HAVING count(*) > 1", self.q(&t));
                let how = How::Query {
                    count: format!(
                        "SELECT count(*), coalesce(sum(n), 0) FROM (SELECT count(*) AS n {dups}) AS ruin_dups"
                    ),
                    sample: format!(
                        "SELECT {list}, count(*) {dups} ORDER BY count(*) DESC, {list} LIMIT {}",
                        self.sample
                    ),
                    columns: shape
                        .keys
                        .iter()
                        .map(|k| match k {
                            crate::schema::KeyPart::Column(c) if self.computed(table, c).is_some() => {
                                SampleColumn { name: c.clone(), key: false, quoted: true }
                            }
                            crate::schema::KeyPart::Column(c) => sample_col(c, false),
                            crate::schema::KeyPart::Expr(e) => {
                                SampleColumn { name: format!("({e})"), key: false, quoted: true }
                            }
                        })
                        .collect(),
                    groups: true,
                };
                make(label, Kind::Unique, how)
            }
            Candidate::Unique { label, columns, shape: None } => {
                if let Some(why) = self.changed_by_plan(table, &columns) {
                    return make(label, Kind::Unique, How::AtApply(why));
                }
                let cols = self.names.columns(table, &columns);
                let list = cols.iter().map(|c| self.q(c)).collect::<Vec<_>>().join(", ");
                // NULLs are distinct: a row with any NULL key column never duplicates another.
                let not_null = cols
                    .iter()
                    .map(|c| format!("{} IS NOT NULL", self.q(c)))
                    .collect::<Vec<_>>()
                    .join(" AND ");
                let dups =
                    format!("FROM {} WHERE {not_null} GROUP BY {list} HAVING count(*) > 1", self.q(&t));
                let how = How::Query {
                    count: format!(
                        "SELECT count(*), coalesce(sum(n), 0) FROM (SELECT count(*) AS n {dups}) AS ruin_dups"
                    ),
                    sample: format!(
                        "SELECT {list}, count(*) {dups} ORDER BY count(*) DESC, {list} LIMIT {}",
                        self.sample
                    ),
                    columns: cols.iter().map(|c| sample_col(c, false)).collect(),
                    groups: true,
                };
                make(label, Kind::Unique, how)
            }
            Candidate::ForeignKey(fk) => {
                let label = format!(
                    "foreign key {} ({}) -> {} ({})",
                    fk.display_name(table),
                    fk.columns.join(", "),
                    fk.ref_table,
                    fk.ref_columns.join(", ")
                );
                let why = self
                    .changed_by_plan(table, &fk.columns)
                    .or_else(|| self.changed_by_plan(&fk.ref_table, &fk.ref_columns));
                if let Some(why) = why {
                    return make(label, Kind::ForeignKey { parent: fk.ref_table.clone() }, How::AtApply(why));
                }
                let cols = self.names.columns(table, &fk.columns);
                let parent = self.names.table(&fk.ref_table);
                let ref_cols = self.names.columns(&fk.ref_table, &fk.ref_columns);
                // MATCH SIMPLE: a row with any key column NULL references nothing.
                let mut cond: Vec<String> =
                    cols.iter().map(|c| format!("ruin_child.{} IS NOT NULL", self.q(c))).collect();
                // A parent table this plan creates is empty: every such row is an orphan.
                if self.current.tables.contains_key(parent) {
                    // The catalog's `=` (#89), unless a key column is of a type only the engine
                    // knows (an extension's), whose `=` is found by name.
                    let foreign = |t: &str, cs: &[&str]| {
                        self.current.tables.get(t).is_some_and(|t| {
                            cs.iter()
                                .any(|c| t.columns.get(*c).is_some_and(|c| crate::steps::foreign_type(&c.ty)))
                        })
                    };
                    let child_cols: Vec<&str> = cols.iter().map(|c| c.as_ref()).collect();
                    let parent_cols: Vec<&str> = ref_cols.iter().map(|c| c.as_ref()).collect();
                    let eq = self.dialect.key_op(
                        "=",
                        foreign(self.names.table(table), &child_cols) || foreign(parent, &parent_cols),
                    );
                    let matches: Vec<String> = cols
                        .iter()
                        .zip(&ref_cols)
                        .map(|(c, r)| format!("ruin_parent.{} {eq} ruin_child.{}", self.q(r), self.q(c)))
                        .collect();
                    cond.push(format!(
                        "NOT EXISTS (SELECT 1 FROM {} AS ruin_parent WHERE {})",
                        self.q(parent),
                        matches.join(" AND ")
                    ));
                }
                make(
                    label,
                    Kind::ForeignKey { parent: fk.ref_table.clone() },
                    rows(&cond.join(" AND "), &cols, Some("ruin_child")),
                )
            }
            Candidate::Check(check) => {
                let label = format!("check {} ({})", check.name, check.expr);
                let reads: Vec<String> = crate::views::referenced_columns(&check.expr).into_iter().collect();
                if let Some(why) = self.changed_by_plan(table, &reads) {
                    return make(label, Kind::Check, How::AtApply(why));
                }
                let Some(expr) = self.names.expr(table, &check.expr) else {
                    return make(
                        label,
                        Kind::Check,
                        How::Unchecked(
                            "it reads a renamed column and could not be rewritten; the engine checks it"
                                .into(),
                        ),
                    );
                };
                // Rows where the check is false; NULL (unknown) passes, as for the constraint.
                let shown: Vec<String> = crate::views::referenced_columns(&expr)
                    .into_iter()
                    .filter_map(|r| have.columns.keys().find(|c| c.eq_ignore_ascii_case(&r)).cloned())
                    .collect();
                make(label, Kind::Check, rows(&format!("NOT ({expr})"), &shown, None))
            }
            Candidate::NotNull(column) => {
                let label = format!("{column} NOT NULL");
                if let Some(expr) = self.computed(table, &column) {
                    return make(label, Kind::NotNull, rows(&format!("({expr}) IS NULL"), &[], None));
                }
                if let Some(why) = self.changed_by_plan(table, std::slice::from_ref(&column)) {
                    return make(label, Kind::NotNull, How::AtApply(why));
                }
                let c = self.names.column(table, &column);
                make(label, Kind::NotNull, rows(&format!("{} IS NULL", self.q(c)), &[], None))
            }
            Candidate::NewNotNull(column) => {
                let label = format!("new column {column}, NOT NULL without a default");
                make(label, Kind::NewNotNull, rows("1 = 1", &[], None))
            }
            Candidate::Converts { column, from, to } => {
                let label = format!("{column} from {from} to {to}");
                let c = self.names.column(table, &column).to_string();
                let testable = !matches!(&to, LogicalType::Enum { name } if enums_changed.contains(name));
                match self.dialect.cast_fails(&self.q(&c), &from, &to).filter(|_| testable) {
                    Some(fails) => make(
                        label,
                        Kind::Converts,
                        rows(
                            &format!("{} IS NOT NULL AND {fails}", self.q(&c)),
                            std::slice::from_ref(&c),
                            None,
                        ),
                    ),
                    None => make(
                        label,
                        Kind::Converts,
                        How::Unchecked(format!(
                            "{} {} cannot test a conversion without running it; {}",
                            self.dialect.name(),
                            self.dialect.version(),
                            self.dialect.unconverted_values()
                        )),
                    ),
                }
            }
            Candidate::EnumValues { column, name, removed } => {
                let label = format!("{column}: enum {name} drops {}", removed.join(", "));
                let c = self.names.column(table, &column).to_string();
                let values: Vec<String> = removed.iter().map(|v| self.dialect.quote_literal(v)).collect();
                let cond = format!("CAST({} AS TEXT) IN ({})", self.q(&c), values.join(", "));
                make(label, Kind::EnumValues, rows(&cond, std::slice::from_ref(&c), None))
            }
        }
    }
}

fn text_like(ty: &LogicalType) -> bool {
    matches!(
        ty,
        LogicalType::Text
            | LogicalType::Varchar { .. }
            | LogicalType::Char { .. }
            | LogicalType::Enum { .. }
            | LogicalType::Uuid
            | LogicalType::Date
            | LogicalType::Time
            | LogicalType::Timestamp { .. }
            | LogicalType::Json
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialect::Capabilities;
    use crate::schema::{PrimaryKey, ReferentialAction, Unique};
    use crate::sql::SqlWriter;
    use crate::version::Version;

    /// Standard SQL, nothing done in place.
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
                native_enums: false,
                rename_rewrites_checks: true,
                rename_constraint: true,
                validate_constraints_separately: false,
                locks_up_front: false,
                roles: false,
                grants_follow_objects: true,
            }
        }
        fn parse_native_type(&self, native: &str) -> LogicalType {
            LogicalType::Native(native.into())
        }
        fn supports_in_place(&self, _: &LogicalOp, _: &Schema) -> bool {
            true
        }
    }

    fn users() -> Schema {
        let mut t = Table::new("users");
        t.columns.insert(
            "id".into(),
            Column { nullable: false, ..Column::new("id", LogicalType::Int { bits: 32 }) },
        );
        t.columns.insert("mail".into(), Column::new("mail", LogicalType::Text));
        t.primary_key = Some(PrimaryKey { columns: vec!["id".into()] });
        let mut s = Schema::default();
        s.tables.insert("users".into(), t);
        s
    }

    fn derived(ops: Vec<LogicalOp>, current: &Schema) -> Vec<Precheck> {
        derive(&LogicalPlan::from_ops(ops), current, &Plain, 5)
    }

    fn query(check: &Precheck) -> (&str, &str) {
        match &check.how {
            How::Query { count, sample, .. } => (count, sample),
            other => panic!("not checked now: {other:?}"),
        }
    }

    #[test]
    fn renamed_columns_are_queried_by_their_current_names() {
        let ops = vec![
            LogicalOp::RenameColumn { table: "users".into(), from: "mail".into(), to: "email".into() },
            LogicalOp::AddUnique {
                table: "users".into(),
                unique: Unique { name: "users_email_key".into(), columns: vec!["email".into()] },
                concurrently: false,
            },
            LogicalOp::AddCheck {
                table: "users".into(),
                check: Check { name: "email_set".into(), expr: "email <> ''".into() },
                validate_separately: false,
            },
        ];
        let checks = derived(ops, &users());
        assert_eq!(checks.len(), 2);
        let (count, sample) = query(&checks[0]);
        assert_eq!(
            count,
            "SELECT count(*), coalesce(sum(n), 0) FROM (SELECT count(*) AS n FROM \"users\" WHERE \"mail\" IS NOT \
             NULL GROUP BY \"mail\" HAVING count(*) > 1) AS ruin_dups"
        );
        assert!(sample.ends_with("ORDER BY count(*) DESC, \"mail\" LIMIT 5"), "{sample}");
        let (count, _) = query(&checks[1]);
        assert_eq!(count, "SELECT count(*) FROM \"users\" WHERE NOT (mail <> '')");
    }

    #[test]
    fn foreign_keys_skip_null_keys_and_new_parents_are_empty() {
        let fk = |ref_table: &str| ForeignKey {
            name: Some("fk".into()),
            columns: vec!["id".into()],
            ref_table: ref_table.into(),
            ref_columns: vec!["id".into()],
            on_delete: ReferentialAction::NoAction,
            on_update: ReferentialAction::NoAction,
        };
        let add = |ref_table: &str| LogicalOp::AddForeignKey {
            table: "users".into(),
            fk: fk(ref_table),
            validate_separately: false,
        };
        let mut current = users();
        current.tables.insert("orgs".into(), Table::new("orgs"));
        let checks = derived(vec![add("orgs")], &current);
        assert_eq!(
            query(&checks[0]).0,
            "SELECT count(*) FROM \"users\" AS ruin_child WHERE ruin_child.\"id\" IS NOT NULL AND NOT EXISTS \
             (SELECT 1 FROM \"orgs\" AS ruin_parent WHERE ruin_parent.\"id\" = ruin_child.\"id\")"
        );
        let checks = derived(vec![add("teams")], &current);
        assert_eq!(
            query(&checks[0]).0,
            "SELECT count(*) FROM \"users\" AS ruin_child WHERE ruin_child.\"id\" IS NOT NULL"
        );

        // Already there (re-added around another change): nothing to check.
        current.tables.get_mut("users").unwrap().foreign_keys.push(fk("orgs"));
        assert!(derived(vec![add("orgs")], &current).is_empty());
    }

    #[test]
    fn rows_the_plan_fills_are_checked_at_apply() {
        let ops = vec![
            LogicalOp::Backfill {
                table: "users".into(),
                column: "mail".into(),
                source: crate::lifecycle::BackfillSource::Sql("'x'".into()),
                key: vec![crate::steps::KeyColumn {
                    name: "id".into(),
                    numeric: true,
                    hex: false,
                    locator: false,
                    foreign: false,
                }],
                batch_size: 100,
                group: Vec::new(),
            },
            LogicalOp::VerifyFilled { table: "users".into(), column: "mail".into() },
            LogicalOp::AlterColumn {
                table: "users".into(),
                from: Column::new("mail", LogicalType::Text),
                to: Column { nullable: false, ..Column::new("mail", LogicalType::Text) },
            },
        ];
        let checks = derived(ops, &users());
        // The verification and the NOT NULL it guards are one constraint.
        assert_eq!(checks.len(), 1, "{checks:?}");
        assert_eq!(checks[0].how, How::AtApply("mail is backfilled by this plan".into()));
    }

    #[test]
    fn new_tables_and_widenings_need_no_check() {
        let mut t = Table::new("fresh");
        t.uniques.insert("u".into(), Unique { name: "u".into(), columns: vec!["a".into()] });
        let ops = vec![
            LogicalOp::CreateTable { table: t },
            LogicalOp::AddUnique {
                table: "fresh".into(),
                unique: Unique { name: "u2".into(), columns: vec!["b".into()] },
                concurrently: false,
            },
            LogicalOp::ReplaceCheck {
                table: "users".into(),
                from: Check { name: "c".into(), expr: "mail IN ('a')".into() },
                to: Check { name: "c".into(), expr: "mail IN ('a', 'b')".into() },
                widening: true,
                validate_separately: false,
            },
        ];
        assert!(derived(ops, &users()).is_empty());
    }

    #[test]
    fn rows_a_rename_rewrites_first_are_not_violations() {
        let rewrite = LogicalOp::RewriteValues {
            table: "users".into(),
            column: "mail".into(),
            r#enum: "e".into(),
            values: vec![("active".into(), "enabled".into())],
            key: vec![crate::steps::KeyColumn {
                name: "id".into(),
                numeric: true,
                hex: false,
                locator: false,
                foreign: false,
            }],
            batch_size: 10,
            feature: None,
            back: false,
        };
        // The column's enum check admits the rewritten value: rows holding it pass.
        let name = crate::planner::enum_check_name("users", "mail");
        let narrow = LogicalOp::ReplaceCheck {
            table: "users".into(),
            from: Check { name: name.clone(), expr: "mail IN ('active', 'enabled')".into() },
            to: Check { name: name.clone(), expr: "mail IN ('enabled')".into() },
            widening: false,
            validate_separately: false,
        };
        let checks = derived(vec![rewrite.clone(), narrow], &users());
        assert_eq!(
            query(&checks[0]).0,
            "SELECT count(*) FROM \"users\" WHERE NOT ((mail IN ('enabled')) OR \"mail\" IN ('active'))"
        );

        // A removed enum value the rows move off is no violation; another one still is.
        let removed = |values: &[&str]| LogicalOp::RecreateEnum {
            from: crate::schema::Enum::new("e", vec!["active".into(), "enabled".into(), "gone".into()]),
            to: crate::schema::Enum::new("e", values.iter().map(|v| v.to_string()).collect()),
            columns: vec![crate::logical::EnumColumn {
                table: "users".into(),
                column: "mail".into(),
                default: None,
            }],
        };
        assert!(derived(vec![rewrite.clone(), removed(&["enabled", "gone"])], &users()).is_empty());
        let checks = derived(vec![rewrite, removed(&["enabled"])], &users());
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].constraint, "mail: enum e drops gone");
    }

    #[test]
    fn reports_counts_and_samples() {
        let check = |kind: Kind, groups: bool| Precheck {
            table: "users".into(),
            constraint: "c".into(),
            kind,
            how: How::Query {
                count: String::new(),
                sample: String::new(),
                columns: vec![
                    SampleColumn { name: "id".into(), key: !groups, quoted: false },
                    SampleColumn { name: "mail".into(), key: false, quoted: true },
                ],
                groups,
            },
        };
        let found = |rows, groups, sample: Vec<Vec<Option<&str>>>| Found {
            rows,
            groups,
            sample: sample
                .into_iter()
                .map(|r| r.into_iter().map(|v| v.map(String::from)).collect())
                .collect(),
        };
        let report = Report {
            checked: vec![
                (
                    check(Kind::Check, false),
                    Ok(found(7, None, vec![vec![Some("1"), Some("it's")], vec![Some("2"), None]])),
                ),
                (
                    check(Kind::Unique, true),
                    Ok(found(2, Some(1), vec![vec![Some("1"), Some("x"), Some("2")]])),
                ),
                (check(Kind::NotNull, false), Ok(found(0, None, vec![]))),
                (check(Kind::NotNull, false), Err("no such column".into())),
            ],
            at_apply: Vec::new(),
            unchecked: Vec::new(),
        };
        assert_eq!(report.violations().len(), 2);
        assert_eq!(
            report.to_string(),
            "Constraint pre-checks against existing rows:\n\
             \x20 FAILS  users: c: 7 rows violate it\n\
             \x20          id = 1: mail = 'it''s'\n\
             \x20          id = 2: mail = NULL\n\
             \x20          ... and 5 more\n\
             \x20 FAILS  users: c: 1 duplicated value across 2 rows\n\
             \x20          id = 1, mail = 'x' (2 rows)\n\
             \x20 ok     users: c\n\
             \x20 ?      users: c: could not check (no such column)\n"
        );
    }
}
