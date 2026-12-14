//! Table rebuild, copy mode: a table copied into a new storage shape while old and new app
//! versions both run (see `docs/design/table-copy.md`).
//!
//! `rebuild { feature = f, before { ... } }` on a table: from expand a *shadow table*
//! (`_ruin_copy_<table>`) in the new shape is kept in step by triggers on the table and filled by
//! a batched copy whose cursor lives in `_ruin_meta`; migrate re-copies any key range the copy
//! skipped and checks the two tables match; contract swaps the shadow in under the table's name,
//! keeping the old table as `_ruin_old_<table>`, kept current by reverse triggers until `feature
//! finish`, so a rollback from contract swaps back without losing writes.
//!
//! The shadow, the old table and the triggers are *derived*: generated into the desired schema
//! (never in the schema files), so normal diffing creates and drops them. The swap itself is
//! [`LogicalOp::SwapTables`], which each dialect lowers its own way: Postgres in one transaction,
//! MySQL statement by statement with a progress record in `_ruin_meta` (the next plan finishes
//! an interrupted swap from what introspection finds), SQLite as its usual table rebuild, at
//! contract, keeping the old table.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::lifecycle::Stage;
use crate::logical::LogicalOp;
use crate::schema::{ForeignKey, Index, IndexKey, Schema, SyncTrigger, Table};
use crate::steps::KeyColumn;

/// `table "<t>" { rebuild { feature = f, batch_size = n, before { ... } } }`, with the stage the
/// feature is at (desired state, every stage). The schema files' table is `new`; until contract
/// the desired schema has `old` (the table as `before` declares it) under the table's name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableRebuild {
    pub feature: String,
    pub table: String,
    pub stage: Stage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_size: Option<u32>,
    /// The table until contract (`before` applied to the declared one).
    pub old: Table,
    /// The table from contract on, as declared.
    pub new: Table,
}

impl TableRebuild {
    /// The old table's key, which rows are matched by between the two tables.
    pub fn old_key(&self) -> Vec<String> {
        self.old.primary_key.as_ref().map(|pk| pk.columns.clone()).unwrap_or_default()
    }

    /// The new shape's primary key columns.
    pub fn new_key(&self) -> Vec<String> {
        self.new.primary_key.as_ref().map(|pk| pk.columns.clone()).unwrap_or_default()
    }

    /// Key columns (old or new) of a type ruin doesn't know whether Postgres's catalog orders.
    pub fn unknown_key_types(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for (shape, keys) in [(&self.old, self.old_key()), (&self.new, self.new_key())] {
            for c in keys {
                if shape.columns.get(&c).is_some_and(|col| !pg_ordered(&col.ty)) && !out.contains(&c) {
                    out.push(c);
                }
            }
        }
        out
    }

    /// Columns whose type changes, as `(name, old type, new type)`.
    pub fn type_changes(&self) -> Vec<(String, crate::types::LogicalType, crate::types::LogicalType)> {
        self.new
            .columns
            .values()
            .filter_map(|c| {
                let old = self.old.columns.get(&c.name)?;
                (old.ty != c.ty).then(|| (c.name.clone(), old.ty.clone(), c.ty.clone()))
            })
            .collect()
    }

    /// The columns both triggers and the copy write: every column but generated ones (the
    /// engine computes those), in the new table's order.
    pub fn copied_columns(&self) -> Vec<String> {
        self.new.columns.values().filter(|c| !c.is_generated()).map(|c| c.name.clone()).collect()
    }

    pub fn shadow(&self) -> String {
        shadow_name(&self.table)
    }

    pub fn retired(&self) -> String {
        old_name(&self.table)
    }
}

/// Prefix of the copy's cursor records in `_ruin_meta`.
pub const META_PREFIX: &str = "table_copy:";
/// Prefix of the swap's progress records (MySQL).
pub const SWAP_PREFIX: &str = "table_copy_swap:";
/// Prefix of the records reverse triggers write when the old table could not take a write.
pub const DIVERGED_PREFIX: &str = "table_copy_diverged:";
/// The feature a rebuild with no copy triggers to name it belongs to (SQLite, from the swap on),
/// for `feature finish` to label the old table's drop.
pub const FEATURE_PREFIX: &str = "table_copy_feature:";

pub fn feature_key(table: &str) -> String {
    format!("{FEATURE_PREFIX}{table}")
}

pub fn cursor_key(table: &str) -> String {
    format!("{META_PREFIX}{table}")
}

pub fn swap_key(table: &str) -> String {
    format!("{SWAP_PREFIX}{table}")
}

pub fn diverged_key(table: &str) -> String {
    format!("{DIVERGED_PREFIX}{table}")
}

/// What `_ruin_meta` records about a rebuild of one table (current state).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyState {
    /// The last key (raw values) the copy recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<Vec<String>>,
    /// The copy walked the whole table.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub done: bool,
    /// A swap an apply started and did not finish (MySQL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swapping: Option<SwapRecord>,
    /// When the old table first missed a write it could not take (after contract).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diverged: Option<String>,
    /// The rebuild's feature, where recorded ([`feature_key`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feature: Option<String>,
}

impl CopyState {
    pub fn is_empty(&self) -> bool {
        *self == CopyState::default()
    }
}

/// A swap started on an engine whose DDL commits statement by statement, as `_ruin_meta` records
/// it before the first statement and clears it after the last.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwapRecord {
    pub feature: String,
    /// Swapping back (a rollback from contract), not in.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub back: bool,
}

impl SwapRecord {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("record serializes")
    }
}

/// The records `_ruin_meta` holds about rebuilds, by table.
pub fn read_states(db: &mut dyn crate::dialect::Database) -> Result<BTreeMap<String, CopyState>> {
    let mut out: BTreeMap<String, CopyState> = BTreeMap::new();
    let corrupt = |key: &str, e: serde_json::Error| {
        Error::Database(format!("corrupt {}.{key}: {e}", crate::state::META_TABLE))
    };
    for (key, json) in db.read_meta_prefix(META_PREFIX)? {
        let Some(table) = key.strip_prefix(META_PREFIX) else { continue };
        if json.trim().is_empty() {
            continue;
        }
        #[derive(Deserialize)]
        struct Cursor {
            #[serde(default)]
            after: Option<Vec<String>>,
            #[serde(default)]
            done: bool,
        }
        let c: Cursor = serde_json::from_str(&json).map_err(|e| corrupt(&key, e))?;
        let state = out.entry(table.to_string()).or_default();
        state.after = c.after;
        state.done = c.done;
    }
    for (key, json) in db.read_meta_prefix(SWAP_PREFIX)? {
        let Some(table) = key.strip_prefix(SWAP_PREFIX) else { continue };
        if json.trim().is_empty() {
            continue;
        }
        let record: SwapRecord = serde_json::from_str(&json).map_err(|e| corrupt(&key, e))?;
        out.entry(table.to_string()).or_default().swapping = Some(record);
    }
    for (key, value) in db.read_meta_prefix(FEATURE_PREFIX)? {
        let Some(table) = key.strip_prefix(FEATURE_PREFIX) else { continue };
        if !value.trim().is_empty() {
            out.entry(table.to_string()).or_default().feature = Some(value.trim().to_string());
        }
    }
    for (key, value) in db.read_meta_prefix(DIVERGED_PREFIX)? {
        let Some(table) = key.strip_prefix(DIVERGED_PREFIX) else { continue };
        if value.trim().is_empty() {
            continue;
        }
        out.entry(table.to_string()).or_default().diverged = Some(value.trim().to_string());
    }
    Ok(out)
}

/// The longest name a rebuild makes: Postgres's identifier limit (63 bytes; it truncates past
/// it), the tightest of the engines (MySQL's is 64).
pub const MAX_NAME: usize = 63;

/// `prefix` and `name`, cut to [`MAX_NAME`] bytes with a hash of `name` where longer (so two
/// long names sharing a beginning get different names).
pub fn reserved(prefix: &str, name: &str) -> String {
    use sha2::{Digest, Sha256};
    let full = format!("{prefix}{name}");
    if full.len() <= MAX_NAME {
        return full;
    }
    let hash: String = Sha256::digest(name.as_bytes()).iter().take(4).map(|b| format!("{b:02x}")).collect();
    let mut cut = MAX_NAME - hash.len() - 1;
    while !full.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}_{hash}", &full[..cut])
}

/// Postgres's built-in types with a btree operator class in `pg_catalog` (as `format_type`
/// spells them, without modifiers), beyond the ones ruin models.
const PG_ORDERED: &[&str] = &[
    "smallint",
    "integer",
    "bigint",
    "int2",
    "int4",
    "int8",
    "real",
    "double precision",
    "float4",
    "float8",
    "numeric",
    "decimal",
    "money",
    "character varying",
    "varchar",
    "character",
    "char",
    "bpchar",
    "text",
    "name",
    "bytea",
    "boolean",
    "bool",
    "date",
    "time",
    "time without time zone",
    "time with time zone",
    "timetz",
    "timestamp",
    "timestamp without time zone",
    "timestamp with time zone",
    "timestamptz",
    "interval",
    "uuid",
    "inet",
    "cidr",
    "macaddr",
    "macaddr8",
    "bit",
    "bit varying",
    "varbit",
    "oid",
    "pg_lsn",
    "tsvector",
    "tsquery",
    "jsonb",
];

/// Whether a column of type `ty` has `pg_catalog`'s `=` and `<` on Postgres: the copy triggers
/// and the walk compare keys with those only (an operator found through the search path could
/// be another role's), and the verify compares other columns as text where they are missing.
/// `json`, `xml`, geometric types and extensions' (`citext`, `ltree`, ...) don't.
pub fn pg_ordered(ty: &crate::types::LogicalType) -> bool {
    use crate::types::LogicalType;
    match ty {
        LogicalType::Json => false,
        LogicalType::Native(name) => {
            let mut base = name.trim().to_ascii_lowercase();
            while let Some(rest) = base.strip_suffix("[]") {
                base = rest.trim_end().to_string();
            }
            // Modifiers out: `timestamp(3) with time zone` -> `timestamp with time zone`.
            let mut plain = String::new();
            let mut depth = 0;
            for ch in base.chars() {
                match ch {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ if depth == 0 => plain.push(ch),
                    _ => {}
                }
            }
            let plain = plain.split_whitespace().collect::<Vec<_>>().join(" ");
            PG_ORDERED.contains(&plain.as_str())
        }
        _ => true,
    }
}

