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
    /// Virtual tables (SQLite: FTS5, R-tree, ...), by name. See docs/design/virtual-tables.md.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub virtual_tables: BTreeMap<String, VirtualTable>,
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
    /// Current state: one-shot enum value renames an apply started and did not finish (engines
    /// whose DDL commits statement by statement), as `_ruin_meta` records them. Planning the
    /// same rename again finishes it, though the database admits both values by then (see
    /// [`crate::enum_renames`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub value_renames_started: Vec<StartedValueRename>,
    /// Current state: tables, views and types an extension owns (Postgres), which introspection
    /// skips: they are the extension's, not the schema's. Schema files may not declare them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extension_objects: Vec<ExtensionObject>,
    /// Current state: columns whose collation isn't their type's default (Postgres), by table and
    /// column. ruin doesn't manage collations; this only tells whether a view can be replaced in
    /// place (`views::keeps_output_columns`: Postgres refuses to change a view column's collation).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub collations: BTreeMap<String, BTreeMap<String, String>>,
    /// Desired state: tables renamed by a table-level `replaces`, at every stage (see
    /// [`crate::table_replaces`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub table_replaces: Vec<crate::table_replaces::TableReplace>,
    /// Current state: table renames an apply started and did not finish (engines whose DDL
    /// commits statement by statement), as `_ruin_meta` records them (see
    /// [`crate::table_replaces`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub table_replaces_started: Vec<crate::table_replaces::Started>,
    /// Desired state: tables rebuilt by a `rebuild` block, at every stage (see
    /// [`crate::table_copy`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub table_rebuilds: Vec<crate::table_copy::TableRebuild>,
    /// Current state: what `_ruin_meta` records about rebuilds (the copy's cursor, an
    /// interrupted swap, a reverse trigger's skipped write), by table (see
    /// [`crate::table_copy`]).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub table_copies: BTreeMap<String, crate::table_copy::CopyState>,
    /// Current state: the size on disk of the tables a rebuild copies (and on MySQL, those whose
    /// key column it widens), in bytes, for plan output. Left out of the fingerprint.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub table_sizes: BTreeMap<String, u64>,
    /// Current state: the schema (Postgres), database (MySQL) or attached database (SQLite,
    /// `main`) ruin manages, as views may qualify table names with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
}

/// An object created by an extension (`CREATE EXTENSION`), in the managed schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionObject {
    /// `table`, `view`, `materialized view` or `type`.
    pub kind: String,
    pub name: String,
    pub extension: String,
}

impl Schema {
    /// Extension-owned objects the schema files (`self`, the desired state) declare, as errors:
    /// planning would try to create, change or drop what the extension manages.
    pub fn declared_extension_objects(&self, current: &Schema) -> Vec<String> {
        current
            .extension_objects
            .iter()
            .filter(|o| match o.kind.as_str() {
                "table" => self.tables.contains_key(&o.name),
                "view" | "materialized view" => self.views.contains_key(&o.name),
                _ => self.enums.contains_key(&o.name),
            })
            .map(|o| {
                format!(
                    "{} {} is owned by extension {}; remove it from the schema files (ruin leaves an \
                     extension's objects to the extension)",
                    o.kind, o.name, o.extension
                )
            })
            .collect()
    }
}

/// A one-shot rename of an enum column's value, recorded before the apply that runs it and
/// cleared once that apply has finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartedValueRename {
    pub table: String,
    pub column: String,
    pub from: String,
    pub to: String,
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
    /// The new column's declared default, which it is added without until contract: an insert
    /// that leaves both columns unset gets it (and with `reverse`, so does the old column). Unset
    /// where the source columns have a default of their own, as a NULL there was written on
    /// purpose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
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
    /// A column group's trigger instead (a split or merge, see [`SyncGroup`]): one trigger keeps
    /// both sides of the group in step. `column` is the group's first new column (it names the
    /// trigger and labels it); `source` and `reverse` are unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<SyncGroup>,
    /// A table rebuild's copy trigger instead (see [`crate::table_copy`]): every write to this
    /// table is written to the same row of another (the shadow, or after the swap the old
    /// table). `column` is empty; `source` and `reverse` are unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<crate::table_copy::CopyLink>,
    /// Introspection found a delete trigger among its parts (MySQL's `_del`, which only
    /// cross-table syncs have), so dropping it drops that too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub on_delete: bool,
    /// Introspection found only some of its parts: an apply stopped while creating them, on an
    /// engine where each is its own statement (MySQL). Planning replaces it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub incomplete: bool,
}

