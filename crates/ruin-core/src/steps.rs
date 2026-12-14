//! Data steps: one-off data changes declared with the schema (`step` blocks), run once per
//! database at a chosen point (the next apply, a lifecycle stage, an on/off feature being
//! enabled), recorded in `_ruin_meta`, and optionally verified. Design:
//! `docs/design/data-steps.md`.
//!
//! ruin owns their *ordering* and *verification*; the transform itself is plain SQL (`sql`), a
//! batched in-place update (`set`), or done by the application (`verify` only, a gate).
//!
//! Planning turns each step into one of:
//!
//! - [`LogicalOp::RunStep`], appended after every schema change, backfill and reference row, and
//!   run by [`crate::state::apply`] once the rest of the plan has committed;
//! - [`LogicalOp::VerifyStep`], a check at the start of the plan: a lifecycle feature leaving the
//!   stage a step is attached to waits for the step's `verify` to hold;
//! - nothing: the step is waiting (its feature has not reached its stage), done, or missed.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::dialect::{Database, Dialect};
use crate::error::{Error, Result};
use crate::lifecycle::{DEFAULT_BATCH_SIZE, Stage, Stages};
use crate::logical::LogicalOp;
use crate::planner::Deferred;
use crate::schema::Schema;
use crate::sql::SqlWriter;
use crate::types::LogicalType;

/// `_ruin_meta` keys of step records: `step:<name>`.
pub const RECORD_PREFIX: &str = "step:";

/// A `step` block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataStep {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// When it runs; `None`: on the next apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<Trigger>,
    pub action: Action,
    /// A query returning one boolean: checked after the step runs (a false result aborts and the
    /// step is not recorded), and, for a step attached to a lifecycle stage, before the feature
    /// leaves that stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify: Option<String>,
    /// Steps that must have run first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<String>,
    /// Constraints and indexes (`unique.<name>`, `index.<name>`, `check.<name>`,
    /// `foreign_key.<name>`) the step prepares the data for: when a plan adds one of them to a
    /// table that already exists, the step runs before the plan's schema changes rather than
    /// after them (a dedupe before a unique key, say).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub before: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Trigger {
    /// When lifecycle `feature` reaches `stage`, after that move's schema changes and backfills.
    Stage { feature: String, stage: Stage },
    /// Once on/off `feature` is enabled (`enabled` is its value in this run).
    Flag { feature: String, enabled: bool },
}

impl fmt::Display for Trigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Trigger::Stage { feature, stage } => write!(f, "{feature}.{stage}"),
            Trigger::Flag { feature, .. } => f.write_str(feature),
        }
    }
}

impl Trigger {
    pub fn feature(&self) -> &str {
        match self {
            Trigger::Stage { feature, .. } | Trigger::Flag { feature, .. } => feature,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    /// Run-once SQL, in one transaction with its record.
    Sql { sql: String },
    /// `UPDATE table SET ... [WHERE filter]`, in batches by primary key.
    Set {
        table: String,
        set: Vec<(String, SetValue)>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filter: Option<String>,
        /// As written; `None` means [`DEFAULT_BATCH_SIZE`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        batch_size: Option<u32>,
    },
    /// Nothing to run: the application does the transform, `verify` says when it is done.
    Verify,
}

/// A value assigned by `set`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum SetValue {
    Sql(String),
    Null,
    Bool(bool),
    Number(String),
    Text(String),
}

impl SetValue {
    fn to_sql<D: SqlWriter + ?Sized>(&self, d: &D) -> String {
        match self {
            SetValue::Sql(s) if crate::sql::strip_wrapping_parens(s.trim()) != s.trim() => {
                s.trim().to_string()
            }
            SetValue::Sql(s) => format!("({})", s.trim()),
            SetValue::Null => "NULL".into(),
            SetValue::Bool(true) => "TRUE".into(),
            SetValue::Bool(false) => "FALSE".into(),
            SetValue::Number(n) => n.clone(),
            SetValue::Text(s) => d.quote_literal(s),
        }
    }
}

impl fmt::Display for SetValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SetValue::Sql(s) => f.write_str(s),
            SetValue::Null => f.write_str("null"),
            SetValue::Bool(b) => write!(f, "{b}"),
            SetValue::Number(n) => f.write_str(n),
            SetValue::Text(s) => write!(f, "{s:?}"),
        }
    }
}

/// A column a batched step orders and resumes by.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyColumn {
    pub name: String,
    /// Compared with bare numbers rather than string literals.
    #[serde(default)]
    pub numeric: bool,
    /// Binary: read back as hex (`SqlWriter::hex_read`) and written as a hex literal.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hex: bool,
    /// The engine's row id (`rowid`), not a declared column: written unquoted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub locator: bool,
    /// Of a type the schema files name natively (an extension's, like `citext`): compared with
    /// the operator its name resolves to, not the catalog's (`SqlWriter::key_op`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub foreign: bool,
}

/// Whether `ty` is a type only the engine knows (an extension's), compared by name (see
/// [`KeyColumn::foreign`]).
pub fn foreign_type(ty: &LogicalType) -> bool {
    match ty {
        LogicalType::Native(name) => !catalog_type(name),
        _ => false,
    }
}

/// Whether a native type name (`varchar(20)`, `timestamp with time zone`, `int4[]`) names one of
/// Postgres's own types, whose operators `pg_catalog` has (round 4 verification: such keys went
/// through bare operators). Anything else (an extension's `citext`, a domain) is foreign.
fn catalog_type(name: &str) -> bool {
    const BUILTIN: &[&str] = &[
        "bigint",
        "bigserial",
        "bit",
        "bit varying",
        "bool",
        "boolean",
        "bpchar",
        "bytea",
        "char",
        "character",
        "character varying",
        "cidr",
        "date",
        "decimal",
        "double precision",
        "float4",
        "float8",
        "inet",
        "int",
        "int2",
        "int4",
        "int8",
        "integer",
        "interval",
        "json",
        "jsonb",
        "macaddr",
        "macaddr8",
        "money",
        "name",
        "numeric",
        "oid",
        "real",
        "serial",
        "smallint",
        "smallserial",
        "text",
        "time",
        "time with time zone",
        "time without time zone",
        "timestamp",
        "timestamp with time zone",
        "timestamp without time zone",
        "timestamptz",
        "timetz",
        "tsquery",
        "tsvector",
        "uuid",
        "varbit",
        "varchar",
        "xml",
    ];
    let name = name.trim().to_ascii_lowercase();
    let name = name.strip_prefix("pg_catalog.").unwrap_or(&name);
    let name = name.trim_end_matches("[]").trim();
    // The type modifier goes, wherever it sits (`varchar(20)`, `timestamp(3) with time zone`).
    let base: String = {
        let mut out = String::new();
        let mut depth = 0;
        for c in name.chars() {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ if depth == 0 => out.push(c),
                _ => {}
            }
        }
        out.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    BUILTIN.contains(&base.as_str())
}