/// The shadow table a rebuild of `table` fills.
pub fn shadow_name(table: &str) -> String {
    reserved("_ruin_copy_", table)
}

/// The name the old table keeps after the swap, until `feature finish`.
pub fn old_name(table: &str) -> String {
    reserved("_ruin_old_", table)
}

/// The temporary name of an index or constraint of the shadow table, where names are shared
/// across a schema (Postgres indexes, MySQL foreign keys).
pub fn copy_name(name: &str) -> String {
    reserved("_ruin_copy_", name)
}

/// The name an index or constraint of the old table takes at the swap, freeing its own.
pub fn retired_name(name: &str) -> String {
    reserved("_ruin_old_", name)
}

/// The shadow's unique index on the old key, where the new shape has none: triggers find rows
/// by it, and the copy skips rows the triggers wrote by it.
pub fn key_index_name(table: &str) -> String {
    reserved("_ruin_key_", table)
}

/// Whether `name` is one a rebuild reserves for a table (its shadow or its old copy).
pub fn is_reserved_table(name: &str) -> bool {
    name.starts_with("_ruin_copy_") || name.starts_with("_ruin_old_")
}

/// What a copy trigger does: every write to the table it is on is written to the same row
/// (matched by the old table's key) of `to`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyLink {
    pub feature: String,
    /// The rebuilt table, by its name in the schema files (for the divergence record).
    pub table: String,
    /// The table written to: the shadow (forward), or the old table (reverse).
    pub to: String,
    /// The old table's key columns.
    pub key: Vec<String>,
    /// Every column written (generated ones aside).
    pub columns: Vec<String>,
    /// From the new table back to the old one, after the swap: a write the old table can't
    /// take is skipped and recorded in `_ruin_meta` ([`diverged_key`]), never failed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reverse: bool,
}

/// Version of what copy triggers do, hashed into their names. 4: on Postgres they fire only
/// on the table they were made for, and only their owner may execute them (#89); MySQL and
/// SQLite triggers didn't change, and one made under 3 is kept there
/// (`lifecycle::adopt_sync_names`).
const COPY_RULES: u32 = 4;

/// The copy rules before 4, which changed Postgres' triggers only.
pub(crate) const COPY_RULES_BEFORE_4: u32 = 3;

/// The hash a copy trigger's name ends with, under copy rules `rules`.
pub(crate) fn copy_hash(link: &CopyLink, rules: u32) -> String {
    use sha2::{Digest, Sha256};
    let definition = serde_json::json!({ "copy": link, "rules": rules });
    Sha256::digest(definition.to_string().as_bytes()).iter().take(4).map(|b| format!("{b:02x}")).collect()
}

/// The sync trigger named for `link`, on table `on`. The name does not depend on the table it
/// is on: on MySQL the swap creates a trigger on one table and renames that table into place.
pub fn copy_sync(on: &str, link: CopyLink) -> SyncTrigger {
    let hash = copy_hash(&link, COPY_RULES);
    let what = if link.reverse { "back" } else { "copy" };
    let name = format!("_ruin_sync_{}_{hash}", crate::lifecycle::sync_stem(&link.table, what));
    let mut sync = SyncTrigger::named(name, on);
    sync.key = link.key.clone();
    sync.columns = link.columns.clone();
    sync.copy = Some(link);
    sync
}

/// A rebuild's copy, as the operations that run it see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableCopy {
    pub feature: String,
    pub table: String,
    pub shadow: String,
    /// The old table's key, to walk and match rows by.
    pub key: Vec<KeyColumn>,
    /// Columns copied (generated ones aside).
    pub columns: Vec<String>,
    /// Every column both tables have (for comparing them).
    pub compared: Vec<String>,
    /// Those of a type Postgres's catalog has no ordering for (`json`, `xml`, geometric and
    /// extension types, see [`pg_ordered`]): compared as text there, where the others take the
    /// catalog's `=`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub foreign_types: Vec<String>,
    pub batch_size: u32,
}

fn yes() -> bool {
    true
}

fn is_yes(b: &bool) -> bool {
    *b
}

/// A check run before a rebuild starts or swaps.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RebuildCheck {
    /// The new shape's key or unique constraint holds on existing rows. `nulls_distinct` false
    /// (`NULLS NOT DISTINCT`): rows sharing NULLs are duplicates too.
    Unique {
        name: String,
        columns: Vec<String>,
        #[serde(default = "yes", skip_serializing_if = "is_yes")]
        nulls_distinct: bool,
    },
    /// Nothing is on the table that the swap would not carry over (Postgres: row-level security,
    /// triggers ruin doesn't manage, publication membership, views in other schemas; MySQL:
    /// triggers ruin doesn't manage), and nothing depends on it but `views` and `children`, the
    /// views the swap rebinds (or the plan drops) and the foreign keys (table, name) it
    /// re-points: the catalog's
    /// dependents are checked (Postgres: views, read from `pg_depend`, and foreign keys; MySQL:
    /// foreign keys, its views naming tables by name), so one ruin ignores or can't read isn't
    /// left on the old table.
    Carried {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        views: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        children: Vec<(String, String)>,
        /// The sync triggers ruin manages on the table, by exact name: any other is refused.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        triggers: Vec<String>,
    },
    /// `table` (a shadow no triggers or records account for) belongs to the role ruin runs as
    /// (Postgres): one another role made could carry anything the copy, run as ruin's role, would
    /// run.
    OwnedByUs,
    /// The key columns `columns` (of types ruin doesn't know) have `pg_catalog`'s btree ordering
    /// (Postgres): an enum, a domain over an ordered type, or a type that coerces to one without
    /// an ordering of its own (`citext` has its own, which the catalog's comparisons wouldn't
    /// use; `ltree` has none of the catalog's).
    OrderedKey { columns: Vec<String> },
    /// `table` (a rebuild's shadow or old table) has no triggers (or Postgres rules) but ruin's:
    /// the copy and the swap, run as ruin's role, would fire them, and the swap would carry them
    /// onto the live table.
    OnlyOurTriggers {
        /// The rebuild's own copy triggers, by name (MySQL: each with its `_upd`, `_del` and
        /// `_ins` parts): any other trigger, whatever its name, is refused.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        allowed: Vec<String>,
    },
    /// Every value of a child's column fits the old type (MySQL, swapping back where the swap
    /// widened it).
    Fits { table: String, column: crate::schema::Column, to: crate::types::LogicalType },
}

/// Where a foreign key referencing the rebuilt table stands, on an engine where the swap
/// re-points it by hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildState {
    /// It references the table moving out.
    Out,
    /// It references the table moving in already (an interrupted swap re-pointed it).
    In,
    /// It is missing (an interrupted swap dropped it).
    Missing,
}

/// A foreign key from another table referencing the rebuilt one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChildKey {
    pub table: String,
    /// The key as it is to reference the rebuilt table (by its name in the schema files).
    pub fk: ForeignKey,
    pub state: ChildState,
    /// The child's column changes type with the key it references (MySQL, which refuses a
    /// foreign key between differing types): `(column as it is, column as it becomes)`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retype: Vec<(crate::schema::Column, crate::schema::Column)>,
}

/// An index or constraint renamed at the swap.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NameChange {
    /// The table holding it once the tables are renamed.
    pub table: String,
    pub from: String,
    pub to: String,
    /// A foreign key (MySQL, dropped and added again under the new name), else an index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fk: Option<ForeignKey>,
    /// Postgres: the primary key's index, looked up rather than named.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub primary_key: bool,
}

/// A view reading the rebuilt table (Postgres, whose views bind to the table, not its name).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwapView {
    pub name: String,
    pub sql: String,
    /// Dropped and created again (its output changes type), privileges restored; else
    /// replaced in place.
    pub recreate: bool,
    /// Reads the table itself (else only views that are recreated).
    pub direct: bool,
}

/// The swap at contract, or back (a rollback from contract).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Swap {
    pub feature: String,
    pub table: String,
    pub shadow: String,
    pub old: String,
    /// Swapping back: `old` moves in under `table`, `table` out under `shadow`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub back: bool,
    /// MySQL: an interrupted swap's `RENAME TABLE` already ran; only what follows it is left.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub renamed: bool,
    /// Names the table moving out gives up, then the ones the table moving in takes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub out_names: Vec<NameChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub in_names: Vec<NameChange>,
    /// Triggers dropped (the direction ending) and created (the one starting).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drop_syncs: Vec<SyncTrigger>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub create_syncs: Vec<SyncTrigger>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<ChildKey>,
    /// Foreign keys of the table to itself: added to the one moving in (which as the shadow had
    /// none), dropped from the one moving out to become the shadow.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub self_keys: Vec<ForeignKey>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drop_self_keys: Vec<ForeignKey>,
    /// MySQL: the indexes it made for `drop_self_keys`, which outlive them (the shadow declares
    /// no such index).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drop_indexes: Vec<String>,
    /// Identity columns of the table moving in, whose sequence (`AUTO_INCREMENT`) continues past
    /// the other's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub identities: Vec<String>,
    /// Postgres: views reading the table, innermost first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub views: Vec<SwapView>,
    /// Columns whose type changes with the swap.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retyped: Vec<String>,
    /// SQLite: the table moving in, as created, and the old table's indexes, dropped to free
    /// their names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incoming: Option<Table>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outgoing_indexes: Vec<String>,
    /// SQLite: swapping back loses the writes since contract (nothing kept the old table
    /// current).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub loses_writes: bool,
}

impl Swap {
    /// The table moving out, by its name before the swap, and the name it moves out to.
    pub fn moving_out(&self) -> (&str, &str) {
        if self.back { (&self.table, &self.shadow) } else { (&self.table, &self.old) }
    }

    /// The table moving in, by its name before the swap.
    pub fn moving_in(&self) -> &str {
        if self.back { &self.old } else { &self.shadow }
    }

