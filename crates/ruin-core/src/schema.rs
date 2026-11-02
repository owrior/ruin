use std::collections::BTreeMap;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::ignore::{Ignore, Unmanaged};
use crate::types::LogicalType;

// TODO: named schemas / namespaces (Postgres `schema`, MySQL databases). SQLite has none, so
// tables are keyed by bare name for now.

/// A complete, dialect-neutral description of a database schema.
///
/// Both sides of a diff use this shape: the desired state parsed from HCL and the current state
/// introspected from a live database.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Schema {
    pub tables: BTreeMap<String, Table>,
    #[serde(default)]
    pub views: BTreeMap<String, View>,
    #[serde(default)]
    pub enums: BTreeMap<String, Enum>,
    /// Dual-write triggers ruin maintains during a lifecycle migration, by name.
    #[serde(default)]
    pub syncs: BTreeMap<String, SyncTrigger>,
    /// Desired state: objects the schema files leave unmanaged (the `ignore` block).
    #[serde(default, skip_serializing_if = "Ignore::is_empty")]
    pub ignore: Ignore,
    /// Current state: objects in the database ruin does not manage, because it cannot represent
    /// them (from introspection) or the ignore rules leave them out (see [`crate::ignore`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmanaged: Vec<Unmanaged>,
    /// Desired state: reference rows declared in `data` blocks, by table (see [`crate::data`]).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub data: BTreeMap<String, crate::data::DataSet>,
    /// Current state: the rows of tables with a data block, as read for planning (only those
    /// rows and columns the blocks manage), in canonical form, by table. Part of the
    /// fingerprint, so a saved plan goes stale when they change.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rows: BTreeMap<String, Vec<crate::data::Row>>,
    /// Desired state: data steps declared in `step` blocks, by name (see [`crate::steps`]).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub steps: BTreeMap<String, crate::steps::DataStep>,
    /// Current state: what `_ruin_meta` records about steps, by name. Part of the fingerprint, so
    /// a saved plan goes stale when a step runs in between.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub step_records: BTreeMap<String, crate::steps::StepRecord>,
    /// Current state: the rows of `_ruin_features` (see [`crate::features`]), by name. Part of
    /// the fingerprint, so a saved plan goes stale when a flag is flipped in between.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub feature_records: BTreeMap<String, crate::features::Record>,
    /// Desired state: roles declared in `role` blocks. Current state: every role (Postgres) or
    /// `'name'@'%'` account (MySQL) on the server, those this database manages marked
    /// [`Role::managed`] (see [`crate::roles`]).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub roles: BTreeMap<String, Role>,
    /// Desired state: privileges declared in `grant` blocks. Current state: privileges held on
    /// this database's tables and views by any role but the object's owner.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub grants: std::collections::BTreeSet<Grant>,
    /// Current state: why roles could not be read (MySQL without access to the `mysql` schema),
    /// in which case `roles` and `grants` are empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roles_unreadable: Option<String>,
}

/// A database role (Postgres) or account (MySQL, `'name'@'%'`). Roles belong to the server, not
/// one database: ruin manages a role from each database whose schema files declare it, and drops
/// one only where nothing outside its plan depends on it (see [`crate::roles`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Role {
    pub name: String,
    /// May log in (Postgres `LOGIN`; MySQL: an unlocked account). Passwords are not managed:
    /// ruin creates a login role with none usable, to be set outside ruin.
    pub login: bool,
    /// Current state: this database's `_ruin_meta` records that ruin created or adopted it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub managed: bool,
    /// Current state: why ruin must never alter or drop it (a superuser, the user ruin connects
    /// as).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected: Option<String>,
    /// Current state, for managed roles: what outside the tables and views ruin manages here
    /// depends on it (privileges or objects in other databases, ...), which dropping it would
    /// break or the engine refuses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held_by: Vec<String>,
}

