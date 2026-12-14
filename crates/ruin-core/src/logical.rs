use std::fmt::{self, Write as _};

use serde::{Deserialize, Serialize};

use crate::data::{Cells, Value, row_label};
use crate::lifecycle::{BackfillSource, Stage};
use crate::schema::{
    Check, Column, Enum, ForeignKey, Index, PrimaryKey, Role, SyncTrigger, Table, Unique, View,
};
use crate::steps::{Action, DataStep, KeyColumn};
use crate::types::LogicalType;

pub type NodeId = usize;

/// Dialect-neutral description of the schema changes to make.
///
/// Produced by the differ, rewritten by optimizer rules, then ordered so that every node appears
/// after the nodes it depends on. `deps` holds indices into `nodes`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LogicalPlan {
    pub nodes: Vec<Node>,
    /// Operations that belong together, filled in by the planner (see `linked`). Derived data:
    /// saved plans have them worked out again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<crate::linked::Group>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Node {
    pub op: LogicalOp,
    pub deps: Vec<NodeId>,
    /// Risks of this operation on the target dialect and version, filled in by the planner.
    #[serde(default)]
    pub hazards: Vec<Hazard>,
    /// Lifecycle feature(s) this operation belongs to, for plan output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feature: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
// Plans hold a handful of operations; boxing the tables in RebuildTable would buy nothing.
#[allow(clippy::large_enum_variant)]
pub enum LogicalOp {
    CreateTable {
        table: Table,
    },
    DropTable {
        table: Table,
    },
    AddColumn {
        table: String,
        column: Column,
    },
    DropColumn {
        table: String,
        column: Column,
    },
    AlterColumn {
        table: String,
        from: Column,
        to: Column,
    },
    SetPrimaryKey {
        table: String,
        from: Option<PrimaryKey>,
        to: Option<PrimaryKey>,
        /// Build the new key's index without blocking writes, then make it the key (Postgres
        /// `CREATE UNIQUE INDEX CONCURRENTLY` + `ADD PRIMARY KEY USING INDEX`). Set by the
        /// optimizer, as for `CreateIndex`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        concurrently: bool,
    },
    CreateIndex {
        table: String,
        index: Index,
        /// Build without blocking writes (Postgres `CONCURRENTLY`), set by the optimizer for
        /// existing tables on engines that support it.
        #[serde(default)]
        concurrently: bool,
    },
    DropIndex {
        table: String,
        index: Index,
        #[serde(default)]
        concurrently: bool,
    },
    AddForeignKey {
        table: String,
        fk: ForeignKey,
        /// Add without checking existing rows, then check them in a separate step that doesn't
        /// block writes (Postgres `NOT VALID` + `VALIDATE CONSTRAINT`). Set by the optimizer.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        validate_separately: bool,
    },
    DropForeignKey {
        table: String,
        fk: ForeignKey,
    },
    /// Renames a foreign key in place (engines with `RENAME CONSTRAINT`); `fk` is the key under
    /// its new name. Elsewhere a renamed key is dropped and added again.
    RenameForeignKey {
        table: String,
        from: String,
        fk: ForeignKey,
    },
    AddUnique {
        table: String,
        unique: Unique,
        /// As for `SetPrimaryKey` (`ADD CONSTRAINT ... UNIQUE USING INDEX`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        concurrently: bool,
    },
    DropUnique {
        table: String,
        unique: Unique,
    },
    AddCheck {
        table: String,
        check: Check,
        /// As for `AddForeignKey`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        validate_separately: bool,
    },
    DropCheck {
        table: String,
        check: Check,
    },
    /// Changes the expression of a check, keeping its name. The table is never without a check:
    /// the new one is in place before the old one goes, where the engine allows.
    ReplaceCheck {
        table: String,
        from: Check,
        to: Check,
        /// `to` admits every row `from` does (see `checks::widens`): it cannot fail.
        widening: bool,
        /// As for `AddForeignKey`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        validate_separately: bool,
    },
    CreateEnum {
        r#enum: Enum,
    },
    DropEnum {
        r#enum: Enum,
    },
    /// Insert one value `after` the previous value, or `before` the first existing one when it
    /// becomes the new first value.
    AddEnumValue {
        name: String,
        value: String,
        after: Option<String>,
        before: Option<String>,
    },
    /// Replace an enum whose values were removed or reordered, converting every column that uses
    /// it (via text).
    RecreateEnum {
        from: Enum,
        to: Enum,
        columns: Vec<EnumColumn>,
    },
    /// Rename one value of an enum type in place (Postgres `ALTER TYPE ... RENAME VALUE`): rows
    /// holding it hold the new value at once. A one-shot `renamed_values` (see `enum_renames`).
    RenameEnumValue {
        name: String,
        from: String,
        to: String,
    },
    /// Rewrite the rows of an enum column holding a renamed value (see `enum_renames`): for each
    /// `(old, new)` pair, `UPDATE ... SET column = new WHERE column = old`, in batches of
    /// `batch_size` rows located by `key` like a backfill.
    RewriteValues {
        table: String,
        column: String,
        #[serde(rename = "enum")]
        r#enum: String,
        values: Vec<(String, String)>,
        key: Vec<crate::steps::KeyColumn>,
        batch_size: u32,
        /// The lifecycle feature the rename moves through; `None` for a one-shot rename.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        feature: Option<String>,
        /// Rows move back to the old value (a lifecycle rename rolled back to off): the trigger
        /// turning the old value into the new one must be gone first.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        back: bool,
    },
    CreateView {
        view: View,
    },
    DropView {
        view: View,
    },
    /// Change a view's query in place, keeping its name, its grants and the views that read it
    /// (see `docs/design/view-switching.md`): `CREATE OR REPLACE VIEW` where the engine has it
    /// (`Dialect::replace_view`). Planned only where the engine accepts the change: on Postgres
    /// when the view's existing output columns keep their names, types and order (new ones
    /// appended), on MySQL for any change, on SQLite (drop and create, in the plan's
    /// transaction) under the Postgres rule. Nothing is taken away, even for a while.
    ReplaceView {
        from: View,
        to: View,
    },
    /// See docs/design/virtual-tables.md.
    CreateVirtualTable {
        vt: crate::schema::VirtualTable,
    },
    DropVirtualTable {
        vt: crate::schema::VirtualTable,
    },
    /// Fill a new column for rows that do not have a value yet (`WHERE column IS NULL`), in
    /// batches of `batch_size` rows located by `key` (primary key columns; empty means the
    /// dialect's row locator, or one unbatched statement).
    Backfill {
        table: String,
        column: String,
        source: BackfillSource,
        key: Vec<crate::steps::KeyColumn>,
        batch_size: u32,
        /// A column group's backfill (a split or merge): every new column with its value, set in
        /// one `UPDATE` for rows whose new columns are all NULL; `column` and `source` are the
        /// first's. Empty for one column.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        group: Vec<(String, BackfillSource)>,
    },
    /// Copy moved columns across to the table they move to (a table split or merge, see
    /// `table_moves`), for rows that do not have them yet, in batches of `batch_size` rows: into
    /// a child table, insert the missing rows that have a value; into a parent table, fill the
    /// rows whose moved columns are all NULL.
    CopyAcross {
        link: crate::schema::TableLink,
        /// The key the insert of missing child rows walks `link.from` by (a split only).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        from_key: Vec<crate::steps::KeyColumn>,
        /// The key the fill of the rows `link.to` has walks it by.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        to_key: Vec<crate::steps::KeyColumn>,
        batch_size: u32,
    },
    /// Install dual-write triggers for a lifecycle migration.
    CreateSync {
        sync: SyncTrigger,
    },
    DropSync {
        sync: SyncTrigger,
    },
    /// Abort unless `column` has no NULL rows (run before a contract tightens it).
    VerifyFilled {
        table: String,
        column: String,
    },
    /// Abort unless `expr` evaluates without error for every row of `table` (run before sync
    /// triggers that compute it are installed, so a transform that fails on existing data stops
    /// the plan instead of leaving a trigger that makes the old app's writes fail).
    VerifyEvaluates {
        table: String,
        /// The column the expression fills.
        column: String,
        expr: String,
        /// Abort instead if two rows give the same key: each transform with the column it fills,
        /// together a unique key (one column, or a group's columns), compared as those columns
        /// compare. The backfill (or an old-version write, through the trigger) would collide.
        /// `column` and `expr` then list them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        distinct: Vec<(String, crate::schema::Column)>,
    },
    RenameTable {
        from: String,
        to: String,
    },
    /// Rename a table and put its compatibility view (`view`) under the old name, so the old app
    /// version keeps working through it (a table-level `replaces` at expand, see
    /// `table_replaces`). One transaction where DDL is transactional; on MySQL a placeholder
    /// swapped in with one `RENAME TABLE`, starting at `resume`.
    RenameToView {
        from: String,
        to: String,
        view: View,
        #[serde(default, skip_serializing_if = "crate::table_replaces::SwapResume::is_start")]
        resume: crate::table_replaces::SwapResume,
    },
    /// The reverse (a rollback to off): drop the compatibility view and give the table (`from`)
    /// its old name (`to`) back. `views_first`: views reading the old name are pointed back at it
    /// before, not after (MySQL, where views name tables by name).
    RenameFromView {
        from: String,
        to: String,
        view: View,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        views_first: bool,
    },
    /// Finish what an interrupted rename left (MySQL): drop the leftover view and table (each if
    /// it exists; a table only if empty) and clear the progress record.
    FinishSwap {
        started: crate::table_replaces::Started,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        drop_view: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        drop_table: Option<String>,
    },
    RenameColumn {
        table: String,
        from: String,
        to: String,
    },
    /// Recreate a table wholesale and copy rows across. Never produced by the differ; introduced
    /// by the optimizer when a dialect cannot perform some change in place.
    RebuildTable {
        from: Table,
        to: Table,
    },
    /// Insert a reference row declared in a `data` block (see `data`).
    InsertRow {
        table: String,
        key: Cells,
        values: Cells,
    },
    /// Set the columns of a reference row that differ from the declaration; `from` holds their
    /// values before (`None` for a column the database does not have yet).
    UpdateRow {
        table: String,
        key: Cells,
        set: Cells,
        from: Vec<(String, Option<Value>)>,
    },
    /// Delete a row a `prune = true` data block does not declare.
    DeleteRow {
        table: String,
        key: Cells,
    },
    /// Run a data step and record it (see `steps`). Runs after the rest of the plan has
    /// committed (or, `before_ddl`, before its schema changes), from `state::apply`.
    RunStep {
        step: DataStep,
        /// The key a `set` step batches by (primary key or row id); empty for one statement.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        key: Vec<KeyColumn>,
        /// Rows per batch for a `set` step with a key.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        batch_size: Option<u32>,
        /// An interrupted run this one resumes: (batches, rows) committed so far.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume: Option<(u64, u64)>,
        /// Runs before the plan's schema changes, not after (`before`: the plan adds a
        /// constraint the step prepares the data for).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        before_ddl: bool,
        /// Runs again: it ran ahead of a constraint that then failed to go in (see
        /// `steps::reopen`), and what that run changed is still changed.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        rerun: bool,
    },
    /// Abort unless a step's `verify` holds: a lifecycle feature leaving the stage the step is
    /// attached to (`gate`), or a verify-only step due now. `completes`: a verify-only step not
    /// yet recorded, recorded done once this holds.
    VerifyStep {
        name: String,
        verify: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gate: Option<(String, Stage)>,
        #[serde(default)]
        completes: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    /// Create a role, which this database then manages (see `roles`).
    CreateRole {
        role: Role,
    },
    /// Manage a role created outside ruin from now on, setting `login` where it differs
    /// (`from_login`).
    AdoptRole {
        role: Role,
        from_login: bool,
    },
    AlterRole {
        name: String,
        login: bool,
    },
    /// Drop a managed role the schema files no longer declare (after revoking its privileges
    /// here).
    DropRole {
        role: Role,
    },
    /// Stop managing a role the schema files no longer declare without dropping it, because
    /// something outside the plan still uses it (`why`). Its privileges here are revoked.
    ReleaseRole {
        name: String,
        why: Vec<String>,
    },
    GrantPrivileges {
        role: String,
        object: String,
        privileges: Vec<String>,
    },
    RevokePrivileges {
        role: String,
        object: String,
        privileges: Vec<String>,
    },
    /// A table rebuild's copy (see `table_copy`): the table's rows inserted into its shadow in
    /// batches walking the old key, each locking the rows it reads in share mode, rows the
    /// triggers wrote kept as they are; the cursor is kept in `_ruin_meta` (`resume`: where an
    /// earlier apply stopped).
    CopyRows {
        copy: crate::table_copy::TableCopy,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume: Option<Vec<String>>,
    },
    /// Rows the copy missed (none, unless something went wrong), copied again with an anti-join,
    /// batched the same way (migrate).
    CopyGaps {
        copy: crate::table_copy::TableCopy,
    },
    /// Abort unless the shadow holds exactly the table's rows, compared both ways (migrate, and
    /// before the swap).
    VerifyCopied {
        copy: crate::table_copy::TableCopy,
    },
    /// Abort unless a rebuild may start or swap (see `table_copy::RebuildCheck`).
    CheckRebuild {
        table: String,
        feature: String,
        check: crate::table_copy::RebuildCheck,
    },
    /// Swap a rebuild's shadow in under the table's name, keeping the old table, or back.
    SwapTables {
        swap: Box<crate::table_copy::Swap>,
    },
    /// Validate foreign keys the swap added `NOT VALID` (Postgres), after it commits:
    /// `(table, key)`.
    ValidateForeignKeys {
        feature: String,
        keys: Vec<(String, String)>,
    },
    /// Delete what `_ruin_meta` records about a rebuild of `table` (rolled back to off, or
    /// finished).
    ForgetCopy {
        table: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        feature: Option<String>,
    },
    /// Delete an interrupted swap's progress record, the swap having stopped before its
    /// `RENAME` (MySQL).
    ForgetSwap {
        table: String,
        feature: String,
    },
}

/// A column converted by `RecreateEnum`, with the default to restore afterwards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumColumn {
    pub table: String,
    pub column: String,
    pub default: Option<String>,
}