    /// The children whose column changes type.
    pub fn retyped_children(&self) -> Vec<String> {
        self.children
            .iter()
            .flat_map(|c| c.retype.iter().map(move |(from, _)| format!("{}.{}", c.table, from.name)))
            .collect()
    }
}

/// What [`resolve`] found to do.
#[derive(Debug, Default)]
pub struct Resolved {
    /// The swaps, ordered with the renames ahead of the rest of the plan.
    pub first: Vec<LogicalOp>,
    /// Checks, at the head of the optimized plan.
    pub checks: Vec<LogicalOp>,
    /// Copies, verifications and clean-ups, after the optimized plan's schema changes.
    pub tail: Vec<LogicalOp>,
    pub deferred: Vec<crate::planner::Deferred>,
    pub held_back: Vec<String>,
    pub notes: Vec<String>,
}

/// Adds each rebuild's shadow table to `desired` at the stages that have one (expand and migrate,
/// on engines that copy then: not SQLite), and on MySQL gives foreign keys referencing a column
/// the rebuild widens their old type until contract (MySQL refuses a key between differing
/// types). Before normalising, so the shadow is normalised (and on MySQL given enum checks) as
/// any table is.
pub fn add_shadows(desired: &mut Schema, dialect: &dyn Dialect) -> Result<()> {
    let engine = dialect.name();
    for r in desired.table_rebuilds.clone() {
        if engine == "mysql" && !r.new.checks.is_empty() {
            let names: Vec<&str> = r.new.checks.keys().map(String::as_str).collect();
            return Err(Error::Schema(format!(
                "table {}: rebuild (feature {}): MySQL check constraint names are shared across the database and \
                 can't be renamed, and adding a check copies the table, so the rebuilt table can't take over {} \
                 without blocking writes. Drop the check first, or rebuild without it and add it back after",
                r.table,
                r.feature,
                names.join(", ")
            )));
        }
        // Postgres: the key (old or new) compared with `pg_catalog`'s operators only. `json` has
        // none; a type ruin doesn't know (an extension's, an enum, a domain) is looked up by the
        // gate (`RebuildCheck::OrderedKey`).
        if engine == "postgres" {
            for (shape, keys) in [(&r.old, r.old_key()), (&r.new, r.new_key())] {
                for c in keys {
                    let Some(col) = shape.columns.get(&c) else { continue };
                    if matches!(col.ty, crate::types::LogicalType::Json) {
                        return Err(Error::Schema(format!(
                            "table {}: rebuild (feature {}): key column {c} is json, which has no ordering: the \
                             copy triggers and the copy match and walk keys by it. Rebuilding a table keyed by it \
                             isn't supported",
                            r.table, r.feature
                        )));
                    }
                }
            }
        }
        // A foreign key of the table to itself keeps its columns' types in step with the key's
        // (MySQL refuses a key between differing types, error 3780).
        if engine == "mysql" {
            let widened: BTreeSet<String> = r.type_changes().into_iter().map(|(c, _, _)| c).collect();
            for fk in r.new.foreign_keys.iter().filter(|fk| fk.ref_table == r.table) {
                for (c, rc) in fk.columns.iter().zip(&fk.ref_columns) {
                    let (Some(col), Some(key)) = (r.new.columns.get(c), r.new.columns.get(rc)) else {
                        continue;
                    };
                    if widened.contains(rc) && col.ty != key.ty {
                        return Err(Error::Schema(format!(
                            "table {}: rebuild (feature {}): foreign key {} has {c} as {} referencing {rc} as {}; \
                             MySQL refuses a foreign key between differing types. Widen {c} with {rc}: declare it {} \
                             and give its earlier type in `before`",
                            r.table,
                            r.feature,
                            fk.display_name(&r.table),
                            col.ty,
                            key.ty,
                            key.ty
                        )));
                    }
                }
            }
        }
        if engine == "mysql" && r.stage < Stage::Contract {
            let widened: BTreeMap<String, crate::types::LogicalType> =
                r.type_changes().into_iter().map(|(c, old, _)| (c, old)).collect();
            for child in desired.tables.values_mut().filter(|t| t.name != r.table) {
                let retype: Vec<(String, crate::types::LogicalType)> = child
                    .foreign_keys
                    .iter()
                    .filter(|fk| fk.ref_table == r.table)
                    .flat_map(|fk| fk.columns.iter().zip(&fk.ref_columns))
                    .filter_map(|(c, rc)| widened.get(rc).map(|ty| (c.clone(), ty.clone())))
                    .collect();
                for (column, ty) in retype {
                    if let Some(col) = child.columns.get_mut(&column) {
                        col.ty = ty;
                    }
                }
            }
        }
        if engine == "sqlite" || !matches!(r.stage, Stage::Expand | Stage::Migrate) {
            continue;
        }
        desired.tables.insert(r.shadow(), shadow_table(&r, engine));
    }
    Ok(())
}

/// `current`, a schema read from files standing in for a database (`ruin diff`, the lowering
/// tests), as applying it would have left the database: each rebuild's shadow, copy triggers
/// and finished copy (expand, migrate), or old table and reverse triggers (contract).
pub fn assume_applied(current: &mut Schema, dialect: &dyn Dialect) {
    let engine = dialect.name();
    for r in std::mem::take(&mut current.table_rebuilds) {
        if engine == "sqlite" {
            if r.stage == Stage::Contract {
                let mut old = r.old.clone();
                old.name = r.retired();
                old.indexes.clear();
                current.tables.insert(old.name.clone(), old);
            }
            continue;
        }
        match r.stage {
            Stage::Expand | Stage::Migrate => {
                current.tables.insert(r.shadow(), shadow_table(&r, engine));
                let sync = forward_sync(&r);
                current.syncs.insert(sync.name.clone(), sync);
                current
                    .table_copies
                    .insert(r.table.clone(), CopyState { done: true, ..CopyState::default() });
            }
            Stage::Contract => {
                let mut old = r.old.clone();
                old.name = r.retired();
                rename_shared(&mut old, engine, |n| Some(retired_name(n)));
                current.tables.insert(old.name.clone(), old);
                let sync = reverse_sync(&r);
                current.syncs.insert(sync.name.clone(), sync);
                current
                    .table_copies
                    .insert(r.table.clone(), CopyState { done: true, ..CopyState::default() });
            }
            Stage::Off => {}
        }
    }
}

/// The shadow table of a rebuild on `engine`: the new shape under [`shadow_name`], with
/// temporary names where names are shared across the schema, no foreign keys to itself (a
/// trigger's write naming a row the copy hasn't reached would fail), and a unique index on the
/// old key where the new shape has none.
pub fn shadow_table(r: &TableRebuild, engine: &str) -> Table {
    let mut s = r.new.clone();
    s.name = r.shadow();
    s.renamed_from.clear();
    s.triggers.clear();
    s.foreign_keys.retain(|fk| fk.ref_table != r.table);
    if engine == "postgres" {
        s.indexes = s
            .indexes
            .into_values()
            .map(|mut i| {
                i.name = copy_name(&i.name);
                (i.name.clone(), i)
            })
            .collect();
        s.uniques = s
            .uniques
            .into_values()
            .map(|mut u| {
                u.name = copy_name(&u.name);
                (u.name.clone(), u)
            })
            .collect();
    }
    if engine == "mysql" {
        for fk in &mut s.foreign_keys {
            fk.name = Some(copy_name(&fk.display_name(&r.table)));
        }
    }
    let key = r.old_key();
    if !has_unique_on(&s, &key, true) {
        s.indexes.insert(
            key_index_name(&r.table),
            Index {
                name: key_index_name(&r.table),
                unique: true,
                keys: key.iter().map(IndexKey::on_column).collect(),
                using: Default::default(),
                include: Vec::new(),
                predicate: None,
                nulls_distinct: true,
            },
        );
    }
    s
}

/// The views and foreign keys on `table` that the model knows (see [`RebuildCheck::Carried`]):
/// views reading it, directly or through other views, as their SQL reads, and views this plan
/// drops (gone before the swap, whatever they read); foreign keys of other tables to it, by
/// table and name.
fn carried(current: &Schema, desired: &Schema, table: &str) -> RebuildCheck {
    let mut reads: BTreeSet<String> = BTreeSet::from([table.to_ascii_lowercase()]);
    loop {
        let more: Vec<String> = current
            .views
            .values()
            .filter(|v| !reads.contains(&v.name.to_ascii_lowercase()))
            .filter(|v| v.depends_on.iter().any(|d| reads.contains(&d.to_ascii_lowercase())))
            .map(|v| v.name.to_ascii_lowercase())
            .collect();
        if more.is_empty() {
            break;
        }
        reads.extend(more);
    }
    let views: Vec<String> = current
        .views
        .values()
        .filter(|v| reads.contains(&v.name.to_ascii_lowercase()) || !desired.views.contains_key(&v.name))
        .map(|v| v.name.clone())
        .collect();
    let children: Vec<(String, String)> = current
        .tables
        .values()
        .filter(|c| c.name != table)
        .flat_map(|c| {
            c.foreign_keys
                .iter()
                .filter(|fk| fk.ref_table == table)
                .map(|fk| (c.name.clone(), fk.display_name(&c.name)))
                .collect::<Vec<_>>()
        })
        .collect();
    let triggers: Vec<String> =
        current.syncs.values().filter(|sy| sy.table == table).map(|sy| sy.name.clone()).collect();
    RebuildCheck::Carried { views, children, triggers }
}

/// Whether `table` has a primary key, unique constraint or plain unique index on exactly
/// `columns` (in any order), at least as strict as one whose NULLs are distinct or not
/// (`nulls_distinct`).
fn has_unique_on(table: &Table, columns: &[String], nulls_distinct: bool) -> bool {
    let same = |cols: &[String]| cols.len() == columns.len() && cols.iter().all(|c| columns.contains(c));
    table.primary_key.as_ref().is_some_and(|pk| same(&pk.columns))
        || (nulls_distinct && table.uniques.values().any(|u| same(&u.columns)))
        || table.indexes.values().any(|i| {
            i.unique
                && (nulls_distinct || !i.nulls_distinct)
                && i.predicate.is_none()
                && i.keys.iter().all(|k| k.is_plain_column())
                && same(&i.columns())
        })
}