#[cfg(test)]
mod catalog_type_tests {
    #[test]
    fn natively_named_builtins_are_the_catalogs() {
        for name in [
            "varchar(20)",
            "VARCHAR(20)",
            "timestamp(3) with time zone",
            "int4[]",
            "pg_catalog.uuid",
            "numeric(10, 2)",
        ] {
            assert!(super::catalog_type(name), "{name}");
        }
        for name in ["citext", "ltree", "public.email", "hstore"] {
            assert!(!super::catalog_type(name), "{name}");
        }
    }
}

/// Operator `op` for comparing `key` (see [`SqlWriter::key_op`]).
fn key_cmp<D: SqlWriter + ?Sized>(d: &D, key: &[KeyColumn], op: &str) -> String {
    d.key_op(op, key.iter().any(|k| k.foreign))
}

/// How a key column's values read back are written into the next batch's SQL (see
/// `SqlWriter::key_repr`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyRepr {
    /// A bare number.
    Number,
    /// A quoted string the engine converts to the column's type.
    Text,
    /// Read as hex, written as a hex literal (binary columns).
    Hex,
}

/// What `_ruin_meta` holds about a step on one database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepRecord {
    /// [`fingerprint`] of the definition that ran.
    pub fingerprint: String,
    pub status: RecordStatus,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    #[serde(default)]
    pub rows: u64,
    #[serde(default)]
    pub batches: u64,
    /// A batched step's progress: the key of the last row of the last committed batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_key: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordStatus {
    /// Some batches committed; the next apply resumes after `last_key`.
    Running,
    Done,
    /// Ran ahead of the schema changes, which then failed on the constraint it prepared (see
    /// [`reopen`]): the next apply runs it again, over the rows it already changed.
    Reopened,
}

/// Identifies what a step does: its SQL, or its table, assignments and filter. Not its
/// description, ordering, trigger, batch size or verify query, which may change after it ran
/// without making it a different step.
pub fn fingerprint(step: &DataStep) -> String {
    let what = match &step.action {
        Action::Sql { sql } => serde_json::json!({ "sql": sql.trim() }),
        Action::Set { table, set, filter, .. } => {
            serde_json::json!({ "table": table, "set": set, "where": filter.as_deref().map(str::trim) })
        }
        Action::Verify => serde_json::json!({ "verify": step.verify.as_deref().map(str::trim) }),
    };
    Sha256::digest(what.to_string().as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// Steps in the order they run: each after the steps its `after` names, otherwise by name.
pub fn order(steps: &BTreeMap<String, DataStep>) -> std::result::Result<Vec<&DataStep>, String> {
    for step in steps.values() {
        for dep in &step.after {
            if !steps.contains_key(dep) {
                return Err(format!("step {}: `after` names step {dep}, which is not declared", step.name));
            }
            if dep == &step.name {
                return Err(format!("step {}: `after` names the step itself", step.name));
            }
        }
    }
    let mut placed: BTreeSet<&str> = BTreeSet::new();
    let mut out = Vec::new();
    while out.len() < steps.len() {
        let next = steps.values().find(|s| {
            !placed.contains(s.name.as_str()) && s.after.iter().all(|d| placed.contains(d.as_str()))
        });
        match next {
            Some(step) => {
                placed.insert(&step.name);
                out.push(step);
            }
            None => {
                let stuck: Vec<&str> =
                    steps.keys().map(String::as_str).filter(|n| !placed.contains(n)).collect();
                return Err(format!("steps {}: their `after` lists form a cycle", stuck.join(", ")));
            }
        }
    }
    Ok(out)
}

/// The first of `DELETE`, `TRUNCATE` or `DROP` used as a keyword in `sql` (outside strings and
/// comments), which makes the step a data-loss change. Not a parser: SQL that does not tokenize
/// is searched for the words.
pub fn deletes_data(sql: &str) -> Option<&'static str> {
    use sqlparser::keywords::Keyword;
    use sqlparser::tokenizer::{Token, Tokenizer};
    let dialect = sqlparser::dialect::GenericDialect {};
    match Tokenizer::new(&dialect, sql).tokenize() {
        Ok(tokens) => tokens.iter().find_map(|t| match t {
            Token::Word(w) if w.quote_style.is_none() => match w.keyword {
                Keyword::DELETE => Some("DELETE"),
                Keyword::TRUNCATE => Some("TRUNCATE"),
                Keyword::DROP => Some("DROP"),
                _ => None,
            },
            _ => None,
        }),
        Err(_) => {
            let upper = sql.to_ascii_uppercase();
            let words: BTreeSet<&str> =
                upper.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').collect();
            ["DELETE", "TRUNCATE", "DROP"].into_iter().find(|w| words.contains(w))
        }
    }
}

/// Where a step stands on one database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub enum Status {
    /// Not due yet: why.
    Waiting(String),
    /// Runs on this apply.
    Pending,
    /// Interrupted after some batches; this apply resumes after the last one.
    Resume { batches: u64, rows: u64 },
    /// Interrupted, and its definition changed since: this apply starts it over.
    Restart,
    /// Ran ahead of a constraint that then failed to go in: this apply runs it again, and what
    /// the first run changed is still changed.
    Rerun,
    /// A verify-only step checked by this apply, done once it holds.
    Check,
    /// A verify-only step at its stage: checked when the feature leaves it.
    AwaitingGate,
    Done {
        at: String,
        rows: u64,
        /// The definition changed after it ran (it will not run again).
        changed: bool,
    },
    /// Will not run on this database: its feature moved past the stage without it.
    Missed(String),
    /// Has not (fully) run, but its feature is leaving its stage: the move is refused.
    Blocked(String),
}

impl Status {
    /// Whether this apply runs or checks the step.
    pub fn is_due(&self) -> bool {
        matches!(
            self,
            Status::Pending | Status::Resume { .. } | Status::Restart | Status::Rerun | Status::Check
        )
    }
}