/// Risk attached to an operation, shown in the plan and gated at apply time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub enum Hazard {
    /// Rows or values are irrecoverably deleted.
    DataLoss(String),
    /// The whole table is rewritten; slow and lock-heavy on large tables.
    TableRewrite(String),
    /// May fail depending on existing data (narrowing a type, adding NOT NULL, ...).
    MayFail(String),
    /// Existing rows get a value nobody wrote (MySQL fills a new NOT NULL column without a
    /// default with `0`, `''`, ...).
    Fills(String),
    /// A data step changes rows (not destructive: plain `apply` runs it).
    WritesData(String),
    /// A role loses privileges: whatever uses it may stop working (not destructive).
    RevokesAccess(String),
    /// Whatever reads a name stops working, though no data is lost (a compatibility view dropped
    /// at contract). Destructive: gated like data loss.
    BreaksReaders(String),
    /// Tables the change doesn't declare are rewritten, blocking writes to them meanwhile (a
    /// rebuild's swap widening child columns on MySQL). Destructive: gated like data loss.
    RewritesTables(String),
    /// Something worth knowing about how the change behaves (not a risk to the plan).
    Note(String),
}

impl Hazard {
    pub fn is_destructive(&self) -> bool {
        matches!(self, Hazard::DataLoss(_) | Hazard::BreaksReaders(_) | Hazard::RewritesTables(_))
    }
}

impl fmt::Display for Hazard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Hazard::DataLoss(d) => write!(f, "DATA LOSS: {d}"),
            Hazard::TableRewrite(d) => write!(f, "table rewrite: {d}"),
            Hazard::MayFail(d) => write!(f, "may fail: {d}"),
            Hazard::Fills(d) => write!(f, "fills existing rows: {d}"),
            Hazard::WritesData(d) => write!(f, "writes data: {d}"),
            Hazard::RevokesAccess(d) => write!(f, "revokes access: {d}"),
            Hazard::BreaksReaders(d) => write!(f, "breaks readers of {d}"),
            Hazard::RewritesTables(d) => write!(f, "REWRITES TABLES: {d}"),
            Hazard::Note(d) => write!(f, "{d}"),
        }
    }
}

/// Plan summary counts, in Terraform's create / change / destroy vocabulary.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    pub create: usize,
    pub change: usize,
    /// Objects dropped and recreated in the same plan (a view, check or index whose definition
    /// changed, or a view recreated around a table change).
    pub replace: usize,
    pub destroy: usize,
    /// Data steps run.
    pub run: usize,
}

impl Summary {
    /// `"1 to add, 0 to change, 2 to destroy"`, with `", N to replace"` and `", N data step(s) to
    /// run"` only when non-zero.
    pub fn describe(&self, add: &str, change: &str, replace: &str, destroy: &str, run: &str) -> String {
        let mut parts = vec![format!("{} {add}", self.create), format!("{} {change}", self.change)];
        if self.replace > 0 {
            parts.push(format!("{} {replace}", self.replace));
        }
        parts.push(format!("{} {destroy}", self.destroy));
        if self.run > 0 {
            parts.push(format!("{} data step(s) {run}", self.run));
        }
        parts.join(", ")
    }
}

impl LogicalOp {
    /// Identities of the object a drop or create acts on, for pairing them into replacements:
    /// `(true, key)` for creates, `(false, key)` for drops. A foreign key has two, its name and
    /// its columns, so a key dropped and added under a new name is a replacement too.
    pub(crate) fn replacement_keys(&self) -> Vec<(bool, String)> {
        let fk_columns = |table: &str, fk: &ForeignKey| {
            format!("foreign key {table}({}) -> {}", fk.columns.join(", "), fk.ref_table)
        };
        match self {
            LogicalOp::AddForeignKey { table, fk, .. } => {
                return vec![
                    (true, format!("foreign key {table}.{}", fk.display_name(table))),
                    (true, fk_columns(table, fk)),
                ];
            }
            LogicalOp::DropForeignKey { table, fk } => {
                return vec![
                    (false, format!("foreign key {table}.{}", fk.display_name(table))),
                    (false, fk_columns(table, fk)),
                ];
            }
            _ => {}
        }
        self.replacement_key().into_iter().collect()
    }

    fn replacement_key(&self) -> Option<(bool, String)> {
        match self {
            LogicalOp::CreateView { view } => Some((true, format!("view {}", view.name))),
            LogicalOp::DropView { view } => Some((false, format!("view {}", view.name))),
            // Only generated columns are dropped and added again in one plan.
            LogicalOp::AddColumn { table, column } => Some((true, format!("column {table}.{}", column.name))),
            LogicalOp::DropColumn { table, column } => {
                Some((false, format!("column {table}.{}", column.name)))
            }
            LogicalOp::CreateVirtualTable { vt } => Some((true, format!("virtual table {}", vt.name))),
            LogicalOp::DropVirtualTable { vt } => Some((false, format!("virtual table {}", vt.name))),
            LogicalOp::AddCheck { table, check, .. } => Some((true, format!("check {table}.{}", check.name))),
            LogicalOp::AddUnique { table, unique, .. } => {
                Some((true, format!("unique {table}.{}", unique.name)))
            }
            LogicalOp::DropUnique { table, unique } => {
                Some((false, format!("unique {table}.{}", unique.name)))
            }
            LogicalOp::DropCheck { table, check } => Some((false, format!("check {table}.{}", check.name))),
            LogicalOp::CreateIndex { table, index, .. } => {
                Some((true, format!("index {table}.{}", index.name)))
            }
            LogicalOp::DropIndex { table, index, .. } => {
                Some((false, format!("index {table}.{}", index.name)))
            }
            _ => None,
        }
    }

    /// Enum types this operation needs to exist.
    pub fn enums_used(&self) -> Vec<&str> {
        let cols: Vec<&Column> = match self {
            LogicalOp::CreateTable { table } => table.columns.values().collect(),
            LogicalOp::RebuildTable { to, .. } => to.columns.values().collect(),
            LogicalOp::AddColumn { column, .. } => vec![column],
            LogicalOp::AlterColumn { to, .. } => vec![to],
            _ => Vec::new(),
        };
        cols.into_iter().filter_map(enum_name).collect()
    }