impl Role {
    pub fn new(name: impl Into<String>, login: bool) -> Self {
        Role { name: name.into(), login, managed: false, protected: None, held_by: Vec::new() }
    }
}

/// One privilege of a role on a table or view: `select`, `insert`, ... (lowercase, as the
/// engine names it).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Grant {
    pub role: String,
    /// The table or view.
    pub object: String,
    pub privilege: String,
}

/// Keeps a column added by a lifecycle feature in step with the column it replaces while old and
/// new app versions both write: writes to the source fill the new column, and (with `reverse`)
/// writes to the new column fill the source.
///
/// The name embeds a hash of the definition, so a changed definition is a different trigger.
/// Introspection only recovers `name` and `table`; triggers are compared by name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncTrigger {
    pub name: String,
    pub table: String,
    /// The new column.
    #[serde(default)]
    pub column: String,
    /// Value for the new column, from the row.
    #[serde(default)]
    pub source: Option<crate::lifecycle::BackfillSource>,
    /// Old column and the value for it, from the row.
    #[serde(default)]
    pub reverse: Option<SyncReverse>,
    /// Columns identifying a row (primary key), for engines whose triggers update by key.
    #[serde(default)]
    pub key: Vec<String>,
    /// The table's columns, for qualifying expressions inside trigger bodies.
    #[serde(default)]
    pub columns: Vec<String>,
    /// A value-translating trigger instead (an enum value rename's sync, see
    /// [`crate::enum_renames`]): a write of a renamed value to `column` stores the new value.
    /// `source` and `reverse` are unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rewrite: Option<ValueRewrite>,
    /// A cross-table trigger instead (a table split or merge, see [`crate::table_moves`]): writes
    /// to this table's moved columns are written to the same row of the other table. `column` is
    /// the first moved column of this table (it names the trigger and labels it); `source` and
    /// `reverse` are unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<TableLink>,
    /// Introspection found a delete trigger among its parts (MySQL's `_del`, which only
    /// cross-table syncs have), so dropping it drops that too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub on_delete: bool,
}

/// Columns moving between two tables keyed one to one (a table split or merge, see
/// [`crate::table_moves`]): what is copied from `from` to `to`, and how the two rows match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableLink {
    /// The lifecycle feature moving the columns (for plan labels).
    pub feature: String,
    pub from: String,
    pub to: String,
    /// `(from column, to column)` pairs identifying the same row: the parent's primary key and
    /// the child's, which references it.
    pub key: Vec<(String, String)>,
    /// `(from column, to column)` for each moved column.
    pub columns: Vec<(String, String)>,
    /// `to` is the child (the table whose primary key references the other's): a missing row is
    /// inserted when there is a value to put in it. Otherwise `to` is the parent, whose row
    /// always exists, and is updated.
    pub to_child: bool,
    /// Writes go both ways: the other table has a trigger writing back.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub both_ways: bool,
}

impl TableLink {
    /// The same link the other way round.
    pub fn reversed(&self) -> TableLink {
        let flip = |pairs: &[(String, String)]| pairs.iter().map(|(a, b)| (b.clone(), a.clone())).collect();
        TableLink {
            feature: self.feature.clone(),
            from: self.to.clone(),
            to: self.from.clone(),
            key: flip(&self.key),
            columns: flip(&self.columns),
            to_child: !self.to_child,
            both_ways: self.both_ways,
        }
    }
}

/// What a value-translating sync trigger does: on insert and update, a value of the column
/// equal to the first of a pair is replaced by the second.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValueRewrite {
    /// The enum whose values are renamed (for plan labels).
    #[serde(rename = "enum")]
    pub r#enum: String,
    /// `(old, new)` pairs.
    pub values: Vec<(String, String)>,
}

impl SyncTrigger {
    /// As recovered by introspection: name and table only.
    pub fn named(name: impl Into<String>, table: impl Into<String>) -> Self {
        SyncTrigger {
            name: name.into(),
            table: table.into(),
            column: String::new(),
            source: None,
            reverse: None,
            key: Vec::new(),
            columns: Vec::new(),
            rewrite: None,
            link: None,
            on_delete: false,
        }
    }

