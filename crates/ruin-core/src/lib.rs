//! Dialect-neutral core of ruin.
//!
//! Pipeline, modelled on query-engine planning:
//!
//! ```text
//! desired Schema ─┐
//!                 ├─ diff ─▶ LogicalPlan ─ optimize ─▶ LogicalPlan ─ Dialect::lower ─▶ PhysicalPlan
//! current Schema ─┘
//! ```
//!
//! The logical plan speaks in schema operations (`AddColumn`, `CreateIndex`, ...) and knows
//! nothing about SQL. Optimizer rules rewrite it using the target dialect's capabilities, and the
//! dialect finally lowers each operation to concrete statements.

pub mod batching;
pub mod casts;
pub mod checks;
pub mod data;
pub mod dialect;
pub mod diff;
pub mod divergence;
pub mod driver;
pub mod enum_renames;
pub mod error;
pub mod features;
pub mod identity;
pub mod ignore;
pub mod indexes;
pub mod lifecycle;
pub mod linked;
pub mod locks;
pub mod logical;
pub mod optimizer;
pub mod physical;
pub mod planner;
pub mod prechecks;
pub mod renames;
pub mod roles;
pub mod row_scope;
pub mod schema;
pub mod sql;
pub mod state;
pub mod steps;
pub mod table_copy;
pub mod table_moves;
pub mod table_replaces;
pub mod types;
pub mod validate;
pub mod version;
pub mod views;

pub use dialect::{Capabilities, Database, Dialect, Trust, Untrusted};
pub use driver::Driver;
pub use error::{Error, Result};
pub use ignore::{Ignore, ObjectKind, Unmanaged};
pub use logical::{Hazard, LogicalOp, LogicalPlan, NodeId};
pub use physical::{ExecReport, PhysicalPlan, Statement, Step, StepKind};
pub use planner::{Deferred, DestructiveChange, ExistingColumn, Plan, PlanOptions, plan};
pub use schema::{
    Check, Column, Enum, ForeignKey, Generated, Grant, Index, IndexKey, IndexMethod, KeyPart, NullsOrder,
    PrimaryKey, ReferentialAction, Role, Schema, SyncGroup, SyncReverse, SyncTrigger, Table, TableLink,
    Unique, ValueRename, ValueRewrite, View, ViewCast, VirtualTable,
};
pub use sql::SqlWriter;
pub use types::LogicalType;
pub use version::Version;