/// A step and where it stands, for plans and `ruin features`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepState {
    pub name: String,
    /// `feature.stage` or `feature`, if attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    pub status: Status,
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Status::Waiting(why) => write!(f, "waiting: {why}"),
            Status::Pending => f.write_str("pending: runs on the next apply"),
            Status::Resume { batches, rows } => {
                write!(f, "interrupted after batch {batches} ({rows} rows): the next apply resumes it")
            }
            Status::Restart => f.write_str("interrupted, and changed since: the next apply starts it over"),
            Status::Rerun => f.write_str(
                "reopened: ran before a constraint that then failed to go in; the next apply runs it again, \
                 over the rows its first run changed",
            ),
            Status::Check => f.write_str("pending: the next apply checks its verify"),
            Status::AwaitingGate => {
                f.write_str("waiting for its verify, checked when the feature leaves its stage")
            }
            Status::Done { at, rows, changed } => {
                write!(f, "done {}", crate::identity::display_time(at))?;
                if *rows > 0 {
                    write!(f, ", {rows} rows")?;
                }
                if *changed {
                    f.write_str(" (changed since; will not run again)")?;
                }
                Ok(())
            }
            Status::Missed(why) | Status::Blocked(why) => f.write_str(why),
        }
    }
}

/// Where each step stands on a database whose records are `records` and lifecycle stages
/// `recorded`, when applying the target stages `targets`. In run order.
pub fn statuses(
    steps: &BTreeMap<String, DataStep>,
    records: &BTreeMap<String, StepRecord>,
    targets: &Stages,
    recorded: &Stages,
) -> std::result::Result<Vec<StepState>, String> {
    statuses_with(steps, records, targets, recorded, None)
}

/// [`statuses`], knowing which constraints and indexes (by name) the database has once the plan
/// ran: a step whose `before` names only constraints it won't have waits for one of them (a
/// clean-up for a key a flag keeps off must run when the key is added, not now).
pub fn statuses_with(
    steps: &BTreeMap<String, DataStep>,
    records: &BTreeMap<String, StepRecord>,
    targets: &Stages,
    recorded: &Stages,
    constraints: Option<&BTreeSet<String>>,
) -> std::result::Result<Vec<StepState>, String> {
    let mut out: Vec<StepState> = Vec::new();
    for step in order(steps)? {
        let record = records.get(&step.name);
        let mut status = status(step, record, targets, recorded, &out);
        if let Some(present) = constraints
            && !step.before.is_empty()
            && status.is_due()
            && !step.before.iter().any(|b| present.contains(target_name(b)))
        {
            status = Status::Waiting(format!(
                "runs before {} is added; the database does not have it, and this plan does not add it",
                step.before.join(" or ")
            ));
        }
        out.push(StepState {
            name: step.name.clone(),
            when: step.when.as_ref().map(ToString::to_string),
            status,
        });
    }
    Ok(out)
}

fn status(
    step: &DataStep,
    record: Option<&StepRecord>,
    targets: &Stages,
    recorded: &Stages,
    earlier: &[StepState],
) -> Status {
    if let Some(rec) = record.filter(|r| r.status == RecordStatus::Done) {
        return Status::Done {
            at: rec.finished_at.clone().unwrap_or_else(|| rec.started_at.clone()),
            rows: rec.rows,
            changed: rec.fingerprint != fingerprint(step) && step.action != Action::Verify,
        };
    }
    let running = record.filter(|r| r.status == RecordStatus::Running);
    let reopened = record.is_some_and(|r| r.status == RecordStatus::Reopened);
    let mut at_stage = false;
    match &step.when {
        None => {}
        Some(Trigger::Flag { feature, enabled: false }) => {
            return Status::Waiting(format!("runs once feature {feature} is enabled"));
        }
        Some(Trigger::Flag { .. }) => {}
        Some(Trigger::Stage { feature, stage }) => {
            let target = targets.get(feature).copied().unwrap_or(Stage::Off);
            let have = recorded.get(feature).copied().unwrap_or(Stage::Off);
            if target < *stage {
                let db =
                    if have != target { format!(" (the database recorded {have})") } else { String::new() };
                return Status::Waiting(format!(
                    "runs when {feature} reaches {stage}; this run targets {target}{db}"
                ));
            }
            if target > *stage {
                if have == *stage {
                    return match (&step.action, running) {
                        (Action::Verify, _) => Status::Check,
                        _ if reopened => Status::Blocked(format!(
                            "{feature} cannot leave {stage}: step {} ran, but the constraint it prepares failed to go \
                             in, so it runs again. Apply at {stage} again first",
                            step.name
                        )),
                        (_, Some(_)) => Status::Blocked(format!(
                            "{feature} cannot leave {stage}: step {} was interrupted. Apply at {stage} again to \
                             finish it first",
                            step.name
                        )),
                        _ => Status::Blocked(format!(
                            "{feature} cannot leave {stage}: step {} (attached to {feature}.{stage}) has not run on \
                             this database. Apply at {stage} first so it runs, or remove the step",
                            step.name
                        )),
                    };
                }
                return if have < *stage {
                    Status::Missed(format!(
                        "skipped: {feature} moves from {have} to {target}, past {stage}, in one apply"
                    ))
                } else {
                    Status::Missed(format!("not run: {feature} was already past {stage} ({have})"))
                };
            }
            at_stage = true;
        }
    }
    for dep in &step.after {
        let Some(state) = earlier.iter().find(|s| &s.name == dep) else { continue };
        let satisfied = matches!(state.status, Status::Done { .. }) || state.status.is_due();
        if !satisfied {
            return Status::Waiting(format!("runs after step {dep}, which has not run"));
        }
    }
    match (&step.action, running) {
        (Action::Verify, _) if at_stage => Status::AwaitingGate,
        (Action::Verify, _) => Status::Check,
        _ if reopened => Status::Rerun,
        (_, Some(rec)) if rec.fingerprint == fingerprint(step) => {
            Status::Resume { batches: rec.batches, rows: rec.rows }
        }
        (_, Some(_)) => Status::Restart,
        _ => Status::Pending,
    }
}

/// The constraint or index name a `before` entry names (`unique.users_email_key` →
/// `users_email_key`).
pub fn target_name(target: &str) -> &str {
    target.split_once('.').map_or(target, |(_, name)| name)
}

/// Planned step operations: gate checks for the front of the plan, steps to run at its end.
#[derive(Debug, Default)]
pub struct Planned {
    pub checks: Vec<LogicalOp>,
    pub runs: Vec<LogicalOp>,
    pub deferred: Vec<Deferred>,
    pub states: Vec<StepState>,
}