/// The unique keys the new shape adds (its primary key, where it changes, and unique
/// constraints and indexes the old one hasn't), which existing rows must satisfy, each with
/// whether its NULLs are distinct.
fn new_unique_keys(r: &TableRebuild) -> Vec<(String, Vec<String>, bool)> {
    let mut out = Vec::new();
    if let Some(pk) = &r.new.primary_key
        && r.old.primary_key.as_ref() != Some(pk)
        && !has_unique_on(&r.old, &pk.columns, true)
    {
        out.push((format!("{}'s primary key", r.table), pk.columns.clone(), true));
    }
    for u in r.new.uniques.values() {
        if !has_unique_on(&r.old, &u.columns, true) {
            out.push((u.name.clone(), u.columns.clone(), true));
        }
    }
    for i in r.new.indexes.values().filter(|i| i.unique && i.predicate.is_none()) {
        if i.keys.iter().all(|k| k.is_plain_column())
            && !has_unique_on(&r.old, &i.columns(), i.nulls_distinct)
        {
            out.push((i.name.clone(), i.columns(), i.nulls_distinct));
        }
    }
    out
}

/// The rebuild's forward copy trigger (table -> shadow).
fn forward_sync(r: &TableRebuild) -> SyncTrigger {
    copy_sync(
        &r.table,
        CopyLink {
            feature: r.feature.clone(),
            table: r.table.clone(),
            to: r.shadow(),
            key: r.old_key(),
            columns: r.copied_columns(),
            reverse: false,
        },
    )
}

/// The rebuild's reverse copy trigger (new table -> old table), after the swap.
fn reverse_sync(r: &TableRebuild) -> SyncTrigger {
    copy_sync(
        &r.table,
        CopyLink {
            feature: r.feature.clone(),
            table: r.table.clone(),
            to: r.retired(),
            key: r.old_key(),
            columns: r.copied_columns(),
            reverse: true,
        },
    )
}

fn is_copy_sync_of(sync: &SyncTrigger, table: &str) -> bool {
    // Introspection knows only names: a copy trigger's stem names the table and `copy`/`back`.
    sync.copy.as_ref().is_some_and(|c| c.table == table)
        || [crate::lifecycle::sync_stem(table, "copy"), crate::lifecycle::sync_stem(table, "back")]
            .iter()
            .any(|stem| {
                sync.name
                    .strip_prefix("_ruin_sync_")
                    .and_then(|rest| rest.rsplit_once('_'))
                    .is_some_and(|(s, h)| s == stem && h.len() == 8)
            })
}

fn is_reverse_name(name: &str, table: &str) -> bool {
    name.strip_prefix("_ruin_sync_")
        .and_then(|rest| rest.rsplit_once('_'))
        .is_some_and(|(s, _)| s == crate::lifecycle::sync_stem(table, "back"))
}