    /// Enum types this operation stops using.
    pub fn enums_released(&self) -> Vec<&str> {
        let cols: Vec<&Column> = match self {
            LogicalOp::DropTable { table } => table.columns.values().collect(),
            LogicalOp::RebuildTable { from, .. } => from.columns.values().collect(),
            LogicalOp::DropColumn { column, .. } => vec![column],
            LogicalOp::AlterColumn { from, .. } => vec![from],
            _ => Vec::new(),
        };
        cols.into_iter().filter_map(enum_name).collect()
    }

    /// What this operation takes away for a while: the object a later operation of the same
    /// plan puts back under the same name (a view recreated, a key re-added around a key change,
    /// a check, unique constraint, index or sync trigger replaced), as (kind, table, name).
    pub(crate) fn dropped(&self) -> Option<(&'static str, &str, String)> {
        match self {
            LogicalOp::DropView { view } => Some(("view", "", view.name.clone())),
            LogicalOp::DropForeignKey { table, fk } => Some(("foreign key", table, fk.display_name(table))),
            LogicalOp::DropCheck { table, check } => Some(("check", table, check.name.clone())),
            LogicalOp::DropUnique { table, unique } => Some(("unique", table, unique.name.clone())),
            LogicalOp::DropIndex { table, index, .. } => Some(("index", table, index.name.clone())),
            LogicalOp::DropSync { sync } => Some(("sync", &sync.table, sync.name.clone())),
            _ => None,
        }
    }

    /// What this operation puts in place, in [`LogicalOp::dropped`]'s terms.
    pub(crate) fn added(&self) -> Option<(&'static str, &str, String)> {
        match self {
            LogicalOp::CreateView { view } => Some(("view", "", view.name.clone())),
            LogicalOp::AddForeignKey { table, fk, .. } => {
                Some(("foreign key", table, fk.display_name(table)))
            }
            LogicalOp::AddCheck { table, check, .. } => Some(("check", table, check.name.clone())),
            LogicalOp::AddUnique { table, unique, .. } => Some(("unique", table, unique.name.clone())),
            LogicalOp::CreateIndex { table, index, .. } => Some(("index", table, index.name.clone())),
            LogicalOp::CreateSync { sync } => Some(("sync", &sync.table, sync.name.clone())),
            _ => None,
        }
    }

    /// The columns a `Backfill` fills: its group's, or its one column (empty for other ops).
    pub fn backfilled(&self) -> Vec<&str> {
        match self {
            LogicalOp::Backfill { group, .. } if !group.is_empty() => {
                group.iter().map(|(c, _)| c.as_str()).collect()
            }
            LogicalOp::Backfill { column, .. } => vec![column.as_str()],
            _ => Vec::new(),
        }
    }

