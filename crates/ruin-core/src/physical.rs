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
    /// CONCURRENTLY`).
    pub transactional: bool,
}

impl Step {
    pub fn new(node: NodeId, sql: impl Into<String>) -> Self {
        Step { node, sql: sql.into(), transactional: true }
    }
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
            if !step.transactional {
                out.push_str("-- (runs outside transaction)\n");
            }
            writeln!(out, "{};", step.sql).unwrap();
        }
        out
    }
}