/// Lines up each rebuild, after normalising and before diffing (as `table_replaces::resolve`
/// does for renames): adds the triggers and (after the swap) the old table to `desired` where
/// the stage has them, applies a swap (or its rollback) to `current`, so the differ sees the
/// tables as the swap leaves them, and returns the operations that make it, the copies and the
/// checks.
pub fn resolve(
    current: &mut Schema,
    desired: &mut Schema,
    dialect: &dyn Dialect,
    options: &crate::planner::PlanOptions,
) -> Result<Resolved> {
    let mut out = Resolved::default();
    let engine = dialect.name();
    let rebuilt: BTreeSet<String> = desired.table_rebuilds.iter().map(|r| r.table.clone()).collect();
    // Rebuilds no longer declared (finished): their records cleared with the old table. The
    // feature, gone from the schema files, from the copy triggers still there, or else (SQLite
    // has none) the one lifecycle feature this plan finishes.
    let finishing: Vec<&String> = options
        .recorded_stages
        .iter()
        .filter(|(f, s)| **s == Stage::Contract && !options.feature_stages.contains_key(*f))
        .map(|(f, _)| f)
        .collect();
    let feature_of = |table: &str| {
        current
            .table_copies
            .get(table)
            .and_then(|st| st.feature.clone())
            .or_else(|| {
                current
                    .syncs
                    .values()
                    .find_map(|sy| sy.copy.as_ref().filter(|l| l.table == table).map(|l| l.feature.clone()))
            })
            .or_else(|| (finishing.len() == 1).then(|| finishing[0].clone()))
    };
    let mut finished: BTreeSet<String> = current
        .table_copies
        .iter()
        .filter(|(t, state)| !rebuilt.contains(*t) && !state.is_empty())
        .map(|(t, _)| t.clone())
        .collect();
    finished.extend(
        current
            .tables
            .keys()
            .filter(|t| !rebuilt.contains(*t) && current.tables.contains_key(&old_name(t)))
            .cloned(),
    );
    for table in finished {
        out.tail.push(LogicalOp::ForgetCopy { feature: feature_of(&table), table });
    }
    // The shadows and old tables there are before the plan, for the trigger check below.
    let existing: Vec<(String, String, Vec<String>, Vec<String>)> = desired
        .table_rebuilds
        .iter()
        .map(|r| {
            let names =
                [r.shadow(), r.retired()].into_iter().filter(|n| current.tables.contains_key(n)).collect();
            let mut allowed = Vec::new();
            for sync in [forward_sync(r), reverse_sync(r)] {
                if engine == "mysql" {
                    allowed.extend(["_upd", "_del", "_ins"].map(|p| format!("{}{p}", sync.name)));
                } else {
                    allowed.push(sync.name);
                }
            }
            (r.table.clone(), r.feature.clone(), names, allowed)
        })
        .collect();
    for r in desired.table_rebuilds.clone() {
        let (t, s, o) = (r.table.clone(), r.shadow(), r.retired());
        let state = current.table_copies.get(&t).cloned().unwrap_or_default();
        let has = |schema: &Schema, n: &str| schema.tables.contains_key(n);
        let moving_into_migrate = options.feature_stages.get(&r.feature) == Some(&Stage::Migrate)
            && options.recorded_stages.get(&r.feature).is_some_and(|s| *s < Stage::Migrate);
        let moving_into_contract = options.feature_stages.get(&r.feature) == Some(&Stage::Contract)
            && options.recorded_stages.get(&r.feature).is_some_and(|s| *s < Stage::Contract);
        if r.old.primary_key.is_none() && r.stage < Stage::Contract {
            return Err(Error::Schema(format!(
                "table {t}: rebuild (feature {}): the table has no primary key (in `before`, or as declared); the \
                 copy walks rows and the triggers match them by it. Declare one first",
                r.feature
            )));
        }
        if !has(current, &t) && !has(current, &o) {
            // A new table (an empty database): created in the shape of the stage, with the
            // shadow and its triggers where the stage has them (the copy, of no rows, records
            // that it is done).
            if engine != "sqlite" && matches!(r.stage, Stage::Expand | Stage::Migrate) {
                let sync = forward_sync(&r);
                desired.syncs.insert(sync.name.clone(), sync);
                if !state.done {
                    out.tail
                        .push(LogicalOp::CopyRows { copy: table_copy(&r, dialect, current), resume: None });
                }
            }
            continue;
        }

        // The old table is ruin's only where this rebuild's triggers or records account for it: one
        // of that name made by someone else is refused, not swapped in. A shadow alone may be one
        // an apply stopped right after creating (before its triggers): it must be ruin's role's
        // (Postgres; MySQL triggers run as their definer, SQLite has no roles), and the copy's
        // check refuses triggers on it that ruin didn't make.
        let ours = !state.is_empty()
            || current.syncs.values().any(|sy| sy.copy.as_ref().is_some_and(|l| l.table == t));
        if !ours && has(current, &o) {
            return Err(Error::Schema(format!(
                "table {o} exists, but no rebuild of {t} made it (no copy triggers or records of one in {}): it is \
                 a name the rebuild (feature {}) reserves. Drop or rename it first",
                crate::state::META_TABLE,
                r.feature
            )));
        }
        if !ours && has(current, &s) {
            out.checks.push(LogicalOp::CheckRebuild {
                table: s.clone(),
                feature: r.feature.clone(),
                check: RebuildCheck::OwnedByUs,
            });
        }

        if engine == "sqlite" {
            sqlite_stage(current, desired, &r, &mut out)?;
            continue;
        }

        let diverged = |action: &str| {
            state.diverged.as_ref().map(|since| {
                Error::Schema(format!(
                    "feature {}: {action} is refused: {o} missed writes since {since} (a write the old shape of {t} \
                     could not take was skipped by the reverse trigger), so swapping back would lose them. Finish \
                     the feature instead",
                    r.feature
                ))
            })
        };
        let interrupted = state.swapping.clone();
        // An interrupted swap whose `RENAME` ran is finished in its own direction first.
        if let Some(rec) = &interrupted {
            let renamed_in = !rec.back && has(current, &o);
            let renamed_back = rec.back && has(current, &s) && !has(current, &o);
            let wants_in = r.stage == Stage::Contract;
            if (renamed_in && !wants_in) || (renamed_back && wants_in) {
                return Err(Error::Schema(format!(
                    "feature {}: an interrupted swap of {t} {} must finish first; set the feature to {} and apply, \
                     then move it again",
                    r.feature,
                    if rec.back { "back to the old table" } else { "to the new table" },
                    if rec.back { "migrate" } else { "contract" }
                )));
            }
        }

        match r.stage {
            Stage::Off | Stage::Expand | Stage::Migrate => {
                if has(current, &o) {
                    if let Some(e) = diverged("rolling back from contract") {
                        return Err(e);
                    }
                    let swap = swap_back(current, desired, &r, dialect, interrupted.is_some())?;
                    out.checks.extend(swap_back_checks(&swap));
                    // Nothing the swap back wouldn't move, and (where triggers kept it) the old
                    // table holds exactly the rows: a backstop for a missed write whose
                    // divergence record failed too.
                    out.checks.push(LogicalOp::CheckRebuild {
                        table: t.clone(),
                        feature: r.feature.clone(),
                        check: carried(current, desired, &t),
                    });
                    if engine != "sqlite" {
                        let mut back = table_copy(&r, dialect, current);
                        back.shadow = o.clone();
                        out.checks.push(LogicalOp::VerifyCopied { copy: back });
                    }
                    if engine == "postgres" {
                        let keys: Vec<(String, String)> = swap
                            .children
                            .iter()
                            .map(|c| (c.table.clone(), c.fk.display_name(&c.table)))
                            .collect();
                        if !keys.is_empty() {
                            out.tail
                                .push(LogicalOp::ValidateForeignKeys { feature: r.feature.clone(), keys });
                        }
                    }
                    apply_swap_back(current, desired, &r, dialect);
                    out.first.push(LogicalOp::SwapTables { swap: Box::new(swap) });
                } else if interrupted.as_ref().is_some_and(|rec| rec.back) {
                    // Swapped back already: what is left are the renames and clean-ups.
                    let swap = swap_back(current, desired, &r, dialect, true)?;
                    out.first.push(LogicalOp::SwapTables { swap: Box::new(swap) });
                    apply_swap_back(current, desired, &r, dialect);
                } else if interrupted.is_some() {
                    // A swap in stopped before its `RENAME`: either target of the foreign keys is
                    // right while the shadow is in step; the record goes.
                    out.tail.push(LogicalOp::ForgetSwap { table: t.clone(), feature: r.feature.clone() });
                }
                // Foreign keys an interrupted swap re-pointed at the shadow reference rows the
                // triggers keep there: as good as the table while it is in step.
                if r.stage != Stage::Off {
                    point_children_at(current, &s, &t);
                }
                if r.stage == Stage::Off {
                    if !state.is_empty() {
                        out.tail.push(LogicalOp::ForgetCopy {
                            table: t.clone(),
                            feature: Some(r.feature.clone()),
                        });
                    }
                    continue;
                }
                let sync = forward_sync(&r);
                desired.syncs.insert(sync.name.clone(), sync);
                let copy = table_copy(&r, dialect, current);
                if !has(current, &s) {
                    // A record left by an earlier copy (rolled back to off, its clean-up
                    // interrupted) goes before the shadow is made, so it can't be taken for this
                    // copy's.
                    if !state.is_empty() {
                        out.checks.push(LogicalOp::ForgetCopy {
                            table: t.clone(),
                            feature: Some(r.feature.clone()),
                        });
                    }
                    // The rebuild starts: nothing it would not carry, and existing rows satisfy the
                    // new keys, before anything is installed.
                    if engine == "postgres" && !r.unknown_key_types().is_empty() {
                        out.checks.push(LogicalOp::CheckRebuild {
                            table: t.clone(),
                            feature: r.feature.clone(),
                            check: RebuildCheck::OrderedKey { columns: r.unknown_key_types() },
                        });
                    }
                    out.checks.push(LogicalOp::CheckRebuild {
                        table: t.clone(),
                        feature: r.feature.clone(),
                        check: carried(current, desired, &t),
                    });
                    for (name, columns, nulls_distinct) in new_unique_keys(&r) {
                        out.checks.push(LogicalOp::CheckRebuild {
                            table: t.clone(),
                            feature: r.feature.clone(),
                            check: RebuildCheck::Unique { name, columns, nulls_distinct },
                        });
                    }
                    out.tail.push(LogicalOp::CopyRows { copy: copy.clone(), resume: None });
                } else if !state.done {
                    out.tail.push(LogicalOp::CopyRows { copy: copy.clone(), resume: state.after.clone() });
                }
                if moving_into_migrate {
                    out.tail.push(LogicalOp::CopyGaps { copy: copy.clone() });
                    out.tail.push(LogicalOp::VerifyCopied { copy });
                }
            }
            Stage::Contract => {
                if has(current, &o) {
                    // Swapped: the old table stays, kept current, until `feature finish`.
                    if interrupted.as_ref().is_some_and(|rec| !rec.back) {
                        let swap = swap_in(current, desired, &r, dialect, true)?;
                        out.first.push(LogicalOp::SwapTables { swap: Box::new(swap) });
                        apply_swap_in(current, desired, &r, dialect);
                    }
                    keep_old(current, desired, &r);
                    continue;
                }
                if !has(current, &s) {
                    return Err(Error::Schema(format!(
                        "feature {}: table {t} is to be rebuilt at contract, but the database has no shadow table \
                         {s} to swap in (the copy runs from expand); set the feature to expand first",
                        r.feature
                    )));
                }
                let copy = table_copy(&r, dialect, current);
                let swap = swap_in(current, desired, &r, dialect, false)?;
                if engine == "mysql" && !swap.retyped_children().is_empty() && options.defer_destructive {
                    // `--apply-non-destructive`: the swap rewrites child tables, so it waits.
                    out.deferred.push(crate::planner::Deferred::Swap {
                        table: t.clone(),
                        feature: r.feature.clone(),
                        children: swap.retyped_children(),
                    });
                    out.held_back.push(r.feature.clone());
                    // The database stays as it is: the shadow kept in step.
                    if let Some(have) = current.tables.get(&t).cloned() {
                        desired.tables.insert(t.clone(), have);
                    }
                    if let Some(have) = current.tables.get(&s).cloned() {
                        desired.tables.insert(s.clone(), have);
                    }
                    for child in &swap.children {
                        if let Some(want) = desired.tables.get_mut(&child.table) {
                            for (from, _) in &child.retype {
                                want.columns.insert(from.name.clone(), from.clone());
                            }
                        }
                    }
                    let sync = forward_sync(&r);
                    desired.syncs.insert(sync.name.clone(), sync);
                    if !state.done {
                        out.tail.push(LogicalOp::CopyRows { copy, resume: state.after.clone() });
                    }
                    continue;
                }
                if !state.done {
                    return Err(Error::Schema(format!(
                        "feature {}: the copy of {t} into {s} has not finished (an apply stopped while it ran); set \
                         the feature to migrate and apply, which resumes it, then contract",
                        r.feature
                    )));
                }
                // Nothing the swap would not carry, and the copy matches, checked outside the
                // swap's lock.
                out.checks.push(LogicalOp::CheckRebuild {
                    table: t.clone(),
                    feature: r.feature.clone(),
                    check: carried(current, desired, &t),
                });
                if moving_into_contract {
                    out.checks.push(LogicalOp::VerifyCopied { copy: copy.clone() });
                }
                if engine == "postgres" {
                    let keys: Vec<(String, String)> = swap
                        .children
                        .iter()
                        .map(|c| (c.table.clone(), c.fk.display_name(&c.table)))
                        .chain(swap.self_keys.iter().map(|fk| (t.clone(), fk.display_name(&t))))
                        .collect();
                    if !keys.is_empty() {
                        out.tail.push(LogicalOp::ValidateForeignKeys { feature: r.feature.clone(), keys });
                    }
                }
                apply_swap_in(current, desired, &r, dialect);
                out.first.push(LogicalOp::SwapTables { swap: Box::new(swap) });
                keep_old(current, desired, &r);
            }
        }
    }
    // Nothing on them but ruin's own triggers, wherever the plan copies into or swaps them.
    for (t, feature, names, allowed) in existing {
        let works = out.first.iter().chain(&out.tail).any(|op| match op {
            LogicalOp::CopyRows { copy, .. } | LogicalOp::CopyGaps { copy } => copy.table == t,
            LogicalOp::SwapTables { swap } => swap.table == t,
            _ => false,
        });
        if works {
            for name in names {
                out.checks.push(LogicalOp::CheckRebuild {
                    table: name,
                    feature: feature.clone(),
                    check: RebuildCheck::OnlyOurTriggers { allowed: allowed.clone() },
                });
            }
        }
    }
    Ok(out)
}

/// After the swap: the old table stays as it is until `feature finish`, with the reverse
/// triggers keeping it current.
fn keep_old(current: &Schema, desired: &mut Schema, r: &TableRebuild) {
    if let Some(old) = current.tables.get(&r.retired()) {
        desired.tables.insert(old.name.clone(), old.clone());
    }
    let sync = reverse_sync(r);
    desired.syncs.insert(sync.name.clone(), sync);
}

fn table_copy(r: &TableRebuild, dialect: &dyn Dialect, current: &Schema) -> TableCopy {
    let key = crate::steps::walk_key(dialect, current.tables.get(&r.table), Some(&r.old), &[]);
    TableCopy {
        feature: r.feature.clone(),
        table: r.table.clone(),
        shadow: r.shadow(),
        key: if key.is_empty() { crate::steps::key_columns(&r.old, &r.old_key()) } else { key },
        columns: r.copied_columns(),
        compared: r.new.columns.keys().cloned().collect(),
        foreign_types: r
            .new
            .columns
            .values()
            .filter(|c| !pg_ordered(&c.ty) || r.old.columns.get(&c.name).is_some_and(|o| !pg_ordered(&o.ty)))
            .map(|c| c.name.clone())
            .collect(),
        batch_size: r.batch_size.unwrap_or(crate::lifecycle::DEFAULT_BATCH_SIZE),
    }
}

/// Foreign keys referencing the rebuilt table that an interrupted swap dropped and had not added
/// back yet: the swap adds them (in the model), and on MySQL the index made for one, left behind
/// by the drop, backs it again (introspection reads such an index as the key's, not declared).
fn restore_children(current: &mut Schema, desired: &Schema, r: &TableRebuild, engine: &str) {
    let skip = [r.table.clone(), r.shadow(), r.retired()];
    for want in desired.tables.values().filter(|t| !skip.contains(&t.name)) {
        let Some(have) = current.tables.get_mut(&want.name) else { continue };
        for fk in want.foreign_keys.iter().filter(|fk| fk.ref_table == r.table) {
            let name = fk.display_name(&want.name);
            if have.foreign_keys.iter().any(|f| f.display_name(&have.name) == name) {
                continue;
            }
            let mut fk = fk.clone();
            fk.name = Some(name.clone());
            if engine == "mysql" {
                have.indexes.retain(|n, i| !(*n == name && i.columns() == fk.columns));
            }
            have.foreign_keys.push(fk);
        }
    }
}

/// Points foreign keys referencing `from` at `to` instead (in the model).
fn point_children_at(schema: &mut Schema, from: &str, to: &str) {
    for fk in schema.tables.values_mut().filter(|t| t.name != from).flat_map(|t| t.foreign_keys.iter_mut()) {
        if fk.ref_table == from {
            fk.ref_table = to.to_string();
        }
    }
}