/// A multi-column `replaces` (a split of one column into several, or a merge of several into
/// one, see `docs/design/multi-column-replaces.md`): both sides are kept in step by one trigger,
/// which evaluates every assignment from one view of the row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncGroup {
    /// The lifecycle feature (for plan labels).
    pub feature: String,
    /// The old side: the replaced column (a split) or columns (a merge).
    pub old: Vec<String>,
    /// Each new column with its `using` (over the row, never reading the new side).
    pub forward: Vec<(String, crate::lifecycle::BackfillSource)>,
    /// Each old column with its `reverse` (over the row, never reading the old side). Empty:
    /// writes to the new side are not synced back.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reverse: Vec<(String, crate::lifecycle::BackfillSource)>,
    /// Each new column's declared default, for an insert that sets neither side (rule 3). Empty
    /// where rule 3 can't apply: no new column declares one, an old column has a default of its
    /// own, or a unique key covers a column of either side.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub defaults: Vec<(String, String)>,
}

impl SyncGroup {
    /// The new side's columns.
    pub fn new_columns(&self) -> Vec<String> {
        self.forward.iter().map(|(c, _)| c.clone()).collect()
    }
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
    /// `from` holds the new copies (the link writing back, see [`TableLink::reversed`]): on
    /// insert, a value there wins over the old copy's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub back: bool,
    /// The new copy's declared default for each of `columns` (empty: none has one), which an
    /// insert leaving both copies unset gets where both rows exist; unset where the old copy has
    /// a default of its own (a NULL there was written on purpose).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub defaults: Vec<Option<String>>,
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
            back: !self.back,
            defaults: self.defaults.clone(),
        }
    }

    /// The new copy's declared default for the `i`th moved column.
    pub fn default_of(&self, i: usize) -> Option<&str> {
        self.defaults.get(i).and_then(Option::as_deref)
    }

    /// The values a trigger inserts into a missing `to` row from record `rec` (`NEW`): the key,
    /// then each moved column, with its default where it has one and the value is NULL.
    pub fn insert_values(&self, rec: &str, quote: impl Fn(&str) -> String) -> String {
        let key = self.key.iter().map(|(f, _)| format!("{rec}.{}", quote(f)));
        let cols = self.columns.iter().enumerate().map(|(i, (f, _))| match self.default_of(i) {
            Some(d) => format!("coalesce({rec}.{}, {d})", quote(f)),
            None => format!("{rec}.{}", quote(f)),
        });
        key.chain(cols).collect::<Vec<_>>().join(", ")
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
            default: None,
            key: Vec::new(),
            columns: Vec::new(),
            rewrite: None,
            link: None,
            group: None,
            copy: None,
            on_delete: false,
            incomplete: false,
        }
    }

    /// A column group's columns an update must change for the new side to follow: the old side,
    /// and any other column of the row a `using` reads (a lookup's key, say). Never the new side.
    pub fn group_sources(&self) -> Vec<String> {
        let Some(group) = &self.group else { return Vec::new() };
        let new = group.new_columns();
        let scope = crate::row_scope::RowScope::stored(&self.table, &self.columns);
        let mut out = group.old.clone();
        for (_, value) in &group.forward {
            let reads: Vec<String> = match value {
                crate::lifecycle::BackfillSource::Column(c) => vec![c.clone()],
                crate::lifecycle::BackfillSource::Sql(s) => crate::row_scope::row_columns_in(s, &scope)
                    .map(|cols| cols.into_iter().collect())
                    .unwrap_or_default(),
            };
            for c in reads {
                if !new.contains(&c) && !out.contains(&c) {
                    out.push(c);
                }
            }
        }
        out
    }

    /// Columns the source value reads (what an update must change for the new column to follow).
    pub fn source_columns(&self) -> Vec<String> {
        match &self.source {
            Some(crate::lifecycle::BackfillSource::Column(c)) => vec![c.clone()],
            // Stored form: inside a lookup subquery only `<table>.<col>` is the row's.
            Some(crate::lifecycle::BackfillSource::Sql(s)) => crate::row_scope::row_columns_in(
                s,
                &crate::row_scope::RowScope::stored(&self.table, &self.columns),
            )
            .map(|cols| cols.into_iter().collect())
            .unwrap_or_default(),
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
    /// `replaces_values { feature = ... }` (a lifecycle change). See [`crate::enum_renames`].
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
    /// Desired state: the casts of the stand-ins a lifecycle stage derived into `sql` (see
    /// docs/design/view-switching.md), whose spelling depends on the engine. `sql` holds each as
    /// `CAST(... AS ruin_cast_<i>)`, `i` indexing this list, until planning renders them for the
    /// engine (`views::render_casts`), which empties it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub casts: Vec<ViewCast>,
    /// A compatibility view ruin derives for a table renamed by a table-level `replaces`: never
    /// in the schema files (see [`crate::table_replaces`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<crate::table_replaces::Compat>,
    /// MySQL: the view's `ALGORITHM`, `SQL SECURITY` and `DEFINER`, as introspected. The schema
    /// files don't declare them; planning carries them from the database's view to the one it
    /// creates or replaces, so a change keeps them (#73, docs/design/view-switching.md).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attributes: Option<ViewAttributes>,
}

/// A MySQL view's attributes (`information_schema.VIEWS`, `SHOW CREATE VIEW`) where they aren't
/// what a plain `CREATE VIEW` by ruin's user gives, kept across a replace: `CREATE OR REPLACE
/// VIEW` would otherwise reset them to `UNDEFINED`, `DEFINER` and the connecting user.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewAttributes {
    /// `MERGE` or `TEMPTABLE` (`None`: `UNDEFINED`, or not known, as without `SHOW VIEW`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub algorithm: Option<String>,
    /// `INVOKER` (`None`: `DEFINER`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub security: Option<String>,
    /// `user@host`, as `information_schema.VIEWS.DEFINER` has it (`None`: the connecting user).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definer: Option<String>,
    /// Whether a replace can restate `definer`: the account exists, and the connecting user may
    /// name another definer (`SET_ANY_DEFINER`, `SET_USER_ID` or `SUPER`). Otherwise the replace
    /// leaves it out, so the connecting user becomes the definer, and the plan says so.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_definer: bool,
}

