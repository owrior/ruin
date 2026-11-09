//! Objects ruin leaves alone: the `ignore { }` block, and what introspection could not model.
//!
//! Introspection does not stop at the first object ruin cannot represent (a partial index, a
//! partitioned table, a column with a collation of its own). It records each one as
//! [`Unmanaged`], with the reason, in [`Schema::unmanaged`], and reads everything else. Planning
//! then takes the database through [`isolate`]: objects the desired schema's [`Ignore`] rules
//! cover are moved out of the schema into that list, and any refused object no rule covers is an
//! error that lists them all at once, with an `ignore` block that would cover them.
//!
//! An ignored object is never introspected into the diff, created or dropped. What would harm one
//! as a side effect (dropping the column an ignored index uses, a SQLite rebuild of a table that
//! has one) is refused by [`check_plan`] rather than done.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::logical::{LogicalOp, LogicalPlan};
use crate::schema::Schema;

/// The kinds of object an `ignore` block can name. Tables and views by name; the rest as
/// `"<table>.<name>"` (a trigger on a view as `"<view>.<trigger>"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectKind {
    Table,
    View,
    Column,
    Index,
    /// Primary key, unique, check, foreign key or exclusion constraint.
    Constraint,
    Trigger,
}

impl ObjectKind {
    pub const ALL: [ObjectKind; 6] = [
        ObjectKind::Table,
        ObjectKind::View,
        ObjectKind::Column,
        ObjectKind::Index,
        ObjectKind::Constraint,
        ObjectKind::Trigger,
    ];

    pub fn noun(self) -> &'static str {
        match self {
            ObjectKind::Table => "table",
            ObjectKind::View => "view",
            ObjectKind::Column => "column",
            ObjectKind::Index => "index",
            ObjectKind::Constraint => "constraint",
            ObjectKind::Trigger => "trigger",
        }
    }

    /// The attribute of the `ignore` block that lists this kind.
    pub fn attribute(self) -> &'static str {
        match self {
            ObjectKind::Table => "tables",
            ObjectKind::View => "views",
            ObjectKind::Column => "columns",
            ObjectKind::Index => "indexes",
            ObjectKind::Constraint => "constraints",
            ObjectKind::Trigger => "triggers",
        }
    }

    pub fn from_attribute(attr: &str) -> Option<Self> {
        ObjectKind::ALL.into_iter().find(|k| k.attribute() == attr)
    }

    /// Whether objects of this kind belong to a table (and are named `"<table>.<name>"`).
    pub fn is_child(self) -> bool {
        !matches!(self, ObjectKind::Table | ObjectKind::View)
    }
}

/// An object in the database that ruin does not manage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unmanaged {
    pub kind: ObjectKind,
    /// The table (or view, for a trigger) the object belongs to; `None` for tables and views.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    pub name: String,
    /// True when ruin cannot represent the object, so it must be ignored for planning to go
    /// ahead. False for objects left unmanaged by an ignore rule, or as a consequence of one.
    pub refused: bool,
    /// Why it is unmanaged, as a phrase following the object: "is partitioned (PARTITION BY)".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Columns of `table` the object uses; `None` when not known (an expression): any of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub columns: Option<Vec<String>>,
    /// Other tables or views the object depends on: a foreign key's target, what a view reads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
}

impl Unmanaged {
    /// An object ruin cannot represent. `table` is the owner of a child object.
    pub fn refused(kind: ObjectKind, table: Option<&str>, name: &str, reason: impl Into<String>) -> Self {
        Unmanaged {
            kind,
            table: table.map(str::to_string),
            name: name.to_string(),
            refused: true,
            reason: Some(reason.into()),
            columns: None,
            depends_on: Vec::new(),
        }
    }

    fn ignored(kind: ObjectKind, table: Option<&str>, name: &str) -> Self {
        Unmanaged { refused: false, reason: None, ..Unmanaged::refused(kind, table, name, "") }
    }

    pub fn with_columns(mut self, columns: Vec<String>) -> Self {
        self.columns = Some(columns);
        self
    }