/// `table` with each index (Postgres) or foreign key (MySQL) renamed by `rename`, where that
/// gives a different name.
fn rename_shared(
    table: &mut Table,
    engine: &str,
    rename: impl Fn(&str) -> Option<String>,
) -> Vec<NameChange> {
    let mut changes = Vec::new();
    if engine == "postgres" {
        let indexes = std::mem::take(&mut table.indexes);
        for (name, mut i) in indexes {
            if let Some(to) = rename(&name) {
                changes.push(NameChange {
                    table: table.name.clone(),
                    from: name.clone(),
                    to: to.clone(),
                    fk: None,
                    primary_key: false,
                });
                i.name = to.clone();
                table.indexes.insert(to, i);
            } else {
                table.indexes.insert(name, i);
            }
        }
        let uniques = std::mem::take(&mut table.uniques);
        for (name, mut u) in uniques {
            if let Some(to) = rename(&name) {
                changes.push(NameChange {
                    table: table.name.clone(),
                    from: name.clone(),
                    to: to.clone(),
                    fk: None,
                    primary_key: false,
                });
                u.name = to.clone();
                table.uniques.insert(to, u);
            } else {
                table.uniques.insert(name, u);
            }
        }
    }
    if engine == "mysql" {
        let tname = table.name.clone();
        for fk in &mut table.foreign_keys {
            let name = fk.display_name(&tname);
            if let Some(to) = rename(&name) {
                let mut renamed = fk.clone();
                renamed.name = Some(to.clone());
                changes.push(NameChange {
                    table: tname.clone(),
                    from: name,
                    to: to.clone(),
                    fk: Some(renamed),
                    primary_key: false,
                });
                fk.name = Some(to);
            }
        }
    }
    changes
}

/// The views reading `table`, transitively, innermost first, with whether each must be dropped
/// and created (its output changes type) or can be replaced in place (Postgres).
fn dependent_views(before: &Schema, after: &Schema, table: &str, dialect: &dyn Dialect) -> Vec<SwapView> {
    let mut out: Vec<SwapView> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut reads: BTreeSet<String> = [table.to_string()].into();
    loop {
        let next: Vec<&crate::schema::View> = before
            .views
            .values()
            .filter(|v| v.compat.is_none() && !seen.contains(&v.name))
            .filter(|v| v.depends_on.iter().any(|d| reads.contains(d)))
            .collect();
        if next.is_empty() {
            break;
        }
        // Innermost first: those reading nothing still to come.
        let pending: BTreeSet<String> = next.iter().map(|v| v.name.clone()).collect();
        let ready: Vec<&crate::schema::View> = next
            .iter()
            .copied()
            .filter(|v| !v.depends_on.iter().any(|d| pending.contains(d) && *d != v.name))
            .collect();
        let batch = if ready.is_empty() { next } else { ready };
        for v in batch {
            let direct = v.depends_on.iter().any(|d| d == table);
            let inner_recreated = out.iter().any(|w| w.recreate && v.depends_on.contains(&w.name));
            let keeps = direct
                && crate::views::keeps_output_columns(
                    &v.sql,
                    before,
                    &v.sql,
                    after,
                    |a, b| dialect.types_equivalent(a, b),
                    |s| dialect.parse_native_type(s),
                );
            out.push(SwapView {
                name: v.name.clone(),
                sql: v.sql.clone(),
                recreate: inner_recreated || (direct && !keeps),
                direct,
            });
            seen.insert(v.name.clone());
            reads.insert(v.name.clone());
        }
    }
    // Views only reading views replaced in place need nothing: they read those by identity.
    out.retain(|v| v.direct || v.recreate);
    out
}

/// The foreign keys from other tables referencing the table being swapped (named `from` in
/// `current`, `table` in `desired`), each with where it stands and, on MySQL, the column type
/// change it needs.
fn child_keys(
    current: &Schema,
    desired: &Schema,
    r: &TableRebuild,
    moving_out: &str,
    moving_in: &str,
    engine: &str,
    back: bool,
) -> Result<Vec<ChildKey>> {
    let mut out = Vec::new();
    let skip = [r.table.as_str(), moving_in, moving_out, &r.shadow(), &r.retired()];
    for child in desired.tables.values().filter(|t| !skip.contains(&t.name.as_str())) {
        let have = current.tables.get(&child.name);
        for fk in child.foreign_keys.iter().filter(|fk| fk.ref_table == r.table) {
            let name = fk.display_name(&child.name);
            let found =
                have.and_then(|h| h.foreign_keys.iter().find(|f| f.display_name(&child.name) == name));
            let state = match found.map(|f| f.ref_table.as_str()) {
                Some(t) if t == moving_in => ChildState::In,
                Some(_) => ChildState::Out,
                None => ChildState::Missing,
            };
            let mut retype = Vec::new();
            if engine == "mysql" {
                let target = if back { &r.old } else { &r.new };
                for (c, rc) in fk.columns.iter().zip(&fk.ref_columns) {
                    let Some(want_ty) = target.columns.get(rc).map(|col| col.ty.clone()) else { continue };
                    let Some(col) = have.and_then(|h| h.columns.get(c)) else { continue };
                    let declared = child.columns.get(c);
                    if !back && declared.is_some_and(|d| d.ty != want_ty) {
                        return Err(Error::Schema(format!(
                            "table {}: column {c} references {}.{rc}, which the rebuild (feature {}) makes {want_ty}, \
                             but is declared {}; MySQL refuses a foreign key between differing types, so the swap \
                             widens it: declare it {want_ty} too",
                            child.name,
                            r.table,
                            r.feature,
                            declared.map(|d| d.ty.to_string()).unwrap_or_default()
                        )));
                    }
                    if col.ty != want_ty {
                        let mut to = col.clone();
                        to.ty = want_ty;
                        retype.push((col.clone(), to));
                    }
                }
            }
            let mut fk = fk.clone();
            fk.name = Some(name);
            out.push(ChildKey { table: child.name.clone(), fk, state, retype });
        }
    }
    Ok(out)
}

/// The swap at contract (see [`Swap`]): the shadow in, the table out under [`old_name`].
/// `renamed`: an interrupted MySQL swap whose `RENAME` ran (the table is the new shape, the old
/// one under its name).
fn swap_in(
    current: &Schema,
    desired: &Schema,
    r: &TableRebuild,
    dialect: &dyn Dialect,
    renamed: bool,
) -> Result<Swap> {
    let engine = dialect.name();
    let (t, s, o) = (r.table.clone(), r.shadow(), r.retired());
    // As the tables are before the swap: under their names then.
    let (outgoing, incoming) = if renamed {
        (current.tables.get(&o).cloned(), current.tables.get(&t).cloned())
    } else {
        (current.tables.get(&t).cloned(), current.tables.get(&s).cloned())
    };
    let (Some(mut outgoing), Some(mut incoming)) = (outgoing, incoming) else {
        return Err(Error::Schema(format!("internal: rebuild of {t}: tables missing for the swap")));
    };
    outgoing.name = o.clone();
    incoming.name = t.clone();
    // The old table frees its shared names; the new one takes them from their temporary form.
    let out_names: Vec<NameChange> = rename_shared(&mut outgoing, engine, |n| {
        (!n.starts_with("_ruin_old_") && !n.starts_with("_ruin_key_")).then(|| retired_name(n))
    });
    let declared: BTreeSet<String> = match engine {
        "postgres" => r.new.indexes.keys().chain(r.new.uniques.keys()).cloned().collect(),
        _ => r.new.foreign_keys.iter().map(|fk| fk.display_name(&t)).collect(),
    };
    let in_names: Vec<NameChange> =
        rename_shared(&mut incoming, engine, |n| declared.iter().find(|d| copy_name(d) == n).cloned());
    let self_keys: Vec<ForeignKey> = r
        .new
        .foreign_keys
        .iter()
        .filter(|fk| fk.ref_table == t)
        .filter(|fk| {
            // Already there (an interrupted swap added it).
            !(renamed && incoming.foreign_keys.iter().any(|f| f.same(fk)))
        })
        .map(|fk| {
            let mut fk = fk.clone();
            fk.name = Some(fk.display_name(&t));
            fk
        })
        .collect();
    let children = child_keys(current, desired, r, &t, &s, engine, false)?;
    let mut after = current.clone();
    apply_swap_in(&mut after, &mut desired.clone(), r, dialect);
    let views = if engine == "postgres" { dependent_views(current, &after, &t, dialect) } else { Vec::new() };
    let drop_syncs: Vec<SyncTrigger> = current
        .syncs
        .values()
        .filter(|sy| is_copy_sync_of(sy, &t) && !is_reverse_name(&sy.name, &t))
        .cloned()
        .map(|mut sy| {
            if renamed {
                sy.table = o.clone();
            }
            sy
        })
        .collect();
    let mut reverse = reverse_sync(r);
    reverse.table = if engine == "mysql" && !renamed { s.clone() } else { t.clone() };
    let create_syncs =
        if renamed && current.syncs.contains_key(&reverse.name) { Vec::new() } else { vec![reverse] };
    Ok(Swap {
        feature: r.feature.clone(),
        table: t.clone(),
        shadow: s,
        old: o,
        back: false,
        renamed,
        out_names: if renamed { pending_renames(current, &out_names) } else { out_names },
        in_names: if renamed { pending_renames(current, &in_names) } else { in_names },
        drop_syncs,
        create_syncs,
        children: if renamed { Vec::new() } else { children },
        self_keys,
        drop_self_keys: Vec::new(),
        drop_indexes: Vec::new(),
        identities: r.new.columns.values().filter(|c| c.identity).map(|c| c.name.clone()).collect(),
        views,
        retyped: r.type_changes().into_iter().map(|(c, _, _)| c).collect(),
        incoming: None,
        outgoing_indexes: Vec::new(),
        loses_writes: false,
    })
}

/// The renames an interrupted swap still has to make: those whose old name the table still has.
fn pending_renames(current: &Schema, changes: &[NameChange]) -> Vec<NameChange> {
    changes
        .iter()
        .filter(|c| {
            current.tables.get(&c.table).is_some_and(|t| {
                t.foreign_keys.iter().any(|fk| fk.display_name(&t.name) == c.from)
                    || t.indexes.contains_key(&c.from)
                    || t.uniques.contains_key(&c.from)
            })
        })
        .cloned()
        .collect()
}