/// Plans `desired`'s steps against the records read into `current`. Steps attached to a feature
/// in `held_back` (its move to contract is not recorded because its drops were deferred) are
/// deferred too, as are steps that delete data when `defer_destructive`, and steps after those.
#[allow(clippy::too_many_arguments)]
pub fn plan(
    current: &Schema,
    desired: &Schema,
    dialect: &dyn Dialect,
    targets: &Stages,
    recorded: &Stages,
    defer_destructive: bool,
    held_back: &[String],
    added: &BTreeSet<String>,
    constraints: &BTreeSet<String>,
) -> Result<Planned> {
    let states = statuses_with(&desired.steps, &current.step_records, targets, recorded, Some(constraints))
        .map_err(Error::Schema)?;
    let blocked: Vec<String> = states
        .iter()
        .filter_map(|s| match &s.status {
            Status::Blocked(why) => Some(why.clone()),
            _ => None,
        })
        .collect();
    if !blocked.is_empty() {
        return Err(Error::Schema(blocked.join("\n")));
    }
    let mut out = Planned::default();
    let mut deferred_names: BTreeSet<&str> = BTreeSet::new();
    for state in &states {
        let step = &desired.steps[&state.name];
        // A lifecycle feature leaving the stage this step is attached to waits for its verify.
        if let (Some(Trigger::Stage { feature, stage }), Some(verify)) = (&step.when, &step.verify) {
            let target = targets.get(feature).copied().unwrap_or(Stage::Off);
            let have = recorded.get(feature).copied().unwrap_or(Stage::Off);
            if have == *stage && target > *stage {
                out.checks.push(LogicalOp::VerifyStep {
                    name: step.name.clone(),
                    verify: verify.clone(),
                    gate: Some((feature.clone(), *stage)),
                    completes: state.status == Status::Check,
                    description: step.description.clone(),
                });
                continue;
            }
        }
        match &state.status {
            Status::Check => out.checks.push(LogicalOp::VerifyStep {
                name: step.name.clone(),
                verify: step.verify.clone().unwrap_or_default(),
                gate: None,
                completes: true,
                description: step.description.clone(),
            }),
            Status::Pending | Status::Resume { .. } | Status::Restart | Status::Rerun => {
                let deletes = match &step.action {
                    Action::Sql { sql } => deletes_data(sql),
                    _ => None,
                };
                let held = match &step.when {
                    Some(Trigger::Stage { feature, stage }) if held_back.contains(feature) => {
                        let have = recorded.get(feature).copied().unwrap_or(Stage::Off);
                        Some(format!(
                            "{feature}'s move to {stage} is held back with its deferred drops; it stays at {have}"
                        ))
                    }
                    _ => None,
                };
                let reason = match (deletes, held) {
                    (Some(word), _) if defer_destructive => {
                        Some(format!("deletes data: its SQL uses {word}"))
                    }
                    (_, Some(why)) => Some(why),
                    _ => step
                        .after
                        .iter()
                        .find(|d| deferred_names.contains(d.as_str()))
                        .map(|d| format!("runs after step {d}, which is deferred")),
                };
                if let Some(reason) = reason {
                    deferred_names.insert(&step.name);
                    out.deferred.push(Deferred::Step { name: step.name.clone(), reason });
                    continue;
                }
                // Ahead of the schema changes when the plan adds a constraint it prepares for.
                let before_ddl = step.before.iter().any(|b| added.contains(b));
                if before_ddl
                    && let Some(dep) = step.after.iter().find(|d| {
                        out.runs.iter().any(|r| {
                            matches!(r, LogicalOp::RunStep { step: s, before_ddl: false, .. } if s.name == **d)
                        })
                    })
                {
                    return Err(Error::Schema(format!(
                        "step {}: runs before the schema changes (this plan adds {}), but it runs after step \
                         {dep}, which runs after them. Give step {dep} the same `before`, or apply them separately",
                        step.name,
                        step.before.iter().filter(|b| added.contains(*b)).cloned().collect::<Vec<_>>().join(", ")
                    )));
                }
                let (key, batch_size) = batching(step, current, desired, dialect, before_ddl)?;
                let resume = match &state.status {
                    Status::Resume { batches, rows } => Some((*batches, *rows)),
                    _ => None,
                };
                let rerun = state.status == Status::Rerun;
                out.runs.push(LogicalOp::RunStep {
                    step: step.clone(),
                    key,
                    batch_size,
                    resume,
                    before_ddl,
                    rerun,
                });
            }
            _ => {}
        }
    }
    out.states = states;
    Ok(out)
}

/// How a `set` step walks its table: by primary key, else the engine's stable row id (SQLite
/// `rowid`), else (no `batch_size` written) in one statement.
fn batching(
    step: &DataStep,
    current: &Schema,
    desired: &Schema,
    dialect: &dyn Dialect,
    before_ddl: bool,
) -> Result<(Vec<KeyColumn>, Option<u32>)> {
    let Action::Set { table, batch_size, .. } = &step.action else { return Ok((Vec::new(), None)) };
    // A step ahead of the schema changes walks the table as it is.
    let (first, second) = if before_ddl { (current, desired) } else { (desired, current) };
    let Some(t) = first.tables.get(table).or_else(|| second.tables.get(table)) else {
        return Err(Error::Schema(format!("step {}: table {table} does not exist", step.name)));
    };
    if let Some(pk) = &t.primary_key {
        return Ok((key_columns(t, &pk.columns), Some(batch_size.unwrap_or(DEFAULT_BATCH_SIZE))));
    }
    if let Some(locator) = dialect.stable_row_id() {
        let key = vec![KeyColumn {
            name: locator.into(),
            numeric: true,
            hex: false,
            locator: true,
            foreign: false,
        }];
        return Ok((key, Some(batch_size.unwrap_or(DEFAULT_BATCH_SIZE))));
    }
    if batch_size.is_some() {
        return Err(Error::Schema(format!(
            "step {}: table {table} has no primary key to batch by. Remove `batch_size` to run the update as \
             one statement, or give the table a primary key",
            step.name
        )));
    }
    Ok((Vec::new(), None))
}

