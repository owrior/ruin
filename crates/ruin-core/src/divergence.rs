//! How a database differs from the schema files, for a one-line summary under a plan: whether it
//! is only *behind* (applying adds or changes what the files declare), or also has objects the
//! files don't declare (from another branch, or made by hand), which applying would drop.
//!
//! Read from the plan's operations, so it agrees with what `apply` would do. Operations a
//! lifecycle feature's stage move explains (labelled with the feature) are not counted: the
//! summary reports those as stage moves instead.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::lifecycle::{Binding, Element};
use crate::logical::LogicalOp;
use crate::planner::{Deferred, Plan};
use crate::schema::Table;

/// What kind of object a difference is about, in the order summaries list them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Table,
    Column,
    Index,
    Constraint,
    View,
    Enum,
    Row,
    Role,
    Privilege,
}

impl Kind {
    fn noun(self, n: usize) -> &'static str {
        match (self, n == 1) {
            (Kind::Table, true) => "table",
            (Kind::Table, false) => "tables",
            (Kind::Column, true) => "column",
            (Kind::Column, false) => "columns",
            (Kind::Index, true) => "index",
            (Kind::Index, false) => "indexes",
            (Kind::Constraint, true) => "constraint",
            (Kind::Constraint, false) => "constraints",
            (Kind::View, true) => "view",
            (Kind::View, false) => "views",
            (Kind::Enum, true) => "enum",
            (Kind::Enum, false) => "enums",
            (Kind::Row, true) => "reference row",
            (Kind::Row, false) => "reference rows",
            (Kind::Role, true) => "role",
            (Kind::Role, false) => "roles",
            (Kind::Privilege, true) => "privilege",
            (Kind::Privilege, false) => "privileges",
        }
    }
}

/// One object: its kind and name (`table.column` for what lives in a table, the table for rows).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Object {
    pub kind: Kind,
    pub name: String,
}

impl fmt::Display for Object {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            Kind::Row => write!(f, "rows of {}", self.name),
            kind => write!(f, "{} {}", kind.noun(1), self.name),
        }
    }
}

/// How the database differs from the schema files, by what applying the plan does about it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Divergence {
    /// Declared in the files, missing from the database: applying adds them.
    pub missing: Vec<Object>,
    /// In both, but different (renames included): applying changes them.
    pub changed: Vec<Object>,
    /// Only in the database: applying drops them (or, deferred, leaves them for later).
    pub extra: Vec<Object>,
    /// Data steps the plan runs.
    pub steps: usize,
}

impl Divergence {
    pub fn is_empty(&self) -> bool {
        self.missing.is_empty() && self.changed.is_empty() && self.extra.is_empty() && self.steps == 0
    }

    /// Whether the database is only behind the files: nothing in it that they don't declare.
    pub fn is_behind(&self) -> bool {
        self.extra.is_empty() && !self.is_empty()
    }

    /// `3 tables, 2 columns to add; 1 column to change; 1 data step to run` (empty when nothing
    /// is missing or changed).
    pub fn describe_behind(&self) -> String {
        let mut parts = Vec::new();
        for (objects, verb) in [(&self.missing, "to add"), (&self.changed, "to change")] {
            if !objects.is_empty() {
                parts.push(format!("{} {verb}", counts(objects)));
            }
        }
        if self.steps > 0 {
            parts.push(format!("{} data step{} to run", self.steps, if self.steps == 1 { "" } else { "s" }));
        }
        parts.join("; ")
    }

    /// The objects only in the database, by name (at most `limit`, then how many more).
    pub fn describe_extra(&self, limit: usize) -> String {
        let mut names: Vec<String> = self.extra.iter().take(limit).map(ToString::to_string).collect();
        if self.extra.len() > limit {
            names.push(format!("and {} more", self.extra.len() - limit));
        }
        names.join(", ")
    }
}

/// `3 tables, 2 columns`.
fn counts(objects: &[Object]) -> String {
    let mut by_kind: BTreeMap<Kind, usize> = BTreeMap::new();
    for o in objects {
        *by_kind.entry(o.kind).or_default() += 1;
    }
    by_kind.iter().map(|(k, n)| format!("{n} {}", k.noun(*n))).collect::<Vec<_>>().join(", ")
}