/// `current` as the swap at contract leaves it.
fn apply_swap_in(current: &mut Schema, desired: &mut Schema, r: &TableRebuild, dialect: &dyn Dialect) {
    let engine = dialect.name();
    let (t, s, o) = (r.table.clone(), r.shadow(), r.retired());
    let renamed = current.tables.contains_key(&o);
    let (outgoing, incoming) = if renamed {
        (current.tables.remove(&o), current.tables.remove(&t))
    } else {
        (current.tables.remove(&t), current.tables.remove(&s))
    };
    let (Some(mut outgoing), Some(mut incoming)) = (outgoing, incoming) else { return };
    outgoing.name = o.clone();
    incoming.name = t.clone();
    rename_shared(&mut outgoing, engine, |n| {
        (!n.starts_with("_ruin_old_") && !n.starts_with("_ruin_key_")).then(|| retired_name(n))
    });
    for fk in outgoing.foreign_keys.iter_mut().filter(|fk| fk.ref_table == t) {
        fk.ref_table = o.clone();
    }
    let declared: BTreeSet<String> = match engine {
        "postgres" => r.new.indexes.keys().chain(r.new.uniques.keys()).cloned().collect(),
        _ => r.new.foreign_keys.iter().map(|fk| fk.display_name(&t)).collect(),
    };
    rename_shared(&mut incoming, engine, |n| declared.iter().find(|d| copy_name(d) == n).cloned());
    for fk in r.new.foreign_keys.iter().filter(|fk| fk.ref_table == t) {
        if !incoming.foreign_keys.iter().any(|f| f.same(fk)) {
            let mut fk = fk.clone();
            fk.name = Some(fk.display_name(&t));
            incoming.foreign_keys.push(fk);
        }
    }
    // MySQL's enum checks keep the names they were made under (database-wide names): the new
    // table's are the shadow's.
    align_enum_checks(&incoming, desired.tables.get_mut(&t));
    current.tables.insert(o.clone(), outgoing);
    current.tables.insert(t.clone(), incoming);
    point_children_at(current, &s, &t);
    restore_children(current, desired, r, engine);
    // Privileges belong to the table where they follow objects (Postgres): the swap copies the
    // table's onto the new one (replacing what it had), and the old one is left to ruin's role
    // (its reverse trigger runs as ruin's role).
    if dialect.capabilities().grants_follow_objects {
        current.grants.retain(|g| g.object != s && g.object != o);
    }
    // Child columns the swap widens (MySQL).
    if engine == "mysql" {
        let widened: BTreeMap<String, crate::types::LogicalType> =
            r.type_changes().into_iter().map(|(c, _, new)| (c, new)).collect();
        for child in current.tables.values_mut().filter(|c| c.name != t && c.name != o) {
            let retype: Vec<(String, crate::types::LogicalType)> = child
                .foreign_keys
                .iter()
                .filter(|fk| fk.ref_table == t)
                .flat_map(|fk| fk.columns.iter().zip(&fk.ref_columns))
                .filter_map(|(c, rc)| widened.get(rc).map(|ty| (c.clone(), ty.clone())))
                .collect();
            for (column, ty) in retype {
                if let Some(col) = child.columns.get_mut(&column) {
                    col.ty = ty;
                }
            }
        }
    }
    current.syncs.retain(|_, sy| !(is_copy_sync_of(sy, &t) && !is_reverse_name(&sy.name, &t)));
    let reverse = reverse_sync(r);
    current.syncs.insert(reverse.name.clone(), reverse);
}

/// The swap back (a rollback from contract): the old table in, the new one out under
/// [`shadow_name`], with the forward triggers again. `interrupted`: a MySQL swap back whose
/// apply stopped (its `RENAME` may have run).
fn swap_back(
    current: &Schema,
    desired: &Schema,
    r: &TableRebuild,
    dialect: &dyn Dialect,
    interrupted: bool,
) -> Result<Swap> {
    let engine = dialect.name();
    let (t, s, o) = (r.table.clone(), r.shadow(), r.retired());
    let renamed = interrupted && current.tables.contains_key(&s) && !current.tables.contains_key(&o);
    let (outgoing, incoming) = if renamed {
        (current.tables.get(&s).cloned(), current.tables.get(&t).cloned())
    } else {
        (current.tables.get(&t).cloned(), current.tables.get(&o).cloned())
    };
    let (Some(mut outgoing), Some(mut incoming)) = (outgoing, incoming) else {
        return Err(Error::Schema(format!("internal: rebuild of {t}: tables missing for the swap back")));
    };
    outgoing.name = s.clone();
    incoming.name = t.clone();
    // The shadow has no keys to itself: the new table's go.
    let drop_self_keys: Vec<ForeignKey> =
        outgoing.foreign_keys.iter().filter(|fk| fk.ref_table == t || fk.ref_table == s).cloned().collect();
    outgoing.foreign_keys.retain(|fk| fk.ref_table != t && fk.ref_table != s);
    let out_names = rename_shared(&mut outgoing, engine, |n| {
        (!n.starts_with("_ruin_copy_") && !n.starts_with("_ruin_key_")).then(|| copy_name(n))
    });
    let in_names = rename_shared(&mut incoming, engine, |n| {
        n.strip_prefix("_ruin_old_").map(str::to_string).filter(|d| retired_name(d) == n)
    });
    let children = child_keys(current, desired, r, &t, &o, engine, true)?;
    let drop_syncs: Vec<SyncTrigger> = current
        .syncs
        .values()
        .filter(|sy| is_reverse_name(&sy.name, &t))
        .cloned()
        .map(|mut sy| {
            if renamed {
                sy.table = s.clone();
            }
            sy
        })
        .collect();
    let mut forward = forward_sync(r);
    forward.table = if engine == "mysql" && !renamed { o.clone() } else { t.clone() };
    let create_syncs =
        if renamed && current.syncs.contains_key(&forward.name) { Vec::new() } else { vec![forward] };
    let mut after = current.clone();
    apply_swap_back(&mut after, desired, r, dialect);
    let views = if engine == "postgres" { dependent_views(current, &after, &t, dialect) } else { Vec::new() };
    Ok(Swap {
        feature: r.feature.clone(),
        table: t.clone(),
        shadow: s,
        old: o,
        back: true,
        renamed,
        out_names: if renamed { pending_renames(current, &out_names) } else { out_names },
        in_names: if renamed { pending_renames(current, &in_names) } else { in_names },
        drop_syncs,
        create_syncs,
        children: if renamed { Vec::new() } else { children },
        self_keys: Vec::new(),
        drop_indexes: if renamed || engine != "mysql" {
            Vec::new()
        } else {
            drop_self_keys
                .iter()
                .map(|fk| fk.display_name(&t))
                .filter(|n| !r.new.indexes.contains_key(n))
                .collect()
        },
        drop_self_keys: if renamed { Vec::new() } else { drop_self_keys },
        identities: r.old.columns.values().filter(|c| c.identity).map(|c| c.name.clone()).collect(),
        views,
        retyped: r.type_changes().into_iter().map(|(c, _, _)| c).collect(),
        incoming: None,
        outgoing_indexes: Vec::new(),
        loses_writes: false,
    })
}

/// Checks a swap back needs first: a child column the swap widened must fit the old type again
/// (MySQL).
fn swap_back_checks(swap: &Swap) -> Vec<LogicalOp> {
    swap.children
        .iter()
        .flat_map(|c| {
            c.retype.iter().map(move |(from, to)| LogicalOp::CheckRebuild {
                table: swap.table.clone(),
                feature: swap.feature.clone(),
                check: RebuildCheck::Fits { table: c.table.clone(), column: from.clone(), to: to.ty.clone() },
            })
        })
        .collect()
}

/// `current` as the swap back leaves it.
fn apply_swap_back(current: &mut Schema, desired: &Schema, r: &TableRebuild, dialect: &dyn Dialect) {
    let engine = dialect.name();
    let (t, s, o) = (r.table.clone(), r.shadow(), r.retired());
    let renamed = current.tables.contains_key(&s) && !current.tables.contains_key(&o);
    let (outgoing, incoming) = if renamed {
        (current.tables.remove(&s), current.tables.remove(&t))
    } else {
        (current.tables.remove(&t), current.tables.remove(&o))
    };
    let (Some(mut outgoing), Some(mut incoming)) = (outgoing, incoming) else { return };
    outgoing.name = s.clone();
    incoming.name = t.clone();
    outgoing.foreign_keys.retain(|fk| fk.ref_table != t && fk.ref_table != s);
    rename_shared(&mut outgoing, engine, |n| {
        (!n.starts_with("_ruin_copy_") && !n.starts_with("_ruin_key_")).then(|| copy_name(n))
    });
    rename_shared(&mut incoming, engine, |n| {
        n.strip_prefix("_ruin_old_").map(str::to_string).filter(|d| retired_name(d) == n)
    });
    for fk in incoming.foreign_keys.iter_mut().filter(|fk| fk.ref_table == o) {
        fk.ref_table = t.clone();
    }
    current.tables.insert(s.clone(), outgoing);
    current.tables.insert(t.clone(), incoming);
    point_children_at(current, &o, &t);
    restore_children(current, desired, r, engine);
    // Where privileges follow objects (Postgres), the swap copies the new table's onto the old
    // one coming back, and the new one, the shadow again, is left to ruin's role.
    if dialect.capabilities().grants_follow_objects {
        current.grants.retain(|g| g.object != s && g.object != o);
    }
    if engine == "mysql" {
        let narrowed: BTreeMap<String, crate::types::LogicalType> =
            r.type_changes().into_iter().map(|(c, old, _)| (c, old)).collect();
        for child in current.tables.values_mut().filter(|c| c.name != t && c.name != s) {
            let retype: Vec<(String, crate::types::LogicalType)> = child
                .foreign_keys
                .iter()
                .filter(|fk| fk.ref_table == t)
                .flat_map(|fk| fk.columns.iter().zip(&fk.ref_columns))
                .filter_map(|(c, rc)| narrowed.get(rc).map(|ty| (c.clone(), ty.clone())))
                .collect();
            for (column, ty) in retype {
                if let Some(col) = child.columns.get_mut(&column) {
                    col.ty = ty;
                }
            }
        }
    }
    current.syncs.retain(|_, sy| !is_reverse_name(&sy.name, &t));
    let forward = forward_sync(r);
    current.syncs.insert(forward.name.clone(), forward);
}