/// A derived expression's cast: to the declared type of the column it stands in for, so the
/// view's output column keeps its type (and Postgres can replace the view in place).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewCast {
    pub ty: LogicalType,
    /// The column the expression stands in for: its collation is the one to keep.
    pub table: String,
    pub column: String,
    /// The columns of `table` the expression reads: their collations are the expression's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reads: Vec<String>,
}

impl View {
    pub fn new(name: impl Into<String>, sql: impl Into<String>, depends_on: Vec<String>) -> Self {
        View {
            name: name.into(),
            sql: sql.into(),
            depends_on,
            casts: Vec::new(),
            compat: None,
            attributes: None,
        }
    }
}

/// A virtual table: a module (`fts5`, `rtree`, ...) and its arguments, passed through as
/// written. See docs/design/virtual-tables.md.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualTable {
    pub name: String,
    /// The module, after `USING`.
    pub module: String,
    /// The text inside the module's parentheses.
    pub args: String,
}

impl VirtualTable {
    /// The arguments split at top-level commas, comments and surrounding whitespace removed.
    pub fn arg_list(&self) -> Vec<String> {
        split_args(&strip_sql_comments(&self.args))
    }

    /// The value of a `key=value` argument, unquoted (FTS5's `content=foods`).
    pub fn option(&self, key: &str) -> Option<String> {
        self.arg_list().into_iter().find_map(|a| {
            let (k, v) = a.split_once('=')?;
            k.trim().eq_ignore_ascii_case(key).then(|| unquote(v.trim()))
        })
    }

    /// The table an FTS5 external-content index reads (`content=...`; not contentless `''`).
    pub fn content_table(&self) -> Option<String> {
        if !self.module.eq_ignore_ascii_case("fts5") {
            return None;
        }
        self.option("content").filter(|c| !c.is_empty())
    }

    /// Arguments that aren't `key=value`: FTS5's columns (with `UNINDEXED`), R-tree's columns.
    pub fn columns(&self) -> Vec<String> {
        self.arg_list()
            .into_iter()
            .filter(|a| !a.contains('='))
            .filter_map(|a| a.split_whitespace().next().map(unquote))
            .collect()
    }

