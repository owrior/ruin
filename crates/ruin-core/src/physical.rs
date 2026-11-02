use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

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
}

/// How a driver runs a step.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepKind {
    /// Run once.
    #[default]
    Exec,
    /// A statement that changes at most a batch of rows: run it repeatedly until it changes none.
    /// Outside a transaction (`transactional: false`), each batch commits on its own.
    Batched,
    /// A query that must return `expect` (as text); anything else aborts the apply with
    /// `message`. Checks run before the changes they guard.
    Check { expect: String, message: String },
    /// Part of a data step: shown in the plan, run by `state::apply` (see `steps::run`) after the
    /// rest of the plan, never by `Database::execute`. `note` says how it runs.
    Data { note: String },
}

/// One statement produced when lowering a logical operation.
#[derive(Debug, Clone, PartialEq)]
pub struct Statement {
    pub sql: String,
    pub transactional: bool,
    pub kind: StepKind,
}

impl Statement {
    /// A statement that must run outside a transaction (e.g. `CREATE INDEX CONCURRENTLY`).
    pub fn non_transactional(sql: impl Into<String>) -> Self {
        Statement { sql: sql.into(), transactional: false, kind: StepKind::Exec }
    }
}

impl From<String> for Statement {
    fn from(sql: String) -> Self {
        Statement { sql, transactional: true, kind: StepKind::Exec }
    }
}

impl Step {
    pub fn new(node: NodeId, sql: impl Into<String>) -> Self {
        Step { node, sql: sql.into(), transactional: true, kind: StepKind::Exec }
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
}

impl PhysicalPlan {
    pub fn to_sql(&self) -> String {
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
                StepKind::Batched => out.push_str("-- (repeated until no rows change)\n"),
                StepKind::Check { expect, .. } => writeln!(out, "-- (check: must return {expect})").unwrap(),
                StepKind::Data { note } => writeln!(out, "-- ({note})").unwrap(),
            }
            if !step.transactional && !matches!(step.kind, StepKind::Data { .. }) {
                out.push_str("-- (runs outside transaction)\n");
            }
            writeln!(out, "{};", step.sql).unwrap();
        }
        out
    }
}