/// Gives `want`'s generated enum checks the names `have` has for the same column and values
/// (the shadow's, on MySQL, which can't rename a check).
fn align_enum_checks(have: &Table, want: Option<&mut Table>) {
    let Some(want) = want else { return };
    let renames: Vec<(String, crate::schema::Check)> = want
        .checks
        .values()
        .filter_map(|w| {
            let col = crate::views::referenced_columns(&w.expr).into_iter().next()?;
            if !crate::planner::is_enum_check(&want.name, w, &col) {
                return None;
            }
            // The shadow's check, by the name it was made under: after a swap stopped past its
            // `RENAME` the table has the shadow's check under its own name, the source recorded
            // for it under the shadow's (so it reads as the server renders it).
            let made = crate::planner::enum_check_name(&shadow_name(&want.name), &col);
            let h = have.checks.values().find(|h| {
                h.name != w.name
                    && ((h.expr == w.expr && crate::planner::is_enum_check(&have.name, h, &col))
                        || h.name == made)
            })?;
            Some((w.name.clone(), crate::schema::Check { expr: w.expr.clone(), ..h.clone() }))
        })
        .collect();
    for (old, check) in renames {
        want.checks.remove(&old);
        want.checks.insert(check.name.clone(), check);
    }
}

/// SQLite: nothing until contract, which rebuilds the table in the plan's transaction keeping
/// the old one; a rollback restores it (losing the writes since).
fn sqlite_stage(
    current: &mut Schema,
    desired: &mut Schema,
    r: &TableRebuild,
    out: &mut Resolved,
) -> Result<()> {
    let (t, o) = (r.table.clone(), r.retired());
    let has_old = current.tables.contains_key(&o);
    if r.stage < Stage::Contract {
        if has_old {
            let Some(old) = current.tables.remove(&o) else { return Ok(()) };
            let mut restored = old.clone();
            restored.name = t.clone();
            out.first.push(LogicalOp::SwapTables {
                swap: Box::new(Swap {
                    feature: r.feature.clone(),
                    table: t.clone(),
                    shadow: r.shadow(),
                    old: o.clone(),
                    back: true,
                    renamed: false,
                    out_names: Vec::new(),
                    in_names: Vec::new(),
                    drop_syncs: Vec::new(),
                    create_syncs: Vec::new(),
                    children: Vec::new(),
                    self_keys: Vec::new(),
                    drop_self_keys: Vec::new(),
                    drop_indexes: Vec::new(),
                    identities: Vec::new(),
                    views: Vec::new(),
                    retyped: r.type_changes().into_iter().map(|(c, _, _)| c).collect(),
                    incoming: Some(restored.clone()),
                    outgoing_indexes: Vec::new(),
                    loses_writes: true,
                }),
            });
            current.tables.insert(t.clone(), restored);
        }
        if current.table_copies.get(&t).is_some_and(|s| !s.is_empty()) {
            out.tail.push(LogicalOp::ForgetCopy { table: t.clone(), feature: Some(r.feature.clone()) });
        }
        return Ok(());
    }
    if has_old {
        keep_old_sqlite(current, desired, r);
        return Ok(());
    }
    let (Some(have), Some(want)) = (current.tables.get(&t).cloned(), desired.tables.get(&t).cloned()) else {
        return Ok(());
    };
    let mut old = have.clone();
    old.name = o.clone();
    let outgoing_indexes: Vec<String> = old.indexes.keys().cloned().collect();
    old.indexes.clear();
    // Renamed with `legacy_alter_table` on: a key to itself still names the table.
    out.first.push(LogicalOp::SwapTables {
        swap: Box::new(Swap {
            feature: r.feature.clone(),
            table: t.clone(),
            shadow: r.shadow(),
            old: o.clone(),
            back: false,
            renamed: false,
            out_names: Vec::new(),
            in_names: Vec::new(),
            drop_syncs: Vec::new(),
            create_syncs: Vec::new(),
            children: Vec::new(),
            self_keys: Vec::new(),
            drop_self_keys: Vec::new(),
            drop_indexes: Vec::new(),
            identities: Vec::new(),
            views: Vec::new(),
            retyped: r.type_changes().into_iter().map(|(c, _, _)| c).collect(),
            incoming: Some(want.clone()),
            outgoing_indexes,
            loses_writes: false,
        }),
    });
    out.checks.push(LogicalOp::CheckRebuild {
        table: t.clone(),
        feature: r.feature.clone(),
        check: carried(current, desired, &t),
    });
    for (name, columns, nulls_distinct) in new_unique_keys(r) {
        out.checks.push(LogicalOp::CheckRebuild {
            table: t.clone(),
            feature: r.feature.clone(),
            check: RebuildCheck::Unique { name, columns, nulls_distinct },
        });
    }
    current.tables.insert(t.clone(), want);
    current.tables.insert(o.clone(), old);
    keep_old_sqlite(current, desired, r);
    Ok(())
}

fn keep_old_sqlite(current: &Schema, desired: &mut Schema, r: &TableRebuild) {
    if let Some(old) = current.tables.get(&r.retired()) {
        desired.tables.insert(old.name.clone(), old.clone());
    }
}

/// The names a plan takes away for the rebuilds it moves (the shadow at the swap, the old
/// table at a swap back or after `feature finish`), with the feature: views still reading one
/// would break (see `table_replaces::refuse_stranded_views`).
pub fn names_taken_away(op: &LogicalOp) -> Option<(String, String)> {
    match op {
        LogicalOp::SwapTables { swap } if swap.back => Some((swap.old.clone(), swap.feature.clone())),
        LogicalOp::SwapTables { swap } => Some((swap.shadow.clone(), swap.feature.clone())),
        LogicalOp::DropTable { table } if is_reserved_table(&table.name) => {
            Some((table.name.clone(), "rebuild".to_string()))
        }
        _ => None,
    }
}

/// `bytes` as people read it: `2.1 GB`, `800 MB`, `12 kB`.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "kB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1000.0 && unit + 1 < UNITS.len() {
        size /= 1000.0;
        unit += 1;
    }
    match unit {
        0 => format!("{bytes} bytes"),
        _ if size < 10.0 => format!("{size:.1} {}", UNITS[unit]),
        _ => format!("{size:.0} {}", UNITS[unit]),
    }
}

/// Plan notes for a swap: what the app sees change, and the old table kept (`sizes`: the
/// tables' sizes on disk, where known).
pub fn swap_hazards(
    swap: &Swap,
    dialect: &str,
    sizes: &BTreeMap<String, u64>,
) -> Vec<crate::logical::Hazard> {
    use crate::logical::Hazard;
    let mut out = Vec::new();
    if swap.loses_writes {
        out.push(Hazard::DataLoss(format!(
            "the writes to {} since contract are lost: SQLite keeps {} without triggers, so it is restored as it \
             was at contract",
            swap.table, swap.old
        )));
    }
    let retyped: Vec<String> = swap
        .children
        .iter()
        .flat_map(|c| {
            let size = sizes.get(&c.table).map(|s| format!(" (~ {})", human_size(*s))).unwrap_or_default();
            c.retype.iter().map(move |(from, _)| format!("{}.{}{size}", c.table, from.name))
        })
        .collect();
    if !retyped.is_empty() {
        out.push(Hazard::RewritesTables(format!(
            "{} the type of {} with the key it references (MySQL refuses a foreign key between differing types): \
             MySQL copies each of those tables, blocking writes to it meanwhile, and its foreign key is unchecked \
             until added back",
            if swap.back { "narrows" } else { "widens" },
            retyped.join(", ")
        )));
    }
    if !swap.retyped.is_empty() && dialect == "postgres" {
        out.push(Hazard::Note(format!(
            "{} change type: server-side prepared statements returning {} fail once per connection after the swap \
             (\"cached plan must not change result type\")",
            swap.retyped.iter().map(|c| format!("{}.{c}", swap.table)).collect::<Vec<_>>().join(", "),
            if swap.retyped.len() == 1 { "it" } else { "them" }
        )));
    }
    if !swap.back && !swap.renamed {
        out.push(Hazard::Note(match dialect {
            "sqlite" => format!(
                "{} as it was is kept as {} until `feature finish`, without triggers: rolling back restores it as \
                 it is now, losing the writes since",
                swap.table, swap.old
            ),
            _ => format!(
                "{} as it was is kept as {}{}, kept current by reverse triggers, until `feature finish` (the \
                 rollback path)",
                swap.table,
                swap.old,
                sizes.get(&swap.table).map(|s| format!(" (~ {})", human_size(*s))).unwrap_or_default()
            ),
        }));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_names() {
        assert_eq!(shadow_name("users"), "_ruin_copy_users");
        assert_eq!(old_name("users"), "_ruin_old_users");
        assert!(is_reserved_table("_ruin_old_users"));
        assert_eq!(old_name(&"x".repeat(80)).len(), 63);
        assert_eq!(reserved("_ruin_old_", &"x".repeat(53)), format!("_ruin_old_{}", "x".repeat(53)));
        assert_ne!(copy_name(&format!("{}a", "x".repeat(60))), copy_name(&format!("{}b", "x".repeat(60))));
    }

    #[test]
    fn copy_sync_names_do_not_depend_on_the_table_they_are_on() {
        let link = CopyLink {
            feature: "f".into(),
            table: "users".into(),
            to: "_ruin_copy_users".into(),
            key: vec!["id".into()],
            columns: vec!["id".into(), "email".into()],
            reverse: false,
        };
        let a = copy_sync("users", link.clone());
        let b = copy_sync("_ruin_old_users", link);
        assert_eq!(a.name, b.name);
        assert!(a.name.starts_with("_ruin_sync_users_copy_"), "{}", a.name);
        assert!(is_copy_sync_of(&SyncTrigger::named(a.name.clone(), "users"), "users"));
    }
}