    pub fn with_depends_on(mut self, depends_on: Vec<String>) -> Self {
        self.depends_on = depends_on;
        self
    }

    /// The name an `ignore` block uses: `name`, or `table.name` for a child object.
    pub fn key(&self) -> String {
        match &self.table {
            Some(table) => format!("{table}.{}", self.name),
            None => self.name.clone(),
        }
    }

    fn uses_column(&self, column: &str) -> bool {
        self.columns.as_ref().is_none_or(|cols| cols.iter().any(|c| c.eq_ignore_ascii_case(column)))
    }
}

impl fmt::Display for Unmanaged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.kind.noun(), self.key())?;
        if let Some(reason) = &self.reason {
            write!(f, " {reason}")?;
        }
        Ok(())
    }
}

/// The `ignore { }` block: names, or glob patterns (`*` any run of characters, `?` one), of
/// objects ruin leaves unmanaged. Ignoring a table also ignores everything on it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ignore {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tables: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub views: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub indexes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constraints: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub triggers: Vec<String>,
}

impl Ignore {
    pub fn is_empty(&self) -> bool {
        ObjectKind::ALL.iter().all(|k| self.patterns(*k).is_empty())
    }

    pub fn patterns(&self, kind: ObjectKind) -> &[String] {
        match kind {
            ObjectKind::Table => &self.tables,
            ObjectKind::View => &self.views,
            ObjectKind::Column => &self.columns,
            ObjectKind::Index => &self.indexes,
            ObjectKind::Constraint => &self.constraints,
            ObjectKind::Trigger => &self.triggers,
        }
    }

    pub fn patterns_mut(&mut self, kind: ObjectKind) -> &mut Vec<String> {
        match kind {
            ObjectKind::Table => &mut self.tables,
            ObjectKind::View => &mut self.views,
            ObjectKind::Column => &mut self.columns,
            ObjectKind::Index => &mut self.indexes,
            ObjectKind::Constraint => &mut self.constraints,
            ObjectKind::Trigger => &mut self.triggers,
        }
    }

    /// The first pattern of `kind` matching `key` (`name`, or `table.name`).
    pub fn matching(&self, kind: ObjectKind, key: &str) -> Option<&str> {
        self.patterns(kind).iter().find(|p| glob(p, key)).map(String::as_str)
    }

    pub fn matches(&self, kind: ObjectKind, key: &str) -> bool {
        self.matching(kind, key).is_some()
    }

    /// Whether `object` is covered: named itself, or its table or view is.
    pub fn covers(&self, object: &Unmanaged) -> bool {
        self.matches(object.kind, &object.key())
            || object
                .table
                .as_deref()
                .is_some_and(|t| self.matches(ObjectKind::Table, t) || self.matches(ObjectKind::View, t))
    }

    pub fn add(&mut self, object: &Unmanaged) {
        let key = object.key();
        let list = self.patterns_mut(object.kind);
        if !list.contains(&key) {
            list.push(key);
        }
    }

    pub fn merge(&mut self, other: &Ignore) {
        for kind in ObjectKind::ALL {
            for p in other.patterns(kind) {
                if !self.patterns(kind).contains(p) {
                    self.patterns_mut(kind).push(p.clone());
                }
            }
        }
    }

    /// Rules naming exactly the refused objects (for `ruin dump` and error messages).
    pub fn for_refused<'a>(objects: impl IntoIterator<Item = &'a Unmanaged>) -> Ignore {
        let mut ignore = Ignore::default();
        for object in objects.into_iter().filter(|o| o.refused) {
            ignore.add(object);
        }
        ignore
    }
}

