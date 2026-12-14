use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::locks::Lock;
use crate::logical::NodeId;

/// Concrete, dialect-specific statements, in execution order.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PhysicalPlan {
    pub dialect: String,
    pub steps: Vec<Step>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Step {
    /// The logical node this statement implements.
    pub node: NodeId,
    pub sql: String,
    /// False for statements that must run outside a transaction (e.g. `CREATE INDEX
    /// CONCURRENTLY`, or batches that commit one at a time).
    pub transactional: bool,
    #[serde(default)]
    pub kind: StepKind,
    /// What the statement locks on objects that exist before the plan, filled in by the dialect
    /// (see `locks`). Derived data: saved plans have them worked out again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locks: Vec<Lock>,
    /// The tables a batched statement writes (filled in from its operation, see
    /// `logical::LogicalOp::writes`), whether or not they exist before the plan: what a driver
    /// that checks before each batch must lock and check (#97 J: a rebuild's copy into its shadow
    /// was left out).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub writes: Vec<String>,
}

/// How a driver runs a step.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepKind {
    /// Run once.
    #[default]
    Exec,
    /// A statement that changes at most a batch of rows: run it repeatedly until it changes none.
    /// Outside a transaction (`transactional: false`), each batch commits on its own. The fallback
    /// for a table with nothing to walk it by (see [`StepKind::Keyset`]).
    Batched {
        /// What the batches do, for progress output (`backfill t.c`).
        #[serde(default, skip_serializing_if = "String::is_empty")]
        label: String,
        /// A query counting the rows still to change, for [`Progress`]: a loop that keeps
        /// changing rows without the count falling (a trigger undoing each batch) is stopped.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending: Option<String>,
    },
    /// A change walking `table` in key order, `limit` keys at a time (see `batching`): read the
    /// next batch's keys (`SELECT key FROM table WHERE key > :after ORDER BY key LIMIT limit`),
    /// then run the step's SQL (which ends in a `WHERE` condition) for the rows after the previous
    /// batch's last key up to this batch's (`... AND range > :after AND range <= :last`; the last
    /// batch has no upper bound). Rows the change skips are not read again in the same walk, so
    /// the work is linear in the table's size. Outside a transaction, each batch commits on its
    /// own.
    Keyset {
        /// What the batches do, for progress output (`backfill t.c`).
        label: String,
        /// The walked table, quoted.
        table: String,
        /// Its key columns, quoted, to order and compare by.
        columns: Vec<String>,
        /// What to select to read each key column back (`hex(k)` for a binary one).
        reads: Vec<String>,
        /// The same columns, to write the keys read back as literals.
        key: Vec<crate::steps::KeyColumn>,
        /// The key columns as the step's SQL names them (qualified when it reads more than one
        /// table).
        range: Vec<String>,
        /// Compare a composite key as a row value (`(a, b) > (1, 2)`), or spelled out
        /// (`a > 1 OR (a = 1 AND b > 2)`) where the engine only walks an index for that (MySQL).
        row_values: bool,
        limit: u32,
        /// A query returning the table's (estimated) row count, for progress output.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        estimate: Option<String>,
        /// A query counting the rows still to change, run after the walk: rows written behind it,
        /// or put back by a trigger, are then taken by `catch_up` (the keyless form), under the
        /// guard against a change that never finishes ([`Progress`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        catch_up: Option<String>,
        /// A walk that keeps its place in `_ruin_meta` (a table rebuild's copy, see
        /// `table_copy`): it starts after the key recorded when the plan was made, and records
        /// each batch's last key as it goes, so an interrupted apply resumes where it stopped.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<Box<Cursor>>,
        /// Take the key comparisons' operators from `pg_catalog` (`OPERATOR(pg_catalog.>)`),
        /// where an operator another role defines for the key's type mustn't be picked up (a
        /// table rebuild on Postgres); else plain operators.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        catalog_operators: bool,
    },
    /// A query that must return `expect` (as text); anything else aborts the apply with
    /// `message`. Checks run before the changes they guard.
    Check { expect: String, message: String },
    /// Part of a data step: shown in the plan, run by `state::apply` (see `steps::run`) after the
    /// rest of the plan, never by `Database::execute`. `note` says how it runs.
    Data { note: String },
}