    /// Whether two definitions are the same: module ignoring case, arguments ignoring comments
    /// and whitespace.
    pub fn same_definition(&self, other: &VirtualTable) -> bool {
        self.module.eq_ignore_ascii_case(&other.module) && self.arg_list() == other.arg_list()
    }
}

/// `sql` without `-- ...` and `/* ... */` comments (outside quotes).
fn strip_sql_comments(sql: &str) -> String {
    let mut out = String::new();
    let mut chars = sql.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            out.push(c);
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' | '`' => {
                quote = Some(c);
                out.push(c);
            }
            '-' if chars.peek() == Some(&'-') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev = ' ';
                for c in chars.by_ref() {
                    if prev == '*' && c == '/' {
                        break;
                    }
                    prev = c;
                }
                out.push(' ');
            }
            _ => out.push(c),
        }
    }
    out
}

/// Splits at commas outside quotes and parentheses; each part with whitespace collapsed.
fn split_args(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let (mut depth, mut quote) = (0i32, None::<char>);
    for c in text.chars() {
        match (quote, c) {
            (Some(q), _) if c == q => {
                quote = None;
                current.push(c);
            }
            (Some(_), _) => current.push(c),
            (None, '\'' | '"' | '`') => {
                quote = Some(c);
                current.push(c);
            }
            (None, '(') => {
                depth += 1;
                current.push(c);
            }
            (None, ')') => {
                depth -= 1;
                current.push(c);
            }
            (None, ',') if depth == 0 => parts.push(std::mem::take(&mut current)),
            _ => current.push(c),
        }
    }
    parts.push(current);
    parts
        .into_iter()
        .map(|p| {
            // Whitespace collapsed, and none around `=`.
            let p = p.split_whitespace().collect::<Vec<_>>().join(" ");
            p.replace(" =", "=").replace("= ", "=")
        })
        .filter(|p| !p.is_empty())
        .collect()
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    for q in ['\'', '"', '`'] {
        if s.len() >= 2 && s.starts_with(q) && s.ends_with(q) {
            return s[1..s.len() - 1].replace(&format!("{q}{q}"), &q.to_string());
        }
    }
    s.to_string()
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
    /// A generated (computed) column: its expression, and whether it is stored. `default` and
    /// `identity` are then unset. See docs/design/generated-columns.md.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated: Option<Generated>,
}

/// How a generated column is computed. `expr` is SQL text over the row's other columns, compared
/// after normalization and `_ruin_meta` reconciliation, as check expressions are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Generated {
    pub expr: String,
    /// Computed on write and stored (`STORED`), rather than computed on read (`VIRTUAL`).
    pub stored: bool,
}

impl Generated {
    /// `STORED` or `VIRTUAL`.
    pub fn keyword(&self) -> &'static str {
        if self.stored { "STORED" } else { "VIRTUAL" }
    }

    /// For plan output: `generated (price * qty) stored`.
    pub fn describe(&self) -> String {
        format!("generated ({}) {}", self.expr, self.keyword().to_ascii_lowercase())
    }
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
            generated: None,
        }
    }

    /// Whether the column's value is computed by the engine.
    pub fn is_generated(&self) -> bool {
        self.generated.is_some()
    }

    /// Whether the column is computed and stored: adding it computes every existing row.
    pub fn is_stored_generated(&self) -> bool {
        self.generated.as_ref().is_some_and(|g| g.stored)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrimaryKey {
    pub columns: Vec<String>,
}

/// An index. The plain form (ascending b-tree keys on columns) is what every engine builds; the
/// other properties are validated per dialect (`Dialect::validate_schema`). See
/// `docs/design/rich-indexes.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Index {
    pub name: String,
    pub unique: bool,
    pub keys: Vec<IndexKey>,
    #[serde(default, skip_serializing_if = "IndexMethod::is_btree")]
    pub using: IndexMethod,
    /// Non-key columns stored in the index (`INCLUDE`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<String>,
    /// Partial index condition (`WHERE ...`), as SQL text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicate: Option<String>,
    /// `false` for `NULLS NOT DISTINCT` (Postgres 15+): NULLs count as equal in a unique index.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub nulls_distinct: bool,
}