/// Glob match: `*` matches any run of characters (dots included), `?` any one character,
/// everything else itself (exactly, case included).
pub fn glob(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

/// Moves what `rules` cover out of `schema` (the live database, as introspected) into
/// `schema.unmanaged`, along with what depends on an unmanaged column (an index, constraint or
/// primary key using it). Returns the refused objects no rule covers; planning must stop if any
/// are left (see [`isolate_or_err`]).
pub fn isolate(schema: &mut Schema, rules: &Ignore) -> Vec<Unmanaged> {
    let mut out: Vec<Unmanaged> = std::mem::take(&mut schema.unmanaged);
    let relations: BTreeSet<String> = schema.tables.keys().chain(schema.views.keys()).cloned().collect();

    let tables: Vec<String> =
        schema.tables.keys().filter(|t| rules.matches(ObjectKind::Table, t)).cloned().collect();
    for name in tables {
        let table = schema.tables.remove(&name).expect("listed above");
        let refs = table.foreign_keys.iter().map(|fk| fk.ref_table.clone()).collect();
        out.push(Unmanaged::ignored(ObjectKind::Table, None, &name).with_depends_on(refs));
    }
    // Virtual tables are tables to the ignore rules (they were, before ruin modelled them).
    let virtual_tables: Vec<String> =
        schema.virtual_tables.keys().filter(|t| rules.matches(ObjectKind::Table, t)).cloned().collect();
    for name in virtual_tables {
        let vt = schema.virtual_tables.remove(&name).expect("listed above");
        out.push(
            Unmanaged::ignored(ObjectKind::Table, None, &name)
                .with_depends_on(vt.content_table().into_iter().collect()),
        );
    }
    let views: Vec<String> =
        schema.views.keys().filter(|v| rules.matches(ObjectKind::View, v)).cloned().collect();
    for name in views {
        let view = schema.views.remove(&name).expect("listed above");
        out.push(
            Unmanaged::ignored(ObjectKind::View, None, &name)
                .with_depends_on(view_reads(&view.sql, &relations)),
        );
    }

    for table in schema.tables.values_mut() {
        let t = table.name.clone();
        let hit = |kind, name: &str| rules.matches(kind, &format!("{t}.{name}"));
        let columns: Vec<String> =
            table.columns.keys().filter(|c| hit(ObjectKind::Column, c)).cloned().collect();
        for c in columns {
            table.columns.shift_remove(&c);
            out.push(Unmanaged::ignored(ObjectKind::Column, Some(&t), &c).with_columns(vec![c.clone()]));
        }
        let indexes: Vec<String> =
            table.indexes.keys().filter(|i| hit(ObjectKind::Index, i)).cloned().collect();
        for i in indexes {
            let index = table.indexes.remove(&i).expect("listed above");
            out.push(
                Unmanaged::ignored(ObjectKind::Index, Some(&t), &i).with_columns(index.referenced_columns()),
            );
        }
        let uniques: Vec<String> =
            table.uniques.keys().filter(|u| hit(ObjectKind::Constraint, u)).cloned().collect();
        for u in uniques {
            let unique = table.uniques.remove(&u).expect("listed above");
            out.push(Unmanaged::ignored(ObjectKind::Constraint, Some(&t), &u).with_columns(unique.columns));
        }
        let checks: Vec<String> =
            table.checks.keys().filter(|c| hit(ObjectKind::Constraint, c)).cloned().collect();
        for c in checks {
            let check = table.checks.remove(&c).expect("listed above");
            let cols = check_columns(&check.expr, table);
            out.push(Unmanaged::ignored(ObjectKind::Constraint, Some(&t), &c).with_columns(cols));
        }
        let mut kept = Vec::new();
        for fk in std::mem::take(&mut table.foreign_keys) {
            let name = fk.display_name(&t);
            if hit(ObjectKind::Constraint, &name) {
                out.push(
                    Unmanaged::ignored(ObjectKind::Constraint, Some(&t), &name)
                        .with_columns(fk.columns.clone())
                        .with_depends_on(vec![fk.ref_table.clone()]),
                );
            } else {
                kept.push(fk);
            }
        }
        table.foreign_keys = kept;
        let triggers: Vec<String> =
            table.triggers.keys().filter(|n| hit(ObjectKind::Trigger, n)).cloned().collect();
        for n in triggers {
            table.triggers.remove(&n);
            out.push(Unmanaged::ignored(ObjectKind::Trigger, Some(&t), &n));
        }
    }

    // What uses an unmanaged column can't be managed either: the schema files can't name the
    // column, so they can't describe the index or constraint.
    let columns: Vec<(String, String)> = out
        .iter()
        .filter(|u| u.kind == ObjectKind::Column)
        .filter_map(|u| u.table.clone().map(|t| (t, u.name.clone())))
        .collect();
    for (t, c) in &columns {
        let because = format!("uses column {t}.{c}, which ruin leaves unmanaged");
        let implied = |kind, table: &str, name: &str| Unmanaged {
            reason: Some(because.clone()),
            ..Unmanaged::ignored(kind, Some(table), name)
        };
        let same = |a: &String| a.eq_ignore_ascii_case(c);
        if let Some(table) = schema.tables.get_mut(t) {
            if table.primary_key.as_ref().is_some_and(|pk| pk.columns.iter().any(same)) {
                let pk = table.primary_key.take().expect("checked");
                out.push(implied(ObjectKind::Constraint, t, "primary_key").with_columns(pk.columns));
            }
            let names: Vec<String> = table
                .indexes
                .values()
                .filter(|i| i.referenced_columns().iter().any(same))
                .map(|i| i.name.clone())
                .collect();
            for n in names {
                let index = table.indexes.remove(&n).expect("listed");
                out.push(implied(ObjectKind::Index, t, &n).with_columns(index.referenced_columns()));
            }
            let names: Vec<String> = table
                .uniques
                .values()
                .filter(|u| u.columns.iter().any(same))
                .map(|u| u.name.clone())
                .collect();
            for n in names {
                let unique = table.uniques.remove(&n).expect("listed");
                out.push(implied(ObjectKind::Constraint, t, &n).with_columns(unique.columns));
            }
            let names: Vec<String> = table
                .checks
                .values()
                .filter(|k| crate::views::referenced_columns(&k.expr).iter().any(same))
                .map(|k| k.name.clone())
                .collect();
            for n in names {
                table.checks.remove(&n);
                out.push(implied(ObjectKind::Constraint, t, &n).with_columns(vec![c.clone()]));
            }
        }
        for table in schema.tables.values_mut() {
            let owner = table.name.clone();
            let mut kept = Vec::new();
            for fk in std::mem::take(&mut table.foreign_keys) {
                let local = owner == *t && fk.columns.iter().any(same);
                let remote = fk.ref_table == *t && fk.ref_columns.iter().any(same);
                if local || remote {
                    out.push(
                        implied(ObjectKind::Constraint, &owner, &fk.display_name(&owner))
                            .with_columns(fk.columns.clone())
                            .with_depends_on(vec![fk.ref_table.clone()]),
                    );
                } else {
                    kept.push(fk);
                }
            }
            table.foreign_keys = kept;
        }
    }

    // Children of an unmanaged table or view go with it.
    let whole: BTreeSet<String> =
        out.iter().filter(|u| !u.kind.is_child() && rules.covers(u)).map(|u| u.name.clone()).collect();
    out.retain(|u| u.table.as_ref().is_none_or(|t| !whole.contains(t)));

    let uncovered = out.iter().filter(|u| u.refused && !rules.covers(u)).cloned().collect();
    schema.unmanaged = out;
    uncovered
}

/// [`isolate`], failing with every refused object no rule covers, and an `ignore` block that
/// would cover them.
pub fn isolate_or_err(schema: &mut Schema, rules: &Ignore) -> Result<()> {
    let uncovered = isolate(schema, rules);
    if uncovered.is_empty() {
        return Ok(());
    }
    let list: Vec<String> = uncovered.iter().map(|u| format!("  - {u}")).collect();
    Err(Error::Unmodelled(format!(
        "the database has objects ruin does not model yet:\n{}\n\nTo leave them unmanaged (never \
         created, changed or dropped), add an `ignore` block to the schema files (`ruin dump` writes \
         one):\n\n{}",
        list.join("\n"),
        ignore_block(&Ignore::for_refused(&uncovered))
    )))
}

/// `ignore { ... }` in HCL, one attribute per kind.
pub fn ignore_block(rules: &Ignore) -> String {
    let width = ObjectKind::ALL
        .iter()
        .filter(|k| !rules.patterns(**k).is_empty())
        .map(|k| k.attribute().len())
        .max()
        .unwrap_or(0);
    let mut out = String::from("ignore {\n");
    for kind in ObjectKind::ALL {
        let list = rules.patterns(kind);
        if !list.is_empty() {
            let items: Vec<String> = list.iter().map(|p| format!("{p:?}")).collect();
            out.push_str(&format!("  {:<width$} = [{}]\n", kind.attribute(), items.join(", ")));
        }
    }
    out.push('}');
    out
}

/// Tables and views of `relations` that a view's query reads.
fn view_reads(sql: &str, relations: &BTreeSet<String>) -> Vec<String> {
    let read = crate::views::referenced_relations(sql);
    relations.iter().filter(|r| read.iter().any(|x| x.eq_ignore_ascii_case(r))).cloned().collect()
}

fn check_columns(expr: &str, table: &crate::schema::Table) -> Vec<String> {
    let read = crate::views::referenced_columns(expr);
    table.columns.keys().filter(|c| read.iter().any(|r| r.eq_ignore_ascii_case(c))).cloned().collect()
}

/// Problems with a desired schema's ignore rules: objects it both declares and ignores.
pub fn declared_and_ignored(schema: &Schema) -> Vec<String> {
    let rules = &schema.ignore;
    if rules.is_empty() {
        return Vec::new();
    }
    let mut problems = Vec::new();
    let mut clash = |kind: ObjectKind, key: String| {
        if let Some(p) = rules.matching(kind, &key) {
            problems.push(format!(
                "{} {key} is declared in the schema files, but also ignored (by {:?} in `ignore {{ {} }}`); \
                 remove one or the other",
                kind.noun(),
                p,
                kind.attribute()
            ));
        }
    };
    for name in schema.virtual_tables.keys() {
        clash(ObjectKind::Table, name.clone());
    }
    for (name, table) in &schema.tables {
        clash(ObjectKind::Table, name.clone());
        for c in table.columns.keys() {
            clash(ObjectKind::Column, format!("{name}.{c}"));
        }
        for i in table.indexes.keys() {
            clash(ObjectKind::Index, format!("{name}.{i}"));
        }
        for c in table.uniques.keys().chain(table.checks.keys()) {
            clash(ObjectKind::Constraint, format!("{name}.{c}"));
        }
        for fk in &table.foreign_keys {
            clash(ObjectKind::Constraint, format!("{name}.{}", fk.display_name(name)));
        }
    }
    for name in schema.views.keys() {
        clash(ObjectKind::View, name.clone());
    }
    problems
}

/// Refuses a plan that would drop or break an unmanaged object as a side effect: dropping or
/// rebuilding its table, dropping a column it uses, or dropping, renaming or recreating what an
/// unmanaged view reads.
pub fn check_plan(plan: &LogicalPlan, unmanaged: &[Unmanaged]) -> Result<()> {
    let mut problems = BTreeSet::new();
    let on = |table: &str| -> Vec<&Unmanaged> {
        unmanaged.iter().filter(|u| u.table.as_deref() == Some(table)).collect()
    };
    let reading = |relation: &str| -> Vec<&Unmanaged> {
        unmanaged
            .iter()
            .filter(|u| {
                matches!(u.kind, ObjectKind::View | ObjectKind::Table)
                    && u.depends_on.iter().any(|d| d == relation)
            })
            .collect()
    };
    let views_reading = |relation: &str| -> Vec<&Unmanaged> {
        reading(relation).into_iter().filter(|u| u.kind == ObjectKind::View).collect()
    };
    for op in plan.ops() {
        let mut hit = |what: String, u: &Unmanaged| {
            problems.insert(format!("{what} would {} {}, which ruin leaves unmanaged", verb(u), describe(u)));
        };
        match op {
            LogicalOp::DropTable { table } => {
                let what = format!("dropping table {}", table.name);
                on(&table.name).into_iter().for_each(|u| hit(what.clone(), u));
                reading(&table.name).into_iter().for_each(|u| hit(what.clone(), u));
                // A foreign key on a managed table, left unmanaged, that references it.
                unmanaged
                    .iter()
                    .filter(|u| u.kind == ObjectKind::Constraint && u.depends_on.contains(&table.name))
                    .for_each(|u| hit(what.clone(), u));
            }
            LogicalOp::RebuildTable { from, .. } => {
                let what = format!("rebuilding table {} (recreating it and copying its rows)", from.name);
                on(&from.name).into_iter().for_each(|u| hit(what.clone(), u));
                views_reading(&from.name).into_iter().for_each(|u| hit(what.clone(), u));
            }
            LogicalOp::DropColumn { table, column } => {
                let what = format!("dropping column {table}.{}", column.name);
                on(table)
                    .into_iter()
                    .filter(|u| u.uses_column(&column.name))
                    .for_each(|u| hit(what.clone(), u));
                views_reading(table).into_iter().for_each(|u| hit(what.clone(), u));
            }
            LogicalOp::RenameColumn { table, from, .. } => {
                let what = format!("renaming column {table}.{from}");
                views_reading(table).into_iter().for_each(|u| hit(what.clone(), u));
            }
            LogicalOp::RenameTable { from, .. } => {
                let what = format!("renaming table {from}");
                views_reading(from).into_iter().for_each(|u| hit(what.clone(), u));
            }
            LogicalOp::DropView { view } => {
                let what = format!("dropping view {}", view.name);
                on(&view.name).into_iter().for_each(|u| hit(what.clone(), u));
                views_reading(&view.name).into_iter().for_each(|u| hit(what.clone(), u));
            }
            _ => {}
        }
    }
    if problems.is_empty() {
        return Ok(());
    }
    let list: Vec<String> = problems.into_iter().map(|p| format!("  - {p}")).collect();
    Err(Error::Schema(format!(
        "this plan would harm objects ruin does not manage:\n{}\nChange or drop those objects yourself first \
         (or stop ignoring them and describe them in the schema files), then plan again.",
        list.join("\n")
    )))
}

fn verb(u: &Unmanaged) -> &'static str {
    match u.kind {
        ObjectKind::View | ObjectKind::Table if u.table.is_none() => "break",
        _ => "drop",
    }
}