/// `columns` of `table` as a key to walk it by (see `batching`).
pub fn key_columns(table: &crate::schema::Table, columns: &[String]) -> Vec<KeyColumn> {
    columns
        .iter()
        .map(|c| KeyColumn {
            name: c.clone(),
            numeric: table.columns.get(c).is_some_and(|col| is_integer(&col.ty)),
            hex: false,
            locator: false,
            foreign: table.columns.get(c).is_some_and(|col| foreign_type(&col.ty)),
        })
        .collect()
}

/// The key a batched change filling `filled` walks a table by: its primary key as the database
/// has it now (`current`), whose columns hold values already, if the plan keeps those columns;
/// else the wanted one (`desired`), if its columns exist now and do not include `filled`. Each
/// column is written back as the type it has after the plan's DDL (which runs first). Empty:
/// nothing to walk by, or a key column the engine cannot walk (see `SqlWriter::key_repr`); the
/// change then falls back to `SqlWriter::walk_key`'s choice.
pub fn walk_key<D: SqlWriter + ?Sized>(
    dialect: &D,
    current: Option<&crate::schema::Table>,
    desired: Option<&crate::schema::Table>,
    filled: &[&str],
) -> Vec<KeyColumn> {
    let usable = |t: &crate::schema::Table, other: Option<&crate::schema::Table>| {
        let pk = t.primary_key.as_ref()?;
        let ok = pk
            .columns
            .iter()
            .all(|c| !filled.contains(&c.as_str()) && other.is_none_or(|o| o.columns.contains_key(c)));
        ok.then(|| pk.columns.clone())
    };
    let Some(names) =
        current.and_then(|t| usable(t, desired)).or_else(|| desired.and_then(|t| usable(t, current)))
    else {
        return Vec::new();
    };
    let typed = |c: &str| {
        desired
            .and_then(|t| t.columns.get(c))
            .or_else(|| current.and_then(|t| t.columns.get(c)))
            .map(|col| &col.ty)
    };
    names
        .iter()
        .map(|c| {
            let ty = typed(c)?;
            let repr = dialect.key_repr(ty)?;
            Some(KeyColumn {
                name: c.clone(),
                numeric: repr == KeyRepr::Number,
                hex: repr == KeyRepr::Hex,
                locator: false,
                foreign: foreign_type(ty),
            })
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default()
}

fn is_integer(ty: &LogicalType) -> bool {
    matches!(ty, LogicalType::Int { .. })
}

// ---------------------------------------------------------------------------------------------
// SQL

/// The verify query as one value, 1 when it holds and 0 otherwise (also for NULL).
pub fn verify_query(verify: &str) -> String {
    format!("SELECT CASE WHEN ({}) THEN 1 ELSE 0 END", verify.trim().trim_end_matches(';').trim())
}

fn key_expr<D: SqlWriter + ?Sized>(d: &D, key: &[KeyColumn]) -> String {
    let cols: Vec<String> =
        key.iter().map(|k| if k.locator { k.name.clone() } else { d.quote_ident(&k.name) }).collect();
    if cols.len() == 1 { cols[0].clone() } else { format!("({})", cols.join(", ")) }
}

/// A key read back from the database as a SQL value.
pub fn key_literal<D: SqlWriter + ?Sized>(d: &D, key: &[KeyColumn], values: &[String]) -> String {
    let lits = key_literals(d, key, values);
    if lits.len() == 1 { lits[0].clone() } else { format!("({})", lits.join(", ")) }
}

/// A key read back from the database, as one SQL value per column.
pub fn key_literals<D: SqlWriter + ?Sized>(d: &D, key: &[KeyColumn], values: &[String]) -> Vec<String> {
    key.iter()
        .zip(values)
        .map(|(k, v)| {
            let integer = v.strip_prefix('-').unwrap_or(v);
            if k.hex && v.bytes().all(|b| b.is_ascii_hexdigit()) {
                d.hex_literal(v)
            } else if k.numeric && !integer.is_empty() && integer.bytes().all(|b| b.is_ascii_digit()) {
                v.clone()
            } else {
                d.quote_literal(v)
            }
        })
        .collect()
}

fn conditions(parts: Vec<String>) -> String {
    if parts.is_empty() { String::new() } else { format!(" WHERE {}", parts.join(" AND ")) }
}

fn filter_part(filter: Option<&str>) -> Option<String> {
    filter.map(|f| format!("({})", f.trim()))
}

/// The keys of the next batch: rows after `after` (a key literal) matching `filter`, in key order.
pub fn batch_select<D: SqlWriter + ?Sized>(
    d: &D,
    table: &str,
    key: &[KeyColumn],
    filter: Option<&str>,
    after: Option<&str>,
    limit: u32,
) -> String {
    let k = key_expr(d, key);
    let cols: Vec<String> =
        key.iter().map(|c| if c.locator { c.name.clone() } else { d.quote_ident(&c.name) }).collect();
    let gt = key_cmp(d, key, ">");
    let mut parts: Vec<String> = after.map(|a| format!("{k} {gt} {a}")).into_iter().collect();
    parts.extend(filter_part(filter));
    format!(
        "SELECT {} FROM {}{} ORDER BY {} LIMIT {limit}",
        cols.join(", "),
        d.quote_ident(table),
        conditions(parts),
        cols.join(", ")
    )
}

fn set_clause<D: SqlWriter + ?Sized>(d: &D, set: &[(String, SetValue)]) -> String {
    set.iter().map(|(c, v)| format!("{} = {}", d.quote_ident(c), v.to_sql(d))).collect::<Vec<_>>().join(", ")
}

/// One batch: the rows with keys in `(after, upto]` matching `filter`.
pub fn batch_update<D: SqlWriter + ?Sized>(
    d: &D,
    table: &str,
    set: &[(String, SetValue)],
    key: &[KeyColumn],
    filter: Option<&str>,
    after: Option<&str>,
    upto: &str,
) -> String {
    let k = key_expr(d, key);
    let (gt, le) = (key_cmp(d, key, ">"), key_cmp(d, key, "<="));
    let mut parts: Vec<String> = after.map(|a| format!("{k} {gt} {a}")).into_iter().collect();
    parts.push(format!("{k} {le} {upto}"));
    parts.extend(filter_part(filter));
    format!("UPDATE {} SET {}{}", d.quote_ident(table), set_clause(d, set), conditions(parts))
}

/// The whole update in one statement (a table without a key to batch by).
pub fn update_all<D: SqlWriter + ?Sized>(
    d: &D,
    table: &str,
    set: &[(String, SetValue)],
    filter: Option<&str>,
) -> String {
    format!(
        "UPDATE {} SET {}{}",
        d.quote_ident(table),
        set_clause(d, set),
        conditions(filter_part(filter).into_iter().collect())
    )
}

/// What a check step says when its verify does not hold.
pub fn verify_message(name: &str, gate: Option<&(String, Stage)>, description: Option<&str>) -> String {
    let what = match gate {
        Some((feature, stage)) => {
            format!("step {name}: verify does not hold, so {feature} cannot leave {stage}")
        }
        None => format!("step {name}: verify does not hold yet"),
    };
    match description {
        Some(d) => format!("{what} ({d})"),
        None => what,
    }
}

// ---------------------------------------------------------------------------------------------
// Running

/// One unit of a step, run by [`Database::run_step_unit`]: `sql`, then `check` (a query that
/// must return 1, else the unit rolls back with `message`), then `_ruin_meta`'s `key` set to
/// `record(rows changed)`, all in one transaction (MySQL commits DDL inside `sql` on its own).
pub struct StepUnit<'a> {
    pub sql: Option<&'a str>,
    /// `sql` is a single statement (rows changed are counted exactly).
    pub single: bool,
    /// (query, message)
    pub check: Option<(&'a str, &'a str)>,
    pub key: &'a str,
    pub record: &'a dyn Fn(u64) -> String,
    /// Set by the driver: how many times it ran the unit again after a lock timeout or a
    /// deadlock rolled it back (see `locks::Retries`), for `ExecReport`.
    pub retried: std::cell::Cell<crate::locks::Retried>,
}

/// What running a step did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepOutcome {
    pub name: String,
    pub rows: u64,
    pub batches: u64,
    /// Batches that an earlier, interrupted apply had committed.
    pub resumed_after: Option<u64>,
    /// Units run again after a lock timeout or a deadlock rolled them back (see
    /// [`StepUnit::retried`]).
    pub retried: crate::locks::Retried,
}