fn yes() -> bool {
    true
}

fn is_true(b: &bool) -> bool {
    *b
}

impl Index {
    /// A plain index: ascending b-tree keys on `columns`.
    pub fn on_columns(name: impl Into<String>, columns: Vec<String>, unique: bool) -> Self {
        Index {
            name: name.into(),
            unique,
            keys: columns.into_iter().map(IndexKey::on_column).collect(),
            using: IndexMethod::BTree,
            include: Vec::new(),
            predicate: None,
            nulls_distinct: true,
        }
    }

    /// The columns named directly as keys, in order (expression keys are skipped).
    pub fn columns(&self) -> Vec<String> {
        self.keys.iter().filter_map(|k| k.column().map(str::to_string)).collect()
    }

    /// Whether every key is a plain ascending column with no other property, and the index has
    /// no method, `INCLUDE`, predicate or nulls option: what every engine builds and what
    /// `columns = [...]` writes.
    pub fn is_plain(&self) -> bool {
        self.keys.iter().all(IndexKey::is_plain_column)
            && self.using.is_btree()
            && self.include.is_empty()
            && self.predicate.is_none()
            && self.nulls_distinct
    }

    /// Whether the index enforces uniqueness over plain columns for every row, so a foreign key
    /// can reference those columns (no expression keys, no predicate).
    pub fn is_unique_key(&self) -> bool {
        self.unique && self.predicate.is_none() && self.keys.iter().all(|k| k.column().is_some())
    }

    /// Whether any key is an expression, or the index has a predicate.
    pub fn has_expressions(&self) -> bool {
        self.predicate.is_some() || self.keys.iter().any(|k| k.expr().is_some())
    }

    /// Every column the index reads: key columns, `INCLUDE` columns, and those named in
    /// expression keys and the predicate (as far as they parse).
    pub fn referenced_columns(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut push = |c: String| {
            if !out.contains(&c) {
                out.push(c);
            }
        };
        for key in &self.keys {
            match &key.part {
                KeyPart::Column(c) => push(c.clone()),
                KeyPart::Expr(e) => crate::views::referenced_columns(e).into_iter().for_each(&mut push),
            }
        }
        self.include.iter().cloned().for_each(&mut push);
        if let Some(p) = &self.predicate {
            crate::views::referenced_columns(p).into_iter().for_each(&mut push);
        }
        out
    }

    /// Renames column `old` to `new` everywhere the index uses it. `None` when an expression
    /// that may read `old` can't be rewritten.
    pub fn rename_column(&self, old: &str, new: &str) -> Option<Index> {
        let mut out = self.clone();
        for key in &mut out.keys {
            match &mut key.part {
                KeyPart::Column(c) if c == old => *c = new.to_string(),
                KeyPart::Column(_) => {}
                KeyPart::Expr(e) => *e = rename_in(e, old, new)?,
            }
        }
        for c in &mut out.include {
            if c == old {
                *c = new.to_string();
            }
        }
        if let Some(p) = &mut out.predicate {
            *p = rename_in(p, old, new)?;
        }
        Some(out)
    }

    /// Applies `f` to each column name used directly (keys and `INCLUDE`). Expression keys and
    /// the predicate are left alone.
    pub fn map_columns(&self, f: impl Fn(&str) -> String) -> Index {
        let mut out = self.clone();
        for key in &mut out.keys {
            if let KeyPart::Column(c) = &mut key.part {
                *c = f(c);
            }
        }
        for c in &mut out.include {
            *c = f(c);
        }
        out
    }

    /// The expressions the engine may rewrite when storing the index, in a fixed order (each
    /// expression key, then the predicate): what `_ruin_meta` records.
    pub fn expressions(&self) -> Vec<String> {
        let mut out: Vec<String> = self.keys.iter().filter_map(|k| k.expr().map(str::to_string)).collect();
        out.extend(self.predicate.clone());
        out
    }