/// Whether a lifecycle feature controls this element.
fn bound(bindings: &[Binding], element: &Element) -> bool {
    bindings.iter().any(|b| &b.element == element)
}

/// Whether a check is one engines without enum types get for an enum column (generated, not
/// declared), by the shape of its name: `..._enum_<8 hex digits>`, or the older `..._enum` (see
/// `planner::enum_check_name`).
fn generated_check(name: &str) -> bool {
    name.ends_with("_enum")
        || name.rsplit_once("_enum_").is_some_and(|(_, hash)| {
            hash.len() == 8 && hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

/// Accumulates creates and drops by object, so a drop and a create of the same object count
/// once, as a change.
#[derive(Default)]
struct Tally {
    created: BTreeMap<Object, Option<String>>,
    dropped: BTreeMap<Object, Option<String>>,
    changed: BTreeSet<Object>,
    steps: usize,
}

impl Tally {
    fn create(&mut self, kind: Kind, name: String) {
        self.created.insert(Object { kind, name }, None);
    }
    fn drop(&mut self, kind: Kind, name: String) {
        self.dropped.insert(Object { kind, name }, None);
    }
    fn change(&mut self, kind: Kind, name: String) {
        self.changed.insert(Object { kind, name });
    }

    /// The differences a table rebuild makes, element by element, leaving out those a lifecycle
    /// feature controls.
    fn rebuild(&mut self, from: &Table, to: &Table, bindings: &[Binding]) {
        let t = &to.name;
        let column = |c: &String| Element::Column { table: t.clone(), column: c.clone() };
        for (name, col) in &to.columns {
            if bound(bindings, &column(name)) {
                continue;
            }
            match from.columns.get(name) {
                None => self.create(Kind::Column, format!("{t}.{name}")),
                Some(old) if old != col => self.change(Kind::Column, format!("{t}.{name}")),
                Some(_) => {}
            }
        }
        for name in from.columns.keys().filter(|c| !to.columns.contains_key(*c)) {
            if !bound(bindings, &column(name)) {
                self.drop(Kind::Column, format!("{t}.{name}"));
            }
        }
        let constraints = |table: &Table| -> BTreeMap<(Kind, String), String> {
            let mut out = BTreeMap::new();
            for (name, i) in &table.indexes {
                out.insert((Kind::Index, name.clone()), format!("{i:?}"));
            }
            for (name, u) in &table.uniques {
                out.insert((Kind::Constraint, name.clone()), format!("{u:?}"));
            }
            for (name, c) in &table.checks {
                if !generated_check(name) {
                    out.insert((Kind::Constraint, name.clone()), format!("{c:?}"));
                }
            }
            for fk in &table.foreign_keys {
                out.insert((Kind::Constraint, fk.display_name(t)), format!("{fk:?}"));
            }
            if let Some(pk) = &table.primary_key {
                out.insert((Kind::Constraint, "primary key".into()), format!("{pk:?}"));
            }
            out
        };
        let (old, new) = (constraints(from), constraints(to));
        let names: BTreeSet<&(Kind, String)> = old.keys().chain(new.keys()).collect();
        for key @ (kind, name) in names {
            if bound(bindings, &Element::Constraint { table: t.clone(), name: name.clone() }) {
                continue;
            }
            let qualified = format!("{t}.{name}");
            match (old.get(key), new.get(key)) {
                (None, Some(_)) => self.create(*kind, qualified),
                (Some(_), None) => self.drop(*kind, qualified),
                (Some(a), Some(b)) if a != b => self.change(*kind, qualified),
                _ => {}
            }
        }
    }

    fn finish(mut self) -> Divergence {
        let both: Vec<Object> =
            self.created.keys().filter(|o| self.dropped.contains_key(*o)).cloned().collect();
        for o in both {
            let (a, b) = (self.created.remove(&o).flatten(), self.dropped.remove(&o).flatten());
            // A view recreated around a change to a table it reads, with the same query, is not
            // a difference of its own.
            if o.kind != Kind::View || a != b {
                self.changed.insert(o);
            }
        }
        Divergence {
            missing: self.created.into_keys().collect(),
            changed: self.changed.into_iter().collect(),
            extra: self.dropped.into_keys().collect(),
            steps: self.steps,
        }
    }
}

/// How the plan's database differs from the schema files it was planned against.
pub fn divergence(plan: &Plan) -> Divergence {
    let mut tally = Tally::default();
    for node in &plan.logical.nodes {
        if let LogicalOp::RunStep { .. } = &node.op {
            tally.steps += 1;
            continue;
        }
        if let LogicalOp::RebuildTable { from, to } = &node.op {
            tally.rebuild(from, to, &plan.bindings);
            continue;
        }
        // A lifecycle stage move, reported as such.
        if node.feature.is_some() {
            continue;
        }
        let in_table = |table: &str, name: &str| format!("{table}.{name}");
        match &node.op {
            LogicalOp::CreateTable { table } => tally.create(Kind::Table, table.name.clone()),
            LogicalOp::DropTable { table } => tally.drop(Kind::Table, table.name.clone()),
            LogicalOp::AddColumn { table, column } => {
                tally.create(Kind::Column, in_table(table, &column.name))
            }
            LogicalOp::DropColumn { table, column } => {
                tally.drop(Kind::Column, in_table(table, &column.name))
            }
            LogicalOp::AlterColumn { table, to, .. } => tally.change(Kind::Column, in_table(table, &to.name)),
            LogicalOp::RenameColumn { table, to, .. } => tally.change(Kind::Column, in_table(table, to)),
            LogicalOp::RenameTable { to, .. }
            | LogicalOp::RenameToView { to, .. }
            | LogicalOp::RenameFromView { to, .. } => tally.change(Kind::Table, to.clone()),
            LogicalOp::FinishSwap { .. }
            | LogicalOp::CopyRows { .. }
            | LogicalOp::CopyGaps { .. }
            | LogicalOp::VerifyCopied { .. }
            | LogicalOp::CheckRebuild { .. }
            | LogicalOp::ValidateForeignKeys { .. }
            | LogicalOp::ForgetCopy { .. }
            | LogicalOp::ForgetSwap { .. } => {}
            LogicalOp::SwapTables { swap } => tally.change(Kind::Table, swap.table.clone()),
            LogicalOp::SetPrimaryKey { table, .. } => {
                tally.change(Kind::Constraint, in_table(table, "primary key"))
            }
            LogicalOp::CreateIndex { table, index, .. } => {
                tally.create(Kind::Index, in_table(table, &index.name))
            }
            LogicalOp::DropIndex { table, index, .. } => {
                tally.drop(Kind::Index, in_table(table, &index.name))
            }
            LogicalOp::AddForeignKey { table, fk, .. } => {
                tally.create(Kind::Constraint, in_table(table, &fk.display_name(table)))
            }
            LogicalOp::DropForeignKey { table, fk } => {
                tally.drop(Kind::Constraint, in_table(table, &fk.display_name(table)))
            }
            LogicalOp::RenameForeignKey { table, fk, .. } => {
                tally.change(Kind::Constraint, in_table(table, &fk.display_name(table)))
            }
            LogicalOp::AddUnique { table, unique, .. } => {
                tally.create(Kind::Constraint, in_table(table, &unique.name))
            }
            LogicalOp::DropUnique { table, unique } => {
                tally.drop(Kind::Constraint, in_table(table, &unique.name))
            }
            // Ruin's own not-null check, left by an apply stopped midway: the database is behind.
            LogicalOp::DropCheck { table, check } if check.name.ends_with(crate::checks::NOT_NULL_SUFFIX) => {
                tally.change(Kind::Constraint, in_table(table, &check.name))
            }
            LogicalOp::AddCheck { table, check, .. } | LogicalOp::DropCheck { table, check } => {
                if !generated_check(&check.name) {
                    let name = in_table(table, &check.name);
                    if matches!(node.op, LogicalOp::AddCheck { .. }) {
                        tally.create(Kind::Constraint, name);
                    } else {
                        tally.drop(Kind::Constraint, name);
                    }
                }
            }
            LogicalOp::ReplaceCheck { table, to, .. } => {
                if !generated_check(&to.name) {
                    tally.change(Kind::Constraint, in_table(table, &to.name))
                }
            }
            LogicalOp::CreateEnum { r#enum } => tally.create(Kind::Enum, r#enum.name.clone()),
            LogicalOp::DropEnum { r#enum } => tally.drop(Kind::Enum, r#enum.name.clone()),
            LogicalOp::AddEnumValue { name, .. } => tally.change(Kind::Enum, name.clone()),
            LogicalOp::RecreateEnum { to, .. } => tally.change(Kind::Enum, to.name.clone()),
            // Renamed values: a change to the enum, whether in place or row by row.
            LogicalOp::RenameEnumValue { name: e, .. } | LogicalOp::RewriteValues { r#enum: e, .. } => {
                tally.change(Kind::Enum, e.clone())
            }
            LogicalOp::CreateView { view } => {
                tally
                    .created
                    .insert(Object { kind: Kind::View, name: view.name.clone() }, Some(view.sql.clone()));
            }
            LogicalOp::ReplaceView { to, .. } => tally.change(Kind::View, to.name.clone()),
            LogicalOp::DropView { view } => {
                tally
                    .dropped
                    .insert(Object { kind: Kind::View, name: view.name.clone() }, Some(view.sql.clone()));
            }
            // Counted as tables: to a reader of the summary they are tables.
            LogicalOp::CreateVirtualTable { vt } => tally.create(Kind::Table, vt.name.clone()),
            LogicalOp::DropVirtualTable { vt } => tally.drop(Kind::Table, vt.name.clone()),
            LogicalOp::InsertRow { table, .. } => tally.create(Kind::Row, table.clone()),
            LogicalOp::UpdateRow { table, .. } => tally.change(Kind::Row, table.clone()),
            LogicalOp::DeleteRow { table, .. } => tally.drop(Kind::Row, table.clone()),
            LogicalOp::CreateRole { role } => tally.create(Kind::Role, role.name.clone()),
            LogicalOp::DropRole { role } => tally.drop(Kind::Role, role.name.clone()),
            LogicalOp::AdoptRole { role, .. } => tally.change(Kind::Role, role.name.clone()),
            LogicalOp::AlterRole { name, .. } | LogicalOp::ReleaseRole { name, .. } => {
                tally.change(Kind::Role, name.clone())
            }
            LogicalOp::GrantPrivileges { role, object, privileges } => {
                for p in privileges {
                    tally.create(Kind::Privilege, format!("{p} on {object} to {role}"));
                }
            }
            LogicalOp::RevokePrivileges { role, object, privileges } => {
                for p in privileges {
                    tally.drop(Kind::Privilege, format!("{p} on {object} from {role}"));
                }
            }
            // Lifecycle machinery and checks: not objects of their own.
            LogicalOp::Backfill { .. }
            | LogicalOp::CopyAcross { .. }
            | LogicalOp::CreateSync { .. }
            | LogicalOp::DropSync { .. }
            | LogicalOp::VerifyFilled { .. }
            | LogicalOp::VerifyEvaluates { .. }
            | LogicalOp::VerifyStep { .. }
            | LogicalOp::RunStep { .. }
            | LogicalOp::RebuildTable { .. } => {}
        }
    }
    let column_bound = |table: &str, column: &str| {
        bound(&plan.bindings, &Element::Column { table: table.into(), column: column.into() })
    };
    for d in &plan.deferred {
        match d {
            Deferred::DropTable { table }
                if !bound(&plan.bindings, &Element::Table { table: table.clone() }) =>
            {
                tally.drop(Kind::Table, table.clone())
            }
            Deferred::DropColumn { table, column, .. } if !column_bound(table, column) => {
                tally.drop(Kind::Column, format!("{table}.{column}"))
            }
            Deferred::ChangeType { table, column, .. } => {
                tally.change(Kind::Column, format!("{table}.{column}"))
            }
            Deferred::DeleteRow { table, .. } => tally.drop(Kind::Row, table.clone()),
            _ => {}
        }
    }
    tally.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logical::{LogicalPlan, Node};
    use crate::schema::{Column, Index, View};
    use crate::types::LogicalType;

    fn plan_of(ops: Vec<(LogicalOp, Option<&str>)>) -> Plan {
        let mut plan: Plan = serde_json::from_value(serde_json::json!({
            "version": 1, "dialect": "sqlite", "dialect_version": "3.45.0", "fingerprint": "",
            "logical": { "nodes": [] }, "physical": { "dialect": "sqlite", "steps": [] }
        }))
        .unwrap();
        plan.logical = LogicalPlan {
            nodes: ops
                .into_iter()
                .map(|(op, f)| Node { op, deps: Vec::new(), hazards: Vec::new(), feature: f.map(Into::into) })
                .collect(),
            groups: Vec::new(),
        };
        plan
    }

    fn col(name: &str) -> Column {
        Column::new(name, LogicalType::Int { bits: 32 })
    }

    /// Ruin's own not-null check, left by an apply stopped midway, is the database being behind,
    /// not an object made outside the files; a hand-added NOT VALID check is extra, and the plan
    /// says why it goes and how to keep it.
    #[test]
    fn leftover_not_null_checks_are_behind() {
        let check = |name: &str, expr: &str| crate::schema::Check { name: name.into(), expr: expr.into() };
        let ours = check("users_email__ruin_not_null", "email IS NOT NULL NOT VALID");
        let plan = plan_of(vec![(LogicalOp::DropCheck { table: "users".into(), check: ours.clone() }, None)]);
        assert!(divergence(&plan).is_behind());
        let op = LogicalOp::DropCheck { table: "users".into(), check: ours };
        assert!(op.describe().1.iter().any(|l| l.contains("ruin's own")), "{:?}", op.describe());
        let theirs = check("users_email_len", "length(email) > 3 NOT VALID");
        let plan =
            plan_of(vec![(LogicalOp::DropCheck { table: "users".into(), check: theirs.clone() }, None)]);
        assert!(!divergence(&plan).is_behind());
        let op = LogicalOp::DropCheck { table: "users".into(), check: theirs };
        assert!(
            op.describe()
                .1
                .iter()
                .any(|l| l.contains("ignore { constraints = [\"users.users_email_len\"] }")),
            "{:?}",
            op.describe()
        );
    }

    #[test]
    fn additions_only_are_behind() {
        let plan = plan_of(vec![
            (LogicalOp::CreateTable { table: Table::new("receipts") }, None),
            (LogicalOp::AddColumn { table: "calls".into(), column: col("duration_ms") }, None),
            (LogicalOp::AddColumn { table: "calls".into(), column: col("region") }, None),
            // A lifecycle stage move is not counted as an object of its own.
            (LogicalOp::DropColumn { table: "calls".into(), column: col("old") }, Some("f")),
        ]);
        let d = divergence(&plan);
        assert!(d.is_behind(), "{d:?}");
        assert_eq!(d.describe_behind(), "1 table, 2 columns to add");
    }

    #[test]
    fn objects_only_in_the_database_are_named() {
        let view = |sql: &str| View::new("v", sql, Vec::new());
        let plan = plan_of(vec![
            (LogicalOp::DropTable { table: Table::new("experiments") }, None),
            (LogicalOp::DropColumn { table: "calls".into(), column: col("scratch") }, None),
            (
                LogicalOp::CreateIndex {
                    table: "calls".into(),
                    index: Index::on_columns("calls_at", vec!["at".into()], false),
                    concurrently: false,
                },
                None,
            ),
            // Recreated unchanged around the table change: not a difference.
            (LogicalOp::DropView { view: view("SELECT 1") }, None),
            (LogicalOp::CreateView { view: view("SELECT 1") }, None),
        ]);
        let d = divergence(&plan);
        assert!(!d.is_behind());
        assert_eq!(d.describe_extra(5), "table experiments, column calls.scratch");
        assert_eq!(d.describe_behind(), "1 index to add");
        assert_eq!(d.describe_extra(1), "table experiments, and 1 more");
    }

    #[test]
    fn generated_enum_checks_are_not_objects() {
        assert!(generated_check(&crate::planner::enum_check_name("t", "mood")));
        assert!(generated_check(&crate::planner::legacy_enum_check_name("t", "mood")));
        assert!(!generated_check("price_positive"));
    }

    #[test]
    fn rebuilds_are_read_element_by_element() {
        let mut from = Table::new("t");
        from.columns.insert("id".into(), col("id"));
        from.columns.insert("gone".into(), col("gone"));
        let mut to = Table::new("t");
        to.columns.insert("id".into(), col("id"));
        to.columns.insert("added".into(), col("added"));
        let plan = plan_of(vec![(LogicalOp::RebuildTable { from, to }, Some("f"))]);
        let d = divergence(&plan);
        assert_eq!(d.missing, vec![Object { kind: Kind::Column, name: "t.added".into() }]);
        assert_eq!(d.extra, vec![Object { kind: Kind::Column, name: "t.gone".into() }]);
    }
}