/// A record of `step` having run, for offline plans (`ruin diff`), where the `from` side's steps
/// count as run.
pub fn assume_ran(step: &DataStep) -> StepRecord {
    StepRecord {
        fingerprint: fingerprint(step),
        status: RecordStatus::Done,
        started_at: String::new(),
        finished_at: None,
        rows: 0,
        batches: 0,
        last_key: None,
    }
}

/// What `Database::execute` says when handed part of a data step, which only
/// [`crate::state::apply`] runs.
pub fn data_step_error(node: usize) -> Error {
    Error::Database(format!("internal: step #{node} is part of a data step, which state::apply runs"))
}

/// Every step record in the database.
pub fn read_records(db: &mut dyn Database) -> Result<BTreeMap<String, StepRecord>> {
    db.read_meta_prefix(RECORD_PREFIX)?
        .into_iter()
        .map(|(key, json)| {
            let name = key[RECORD_PREFIX.len()..].to_string();
            serde_json::from_str(&json)
                .map(|r| (name, r))
                .map_err(|e| Error::Database(format!("corrupt {}.{key}: {e}", crate::state::META_TABLE)))
        })
        .collect()
}

/// Reopens a step that ran ahead of the schema changes when the constraint it prepared then
/// failed to go in: the next apply runs it again before the constraint rather than skipping it
/// as done. Its rows stay changed, so the step must be safe to run twice (a clean-up finds less
/// to do the second time); plans say so (`! runs again`).
pub fn reopen(db: &mut dyn Database, step: &str) -> Result<()> {
    let Some(mut record) = read_records(db)?.remove(step) else { return Ok(()) };
    record.status = RecordStatus::Reopened;
    record.finished_at = None;
    record.last_key = None;
    record.rows = 0;
    record.batches = 0;
    db.write_meta(
        &format!("{RECORD_PREFIX}{step}"),
        &serde_json::to_string(&record).expect("record serializes"),
    )
}

/// Marks a verify-only step done (its verify held at a check in this apply).
pub fn record_checked(db: &mut dyn Database, step: &str, verify: &str) -> Result<()> {
    let now = now();
    let record = StepRecord {
        fingerprint: fingerprint(&DataStep {
            name: step.into(),
            description: None,
            when: None,
            action: Action::Verify,
            verify: Some(verify.into()),
            after: Vec::new(),
            before: Vec::new(),
        }),
        status: RecordStatus::Done,
        started_at: now.clone(),
        finished_at: Some(now),
        rows: 0,
        batches: 0,
        last_key: None,
    };
    db.write_meta(
        &format!("{RECORD_PREFIX}{step}"),
        &serde_json::to_string(&record).expect("record serializes"),
    )
}

fn now() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    crate::identity::rfc3339(secs)
}

