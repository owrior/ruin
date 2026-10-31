use crate::error::Result;
use crate::logical::{LogicalOp, LogicalPlan};
use crate::physical::PhysicalPlan;
use crate::schema::Schema;
use crate::types::LogicalType;

/// Coarse feature flags the optimizer consults.
#[derive(Debug, Clone, Copy)]
pub struct Capabilities {
    /// DDL can run inside a transaction and roll back (SQLite, Postgres: yes; MySQL: no).
    pub transactional_ddl: bool,
    /// Index builds can avoid blocking writes (`CREATE INDEX CONCURRENTLY`).
    pub concurrent_index: bool,
}

/// Pure translation layer for one SQL engine. No I/O happens here, so everything a dialect does
/// can be tested without a database.
pub trait Dialect {
    fn name(&self) -> &'static str;

    fn capabilities(&self) -> Capabilities;

    /// Maps a native type spelling to the neutral type space via the dialect's alias table.
    fn parse_native_type(&self, native: &str) -> LogicalType;

    fn render_type(&self, ty: &LogicalType) -> String;

    /// Whether two types are the same *on this engine*. SQLite, for example, stores `int` and
    /// `bigint` identically, so changing one into the other must not produce a diff.
    fn types_equivalent(&self, a: &LogicalType, b: &LogicalType) -> bool {
        a == b
    }

    /// Canonical form of a default expression, so `(0)` and `0` compare equal.
    fn normalize_default(&self, expr: &str) -> String {
        expr.trim().to_string()
    }

    /// Whether the engine can perform this operation in place. Anything unsupported on a table is
    /// folded into a full table rebuild by the optimizer.
    fn supports_in_place(&self, op: &LogicalOp) -> bool;

    /// Lowers an optimized, ordered logical plan to concrete statements.
    fn lower(&self, plan: &LogicalPlan) -> Result<PhysicalPlan>;
}

/// A live connection: the I/O half of a dialect.
pub trait Database {
    fn dialect(&self) -> &dyn Dialect;

    fn introspect(&mut self) -> Result<Schema>;

    fn execute(&mut self, plan: &PhysicalPlan) -> Result<()>;
}