fn describe(u: &Unmanaged) -> String {
    match u.kind {
        ObjectKind::View | ObjectKind::Table => format!("{} {} (it reads it)", u.kind.noun(), u.key()),
        _ => format!("{} {}", u.kind.noun(), u.key()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{Column, ForeignKey, Index, PrimaryKey, ReferentialAction, Table, Unique};
    use crate::types::LogicalType;

    #[test]
    fn globs() {
        assert!(glob("measurements_*", "measurements_2026"));
        assert!(glob("*.*_brin", "shops.shops_name_brin"));
        assert!(glob("t?", "t1"));
        assert!(glob("*", ""));
        assert!(!glob("t?", "t"));
        assert!(!glob("audit", "audit_log"));
        assert!(glob("a*b*c", "aXbYbZc"));
        assert!(!glob("Users", "users"), "case-sensitive");
    }

    fn shops() -> Schema {
        let mut t = Table::new("shops");
        for c in ["id", "name", "note"] {
            t.columns.insert(c.into(), Column::new(c, LogicalType::Text));
        }
        t.primary_key = Some(PrimaryKey { columns: vec!["id".into()] });
        t.indexes
            .insert("shops_note_idx".into(), Index::on_columns("shops_note_idx", vec!["note".into()], false));
        t.uniques.insert(
            "shops_name_key".into(),
            Unique { name: "shops_name_key".into(), columns: vec!["name".into()] },
        );
        let mut o = Table::new("orders");
        o.columns.insert("shop".into(), Column::new("shop", LogicalType::Text));
        o.foreign_keys.push(ForeignKey {
            name: Some("orders_shop_fk".into()),
            columns: vec!["shop".into()],
            ref_table: "shops".into(),
            ref_columns: vec!["note".into()],
            on_delete: ReferentialAction::NoAction,
            on_update: ReferentialAction::NoAction,
        });
        let mut s = Schema::default();
        s.tables.insert("shops".into(), t);
        s.tables.insert("orders".into(), o);
        s
    }

    #[test]
    fn refusals_are_reported_together_with_a_block_that_covers_them() {
        let mut s = shops();
        s.unmanaged.push(Unmanaged::refused(ObjectKind::Table, None, "measurements", "is partitioned"));
        s.unmanaged.push(Unmanaged::refused(ObjectKind::Index, Some("shops"), "shops_hash", "uses hash"));
        let err = isolate_or_err(&mut s.clone(), &Ignore::default()).unwrap_err().to_string();
        assert!(err.contains("table measurements is partitioned"), "{err}");
        assert!(err.contains("index shops.shops_hash uses hash"), "{err}");
        assert!(
            err.contains("tables  = [\"measurements\"]") && err.contains("indexes = [\"shops.shops_hash\"]"),
            "{err}"
        );

        let rules = Ignore {
            tables: vec!["meas*".into()],
            indexes: vec!["shops.shops_hash".into()],
            ..Default::default()
        };
        isolate_or_err(&mut s, &rules).unwrap();
        assert_eq!(s.tables.len(), 2);
    }

    #[test]
    fn ignoring_a_table_covers_its_children() {
        let mut s = shops();
        s.unmanaged.push(Unmanaged::refused(ObjectKind::Index, Some("shops"), "shops_hash", "uses hash"));
        let rules = Ignore { tables: vec!["shops".into()], ..Default::default() };
        isolate_or_err(&mut s, &rules).unwrap();
        assert!(!s.tables.contains_key("shops"));
        assert!(s.unmanaged.iter().all(|u| u.table.as_deref() != Some("shops")), "{:?}", s.unmanaged);
        // The foreign key into it stays managed.
        assert_eq!(s.tables["orders"].foreign_keys.len(), 1);
    }

    #[test]
    fn what_uses_an_unmanaged_column_is_unmanaged_too() {
        let mut s = shops();
        let rules = Ignore { columns: vec!["shops.note".into()], ..Default::default() };
        isolate_or_err(&mut s, &rules).unwrap();
        assert!(!s.tables["shops"].columns.contains_key("note"));
        assert!(s.tables["shops"].indexes.is_empty());
        assert!(s.tables["orders"].foreign_keys.is_empty(), "the key referencing it goes too");
        assert_eq!(s.tables["shops"].uniques.len(), 1, "unrelated constraints stay");
        let keys: Vec<String> = s.unmanaged.iter().map(Unmanaged::key).collect();
        assert!(
            keys.contains(&"shops.shops_note_idx".to_string())
                && keys.contains(&"orders.orders_shop_fk".to_string()),
            "{keys:?}"
        );
    }

    #[test]
    fn plans_that_would_harm_unmanaged_objects_are_refused() {
        let mut s = shops();
        let rules = Ignore { indexes: vec!["shops.shops_note_idx".into()], ..Default::default() };
        isolate_or_err(&mut s, &rules).unwrap();
        let note = Column::new("note", LogicalType::Text);
        let drop = LogicalPlan::from_ops(vec![LogicalOp::DropColumn { table: "shops".into(), column: note }]);
        let err = check_plan(&drop, &s.unmanaged).unwrap_err().to_string();
        assert!(err.contains("dropping column shops.note would drop index shops.shops_note_idx"), "{err}");
        let name = Column::new("name", LogicalType::Text);
        let other =
            LogicalPlan::from_ops(vec![LogicalOp::DropColumn { table: "shops".into(), column: name }]);
        check_plan(&other, &s.unmanaged).unwrap();
        let table = s.tables["shops"].clone();
        let rebuild = LogicalPlan::from_ops(vec![LogicalOp::RebuildTable { from: table.clone(), to: table }]);
        assert!(check_plan(&rebuild, &s.unmanaged).is_err());
    }

    #[test]
    fn declaring_an_ignored_object_is_an_error() {
        let mut s = shops();
        s.ignore.tables.push("sho*".into());
        let problems = declared_and_ignored(&s);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("table shops is declared"), "{}", problems[0]);
    }
}