    pub fn table_name(&self) -> &str {
        match self {
            LogicalOp::CreateTable { table } | LogicalOp::DropTable { table } => &table.name,
            LogicalOp::RebuildTable { to, .. } => &to.name,
            LogicalOp::RenameTable { to, .. }
            | LogicalOp::RenameToView { to, .. }
            | LogicalOp::RenameFromView { to, .. } => to,
            LogicalOp::FinishSwap { started, .. } => &started.old,
            LogicalOp::CopyRows { copy, .. }
            | LogicalOp::CopyGaps { copy }
            | LogicalOp::VerifyCopied { copy } => &copy.table,
            LogicalOp::CheckRebuild { table, .. }
            | LogicalOp::ForgetCopy { table, .. }
            | LogicalOp::ForgetSwap { table, .. } => table,
            LogicalOp::SwapTables { swap } => &swap.table,
            LogicalOp::ValidateForeignKeys { keys, feature } => {
                keys.first().map(|(t, _)| t.as_str()).unwrap_or(feature.as_str())
            }
            LogicalOp::CreateView { view } | LogicalOp::DropView { view } => &view.name,
            LogicalOp::ReplaceView { to, .. } => &to.name,
            LogicalOp::CreateVirtualTable { vt } | LogicalOp::DropVirtualTable { vt } => &vt.name,
            LogicalOp::CreateSync { sync } | LogicalOp::DropSync { sync } => &sync.table,
            LogicalOp::CopyAcross { link, .. } => &link.to,
            LogicalOp::CreateEnum { r#enum } | LogicalOp::DropEnum { r#enum } => &r#enum.name,
            LogicalOp::AddEnumValue { name, .. } => name,
            LogicalOp::RecreateEnum { to, .. } => &to.name,
            LogicalOp::RenameEnumValue { name, .. } => name,
            LogicalOp::RunStep { step, .. } => match &step.action {
                Action::Set { table, .. } => table,
                _ => &step.name,
            },
            LogicalOp::VerifyStep { name, .. } => name,
            LogicalOp::CreateRole { role }
            | LogicalOp::AdoptRole { role, .. }
            | LogicalOp::DropRole { role } => &role.name,
            LogicalOp::AlterRole { name, .. } | LogicalOp::ReleaseRole { name, .. } => name,
            LogicalOp::GrantPrivileges { object, .. } | LogicalOp::RevokePrivileges { object, .. } => object,
            LogicalOp::RenameColumn { table, .. }
            | LogicalOp::Backfill { table, .. }
            | LogicalOp::RewriteValues { table, .. }
            | LogicalOp::VerifyFilled { table, .. }
            | LogicalOp::VerifyEvaluates { table, .. }
            | LogicalOp::AddColumn { table, .. }
            | LogicalOp::DropColumn { table, .. }
            | LogicalOp::AlterColumn { table, .. }
            | LogicalOp::SetPrimaryKey { table, .. }
            | LogicalOp::CreateIndex { table, .. }
            | LogicalOp::DropIndex { table, .. }
            | LogicalOp::AddForeignKey { table, .. }
            | LogicalOp::DropForeignKey { table, .. }
            | LogicalOp::RenameForeignKey { table, .. }
            | LogicalOp::AddUnique { table, .. }
            | LogicalOp::DropUnique { table, .. }
            | LogicalOp::AddCheck { table, .. }
            | LogicalOp::DropCheck { table, .. }
            | LogicalOp::ReplaceCheck { table, .. }
            | LogicalOp::InsertRow { table, .. }
            | LogicalOp::UpdateRow { table, .. }
            | LogicalOp::DeleteRow { table, .. } => table,
        }
    }

    /// The tables the operation's batched statements write (see `physical::Step::writes`).
    pub fn writes(&self) -> Vec<String> {
        match self {
            LogicalOp::Backfill { table, .. } | LogicalOp::RewriteValues { table, .. } => vec![table.clone()],
            LogicalOp::CopyAcross { link, .. } => vec![link.to.clone()],
            LogicalOp::CopyRows { copy, .. } | LogicalOp::CopyGaps { copy } => {
                vec![copy.shadow.clone(), "_ruin_meta".to_string()]
            }
            LogicalOp::RunStep { step, .. } => match &step.action {
                crate::steps::Action::Set { table, .. } => vec![table.clone()],
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    /// What each data-loss hazard of [`LogicalOp::hazards`] deletes, in the same order: a table
    /// (`column` is `None`) or a column. Used to tie each deletion to the lifecycle feature it
    /// belongs to, so approval can be given per feature.
    pub fn data_loss_subjects(&self) -> Vec<(String, Option<String>)> {
        match self {
            LogicalOp::DropTable { table } => vec![(table.name.clone(), None)],
            LogicalOp::DropView { view } if view.compat.is_some() => vec![(view.name.clone(), None)],
            // A generated column's values are computed from the rest of the row: nothing is lost.
            LogicalOp::DropColumn { table, column } if !column.is_generated() => {
                vec![(table.clone(), Some(column.name.clone()))]
            }
            LogicalOp::AlterColumn { table, from, to } => {
                match crate::casts::classify_cast(&from.ty, &to.ty) {
                    crate::casts::CastSafety::Lossy(_) => vec![(table.clone(), Some(to.name.clone()))],
                    _ => Vec::new(),
                }
            }
            LogicalOp::RebuildTable { from, to } => from
                .columns
                .values()
                .filter(|c| loses_values(c, to))
                .map(|c| (to.name.clone(), Some(c.name.clone())))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Dialect-independent risks. Dialects extend these via `Dialect::hazards`.
    pub fn hazards(&self) -> Vec<Hazard> {
        match self {
            LogicalOp::DropTable { table } => {
                vec![Hazard::DataLoss(format!("drops table {} and all its rows", table.name))]
            }
            // No data in it, but whatever still reads the old name stops working.
            LogicalOp::DropView { view } if view.compat.is_some() => vec![Hazard::BreaksReaders(format!(
                "{} (the compatibility view of {})",
                view.name,
                view.compat.as_ref().map(|c| c.table.as_str()).unwrap_or_default()
            ))],
            LogicalOp::DropColumn { table, column } if !column.is_generated() => {
                vec![Hazard::DataLoss(format!("drops column {table}.{}", column.name))]
            }
            LogicalOp::AddColumn { table, column } if column.is_generated() => {
                let mut hazards = Vec::new();
                if let Some(g) = column.generated.as_ref().filter(|g| g.stored) {
                    hazards.push(Hazard::TableRewrite(format!(
                        "{table}.{}: a stored generated column computes {} for every existing row, rewriting \
                         the table",
                        column.name, g.expr
                    )));
                }
                if !column.nullable {
                    hazards.push(Hazard::MayFail(format!(
                        "{table}.{} is NOT NULL: fails if its expression is NULL for an existing row",
                        column.name
                    )));
                }
                hazards
            }
            // An external-content index is rebuilt from its table; anything else holds its own rows.
            LogicalOp::DropVirtualTable { vt } if vt.content_table().is_none() => {
                vec![Hazard::DataLoss(format!("drops virtual table {} and all its rows", vt.name))]
            }
            LogicalOp::AddColumn { table, column } if !column.nullable && column.default.is_none() => {
                vec![Hazard::MayFail(format!(
                    "{table}.{} is NOT NULL without a default; fails if the table has rows",
                    column.name
                ))]
            }
            LogicalOp::AlterColumn { table, from, to } => {
                let mut hazards = Vec::new();
                let change = format!("{table}.{}: changing {} to {}", to.name, from.ty, to.ty);
                match crate::casts::classify_cast(&from.ty, &to.ty) {
                    crate::casts::CastSafety::Safe => {}
                    crate::casts::CastSafety::MayFail(why) => {
                        hazards.push(Hazard::MayFail(format!("{change}: {why}")))
                    }
                    crate::casts::CastSafety::Lossy(why) => {
                        hazards.push(Hazard::DataLoss(format!("{change}: {why}")))
                    }
                }
                if from.nullable && !to.nullable {
                    hazards.push(Hazard::MayFail(format!("{table}.{}: fails if any row is NULL", to.name)));
                }
                hazards
            }
            LogicalOp::AddCheck { table, check, .. } => {
                vec![Hazard::MayFail(format!("{table}: fails if existing rows violate check {}", check.name))]
            }
            LogicalOp::ReplaceCheck { table, to, widening: false, .. } => {
                vec![Hazard::MayFail(format!(
                    "{table}: fails if existing rows violate the new check {}",
                    to.name
                ))]
            }
            LogicalOp::CreateSync { sync } => {
                let transform = |v: Option<&BackfillSource>| matches!(v, Some(BackfillSource::Sql(_)));
                if transform(sync.source.as_ref()) || transform(sync.reverse.as_ref().map(|r| &r.value)) {
                    vec![Hazard::MayFail(format!(
                        "{}: old-app writes fail if the transform errors on a value they write (e.g. a value \
                         that does not convert); check the expression handles every value",
                        sync.table
                    ))]
                } else {
                    Vec::new()
                }
            }
            LogicalOp::DeleteRow { table, key } => {
                vec![Hazard::DataLoss(format!("deletes row {} (prune = true)", row_label(table, key)))]
            }
            LogicalOp::DropRole { role } => vec![Hazard::DataLoss(format!(
                "drops role {}: whatever connects as it stops working, and a password set outside ruin is lost",
                role.name
            ))],
            LogicalOp::RevokePrivileges { role, object, privileges } => vec![Hazard::RevokesAccess(format!(
                "{role} can no longer {} {object}; whatever relies on it fails",
                privilege_verbs(privileges)
            ))],
            LogicalOp::RunStep { step, batch_size, .. } => match &step.action {
                Action::Sql { sql } => {
                    let mut hazards = Vec::new();
                    if let Some(word) = crate::steps::deletes_data(sql) {
                        hazards.push(Hazard::DataLoss(format!(
                            "step {} deletes data (its SQL uses {word})",
                            step.name
                        )));
                    }
                    hazards.push(Hazard::WritesData(
                        "runs once on this database, in one transaction with its record".into(),
                    ));
                    hazards
                }
                Action::Set { table, .. } => vec![Hazard::WritesData(match batch_size {
                    Some(_) => format!(
                        "updates {table} once on this database; each batch commits on its own, so an \
                         interrupted apply resumes"
                    ),
                    None => format!(
                        "updates {table} once on this database, in one statement (no key to batch by)"
                    ),
                })],
                Action::Verify => Vec::new(),
            },
            LogicalOp::AddUnique { table, unique, .. } => vec![Hazard::MayFail(format!(
                "{table}: fails if existing rows have duplicate ({})",
                unique.columns.join(", ")
            ))],
            LogicalOp::RecreateEnum { from, to, columns } => {
                let removed: Vec<&String> = from.values.iter().filter(|v| !to.values.contains(v)).collect();
                let mut hazards = Vec::new();
                if !removed.is_empty() {
                    hazards.push(Hazard::MayFail(format!(
                        "enum {}: rows still using {} fail to convert",
                        to.name,
                        removed.iter().map(|v| format!("{v:?}")).collect::<Vec<_>>().join(", ")
                    )));
                }
                for c in columns {
                    hazards.push(Hazard::TableRewrite(format!(
                        "{}.{} is converted to the new enum",
                        c.table, c.column
                    )));
                }
                hazards
            }
            LogicalOp::RenameEnumValue { name, from, to } => vec![Hazard::MayFail(format!(
                "enum {name}: rows holding {from:?} hold {to:?} at once; app versions still writing {from:?} \
                 fail from then on (replaces_values {{ feature = ... }} lets old and new versions run side by side)"
            ))],
            LogicalOp::RewriteValues { table, column, values, batch_size, feature, .. } => {
                let pairs =
                    values.iter().map(|(a, b)| format!("{a:?} to {b:?}")).collect::<Vec<_>>().join(", ");
                let mut hazards = vec![Hazard::WritesData(format!(
                    "rewrites rows of {table}.{column} from {pairs}, {batch_size} rows per batch"
                ))];
                if feature.is_none() {
                    let old = values.iter().map(|(a, _)| format!("{a:?}")).collect::<Vec<_>>().join(", ");
                    hazards.push(Hazard::MayFail(format!(
                        "{table}.{column}: app versions still writing {old} fail once this plan completes \
                         (replaces_values {{ feature = ... }} lets old and new versions run side by side)"
                    )));
                }
                hazards
            }
            LogicalOp::RebuildTable { from, to } => {
                let mut hazards =
                    vec![Hazard::TableRewrite(format!("{} is recreated and its rows copied", to.name))];
                for col in from.columns.values().filter(|c| loses_values(c, to)) {
                    hazards.push(Hazard::DataLoss(format!("drops column {}.{}", to.name, col.name)));
                }
                for col in to.columns.values() {
                    match from.columns.get(&col.name) {
                        None | Some(Column { generated: Some(_), .. })
                            if col.is_generated()
                                && !col.nullable
                                && Some(col) != from.columns.get(&col.name) =>
                        {
                            hazards.push(Hazard::MayFail(format!(
                                "{}.{} is NOT NULL: fails if its expression is NULL for an existing row",
                                to.name, col.name
                            )));
                        }
                        None if !col.nullable && col.default.is_none() && !col.is_generated() => {
                            hazards.push(Hazard::MayFail(format!(
                                "{}.{} is NOT NULL without a default; fails if the table has rows",
                                to.name, col.name
                            )));
                        }
                        Some(old) if old.nullable && !col.nullable => {
                            hazards.push(Hazard::MayFail(format!(
                                "{}.{}: fails if any row is NULL",
                                to.name, col.name
                            )));
                        }
                        _ => {}
                    }
                }
                // Constraints new to the table are checked against the copied rows.
                // Not worth a warning: an unchanged or widened check, or one that reads only
                // columns the rebuild adds without a default (copied rows hold NULL there).
                let added_null = |name: &str| {
                    !from.columns.keys().any(|k| k.eq_ignore_ascii_case(name))
                        && to
                            .columns
                            .values()
                            .any(|c| c.name.eq_ignore_ascii_case(name) && c.default.is_none())
                };
                let looser = |c: &crate::schema::Check| {
                    let widened = from.checks.get(&c.name).is_some_and(|old| {
                        old.expr == c.expr || crate::checks::widens_as_written(&old.expr, &c.expr)
                    });
                    let reads = crate::views::referenced_columns(&c.expr);
                    widened || (!reads.is_empty() && reads.iter().all(|r| added_null(r)))
                };
                for check in to.checks.values().filter(|c| !looser(c)) {
                    hazards.push(Hazard::MayFail(format!(
                        "{}: fails if existing rows violate check {}",
                        to.name, check.name
                    )));
                }
                let had_unique = |cols: &[String]| {
                    from.uniques.values().any(|u| u.columns == cols)
                        || from.indexes.values().any(|i| i.is_unique_key() && i.columns() == cols)
                        || from.primary_key.as_ref().is_some_and(|pk| pk.columns == cols)
                };
                let new_uniques = to
                    .uniques
                    .values()
                    .map(|u| u.columns.clone())
                    .chain(to.indexes.values().filter(|i| i.is_unique_key()).map(|i| i.columns()))
                    .chain(to.primary_key.iter().map(|pk| pk.columns.clone()));
                for cols in new_uniques.filter(|c| !had_unique(c)) {
                    hazards.push(Hazard::MayFail(format!(
                        "{}: fails if existing rows have duplicate ({})",
                        to.name,
                        cols.join(", ")
                    )));
                }
                // Unique indexes over expressions or with a predicate: new unless the same index
                // was there.
                for index in to.indexes.values().filter(|i| i.unique && !i.is_unique_key()) {
                    if from.indexes.get(&index.name) != Some(index) {
                        hazards.push(Hazard::MayFail(format!(
                            "{}: fails if existing rows have duplicate ({}){}",
                            to.name,
                            index.key_text(),
                            index.options_text()
                        )));
                    }
                }
                for fk in
                    to.foreign_keys.iter().filter(|fk| !from.foreign_keys.iter().any(|f| f.same_shape(fk)))
                {
                    hazards.push(Hazard::MayFail(format!(
                        "{}: fails if existing rows violate foreign key ({}) -> {}",
                        to.name,
                        fk.columns.join(", "),
                        fk.ref_table
                    )));
                }
                hazards
            }
            _ => Vec::new(),
        }
    }

    /// Terraform-style marker: `+` create, `-` destroy, `~` change in place, `±` replace.
    pub fn symbol(&self) -> char {
        match self {
            LogicalOp::CreateTable { .. }
            | LogicalOp::AddColumn { .. }
            | LogicalOp::CreateIndex { .. }
            | LogicalOp::AddForeignKey { .. }
            | LogicalOp::AddCheck { .. }
            | LogicalOp::AddUnique { .. }
            | LogicalOp::CreateSync { .. }
            | LogicalOp::CreateView { .. }
            | LogicalOp::CreateVirtualTable { .. }
            | LogicalOp::CreateEnum { .. }
            | LogicalOp::AddEnumValue { .. }
            | LogicalOp::CreateRole { .. }
            | LogicalOp::GrantPrivileges { .. }
            | LogicalOp::InsertRow { .. } => '+',
            LogicalOp::DropTable { .. }
            | LogicalOp::DropColumn { .. }
            | LogicalOp::DropIndex { .. }
            | LogicalOp::DropForeignKey { .. }
            | LogicalOp::DropCheck { .. }
            | LogicalOp::DropUnique { .. }
            | LogicalOp::DropSync { .. }
            | LogicalOp::DropView { .. }
            | LogicalOp::DropVirtualTable { .. }
            | LogicalOp::DropEnum { .. }
            | LogicalOp::DropRole { .. }
            | LogicalOp::RevokePrivileges { .. }
            | LogicalOp::DeleteRow { .. } => '-',
            LogicalOp::AlterColumn { .. }
            | LogicalOp::SetPrimaryKey { .. }
            | LogicalOp::RenameTable { .. }
            | LogicalOp::RenameToView { .. }
            | LogicalOp::RenameFromView { .. }
            | LogicalOp::FinishSwap { .. }
            | LogicalOp::RenameColumn { .. }
            | LogicalOp::RenameForeignKey { .. }
            | LogicalOp::ReplaceView { .. }
            | LogicalOp::Backfill { .. }
            | LogicalOp::CopyAcross { .. }
            | LogicalOp::RenameEnumValue { .. }
            | LogicalOp::RewriteValues { .. }
            | LogicalOp::UpdateRow { .. }
            | LogicalOp::AdoptRole { .. }
            | LogicalOp::AlterRole { .. }
            | LogicalOp::ReleaseRole { .. }
            | LogicalOp::ReplaceCheck { widening: true, .. }
            | LogicalOp::CopyRows { .. }
            | LogicalOp::CopyGaps { .. }
            | LogicalOp::SwapTables { .. }
            | LogicalOp::ValidateForeignKeys { .. }
            | LogicalOp::ForgetCopy { .. }
            | LogicalOp::ForgetSwap { .. } => '~',
            LogicalOp::VerifyFilled { .. }
            | LogicalOp::VerifyEvaluates { .. }
            | LogicalOp::VerifyStep { .. }
            | LogicalOp::VerifyCopied { .. }
            | LogicalOp::CheckRebuild { .. } => '?',
            LogicalOp::RunStep { .. } => '>',
            LogicalOp::RebuildTable { .. }
            | LogicalOp::RecreateEnum { .. }
            | LogicalOp::ReplaceCheck { widening: false, .. } => '±',
        }
    }

    /// The one-line description plans show: `rebuild table posts`, `add column users.email`.
    pub fn headline(&self) -> String {
        self.describe().0
    }

    /// One-line description, plus indented detail lines.
    pub(crate) fn describe(&self) -> (String, Vec<String>) {
        match self {
            LogicalOp::CopyRows { copy, resume } => (
                format!("copy {} -> {} (batches of {})", copy.table, copy.shadow, copy.batch_size),
                match resume {
                    Some(after) => vec![format!("resumes after key ({})", after.join(", "))],
                    None => Vec::new(),
                },
            ),
            LogicalOp::CopyGaps { copy } => {
                (format!("copy rows of {} missing from {}", copy.table, copy.shadow), Vec::new())
            }
            LogicalOp::VerifyCopied { copy } => {
                (format!("verify {} holds exactly the rows of {}", copy.shadow, copy.table), Vec::new())
            }
            LogicalOp::CheckRebuild { table, check, .. } => match check {
                crate::table_copy::RebuildCheck::Unique { name, columns, .. } => (
                    format!("verify {table} has no duplicate ({}) for {name}", columns.join(", ")),
                    Vec::new(),
                ),
                crate::table_copy::RebuildCheck::OrderedKey { columns } => (
                    format!("verify {table}'s key ({}) is ordered by the catalog", columns.join(", ")),
                    Vec::new(),
                ),
                crate::table_copy::RebuildCheck::OwnedByUs => {
                    (format!("verify {table} belongs to ruin's role"), Vec::new())
                }
                crate::table_copy::RebuildCheck::OnlyOurTriggers { .. } => {
                    (format!("verify {table} has no triggers but ruin's"), Vec::new())
                }
                crate::table_copy::RebuildCheck::Carried { .. } => {
                    (format!("verify the swap can carry everything {table} has"), Vec::new())
                }
                crate::table_copy::RebuildCheck::Fits { table: child, column, to } => {
                    (format!("verify every {child}.{} fits {to}", column.name), Vec::new())
                }
            },
            LogicalOp::SwapTables { swap } => {
                let (out_of, out_to) = swap.moving_out();
                let mut lines = match (&swap.incoming, swap.back) {
                    // SQLite: the table rebuilt, the old one kept beside it (or restored).
                    (Some(_), false) => vec![format!(
                        "{} rebuilt in the new shape, the old one kept as {}",
                        swap.table, swap.old
                    )],
                    (Some(_), true) => {
                        vec![format!("{} dropped, {} renamed back to {}", swap.table, swap.old, swap.table)]
                    }
                    (None, _) => {
                        vec![format!("{out_of} -> {out_to}, {} -> {}", swap.moving_in(), swap.table)]
                    }
                };
                for c in &swap.children {
                    let retype: Vec<String> = c
                        .retype
                        .iter()
                        .map(|(from, to)| format!("{}.{} {} -> {}", c.table, from.name, from.ty, to.ty))
                        .collect();
                    lines.push(match retype.is_empty() {
                        true => format!("re-point {}.{}", c.table, c.fk.display_name(&c.table)),
                        false => format!(
                            "re-point {}.{} ({})",
                            c.table,
                            c.fk.display_name(&c.table),
                            retype.join(", ")
                        ),
                    });
                }
                for v in &swap.views {
                    lines.push(format!(
                        "{} view {}",
                        if v.recreate { "recreate" } else { "replace" },
                        v.name
                    ));
                }
                let head = match (swap.back, swap.renamed) {
                    (false, false) if swap.incoming.is_some() => {
                        format!("rebuild {} in the new shape", swap.table)
                    }
                    (true, false) if swap.incoming.is_some() => {
                        format!("restore {} from {}", swap.table, swap.old)
                    }
                    (false, false) => format!("swap {} in as {}", swap.shadow, swap.table),
                    (true, false) => format!("swap {} back in as {}", swap.old, swap.table),
                    (false, true) => format!("finish the swap of {}", swap.table),
                    (true, true) => format!("finish the swap back of {}", swap.table),
                };
                (head, lines)
            }
            LogicalOp::ValidateForeignKeys { keys, .. } => (
                format!(
                    "validate {}",
                    keys.iter().map(|(t, k)| format!("{t}.{k}")).collect::<Vec<_>>().join(", ")
                ),
                Vec::new(),
            ),
            LogicalOp::ForgetCopy { table, .. } => {
                (format!("forget the rebuild records of {table}"), Vec::new())
            }
            LogicalOp::ForgetSwap { table, .. } => {
                (format!("forget the interrupted swap of {table}"), Vec::new())
            }
            LogicalOp::CreateTable { table } => {
                (format!("create table {}", table.name), table.columns.values().map(column_line).collect())
            }
            LogicalOp::DropTable { table } => (format!("drop table {}", table.name), Vec::new()),
            LogicalOp::InsertRow { table, key, values } => (
                format!("row {}", row_label(table, key)),
                key.iter().chain(values).map(|(c, v)| format!("{c} = {v}")).collect(),
            ),
            LogicalOp::UpdateRow { table, key, set, from } => (
                format!("row {}", row_label(table, key)),
                set.iter()
                    .zip(from)
                    .map(|((c, v), (_, old))| match old {
                        Some(old) => format!("{c}: {old} -> {v}"),
                        None => format!("{c}: (new column) -> {v}"),
                    })
                    .collect(),
            ),
            LogicalOp::DeleteRow { table, key } => (format!("row {}", row_label(table, key)), Vec::new()),
            LogicalOp::RunStep { step, key, batch_size, resume, before_ddl, .. } => {
                let mut lines: Vec<String> = step.description.iter().map(|d| format!("# {d}")).collect();
                if *before_ddl {
                    lines.push(format!(
                        "runs just before {} is added (the plan commits in parts here)",
                        step.before.join(", ")
                    ));
                }
                match &step.action {
                    Action::Sql { sql } => lines.extend(sql.trim().lines().map(|l| l.trim_end().to_string())),
                    Action::Set { table, set, filter, .. } => {
                        lines.extend(set.iter().map(|(c, v)| format!("set {table}.{c} = {v}")));
                        if let Some(f) = filter {
                            lines.push(format!("where {}", f.trim()));
                        }
                        let by: Vec<&str> = key.iter().map(|k| k.name.as_str()).collect();
                        lines.push(match batch_size {
                            Some(n) => format!("{n} rows at a time, by {}", by.join(", ")),
                            None => "in one statement".into(),
                        });
                    }
                    Action::Verify => {}
                }
                if let Some(v) = &step.verify {
                    lines.push(format!("verify: {}", v.trim()));
                }
                if let Some((batches, rows)) = resume {
                    lines.push(format!(
                        "resumes after batch {batches} ({rows} rows done by an interrupted apply)"
                    ));
                }
                (format!("run step {}", step.name), lines)
            }
            LogicalOp::VerifyStep { name, verify, gate, completes, description } => {
                let mut lines = vec![verify.trim().to_string()];
                match gate {
                    Some((feature, stage)) => lines.push(format!("required before {feature} leaves {stage}")),
                    None => lines.push("required before anything else in this apply".into()),
                }
                if *completes {
                    lines.push("the application does this step; it is done once this holds".into());
                }
                if let Some(d) = description {
                    lines.push(format!("# {d}"));
                }
                (format!("verify step {name}"), lines)
            }
            LogicalOp::RenameTable { from, to } => (format!("rename table {from} -> {to}"), Vec::new()),
            LogicalOp::RenameToView { from, to, resume, .. } => (
                format!("rename table {from} -> {to}, compatibility view {from} -> {to} (written through)"),
                match resume {
                    crate::table_replaces::SwapResume::Start => Vec::new(),
                    crate::table_replaces::SwapResume::Placeholder => {
                        vec!["resumes an interrupted apply: the placeholder table is already there".into()]
                    }
                },
            ),
            LogicalOp::RenameFromView { from, to, .. } => {
                (format!("drop compatibility view {to}, rename table {from} -> {to}"), Vec::new())
            }
            LogicalOp::FinishSwap { started, drop_view, drop_table } => {
                let what = if started.rollback { "rollback" } else { "rename" };
                let mut lines = Vec::new();
                lines.extend(drop_view.iter().map(|v| format!("drop view {v} (if there)")));
                lines.extend(
                    drop_table.iter().map(|t| format!("drop placeholder table {t} (if there and empty)")),
                );
                (format!("finish the interrupted {what} of table {} -> {}", started.old, started.new), lines)
            }
            LogicalOp::CreateRole { role } => {
                (format!("create role {}", role.name), vec![login_line(role.login)])
            }
            LogicalOp::AdoptRole { role, from_login } => {
                let mut lines =
                    vec!["exists, created outside ruin: this database manages it from now on".to_string()];
                if *from_login != role.login {
                    lines.push(format!("login {from_login} -> {}", role.login));
                }
                (format!("adopt role {}", role.name), lines)
            }
            LogicalOp::AlterRole { name, login } => {
                (format!("alter role {name}"), vec![format!("login {} -> {login}", !login)])
            }
            LogicalOp::DropRole { role } => (format!("drop role {}", role.name), Vec::new()),
            LogicalOp::ReleaseRole { name, why } => {
                let mut lines = vec!["no longer declared; not dropped, because it".to_string()];
                lines.extend(why.iter().map(|w| format!("  {w}")));
                lines.push("this database stops managing it".into());
                (format!("release role {name}"), lines)
            }
            LogicalOp::GrantPrivileges { role, object, privileges } => {
                (format!("grant {} on {object} to {role}", privileges.join(", ")), Vec::new())
            }
            LogicalOp::RevokePrivileges { role, object, privileges } => {
                (format!("revoke {} on {object} from {role}", privileges.join(", ")), Vec::new())
            }
            LogicalOp::Backfill { table, batch_size, group, .. } if !group.is_empty() => {
                let cols: Vec<&str> = group.iter().map(|(c, _)| c.as_str()).collect();
                let mut lines: Vec<String> = group
                    .iter()
                    .map(|(c, v)| match v {
                        BackfillSource::Column(src) => format!("{c} from {src}"),
                        BackfillSource::Sql(s) => format!("{c} = {s}"),
                    })
                    .collect();
                let (target, unset) = match cols.as_slice() {
                    [one] => (one.to_string(), format!("{one} is null")),
                    _ => (format!("{{{}}}", cols.join(", ")), format!("{} are all null", cols.join(", "))),
                };
                lines.push(format!("where {unset}, {batch_size} rows at a time"));
                (format!("backfill {table}.{target}"), lines)
            }
            LogicalOp::Backfill { table, column, source, batch_size, .. } => (
                format!("backfill {table}.{column}"),
                vec![match source {
                    BackfillSource::Column(c) => {
                        format!("from {c}, where {column} is null, {batch_size} rows at a time")
                    }
                    BackfillSource::Sql(s) => {
                        format!("= {s}, where {column} is null, {batch_size} rows at a time")
                    }
                }],
            ),
            LogicalOp::CopyAcross { link, batch_size, .. } => {
                let cols: Vec<String> = link.columns.iter().map(|(from, _)| from.clone()).collect();
                let key = |pairs: &[(String, String)]| {
                    pairs
                        .iter()
                        .map(|(f, t)| format!("{}.{t} = {}.{f}", link.to, link.from))
                        .collect::<Vec<_>>()
                };
                let how = if link.to_child {
                    format!(
                        "inserts the missing {} rows of {} rows with a value to move, then fills each moved column \
                         that is null in the existing ones",
                        link.to, link.from
                    )
                } else {
                    format!(
                        "fills each moved column that is null in the {} rows, from {} rows with a value",
                        link.to, link.from
                    )
                };
                (
                    format!("copy {} from {} to {}", cols.join(", "), link.from, link.to),
                    vec![
                        format!("{how}, {batch_size} rows at a time"),
                        format!("by {}", key(&link.key).join(", ")),
                    ],
                )
            }
            LogicalOp::CreateSync { sync } if sync.link.is_some() => {
                let link = sync.link.as_ref().expect("checked");
                let cols: Vec<String> = link.columns.iter().map(|(from, _)| from.clone()).collect();
                let mut lines = vec![format!(
                    "writes to {}.{{{}}} are written to the same {} row{}",
                    link.from,
                    cols.join(", "),
                    link.to,
                    if link.to_child { " (inserted if missing and there is a value)" } else { "" }
                )];
                if !link.to_child {
                    lines.push(format!("deleting a {} row clears them in {}", link.from, link.to));
                }
                (format!("create sync trigger {} on {}", sync.name, sync.table), lines)
            }
            LogicalOp::CreateSync { sync } if sync.group.is_some() => {
                let group = sync.group.as_ref().expect("checked");
                let new = group.new_columns();
                let mut lines =
                    vec![format!("writes to {{{}}} fill {{{}}}", group.old.join(", "), new.join(", "))];
                lines.extend(group.forward.iter().map(|(c, v)| match v {
                    BackfillSource::Column(src) => format!("  {c} from {src}"),
                    BackfillSource::Sql(s) => format!("  {c} = {s}"),
                }));
                if !group.reverse.is_empty() {
                    lines.push(format!("writes to {{{}}} fill {{{}}}", new.join(", "), group.old.join(", ")));
                    lines.extend(group.reverse.iter().map(|(c, v)| match v {
                        BackfillSource::Column(src) => format!("  {c} from {src}"),
                        BackfillSource::Sql(s) => format!("  {c} = {s}"),
                    }));
                }
                (format!("create sync trigger {} on {}", sync.name, sync.table), lines)
            }
            LogicalOp::CreateSync { sync } => {
                let mut lines = vec![match &sync.source {
                    Some(crate::lifecycle::BackfillSource::Column(c)) => {
                        format!("writes to {c} fill {}", sync.column)
                    }
                    Some(crate::lifecycle::BackfillSource::Sql(s)) => {
                        format!("writes fill {} = {s}", sync.column)
                    }
                    None => match &sync.rewrite {
                        Some(rw) => {
                            let pairs: Vec<String> =
                                rw.values.iter().map(|(a, b)| format!("{a:?} as {b:?}")).collect();
                            format!("writes of {} store {}", sync.column, pairs.join(", "))
                        }
                        None => match &sync.copy {
                            Some(c) if c.reverse => format!(
                                "writes to {} are written to {} (matched by {}); a write it can't take is skipped and \
                                 recorded",
                                sync.table,
                                c.to,
                                c.key.join(", ")
                            ),
                            Some(c) => format!(
                                "writes to {} are written to {} (matched by {}), in the writer's transaction",
                                sync.table,
                                c.to,
                                c.key.join(", ")
                            ),
                            None => String::new(),
                        },
                    },
                }];
                if let Some(rev) = &sync.reverse {
                    lines.push(format!("writes to {} fill {}", sync.column, rev.column));
                }
                (format!("create sync trigger {} on {}", sync.name, sync.table), lines)
            }
            LogicalOp::DropSync { sync } => {
                (format!("drop sync trigger {} on {}", sync.name, sync.table), Vec::new())
            }
            LogicalOp::VerifyFilled { table, column } => (
                format!("verify {table}.{column} has no NULL rows"),
                vec!["required before it is tightened".into()],
            ),
            LogicalOp::VerifyEvaluates { table, column, expr, distinct } if !distinct.is_empty() => (
                format!("verify {expr} gives no duplicate values in {table}"),
                vec![format!("before installing the trigger that fills {column} with it (a unique key)")],
            ),
            LogicalOp::VerifyEvaluates { table, column, expr, .. } => (
                format!("verify {expr} evaluates for every row of {table}"),
                vec![format!("before installing the trigger that fills {column} with it")],
            ),
            LogicalOp::CreateView { view } => (
                format!("create view {}", view.name),
                view.sql.trim().lines().map(str::trim).map(String::from).collect(),
            ),
            LogicalOp::DropView { view } if view.compat.is_some() => {
                (format!("drop compatibility view {}", view.name), Vec::new())
            }
            LogicalOp::DropView { view } => (format!("drop view {}", view.name), Vec::new()),
            LogicalOp::ReplaceView { to, .. } => (
                format!("replace view {}", to.name),
                to.sql.trim().lines().map(str::trim).map(String::from).collect(),
            ),
            LogicalOp::CreateVirtualTable { vt } => (
                format!("create virtual table {}", vt.name),
                vec![format!("using {}({})", vt.module, vt.arg_list().join(", "))],
            ),
            LogicalOp::DropVirtualTable { vt } => (format!("drop virtual table {}", vt.name), Vec::new()),
            LogicalOp::CreateEnum { r#enum } => {
                (format!("create enum {}", r#enum.name), vec![format!("({})", r#enum.values.join(", "))])
            }
            LogicalOp::DropEnum { r#enum } => (format!("drop enum {}", r#enum.name), Vec::new()),
            LogicalOp::AddEnumValue { name, value, after, before } => (
                format!("add value {value:?} to enum {name}"),
                vec![match (after, before) {
                    (Some(prev), _) => format!("after {prev:?}"),
                    (None, Some(next)) => format!("before {next:?}"),
                    (None, None) => String::new(),
                }],
            ),
            LogicalOp::RecreateEnum { from, to, columns } => {
                let mut lines = vec![format!("({}) -> ({})", from.values.join(", "), to.values.join(", "))];
                lines.extend(columns.iter().map(|c| format!("converts {}.{}", c.table, c.column)));
                (format!("recreate enum {}", to.name), lines)
            }
            LogicalOp::RenameEnumValue { name, from, to } => {
                (format!("rename value {from:?} of enum {name} -> {to:?}"), Vec::new())
            }
            LogicalOp::RewriteValues { table, column, values, .. } => (
                format!("rewrite values of {table}.{column}"),
                values.iter().map(|(a, b)| format!("{a:?} -> {b:?}")).collect(),
            ),
            LogicalOp::AddCheck { table, check, validate_separately } => {
                let mut lines = vec![check.expr.clone()];
                if *validate_separately {
                    lines.push(VALIDATED_SEPARATELY.into());
                }
                (format!("add check {} on {table}", check.name), lines)
            }
            LogicalOp::ReplaceCheck { table, from, to, widening, validate_separately } => {
                let mut lines = vec![format!("{} -> {}", from.expr, to.expr)];
                if from.expr.strip_suffix(crate::checks::NOT_VALID) == Some(to.expr.as_str()) {
                    lines.push(
                        "NOT VALID in the database (an apply stopped before validating it): replaced, so rows \
                         written before it was added are checked too"
                            .into(),
                    );
                }
                if *validate_separately {
                    lines.push(VALIDATED_SEPARATELY.into());
                }
                let verb = if *widening { "widen" } else { "replace" };
                (format!("{verb} check {} on {table}", to.name), lines)
            }
            LogicalOp::AddUnique { table, unique, concurrently } => (
                format!("add unique {} on {table} ({})", unique.name, unique.columns.join(", ")),
                if *concurrently { vec![INDEX_BUILT_CONCURRENTLY.into()] } else { Vec::new() },
            ),
            LogicalOp::DropUnique { table, unique } => {
                (format!("drop unique {} on {table}", unique.name), Vec::new())
            }
            LogicalOp::DropCheck { table, check } => {
                let mut lines = Vec::new();
                if check.name.ends_with(crate::checks::NOT_NULL_SUFFIX) {
                    lines.push(
                        "ruin's own, left by an apply stopped before it finished making the column NOT NULL"
                            .into(),
                    );
                } else if check.expr.ends_with(crate::checks::NOT_VALID) {
                    lines.push(format!(
                        "NOT VALID: added outside ruin (rows written before it aren't checked), and the schema files \
                         don't declare it (earlier ruin versions didn't see NOT VALID checks, so they left it \
                         alone). Declare it to keep it (the first apply validates it), or keep it as it is with \
                         `ignore {{ constraints = [\"{table}.{}\"] }}`",
                        check.name
                    ));
                }
                (format!("drop check {} on {table}", check.name), lines)
            }
            LogicalOp::RenameColumn { table, from, to } => {
                (format!("rename column {table}.{from} -> {to}"), Vec::new())
            }
            LogicalOp::AddColumn { table, column } => {
                (format!("add column {table}.{}", column.name), vec![column_line(column)])
            }
            LogicalOp::DropColumn { table, column } => {
                (format!("drop column {table}.{}", column.name), Vec::new())
            }
            LogicalOp::AlterColumn { table, from, to } => {
                (format!("alter column {table}.{}", to.name), column_changes(from, to))
            }
            LogicalOp::SetPrimaryKey { table, from, to, concurrently } => {
                let mut lines = vec![format!("{} -> {}", pk_text(from), pk_text(to))];
                if *concurrently {
                    lines.push(INDEX_BUILT_CONCURRENTLY.into());
                }
                (format!("set primary key on {table}"), lines)
            }
            LogicalOp::CreateIndex { table, index, concurrently } => (
                format!(
                    "create {}index {} on {table} ({}){}",
                    if index.unique { "unique " } else { "" },
                    index.name,
                    index.key_text(),
                    index.options_text()
                ),
                if *concurrently { vec!["concurrently, without blocking writes".into()] } else { Vec::new() },
            ),
            LogicalOp::DropIndex { table, index, .. } => {
                (format!("drop index {} on {table}", index.name), Vec::new())
            }
            LogicalOp::AddForeignKey { table, fk, validate_separately } => (
                format!(
                    "add foreign key {} on {table}({}) -> {}({})",
                    fk.display_name(table),
                    fk.columns.join(", "),
                    fk.ref_table,
                    fk.ref_columns.join(", ")
                ),
                if *validate_separately { vec![VALIDATED_SEPARATELY.into()] } else { Vec::new() },
            ),
            LogicalOp::DropForeignKey { table, fk } => (
                format!(
                    "drop foreign key {} on {table}({}) -> {}",
                    fk.display_name(table),
                    fk.columns.join(", "),
                    fk.ref_table
                ),
                Vec::new(),
            ),
            LogicalOp::RenameForeignKey { table, from, fk } => {
                (format!("rename foreign key {from} -> {} on {table}", fk.display_name(table)), Vec::new())
            }
            LogicalOp::RebuildTable { from, to } => {
                let mut lines = Vec::new();
                for col in to.columns.values() {
                    match from.columns.get(&col.name) {
                        None => lines.push(format!("+ {}", column_line(col))),
                        Some(old) if old != col => {
                            for change in column_changes(old, col) {
                                lines.push(format!("~ {}: {change}", col.name));
                            }
                        }
                        Some(_) => {}
                    }
                }
                for col in from.columns.values().filter(|c| !to.columns.contains_key(&c.name)) {
                    lines.push(format!("- {}", col.name));
                }
                if from.primary_key != to.primary_key {
                    lines.push(format!(
                        "~ primary key: {} -> {}",
                        pk_text(&from.primary_key),
                        pk_text(&to.primary_key)
                    ));
                }
                for fk in &to.foreign_keys {
                    if let Some(old) = from.foreign_keys.iter().find(|f| f.same_shape(fk) && !f.same(fk)) {
                        lines.push(format!(
                            "~ foreign key {} -> {}",
                            old.display_name(&from.name),
                            fk.display_name(&to.name)
                        ));
                    }
                    if !from.foreign_keys.iter().any(|f| f.same_shape(fk)) {
                        lines.push(format!(
                            "+ foreign key ({}) -> {}({})",
                            fk.columns.join(", "),
                            fk.ref_table,
                            fk.ref_columns.join(", ")
                        ));
                    }
                }
                for u in to.uniques.values().filter(|u| from.uniques.get(&u.name) != Some(*u)) {
                    lines.push(format!("+ unique {} ({})", u.name, u.columns.join(", ")));
                }
                for u in from.uniques.values().filter(|u| !to.uniques.contains_key(&u.name)) {
                    lines.push(format!("- unique {}", u.name));
                }
                for check in to.checks.values().filter(|c| from.checks.get(&c.name) != Some(*c)) {
                    lines.push(format!("+ check {}: {}", check.name, check.expr));
                }
                for check in from.checks.values().filter(|c| !to.checks.contains_key(&c.name)) {
                    lines.push(format!("- check {}", check.name));
                }
                for fk in &from.foreign_keys {
                    if !to.foreign_keys.iter().any(|f| f.same_shape(fk)) {
                        lines.push(format!("- foreign key ({}) -> {}", fk.columns.join(", "), fk.ref_table));
                    }
                }
                for trigger in from.triggers.keys() {
                    lines.push(format!("= trigger {trigger} (not modelled; re-created as stored)"));
                }
                (format!("rebuild table {}", to.name), lines)
            }
        }
    }
}

/// Plan detail for constraints added `NOT VALID` and validated afterwards.
const VALIDATED_SEPARATELY: &str =
    "existing rows validated afterwards, without blocking writes (outside the plan's transaction)";

/// Plan detail for unique constraints and primary keys made from an index built concurrently.
const INDEX_BUILT_CONCURRENTLY: &str =
    "its index built concurrently first, without blocking writes (outside the plan's transaction)";

fn login_line(login: bool) -> String {
    if login { "login (no password: set one outside ruin)".into() } else { "no login".into() }
}

/// `select from, insert into` for a hazard line.
fn privilege_verbs(privileges: &[String]) -> String {
    let verbs: Vec<String> = privileges
        .iter()
        .map(|p| match p.as_str() {
            "select" | "delete" => format!("{p} from"),
            "insert" => "insert into".to_string(),
            "update" | "truncate" => p.clone(),
            other => format!("use {other} on"),
        })
        .collect();
    verbs.join(" or ")
}

fn enum_name(c: &Column) -> Option<&str> {
    match &c.ty {
        LogicalType::Enum { name } => Some(name),
        _ => None,
    }
}

/// Whether a rebuild into `to` loses the values `col` stores: it is dropped, or becomes a
/// generated column (a generated column's own values are computed, and lose nothing).
fn loses_values(col: &Column, to: &Table) -> bool {
    !col.is_generated() && to.columns.get(&col.name).is_none_or(Column::is_generated)
}

fn column_line(c: &Column) -> String {
    let mut s = format!("{} {}", c.name, c.ty);
    if let Some(g) = &c.generated {
        write!(s, " {}", g.describe()).unwrap();
    }
    if !c.nullable {
        s.push_str(" not null");
    }
    if let Some(d) = &c.default {
        write!(s, " default {d}").unwrap();
    }
    if c.identity {
        s.push_str(" identity");
    }
    s
}

fn column_changes(from: &Column, to: &Column) -> Vec<String> {
    let mut out = Vec::new();
    if from.ty != to.ty {
        out.push(format!("type {} -> {}", from.ty, to.ty));
    }
    if from.nullable != to.nullable {
        out.push(if to.nullable { "drop not null".into() } else { "set not null".into() });
    }
    if from.default != to.default {
        out.push(format!(
            "default {} -> {}",
            from.default.as_deref().unwrap_or("none"),
            to.default.as_deref().unwrap_or("none")
        ));
    }
    if from.identity != to.identity {
        out.push(format!("identity {} -> {}", from.identity, to.identity));
    }
    if from.generated != to.generated {
        let show = |g: &Option<crate::schema::Generated>| {
            g.as_ref().map_or("not generated".into(), |g| g.describe())
        };
        out.push(format!("{} -> {}", show(&from.generated), show(&to.generated)));
    }
    out
}

fn pk_text(pk: &Option<PrimaryKey>) -> String {
    match pk {
        Some(pk) => format!("({})", pk.columns.join(", ")),
        None => "none".into(),
    }
}

impl LogicalPlan {
    /// Whether nothing may be moved out of the plan's transactions that could stay in them (a
    /// concurrent index build or drop, a unique constraint's or key's concurrent build, NOT
    /// NULL's validation): committing early
    /// would leave something the plan only takes away for a while missing meanwhile, and for
    /// good if the later step failed. That is: something dropped and put back under the same
    /// name (a view recreated, a foreign key re-added around a key change, a replaced check,
    /// unique constraint, index or sync trigger), a table rebuilt, an enum recreated, or a data
    /// step run ahead of a constraint (what follows it must roll back with the constraint). A
    /// plain drop is the end state: committing it early loses nothing.
    pub fn keeps_transactions_whole(&self) -> bool {
        let added: Vec<_> = self.nodes.iter().filter_map(|n| n.op.added()).collect();
        self.nodes.iter().any(|n| match &n.op {
            LogicalOp::RebuildTable { .. }
            | LogicalOp::RecreateEnum { .. }
            | LogicalOp::RunStep { before_ddl: true, .. } => true,
            op => op.dropped().is_some_and(|d| added.contains(&d)),
        })
    }

    /// Keeps unique constraints and keys in the plan's transactions where
    /// [`LogicalPlan::keeps_transactions_whole`] says so, and index builds and drops where they
    /// would otherwise run while something is taken away for a while: a `CREATE`/`DROP INDEX
    /// CONCURRENTLY` runs outside the transaction, committing what came before it (a view
    /// dropped around a column replace, say), which would stay gone if a later step failed.
    ///
    /// The windows: from the drop of something put back under the same name (a view, foreign
    /// key, check, unique constraint or sync trigger) to its return, from a column's drop to its
    /// return under the same name (a replace), and from a data step run ahead of a constraint to
    /// that constraint, each end included. An index operation in one stays in the transaction,
    /// and so do both halves of an index dropped and put back that reads a replaced column (see
    /// [`LogicalPlan::tied_indexes`]). Any other index dropped and built again opens no window: its
    /// drop and build stay concurrent, as a non-concurrent drop would hold `ACCESS EXCLUSIVE`
    /// through the build; if the build fails, the index is missing until the next apply. A table
    /// rebuilt or an enum recreated is one operation, which nothing runs in the middle of.
    /// Expects the plan in order.
    pub fn keep_transactions_whole(&mut self) {
        if !self.keeps_transactions_whole() {
            return;
        }
        let ops: Vec<&LogicalOp> = self.nodes.iter().map(|n| &n.op).collect();
        // What `op` takes away and puts back: put-backs other than indexes, and column replaces.
        let away = |op: &LogicalOp| -> Option<(&'static str, String, String)> {
            match op {
                LogicalOp::DropColumn { table, column } => {
                    Some(("column", table.clone(), column.name.clone()))
                }
                op => op.dropped().filter(|d| d.0 != "index").map(|(k, t, n)| (k, t.to_string(), n)),
            }
        };
        let back = |op: &LogicalOp| -> Option<(&'static str, String, String)> {
            match op {
                LogicalOp::AddColumn { table, column } => {
                    Some(("column", table.clone(), column.name.clone()))
                }
                op => op.added().filter(|a| a.0 != "index").map(|(k, t, n)| (k, t.to_string(), n)),
            }
        };
        let mut windows: Vec<(usize, usize)> = Vec::new();
        for (i, op) in ops.iter().enumerate() {
            if let Some(key) = away(op)
                && let Some(j) = ops.iter().rposition(|o| back(o).as_ref() == Some(&key))
                && j > i
            {
                windows.push((i, j));
            }
            // A data step ahead of a constraint: the planner places it just before the operation
            // adding the constraint (`planner::plan`), after any other steps ahead of the same one.
            if matches!(op, LogicalOp::RunStep { before_ddl: true, .. }) {
                let constraint = (i + 1..ops.len())
                    .find(|&k| !matches!(ops[k], LogicalOp::RunStep { before_ddl: true, .. }));
                debug_assert!(constraint.is_some(), "a step ahead of a constraint ends the plan");
                windows.push((i, constraint.unwrap_or(i)));
            }
        }
        // Indexes dropped and put back on a column replaced (see `LogicalPlan::tied_indexes`).
        let tied = Self::tied_indexes(&ops);
        let mut pairs: Vec<(usize, usize)> = Vec::new();
        for (i, op) in ops.iter().enumerate() {
            if let Some(d) = op.dropped().filter(|d| d.0 == "index" && tied.contains(d))
                && let Some(j) = ops.iter().rposition(|o| o.added().is_some_and(|a| a == d))
            {
                pairs.push((i, j));
            }
        }
        let inside = |k: usize| {
            windows.iter().any(|&(i, j)| i <= k && k <= j) || pairs.iter().any(|&(i, j)| k == i || k == j)
        };
        for (k, node) in self.nodes.iter_mut().enumerate() {
            match &mut node.op {
                LogicalOp::AddUnique { concurrently, .. } | LogicalOp::SetPrimaryKey { concurrently, .. } => {
                    *concurrently = false;
                }
                LogicalOp::CreateIndex { concurrently, .. } | LogicalOp::DropIndex { concurrently, .. }
                    if inside(k) =>
                {
                    *concurrently = false;
                }
                _ => {}
            }
        }
    }

    /// Indexes `ops` drop and put back that read a column the plan replaces (drops and adds
    /// again under the same name, a generated column's new expression, say), in
    /// [`LogicalOp::dropped`]'s terms: they go and come back with the column, in its transaction.
    /// Other indexes put back are independent of the rest of the plan.
    pub(crate) fn tied_indexes<'a>(ops: &[&'a LogicalOp]) -> Vec<(&'static str, &'a str, String)> {
        let replaced: Vec<(&str, &str)> = ops
            .iter()
            .filter_map(|op| match op {
                LogicalOp::DropColumn { table, column }
                    if ops.iter().any(|o| {
                        matches!(o, LogicalOp::AddColumn { table: t, column: c } if t == table && c.name == column.name)
                    }) =>
                {
                    Some((table.as_str(), column.name.as_str()))
                }
                _ => None,
            })
            .collect();
        let put_back = Self::put_back_refs(ops);
        ops.iter()
            .filter_map(|op| match op {
                LogicalOp::DropIndex { table, index, .. }
                    if put_back.contains(&("index", table.as_str(), index.name.clone()))
                        && replaced.iter().any(|(t, c)| {
                            t == table && index.referenced_columns().iter().any(|r| r.eq_ignore_ascii_case(c))
                        }) =>
                {
                    Some(("index", table.as_str(), index.name.clone()))
                }
                _ => None,
            })
            .collect()
    }

    fn put_back_refs<'a>(ops: &[&'a LogicalOp]) -> Vec<(&'static str, &'a str, String)> {
        let added: Vec<_> = ops.iter().filter_map(|op| op.added()).collect();
        ops.iter().filter_map(|op| op.dropped()).filter(|d| added.contains(d)).collect()
    }

    /// What `ops` drop and put back under the same name (see [`LogicalOp::dropped`]).
    pub(crate) fn put_back(ops: &[LogicalOp]) -> Vec<(&'static str, &str, String)> {
        let added: Vec<_> = ops.iter().filter_map(LogicalOp::added).collect();
        ops.iter().filter_map(LogicalOp::dropped).filter(|d| added.contains(d)).collect()
    }

    pub fn from_ops(ops: impl IntoIterator<Item = LogicalOp>) -> Self {
        LogicalPlan {
            nodes: ops
                .into_iter()
                .map(|op| Node { op, deps: Vec::new(), hazards: Vec::new(), feature: None })
                .collect(),
            groups: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn ops(&self) -> impl Iterator<Item = &LogicalOp> {
        self.nodes.iter().map(|n| &n.op)
    }

    pub fn hazards(&self) -> Vec<Hazard> {
        self.nodes.iter().flat_map(|n| n.hazards.iter().cloned()).collect()
    }

    pub fn summary(&self) -> Summary {
        let keys = |create: bool| -> std::collections::BTreeSet<String> {
            self.ops()
                .flat_map(LogicalOp::replacement_keys)
                .filter(|(c, _)| *c == create)
                .map(|(_, k)| k)
                .collect()
        };
        let replaced: std::collections::BTreeSet<String> =
            keys(true).intersection(&keys(false)).cloned().collect();
        let is_replaced = |op: &LogicalOp| op.replacement_keys().iter().any(|(_, k)| replaced.contains(k));

        let replace = self.ops().filter(|op| is_replaced(op) && op.replacement_keys()[0].0).count();
        let mut s = Summary { replace, ..Summary::default() };
        for op in self.ops() {
            if is_replaced(op)
                || matches!(
                    op,
                    LogicalOp::VerifyFilled { .. }
                        | LogicalOp::VerifyEvaluates { .. }
                        | LogicalOp::VerifyStep { .. }
                )
            {
                continue;
            }
            if let LogicalOp::RunStep { .. } = op {
                s.run += 1;
                continue;
            }
            if let LogicalOp::ReplaceCheck { widening: false, .. } = op {
                s.replace += 1;
                continue;
            }
            match op.symbol() {
                '+' => s.create += 1,
                '-' => s.destroy += 1,
                _ => s.change += 1,
            }
        }
        s
    }

    /// Human-readable plan, in the spirit of `terraform plan` and Polars' `explain()`.
    pub fn explain(&self) -> String {
        self.explain_with(None)
    }

    /// As [`LogicalPlan::explain`], with what each operation's statements in `physical` lock
    /// (one line per lock, see `locks::summarize`).
    pub fn explain_with(&self, physical: Option<&crate::physical::PhysicalPlan>) -> String {
        let mut out = String::new();
        for (i, node) in self.nodes.iter().enumerate() {
            let (head, details) = node.op.describe();
            let deps = if node.deps.is_empty() {
                String::new()
            } else {
                let ids: Vec<_> = node.deps.iter().map(|d| format!("#{d}")).collect();
                format!("  (after {})", ids.join(", "))
            };
            let feature = node.feature.as_ref().map(|f| format!("  [{f}]")).unwrap_or_default();
            writeln!(out, "#{i} {} {head}{deps}{feature}", node.op.symbol()).unwrap();
            for line in details {
                writeln!(out, "      {line}").unwrap();
            }
            for hazard in &node.hazards {
                writeln!(out, "      ! {hazard}").unwrap();
            }
            if let Some(physical) = physical {
                // A database-wide lock is held until the plan's transaction commits whatever the
                // statement; it is worth a line only where the statement takes long.
                let locks = crate::locks::summarize(physical.steps.iter().filter(|s| s.node == i));
                for lock in locks.iter().filter(|l| !l.database || l.duration.is_long()) {
                    writeln!(out, "      lock: {lock}").unwrap();
                }
            }
        }
        if !self.groups.is_empty() {
            writeln!(out, "\nLinked steps:").unwrap();
            for g in &self.groups {
                let ids: Vec<String> = g.nodes.iter().map(|n| format!("#{n}")).collect();
                writeln!(out, "  {} ({})", g.title, ids.join(", ")).unwrap();
                writeln!(out, "      {}", g.why).unwrap();
            }
        }
        let s = self.summary();
        write!(out, "\nPlan: {}.", s.describe("to add", "to change", "to replace", "to destroy", "to run"))
            .unwrap();
        out
    }
}