/// Runs a step (a [`LogicalOp::RunStep`]) and records it. A batched step commits each batch with
/// its progress, resuming after the last committed batch of an interrupted run of the same
/// definition; the verify runs after the last batch, and only then is the step recorded done.
pub fn run(
    db: &mut dyn Database,
    step: &DataStep,
    key: &[KeyColumn],
    batch_size: Option<u32>,
) -> Result<StepOutcome> {
    let record_key = format!("{RECORD_PREFIX}{}", step.name);
    let fp = fingerprint(step);
    let previous = read_records(db)?.remove(&step.name);
    let mut outcome = StepOutcome {
        name: step.name.clone(),
        rows: 0,
        batches: 0,
        resumed_after: None,
        retried: Default::default(),
    };
    let count = |outcome: &mut StepOutcome, unit: &StepUnit<'_>| {
        let r = unit.retried.get();
        outcome.retried.lock_timeouts += r.lock_timeouts;
        outcome.retried.deadlocks += r.deadlocks;
    };
    if previous.as_ref().is_some_and(|r| r.status == RecordStatus::Done) {
        // Run by someone else since this plan was made.
        return Ok(outcome);
    }
    let resumed = previous.filter(|r| r.fingerprint == fp);
    let started = resumed.as_ref().map_or_else(now, |r| r.started_at.clone());
    let verify = step.verify.as_deref().map(verify_query);
    let message =
        format!("step {}: verify does not hold after it ran, so it is not recorded as done", step.name);
    let check = verify.as_deref().map(|q| (q, message.as_str()));
    let record = |status, rows, batches, last_key: Option<Vec<String>>| {
        let rec = StepRecord {
            fingerprint: fp.clone(),
            status,
            started_at: started.clone(),
            finished_at: (status == RecordStatus::Done).then(now),
            rows,
            batches,
            last_key,
        };
        serde_json::to_string(&rec).expect("record serializes")
    };
    match &step.action {
        Action::Verify => {}
        Action::Sql { sql } => {
            let done = |rows| record(RecordStatus::Done, rows, 0, None);
            let unit = StepUnit {
                sql: Some(sql),
                single: false,
                check,
                key: &record_key,
                record: &done,
                retried: Default::default(),
            };
            let ran = db.run_step_unit(&unit);
            count(&mut outcome, &unit);
            outcome.rows = ran?;
        }
        Action::Set { table, set, filter, .. } => match batch_size {
            None => {
                let sql = update_all(db.dialect(), table, set, filter.as_deref());
                let done = |rows| record(RecordStatus::Done, rows, 1, None);
                let unit = StepUnit {
                    sql: Some(&sql),
                    single: true,
                    check,
                    key: &record_key,
                    record: &done,
                    retried: Default::default(),
                };
                let ran = db.run_step_unit(&unit);
                count(&mut outcome, &unit);
                outcome.rows = ran?;
                outcome.batches = 1;
            }
            Some(limit) => {
                let mut last = resumed.as_ref().and_then(|r| r.last_key.clone());
                if let Some(r) = &resumed {
                    outcome.rows = r.rows;
                    outcome.batches = r.batches;
                    outcome.resumed_after = Some(r.batches);
                }
                let label = format!("step {}", step.name);
                loop {
                    let after = last.as_ref().map(|l| key_literal(db.dialect(), key, l));
                    let select =
                        batch_select(db.dialect(), table, key, filter.as_deref(), after.as_deref(), limit);
                    let found = db.query_rows(&select)?;
                    let Some(end) = found.last() else { break };
                    let end: Vec<String> = end
                        .iter()
                        .map(|v| {
                            v.clone().ok_or_else(|| {
                                Error::Database(format!(
                                    "step {}: a row of {table} has a NULL key",
                                    step.name
                                ))
                            })
                        })
                        .collect::<Result<_>>()?;
                    let upto = key_literal(db.dialect(), key, &end);
                    let update = batch_update(
                        db.dialect(),
                        table,
                        set,
                        key,
                        filter.as_deref(),
                        after.as_deref(),
                        &upto,
                    );
                    let (rows, batches) = (outcome.rows, outcome.batches);
                    let progress =
                        |n| record(RecordStatus::Running, rows + n, batches + 1, Some(end.clone()));
                    let unit = StepUnit {
                        sql: Some(&update),
                        single: true,
                        check: None,
                        key: &record_key,
                        record: &progress,
                        retried: Default::default(),
                    };
                    let ran = db.run_step_unit(&unit);
                    count(&mut outcome, &unit);
                    let changed = ran.map_err(|e| {
                        Error::Database(format!(
                            "step {} failed in batch {}: {e}\n  batches before it are committed; the next apply \
                             resumes after them",
                            step.name,
                            batches + 1
                        ))
                    })?;
                    outcome.rows += changed;
                    outcome.batches += 1;
                    last = Some(end);
                    let more = found.len() as u64 >= u64::from(limit);
                    crate::batching::report_progress(&crate::batching::BatchProgress {
                        label: &label,
                        batches: outcome.batches,
                        changed: outcome.rows,
                        scanned: None,
                        total: None,
                        done: !more,
                    });
                    if !more {
                        break;
                    }
                    // Each batch commits with its progress: a pause leaves room for replicas.
                    crate::batching::sleep_between(true);
                }
                let (rows, batches) = (outcome.rows, outcome.batches);
                let done = |_| record(RecordStatus::Done, rows, batches, None);
                let unit = StepUnit {
                    sql: None,
                    single: true,
                    check,
                    key: &record_key,
                    record: &done,
                    retried: Default::default(),
                };
                let ran = db.run_step_unit(&unit);
                count(&mut outcome, &unit);
                ran?;
            }
        },
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Plain;

    impl SqlWriter for Plain {
        fn render_type(&self, ty: &LogicalType) -> String {
            ty.to_string()
        }
    }

    /// Refuses enum keys, as MySQL does.
    struct NoEnumKeys;

    impl SqlWriter for NoEnumKeys {
        fn render_type(&self, ty: &LogicalType) -> String {
            ty.to_string()
        }
        fn key_repr(&self, ty: &LogicalType) -> Option<KeyRepr> {
            if matches!(ty, LogicalType::Enum { .. }) { None } else { Plain.key_repr(ty) }
        }
    }

    fn table(columns: &[(&str, LogicalType)], pk: &[&str]) -> crate::schema::Table {
        let mut t = crate::schema::Table::new("t");
        for (name, ty) in columns {
            t.columns.insert(name.to_string(), crate::schema::Column::new(*name, ty.clone()));
        }
        t.primary_key =
            Some(crate::schema::PrimaryKey { columns: pk.iter().map(|c| c.to_string()).collect() });
        t
    }

    fn names(key: &[KeyColumn]) -> Vec<(&str, bool, bool)> {
        key.iter().map(|k| (k.name.as_str(), k.numeric, k.hex)).collect()
    }

    #[test]
    fn walk_key_choice() {
        let int = LogicalType::Int { bits: 64 };
        let text = LogicalType::Text;
        // The current key, typed as after the plan's DDL (int -> text in the same plan).
        let now = table(&[("id", int.clone()), ("c", text.clone())], &["id"]);
        let want = table(&[("id", text.clone()), ("c", text.clone())], &["id"]);
        assert_eq!(names(&walk_key(&Plain, Some(&now), Some(&want), &["c"])), [("id", false, false)]);
        // A key the change fills is not walked by; the current one is.
        let moved = table(&[("id", int.clone()), ("id2", int.clone())], &["id2"]);
        let before = table(&[("id", int.clone())], &["id"]);
        assert_eq!(names(&walk_key(&Plain, Some(&before), Some(&moved), &["id2"])), [("id", true, false)]);
        // The current key's columns go: the wanted one, unless it is the one being filled.
        let now = table(&[("old", int.clone()), ("id2", int.clone())], &["old"]);
        let want = table(&[("id2", int.clone())], &["id2"]);
        assert_eq!(names(&walk_key(&Plain, Some(&now), Some(&want), &[])), [("id2", true, false)]);
        assert!(walk_key(&Plain, Some(&now), Some(&want), &["id2"]).is_empty());
        // Binary keys read back as hex; a key the engine cannot walk: none.
        let bin = table(&[("k", LogicalType::Bytes)], &["k"]);
        assert_eq!(names(&walk_key(&Plain, Some(&bin), Some(&bin), &[])), [("k", false, true)]);
        let e = table(&[("k", LogicalType::Enum { name: "e".into() }), ("id", int)], &["k", "id"]);
        assert_eq!(walk_key(&Plain, Some(&e), Some(&e), &[]).len(), 2);
        assert!(walk_key(&NoEnumKeys, Some(&e), Some(&e), &[]).is_empty());
    }

    #[test]
    fn key_literals_by_kind() {
        let key = [
            KeyColumn { name: "a".into(), numeric: true, hex: false, locator: false, foreign: false },
            KeyColumn { name: "b".into(), numeric: false, hex: true, locator: false, foreign: false },
            KeyColumn { name: "c".into(), numeric: false, hex: false, locator: false, foreign: false },
        ];
        let values = ["-12".to_string(), "F7FF".to_string(), "o'b".to_string()];
        assert_eq!(key_literals(&Plain, &key, &values), ["-12", "X'F7FF'", "'o''b'"]);
    }

    fn step(name: &str, after: &[&str]) -> DataStep {
        DataStep {
            name: name.into(),
            description: None,
            when: None,
            action: Action::Sql { sql: format!("UPDATE t SET x = '{name}'") },
            verify: None,
            after: after.iter().map(|s| s.to_string()).collect(),
            before: Vec::new(),
        }
    }

    fn steps(list: Vec<DataStep>) -> BTreeMap<String, DataStep> {
        list.into_iter().map(|s| (s.name.clone(), s)).collect()
    }

    #[test]
    fn order_follows_after_then_names() {
        let all = steps(vec![step("a", &["c"]), step("b", &[]), step("c", &[])]);
        let names: Vec<&str> = order(&all).unwrap().iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["b", "c", "a"]);

        let cycle = steps(vec![step("a", &["b"]), step("b", &["a"]), step("c", &[])]);
        let err = order(&cycle).unwrap_err();
        assert!(err.contains("steps a, b") && err.contains("cycle"), "{err}");
        let unknown = steps(vec![step("a", &["zz"])]);
        assert!(order(&unknown).unwrap_err().contains("step zz, which is not declared"));
    }

    #[test]
    fn deleting_sql_is_recognised_outside_strings_and_comments() {
        assert_eq!(deletes_data("DELETE FROM t WHERE x = 1"), Some("DELETE"));
        assert_eq!(deletes_data("update t set a = 1; truncate t2"), Some("TRUNCATE"));
        assert_eq!(deletes_data("UPDATE t SET note = 'delete me' -- drop later"), None);
        assert_eq!(deletes_data("UPDATE \"delete\" SET a = 1"), None);
    }

    #[test]
    fn fingerprints_ignore_what_does_not_change_the_data() {
        let a = step("a", &[]);
        let mut b = a.clone();
        b.description = Some("why".into());
        b.after = vec!["x".into()];
        b.verify = Some("SELECT 1 = 1".into());
        assert_eq!(fingerprint(&a), fingerprint(&b));
        b.action = Action::Sql { sql: "UPDATE t SET x = 'other'".into() };
        assert_ne!(fingerprint(&a), fingerprint(&b));
    }

    fn at(feature: &str, stage: Stage) -> Stages {
        [(feature.to_string(), stage)].into_iter().collect()
    }

    #[test]
    fn lifecycle_steps_wait_run_and_gate() {
        let mut s = step("fill", &[]);
        s.when = Some(Trigger::Stage { feature: "f".into(), stage: Stage::Migrate });
        let all = steps(vec![s.clone()]);
        let none = BTreeMap::new();
        let st =
            |target, have| statuses(&all, &none, &at("f", target), &at("f", have)).unwrap()[0].status.clone();
        assert!(matches!(st(Stage::Expand, Stage::Expand), Status::Waiting(_)));
        assert_eq!(st(Stage::Migrate, Stage::Expand), Status::Pending);
        assert_eq!(st(Stage::Migrate, Stage::Migrate), Status::Pending);
        assert!(matches!(st(Stage::Contract, Stage::Migrate), Status::Blocked(_)));
        assert!(matches!(st(Stage::Contract, Stage::Expand), Status::Missed(_)));
        assert!(matches!(st(Stage::Contract, Stage::Contract), Status::Missed(_)));

        let mut v = s;
        v.action = Action::Verify;
        v.verify = Some("SELECT true".into());
        let all = steps(vec![v]);
        let st =
            |target, have| statuses(&all, &none, &at("f", target), &at("f", have)).unwrap()[0].status.clone();
        assert_eq!(st(Stage::Migrate, Stage::Expand), Status::AwaitingGate);
        assert_eq!(st(Stage::Contract, Stage::Migrate), Status::Check);
    }

    #[test]
    fn records_decide_done_resume_and_restart() {
        let s = step("a", &[]);
        let all = steps(vec![s.clone(), step("b", &["a"])]);
        let rec = |status, fp: String| StepRecord {
            fingerprint: fp,
            status,
            started_at: "2026-11-02T10:00:00Z".into(),
            finished_at: None,
            rows: 7,
            batches: 2,
            last_key: Some(vec!["10".into()]),
        };
        let run = |r: StepRecord| {
            let records = [("a".to_string(), r)].into_iter().collect();
            statuses(&all, &records, &Stages::new(), &Stages::new()).unwrap()
        };
        let states = run(rec(RecordStatus::Done, fingerprint(&s)));
        assert!(matches!(states[0].status, Status::Done { changed: false, .. }));
        assert_eq!(states[1].status, Status::Pending, "b runs after a, which is done");
        assert!(matches!(
            run(rec(RecordStatus::Done, "old".into()))[0].status,
            Status::Done { changed: true, .. }
        ));
        assert_eq!(
            run(rec(RecordStatus::Running, fingerprint(&s)))[0].status,
            Status::Resume { batches: 2, rows: 7 }
        );
        assert_eq!(run(rec(RecordStatus::Running, "old".into()))[0].status, Status::Restart);
    }

    #[test]
    fn steps_after_a_waiting_step_wait() {
        let mut first = step("a", &[]);
        first.when = Some(Trigger::Flag { feature: "f".into(), enabled: false });
        let all = steps(vec![first, step("b", &["a"])]);
        let states = statuses(&all, &BTreeMap::new(), &Stages::new(), &Stages::new()).unwrap();
        assert!(
            matches!(&states[1].status, Status::Waiting(why) if why.contains("after step a")),
            "{states:?}"
        );
    }
}