    /// Columns the source value reads (what an update must change for the new column to follow).
    pub fn source_columns(&self) -> Vec<String> {
        match &self.source {
            Some(crate::lifecycle::BackfillSource::Column(c)) => vec![c.clone()],
            Some(crate::lifecycle::BackfillSource::Sql(s)) => crate::views::referenced_columns(s)
                .into_iter()
                .filter(|c| self.columns.iter().any(|t| t.eq_ignore_ascii_case(c)))
                .collect(),
            None => Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncReverse {
    pub column: String,
    pub value: crate::lifecycle::BackfillSource,
}

/// A named enumerated type. Value order is significant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Enum {
    pub name: String,
    pub values: Vec<String>,
    /// Renamed values (desired state only, like `renamed_from`): `renamed_values` (one-shot) or
    /// `rename_values { feature = ... }` (a lifecycle change). See [`crate::enum_renames`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub renamed_values: Vec<ValueRename>,
}

impl Enum {
    pub fn new(name: impl Into<String>, values: Vec<String>) -> Self {
        Enum { name: name.into(), values, renamed_values: Vec::new() }
    }
}

/// One renamed enum value: rows holding `from` come to hold `to`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValueRename {
    pub from: String,
    pub to: String,
    /// The lifecycle feature the rename moves through; `None` for a one-shot rename.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feature: Option<String>,
    /// Rows per batch when rows are rewritten.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_size: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct View {
    pub name: String,
    /// The view's query. Compared after normalization and `_ruin_meta` reconciliation, since
    /// engines rewrite stored view definitions.
    pub sql: String,
    /// Tables and views this one reads. Declared in HCL and/or filled in by
    /// `views::resolve_dependencies`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Table {
    pub name: String,
    /// Column order is significant: it is the order used when creating the table.
    pub columns: IndexMap<String, Column>,
    pub primary_key: Option<PrimaryKey>,
    pub indexes: BTreeMap<String, Index>,
    /// Foreign keys are matched by name, and by shape where the database reports no name (a
    /// SQLite key declared without `CONSTRAINT <name>`).
    pub foreign_keys: Vec<ForeignKey>,
    /// Previous names, newest last. Desired-state only: tells the planner to rename instead of
    /// drop-and-create.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub renamed_from: Vec<String>,
    #[serde(default)]
    pub checks: BTreeMap<String, Check>,
    #[serde(default)]
    pub uniques: BTreeMap<String, Unique>,
    /// Triggers on this table that ruin does not model (the user's own), by name, as the engine
    /// stores their `CREATE TRIGGER` statement. Current-state only: never diffed, but a table
    /// rebuild re-creates them verbatim, since dropping the old table drops its triggers.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub triggers: BTreeMap<String, String>,
}

impl Table {
    pub fn new(name: impl Into<String>) -> Self {
        Table {
            name: name.into(),
            columns: IndexMap::new(),
            primary_key: None,
            indexes: BTreeMap::new(),
            foreign_keys: Vec::new(),
            renamed_from: Vec::new(),
            checks: BTreeMap::new(),
            uniques: BTreeMap::new(),
            triggers: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Column {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: LogicalType,
    pub nullable: bool,
    /// Default expression as SQL text, e.g. `0`, `'draft'`, `CURRENT_TIMESTAMP`.
    pub default: Option<String>,
    /// Auto-generated integer key (`AUTOINCREMENT`, `GENERATED ... AS IDENTITY`, ...).
    pub identity: bool,
    /// Previous names, newest last (desired-state only, like `Table::renamed_from`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub renamed_from: Vec<String>,
}

impl Column {
    /// A nullable column with no default.
    pub fn new(name: impl Into<String>, ty: LogicalType) -> Self {
        Column {
            name: name.into(),
            ty,
            nullable: true,
            default: None,
            identity: false,
            renamed_from: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrimaryKey {
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Index {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
}

/// A named `UNIQUE` constraint. Distinct from a unique index: it is a constraint (and can back
/// a foreign key on every engine), and engines name and report it separately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unique {
    pub name: String,
    pub columns: Vec<String>,
}

/// A named `CHECK` constraint. `expr` is SQL text, compared after normalization and
/// `_ruin_meta` reconciliation (engines rewrite check expressions heavily).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub name: String,
    pub expr: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignKey {
    pub name: Option<String>,
    pub columns: Vec<String>,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
    pub on_delete: ReferentialAction,
    pub on_update: ReferentialAction,
}

impl ForeignKey {
    /// Structural identity, ignoring the (possibly unreported) constraint name.
    pub fn same_shape(&self, other: &ForeignKey) -> bool {
        self.columns == other.columns
            && self.ref_table == other.ref_table
            && self.ref_columns == other.ref_columns
            && self.on_delete == other.on_delete
            && self.on_update == other.on_update
    }

    /// The same foreign key: same shape, and the same name unless one side has none (SQLite
    /// reports no name for a key declared without `CONSTRAINT <name>`).
    pub fn same(&self, other: &ForeignKey) -> bool {
        self.same_shape(other)
            && match (&self.name, &other.name) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            }
    }

    pub fn display_name(&self, table: &str) -> String {
        self.name.clone().unwrap_or_else(|| format!("{table}_{}_fkey", self.columns.join("_")))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReferentialAction {
    #[default]
    NoAction,
    Restrict,
    Cascade,
    SetNull,
    SetDefault,
}

impl ReferentialAction {
    pub fn as_sql(self) -> &'static str {
        match self {
            ReferentialAction::NoAction => "NO ACTION",
            ReferentialAction::Restrict => "RESTRICT",
            ReferentialAction::Cascade => "CASCADE",
            ReferentialAction::SetNull => "SET NULL",
            ReferentialAction::SetDefault => "SET DEFAULT",
        }
    }

    pub fn from_sql(s: &str) -> Option<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "NO ACTION" | "" => Some(ReferentialAction::NoAction),
            "RESTRICT" => Some(ReferentialAction::Restrict),
            "CASCADE" => Some(ReferentialAction::Cascade),
            "SET NULL" => Some(ReferentialAction::SetNull),
            "SET DEFAULT" => Some(ReferentialAction::SetDefault),
            _ => None,
        }
    }
}

impl Schema {
    /// Applies invariants every engine enforces, so both diff sides agree on them: primary key
    /// and identity columns are never nullable.
    pub fn normalize(&mut self) {
        for table in self.tables.values_mut() {
            for col in table.columns.values_mut().filter(|c| c.identity) {
                col.nullable = false;
            }
            if let Some(pk) = &table.primary_key {
                for name in &pk.columns {
                    if let Some(col) = table.columns.get_mut(name) {
                        col.nullable = false;
                    }
                }
            }
        }
    }

    /// Whether a column a view reads (`table.column`, or a bare column) is one the ignore rules
    /// leave unmanaged, so the schema files cannot declare it.
    fn ignores_column(&self, column: &str) -> bool {
        use crate::ignore::ObjectKind;
        match column.split_once('.') {
            Some(_) => self.ignore.matches(ObjectKind::Column, column),
            None => {
                self.tables.keys().any(|t| self.ignore.matches(ObjectKind::Column, &format!("{t}.{column}")))
            }
        }
    }

    /// Checks references inside the schema (columns named by keys and indexes exist, foreign keys
    /// point at real tables and columns).
    pub fn validate(&self) -> Result<(), String> {
        let mut problems = Vec::new();
        for table in self.tables.values() {
            for old in table.renamed_from.iter().filter(|old| self.tables.contains_key(*old)) {
                problems.push(format!(
                    "{}: renamed_from `{old}`, but table `{old}` is still defined",
                    table.name
                ));
            }
            for col in table.columns.values() {
                for old in col.renamed_from.iter().filter(|old| table.columns.contains_key(*old)) {
                    problems.push(format!(
                        "{}.{}: renamed_from `{old}`, but column `{old}` is still defined",
                        table.name, col.name
                    ));
                }
            }
            let has = |c: &String| table.columns.contains_key(c);
            if let Some(pk) = &table.primary_key {
                for c in pk.columns.iter().filter(|c| !has(c)) {
                    problems.push(format!("{}: primary key references unknown column {c}", table.name));
                }
            }
            for unique in table.uniques.values() {
                for c in unique.columns.iter().filter(|c| !has(c)) {
                    problems.push(format!("{}.{}: unknown column {c}", table.name, unique.name));
                }
            }
            for index in table.indexes.values() {
                for c in index.columns.iter().filter(|c| !has(c)) {
                    problems.push(format!("{}.{}: unknown column {c}", table.name, index.name));
                }
            }
            for fk in &table.foreign_keys {
                for c in fk.columns.iter().filter(|c| !has(c)) {
                    problems.push(format!("{}: foreign key uses unknown column {c}", table.name));
                }
                match self.tables.get(&fk.ref_table) {
                    // Left unmanaged: ruin can't see its columns.
                    None if self.ignore.matches(crate::ignore::ObjectKind::Table, &fk.ref_table) => {}
                    None => problems.push(format!(
                        "{}: foreign key references unknown table {}",
                        table.name, fk.ref_table
                    )),
                    Some(target) => {
                        for c in fk.ref_columns.iter().filter(|c| !target.columns.contains_key(*c)) {
                            problems.push(format!(
                                "{}: foreign key references unknown column {}.{c}",
                                table.name, fk.ref_table
                            ));
                        }
                    }
                }
                if fk.columns.len() != fk.ref_columns.len() {
                    problems.push(format!("{}: foreign key column count mismatch", table.name));
                }
            }
        }
        for table in self.tables.values() {
            for col in table.columns.values() {
                if let LogicalType::Enum { name } = &col.ty
                    && !self.enums.contains_key(name)
                {
                    problems.push(format!("{}.{}: unknown enum {name}", table.name, col.name));
                }
            }
        }
        for e in self.enums.values() {
            if self.tables.contains_key(&e.name) || self.views.contains_key(&e.name) {
                problems.push(format!("enum {} has the same name as a table or view", e.name));
            }
            if e.values.is_empty() {
                problems.push(format!("enum {} has no values", e.name));
            }
            let mut seen = std::collections::BTreeSet::new();
            for v in e.values.iter().filter(|v| !seen.insert(*v)) {
                problems.push(format!("enum {}: duplicate value {v:?}", e.name));
            }
        }
        for view in self.views.values() {
            if self.tables.contains_key(&view.name) {
                problems.push(format!("view {} has the same name as a table", view.name));
            }
            for dep in view
                .depends_on
                .iter()
                .filter(|d| !self.tables.contains_key(*d) && !self.views.contains_key(*d))
                .filter(|d| {
                    !self.ignore.matches(crate::ignore::ObjectKind::Table, d)
                        && !self.ignore.matches(crate::ignore::ObjectKind::View, d)
                })
            {
                problems.push(format!("view {}: depends on unknown table or view {dep}", view.name));
            }
            for col in
                crate::views::unknown_columns(&view.sql, self).into_iter().filter(|c| !self.ignores_column(c))
            {
                problems.push(format!("view {}: reads {col}, which does not exist", view.name));
            }
        }
        problems.extend(crate::ignore::declared_and_ignored(self));
        problems.extend(crate::data::validate(self));
        problems.extend(crate::roles::validate(self));
        problems.extend(crate::validate::neutral_problems(self));
        if problems.is_empty() { Ok(()) } else { Err(problems.join("\n")) }
    }
}