/// Where a [`StepKind::Keyset`] walk keeps its place (see `batching`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    /// The raw key values (as read back) the walk starts after: where an earlier apply stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<Vec<String>>,
    /// Records a batch's last key: [`CURSOR_MARK`] stands for the record (a SQL string literal of
    /// its JSON). Run after each batch; `None` where the batch's own SQL holds the mark and so
    /// records it in the same statement (Postgres).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<String>,
    /// Run once the walk is done: records that the whole table was walked.
    pub done: String,
}

/// In a keyset step's SQL (or its cursor's record), stands for the key range of the batch
/// (each condition preceded by ` AND `) instead of it being appended at the end.
pub const RANGE_MARK: &str = "/*ruin:range*/";
/// In a cursor's SQL, stands for the batch's record: a string literal of its JSON.
pub const CURSOR_MARK: &str = "/*ruin:cursor*/";

/// Guards a [`StepKind::Batched`] loop against running forever: every batch should take rows out
/// of the pending set, so once more rows have changed than were pending (twice over, plus slack
/// for rows written meanwhile), the pending count is read again, and the loop fails if it has
/// not fallen since the last count. Costs one count per that many rows, not one per batch.
#[derive(Debug, Clone)]
pub struct Progress {
    pending: u64,
    changed: u64,
    limit: u64,
}

impl Progress {
    const SLACK: u64 = 1000;

    /// Starts from the count of pending rows before the first batch.
    pub fn new(pending: u64) -> Self {
        Progress { pending, changed: 0, limit: 2 * pending + Self::SLACK }
    }

    /// After a batch that changed `rows`: whether the pending rows should be counted again.
    pub fn batch(&mut self, rows: u64) -> bool {
        self.changed += rows;
        self.changed > self.limit
    }

    /// The pending rows counted again: an error if their number has not fallen.
    pub fn recount(&mut self, pending: u64, sql: &str) -> crate::Result<()> {
        if pending >= self.pending {
            return Err(crate::Error::Database(format!(
                "a batched step has changed {} rows, yet {pending} rows are still pending ({} when last counted): \
                 something undoes each batch (a trigger?), so it would never finish. Stopped: {sql}",
                self.changed, self.pending
            )));
        }
        self.pending = pending;
        self.limit = self.changed + 2 * pending + Self::SLACK;
        Ok(())
    }
}

/// One statement produced when lowering a logical operation.
#[derive(Debug, Clone, PartialEq)]
pub struct Statement {
    pub sql: String,
    pub transactional: bool,
    pub kind: StepKind,
    pub locks: Vec<Lock>,
}

impl Statement {
    /// A statement that must run outside a transaction (e.g. `CREATE INDEX CONCURRENTLY`).
    pub fn non_transactional(sql: impl Into<String>) -> Self {
        Statement { sql: sql.into(), transactional: false, kind: StepKind::Exec, locks: Vec::new() }
    }

    /// The statement, taking `lock` too.
    pub fn lock(mut self, lock: Lock) -> Self {
        self.locks.push(lock);
        self
    }

    /// The statement, taking `locks` too.
    pub fn locks(mut self, locks: impl IntoIterator<Item = Lock>) -> Self {
        self.locks.extend(locks);
        self
    }
}

impl From<String> for Statement {
    fn from(sql: String) -> Self {
        Statement { sql, transactional: true, kind: StepKind::Exec, locks: Vec::new() }
    }
}

impl Step {
    pub fn new(node: NodeId, sql: impl Into<String>) -> Self {
        Step {
            node,
            sql: sql.into(),
            transactional: true,
            kind: StepKind::Exec,
            locks: Vec::new(),
            writes: Vec::new(),
        }
    }
}