    /// The keys for plan output: `email, (lower(name)), created_at desc`.
    pub fn key_text(&self) -> String {
        let keys: Vec<String> = self
            .keys
            .iter()
            .map(|k| {
                let mut s = match &k.part {
                    KeyPart::Column(c) => c.clone(),
                    KeyPart::Expr(e) => format!("({e})"),
                };
                if let Some(n) = k.prefix {
                    s.push_str(&format!("({n})"));
                }
                if let Some(c) = &k.collation {
                    s.push_str(&format!(" collate {c}"));
                }
                if let Some(o) = &k.opclass {
                    s.push_str(&format!(" {o}"));
                }
                if k.desc {
                    s.push_str(" desc");
                }
                if let Some(n) = k.nulls {
                    s.push_str(&format!(" nulls {}", n.keyword()));
                }
                s
            })
            .collect();
        keys.join(", ")
    }

    /// What follows the keys in plan output: ` using gin`, ` include (title)`,
    /// ` nulls not distinct`, ` where deleted_at IS NULL`, as they apply.
    pub fn options_text(&self) -> String {
        let mut out = String::new();
        if !self.using.is_btree() {
            out.push_str(&format!(" using {}", self.using.keyword()));
        }
        if !self.include.is_empty() {
            out.push_str(&format!(" include ({})", self.include.join(", ")));
        }
        if !self.nulls_distinct {
            out.push_str(" nulls not distinct");
        }
        if let Some(p) = &self.predicate {
            out.push_str(&format!(" where {p}"));
        }
        out
    }

    /// Replaces [`Index::expressions`] with `exprs` (same length and order).
    pub fn set_expressions(&mut self, exprs: &[String]) {
        let mut it = exprs.iter();
        for key in &mut self.keys {
            if let KeyPart::Expr(e) = &mut key.part
                && let Some(new) = it.next()
            {
                *e = new.clone();
            }
        }
        if let Some(p) = &mut self.predicate
            && let Some(new) = it.next()
        {
            *p = new.clone();
        }
    }
}

fn rename_in(expr: &str, old: &str, new: &str) -> Option<String> {
    if !crate::views::may_read_column(expr, old) {
        return Some(expr.to_string());
    }
    crate::views::rename_column_in_expr(expr, old, new)
}

/// One key of an index: a column or an expression, with its ordering and options.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexKey {
    pub part: KeyPart,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub desc: bool,
    /// Only when it isn't the default for the direction (`ASC NULLS LAST`, `DESC NULLS FIRST`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nulls: Option<NullsOrder>,
    /// Postgres operator class, when not the type's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opclass: Option<String>,
    /// When not the column's own collation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collation: Option<String>,
    /// MySQL prefix length (characters or bytes, as the engine counts them).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<u32>,
}

impl IndexKey {
    pub fn on_column(name: impl Into<String>) -> Self {
        IndexKey::new(KeyPart::Column(name.into()))
    }

    pub fn on_expr(sql: impl Into<String>) -> Self {
        IndexKey::new(KeyPart::Expr(sql.into()))
    }

    fn new(part: KeyPart) -> Self {
        IndexKey { part, desc: false, nulls: None, opclass: None, collation: None, prefix: None }
    }

    /// The column, for a column key.
    pub fn column(&self) -> Option<&str> {
        match &self.part {
            KeyPart::Column(c) => Some(c),
            KeyPart::Expr(_) => None,
        }
    }

    /// The SQL, for an expression key.
    pub fn expr(&self) -> Option<&str> {
        match &self.part {
            KeyPart::Expr(e) => Some(e),
            KeyPart::Column(_) => None,
        }
    }

    pub fn is_plain_column(&self) -> bool {
        self.column().is_some()
            && !self.desc
            && self.nulls.is_none()
            && self.opclass.is_none()
            && self.collation.is_none()
            && self.prefix.is_none()
    }