/// What executing a plan did beyond running its DDL.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecReport {
    /// Rows changed by batched steps (backfills).
    pub rows: u64,
    /// Batches run (each a statement changing at most one batch of rows).
    pub batches: u64,
    /// Data steps run (see `steps`), in order.
    pub steps: Vec<crate::steps::StepOutcome>,
    /// Statements or transactions run again after waiting longer than the lock timeout for a
    /// lock (see `locks::LockTimeout`).
    pub lock_retries: u64,
    /// Statements or transactions run again after being rolled back as the victim of a deadlock
    /// with another transaction (Postgres `40P01`, MySQL `1213`). They share the lock retries'
    /// budget.
    pub deadlock_retries: u64,
}

impl PhysicalPlan {
    /// Whether both run the same statements the same way, whatever locks they record (saved
    /// plans from before locks were recorded, or recorded differently, still match).
    pub fn same_statements(&self, other: &PhysicalPlan) -> bool {
        self.dialect == other.dialect
            && self.steps.len() == other.steps.len()
            && self.steps.iter().zip(&other.steps).all(|(a, b)| {
                a.node == b.node && a.sql == b.sql && a.transactional == b.transactional && a.kind == b.kind
            })
    }

    pub fn to_sql(&self) -> String {
        self.render(false)
    }

    /// The SQL, with a `-- lock:` comment before each statement for each lock it takes.
    pub fn to_sql_with_locks(&self) -> String {
        self.render(true)
    }

    fn render(&self, locks: bool) -> String {
        let mut out = String::new();
        let mut last = None;
        for step in &self.steps {
            if last != Some(step.node) {
                if last.is_some() {
                    out.push('\n');
                }
                writeln!(out, "-- #{}", step.node).unwrap();
                last = Some(step.node);
            }
            match &step.kind {
                StepKind::Exec => {}
                StepKind::Batched { .. } => out.push_str("-- (repeated until no rows change)\n"),
                StepKind::Keyset { limit, .. } => writeln!(
                    out,
                    "-- (in batches of {limit} rows in key order: each batch's keys, then the change up to the last)"
                )
                .unwrap(),
                StepKind::Check { expect, .. } => writeln!(out, "-- (check: must return {expect})").unwrap(),
                StepKind::Data { note } => writeln!(out, "-- ({note})").unwrap(),
            }
            if !step.transactional && !matches!(step.kind, StepKind::Data { .. }) {
                out.push_str("-- (runs outside transaction)\n");
            }
            if locks {
                for lock in &step.locks {
                    writeln!(out, "-- lock: {lock}").unwrap();
                }
            }
            match &step.kind {
                StepKind::Keyset { catch_up, cursor, .. } => {
                    let (select, change) = crate::batching::templates(step).expect("a keyset step");
                    if let Some(c) = cursor {
                        let start = match &c.start {
                            Some(after) => format!(", starting after ({})", after.join(", ")),
                            None => String::new(),
                        };
                        writeln!(out, "-- (keeps its place in _ruin_meta as :cursor{start})").unwrap();
                    }
                    writeln!(out, "{select};\n{change};").unwrap();
                    if let Some(rec) = cursor.as_ref().and_then(|c| c.record.as_deref()) {
                        writeln!(out, "{};", rec.replace(CURSOR_MARK, ":cursor")).unwrap();
                    }
                    if let Some(sql) = catch_up {
                        writeln!(
                            out,
                            "-- (then, if rows are still pending: repeated until no rows change)\n{sql};"
                        )
                        .unwrap();
                    }
                }
                _ => writeln!(out, "{};", step.sql).unwrap(),
            }
        }
        out
    }
}

#[cfg(test)]
mod progress_tests {
    use super::Progress;

    #[test]
    fn a_loop_whose_pending_count_does_not_fall_is_stopped() {
        let mut p = Progress::new(10);
        let mut checks = 0;
        let mut result = Ok(());
        for _ in 0..1000 {
            if p.batch(10) {
                checks += 1;
                result = p.recount(10, "UPDATE t");
                if result.is_err() {
                    break;
                }
            }
        }
        assert!(result.unwrap_err().to_string().contains("undoes each batch"));
        assert_eq!(checks, 1);
        // Falling counts go on, re-checked rarely.
        let mut p = Progress::new(5000);
        let mut pending = 5000u64;
        while pending > 0 {
            pending -= 100;
            if p.batch(100) {
                p.recount(pending, "UPDATE t").unwrap();
            }
        }
    }
}