    /// Drops a `nulls` that only restates the default for the key's direction.
    pub fn normalize_nulls(&mut self) {
        let default = if self.desc { NullsOrder::First } else { NullsOrder::Last };
        if self.nulls == Some(default) {
            self.nulls = None;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyPart {
    Column(String),
    Expr(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NullsOrder {
    First,
    Last,
}

impl NullsOrder {
    pub fn keyword(self) -> &'static str {
        match self {
            NullsOrder::First => "first",
            NullsOrder::Last => "last",
        }
    }
}

/// An index's access method (`USING ...`). Which ones an engine accepts is up to its dialect.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexMethod {
    #[default]
    BTree,
    Hash,
    Gin,
    Gist,
    Brin,
    SpGist,
    Fulltext,
    Spatial,
}

impl IndexMethod {
    pub const ALL: [IndexMethod; 8] = [
        IndexMethod::BTree,
        IndexMethod::Hash,
        IndexMethod::Gin,
        IndexMethod::Gist,
        IndexMethod::Brin,
        IndexMethod::SpGist,
        IndexMethod::Fulltext,
        IndexMethod::Spatial,
    ];

    pub fn is_btree(&self) -> bool {
        *self == IndexMethod::BTree
    }

    /// The HCL keyword and the Postgres `USING` name.
    pub fn keyword(self) -> &'static str {
        match self {
            IndexMethod::BTree => "btree",
            IndexMethod::Hash => "hash",
            IndexMethod::Gin => "gin",
            IndexMethod::Gist => "gist",
            IndexMethod::Brin => "brin",
            IndexMethod::SpGist => "spgist",
            IndexMethod::Fulltext => "fulltext",
            IndexMethod::Spatial => "spatial",
        }
    }

    pub fn from_keyword(s: &str) -> Option<Self> {
        IndexMethod::ALL.into_iter().find(|m| m.keyword().eq_ignore_ascii_case(s))
    }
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
                for c in index.referenced_columns().iter().filter(|c| !has(c)) {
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
        for vt in self.virtual_tables.values() {
            if self.tables.contains_key(&vt.name) || self.views.contains_key(&vt.name) {
                problems.push(format!("virtual table {} has the same name as a table or view", vt.name));
            }
            let Some(content) = vt.content_table() else { continue };
            let Some(table) = self.tables.get(&content) else {
                if !self.ignore.matches(crate::ignore::ObjectKind::Table, &content) {
                    problems.push(format!(
                        "virtual table {}: its content table {content} does not exist",
                        vt.name
                    ));
                }
                continue;
            };
            let missing: Vec<String> = vt
                .columns()
                .into_iter()
                .chain(vt.option("content_rowid").filter(|c| !c.eq_ignore_ascii_case("rowid")))
                .filter(|c| !table.columns.keys().any(|k| k.eq_ignore_ascii_case(c)))
                .collect();
            for c in missing {
                problems.push(format!(
                    "virtual table {}: reads column {c} of its content table {content}, which has no such column",
                    vt.name
                ));
            }
        }
        problems.extend(crate::ignore::declared_and_ignored(self));
        problems.extend(crate::data::validate(self));
        problems.extend(crate::roles::validate(self));
        problems.extend(crate::validate::neutral_problems(self));
        if problems.is_empty() { Ok(()) } else { Err(problems.join("\n")) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vt(module: &str, args: &str) -> VirtualTable {
        VirtualTable { name: "f".into(), module: module.into(), args: args.into() }
    }

    /// nible's two indexes, as SQLite stores them (comment included).
    #[test]
    fn fts5_arguments_parse() {
        let foods = vt(
            "fts5",
            "\n    name, display_name, display_uk, display_us,\n    content=foods, content_rowid=fdc_id",
        );
        assert_eq!(foods.content_table().as_deref(), Some("foods"));
        assert_eq!(foods.option("content_rowid").as_deref(), Some("fdc_id"));
        assert_eq!(foods.columns(), ["name", "display_name", "display_uk", "display_us"]);

        let nodes = vt(
            "fts5",
            "\n    text,\n    tokenize = 'trigram',         -- case-insensitive (default)\n    content = search_nodes, content_rowid = id",
        );
        assert_eq!(nodes.content_table().as_deref(), Some("search_nodes"));
        assert_eq!(nodes.option("tokenize").as_deref(), Some("trigram"));
        assert_eq!(nodes.columns(), ["text"]);
        // Comments and spacing don't make a difference.
        assert!(nodes.same_definition(&vt(
            "FTS5",
            "text, tokenize='trigram', content=search_nodes, content_rowid=id"
        )));
        assert!(
            !nodes.same_definition(&vt(
                "fts5",
                "text, tokenize='porter', content=search_nodes, content_rowid=id"
            ))
        );

        assert_eq!(vt("fts5", "a, content=''").content_table(), None, "contentless");
        assert_eq!(vt("fts5", "a, b UNINDEXED").columns(), ["a", "b"]);
        assert_eq!(vt("rtree", "id, x0, x1").content_table(), None);
    }
}
