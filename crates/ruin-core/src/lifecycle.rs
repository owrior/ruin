//! Expand / migrate / contract.
//!
//! A *lifecycle* feature moves each environment through stages. Schema elements bind to stages
//! with `from` (present from a stage on) and `until` (present until a stage is reached), so the
//! schema files describe the final shape while each environment gets the shape for its stage.
//! The front end resolves presence and relaxation; this module holds the shared vocabulary, the
//! stage-transition rules, and which backfills a transition triggers.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::logical::LogicalOp;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Off,
    /// New structures exist alongside old ones; `NOT NULL` is relaxed on both.
    Expand,
    /// As expand, and backfills have run.
    Migrate,
    /// Old structures are gone; new ones are tightened.
    Contract,
}

impl Stage {
    pub const ALL: [Stage; 4] = [Stage::Off, Stage::Expand, Stage::Migrate, Stage::Contract];

    pub fn as_str(self) -> &'static str {
        match self {
            Stage::Off => "off",
            Stage::Expand => "expand",
            Stage::Migrate => "migrate",
            Stage::Contract => "contract",
        }
    }

    pub fn next(self) -> Option<Stage> {
        match self {
            Stage::Off => Some(Stage::Expand),
            Stage::Expand => Some(Stage::Migrate),
            Stage::Migrate => Some(Stage::Contract),
            Stage::Contract => None,
        }
    }

    /// What to do after moving from `from` to this stage, for plan output. `env_flag` is the
    /// ` -e <env>` to put in the suggested commands (empty for the default environment).
    pub fn guidance_after(self, from: Stage, feature: &str, env_flag: &str) -> String {
        if self < from {
            format!(
                "rolled back from {from}: the new structures are removed and the old ones are back in \
                 shape; `ruin feature set {feature} expand{env_flag}` starts again"
            )
        } else {
            self.guidance(feature, env_flag)
        }
    }

    /// What to do after reaching this stage, for plan output (see [`Stage::guidance_after`]).
    pub fn guidance(self, feature: &str, env_flag: &str) -> String {
        match self {
            Stage::Off => format!("`ruin feature advance {feature}{env_flag}` starts it (expand)"),
            Stage::Expand => format!(
                "roll out the app version that uses the new structures; once no old app instances remain, \
                 `ruin feature advance {feature}{env_flag}` (migrate: without sync, a catch-up backfill for rows \
                 old app instances wrote since)"
            ),
            Stage::Migrate => format!(
                "once the old app version need not come back, `ruin feature advance {feature}{env_flag} \
                 --allow-destructive={feature}` (contract: removes the old structures)"
            ),
            Stage::Contract => {
                format!(
                    "done here; once every environment is at contract, run `ruin feature finish {feature}`"
                )
            }
        }
    }

    /// Which app versions may run against a database at this stage: the one definition the
    /// docs, the transition rules and `feature advance --plan-only` share. "Old" is the version
    /// from before the feature, "new" the one written for its final shape.
    pub fn app_versions(self) -> &'static str {
        match self {
            Stage::Off => "only the old app version",
            Stage::Expand => {
                "the old and the new app version side by side (the new one rolls out during expand)"
            }
            Stage::Migrate => {
                "only the new app version (every old instance is gone; it may come back only through a \
                 rollback the feature's sync allows)"
            }
            Stage::Contract => "only the new app version, which no longer touches the old structures",
        }
    }
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Stage {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        Stage::ALL
            .into_iter()
            .find(|stage| stage.as_str().eq_ignore_ascii_case(s))
            .ok_or_else(|| format!("unknown stage `{s}` (off, expand, migrate, contract)"))
    }
}

/// Stage per lifecycle feature.
pub type Stages = BTreeMap<String, Stage>;

/// A schema element whose presence or shape a lifecycle feature controls.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Element {
    Table {
        table: String,
    },
    Column {
        table: String,
        column: String,
    },
    /// An index, unique constraint, check or foreign key, by name.
    Constraint {
        table: String,
        name: String,
    },
    View {
        view: String,
    },
    Enum {
        name: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub feature: String,
    pub element: Element,
}

/// Where a new column's data comes from when its feature reaches `migrate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum BackfillSource {
    /// Copy another column of the same table.
    Column(String),
    /// Any SQL expression over the row.
    Sql(String),
}

/// Version of what copy triggers do, hashed into their names so that a database holding
/// triggers made under older rules gets them replaced. 2: per-pair insert rules and no default on
/// the new column before contract (see `docs/design/expand-migrate-contract.md`, #27).
pub const SYNC_RULES: u32 = 2;

/// Version of what a column's (or a column group's) sync trigger does, hashed into its name. 3:
/// on Postgres, the trigger compares values as text and `TG_OP` with `pg_catalog`'s `=`, so a
/// ruin backfill firing it resolves no operator through the search path (#89). Nothing changed
/// on MySQL and SQLite, where a trigger made under [`SYNC_RULES`] is kept ([`adopt_sync_names`]).
pub const SAME_TABLE_RULES: u32 = 3;

/// Version of what a table move's sync triggers do (see [`link_sync_name`]). 3: on Postgres they
/// run as a fixed role (`SECURITY DEFINER`) with a pinned search path, every relation qualified
/// and `pg_catalog`'s operators (#88, #89; `docs/design/security.md`). Nothing changed on MySQL
/// and SQLite, where a trigger made under 2 is kept ([`adopt_sync_names`]).
pub const LINK_RULES: u32 = 3;

/// The first 4 bytes of a definition's SHA-256, in hex.
fn short_hash(definition: &serde_json::Value) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(definition.to_string().as_bytes()).iter().take(4).map(|b| format!("{b:02x}")).collect()
}

/// Adds the table to a sync definition, as names hashed it before #64.
fn with_table(mut definition: serde_json::Value, table: &str) -> serde_json::Value {
    definition["table"] = serde_json::Value::from(table);
    definition
}

fn copy_definition(
    column: &str,
    source: &BackfillSource,
    reverse: Option<&(String, BackfillSource)>,
    default: Option<&str>,
    rules: u32,
) -> serde_json::Value {
    serde_json::json!({
        "column": column, "source": source, "reverse": reverse, "default": default, "rules": rules,
    })
}

fn rewrite_definition(column: &str, values: &[(String, String)]) -> serde_json::Value {
    serde_json::json!({ "column": column, "rewrite": values })
}

fn link_definition(column: &str, link: &crate::schema::TableLink, rules: u32) -> serde_json::Value {
    serde_json::json!({ "column": column, "link": link, "rules": rules })
}

/// A column group's definition as names hash it: transforms through [`hashed_transform`], and
/// the feature left out (renaming the feature changes nothing the trigger does).
fn group_definition(
    table: &str,
    column: &str,
    group: &crate::schema::SyncGroup,
    rules: u32,
) -> serde_json::Value {
    let hashed = |pairs: &[(String, BackfillSource)]| -> Vec<(String, BackfillSource)> {
        pairs.iter().map(|(c, v)| (c.clone(), hashed_transform(v, table).0)).collect()
    };
    serde_json::json!({
        "column": column,
        "group": {
            "old": group.old,
            "forward": hashed(&group.forward),
            "reverse": hashed(&group.reverse),
            "defaults": group.defaults,
        },
        "rules": rules,
    })
}

/// Name for a sync trigger: `_ruin_sync_<table>_<column>_<hash of the definition>`, within
/// Postgres' 63-byte identifier limit (leaving room for SQLite's per-event suffixes). `default`
/// is the new column's declared default. The hash leaves the table out: triggers follow a renamed
/// table, and their bodies name no table, so a trigger stays valid across a rename and is matched
/// by the table it is on, its column and its hash ([`adopt_sync_names`]), whatever table its name
/// still shows.
///
/// So does a `sql()` transform's text ([`hashed_transform`]): the stored form keeps
/// `<table>.<column>` only inside a lookup whose own table has that column too (see
/// `row_scope`, #62), which it never did before. Such a transform adds a `qualified` flag to the
/// hash instead, so SQLite, whose triggers before #62 read the lookup table's column there,
/// replaces them, while the other engines keep theirs ([`adopt_sync_names`]).
pub fn sync_name(
    table: &str,
    column: &str,
    source: &BackfillSource,
    reverse: Option<&(String, BackfillSource)>,
    default: Option<&str>,
) -> String {
    sync_name_under_rules(SAME_TABLE_RULES, table, column, source, reverse, default)
}

/// [`sync_name`] as ruin gave it under same-table rules `rules` (an older version's name, which
/// [`adopt_sync_names`] keeps where only Postgres' triggers changed since).
pub fn sync_name_under_rules(
    rules: u32,
    table: &str,
    column: &str,
    source: &BackfillSource,
    reverse: Option<&(String, BackfillSource)>,
    default: Option<&str>,
) -> String {
    let (definition, qualified) = hashed_copy(table, column, source, reverse, default, rules);
    let hash = short_hash(&flag_qualified(definition, qualified));
    format!("_ruin_sync_{}_{hash}", sync_stem(table, column))
}

/// A copy sync's definition as names hash it, transforms through [`hashed_transform`], without
/// the `qualified` flag; and whether a transform kept the table's name for a shadowed column.
fn hashed_copy(
    table: &str,
    column: &str,
    source: &BackfillSource,
    reverse: Option<&(String, BackfillSource)>,
    default: Option<&str>,
    rules: u32,
) -> (serde_json::Value, bool) {
    let (source, mut qualified) = hashed_transform(source, table);
    let reverse = reverse.map(|(c, v)| {
        let (v, q) = hashed_transform(v, table);
        qualified |= q;
        (c.clone(), v)
    });
    (copy_definition(column, &source, reverse.as_ref(), default, rules), qualified)
}

fn flag_qualified(mut definition: serde_json::Value, qualified: bool) -> serde_json::Value {
    if qualified {
        definition["qualified"] = serde_json::Value::Bool(true);
    }
    definition
}

/// A copy sync's [`hashed_copy`] (on the table it is on now).
fn copy_parts(sync: &crate::schema::SyncTrigger, rules: u32) -> Option<(serde_json::Value, bool)> {
    if sync.link.is_some() || sync.rewrite.is_some() || sync.group.is_some() {
        return None;
    }
    let reverse = sync.reverse.as_ref().map(|r| (r.column.clone(), r.value.clone()));
    Some(hashed_copy(
        &sync.table,
        &sync.column,
        sync.source.as_ref()?,
        reverse.as_ref(),
        sync.default.as_deref(),
        rules,
    ))
}

/// A transform as sync trigger names hash it: references to the row qualified with `table`
/// unqualified, and whether there were any.
pub fn hashed_transform(source: &BackfillSource, table: &str) -> (BackfillSource, bool) {
    match source {
        BackfillSource::Sql(s) => {
            let bare = crate::views::unqualify_table(s, table).unwrap_or_else(|| s.clone());
            let qualified = bare != *s;
            (BackfillSource::Sql(bare), qualified)
        }
        other => (other.clone(), false),
    }
}

/// Name for an enum value rename's trigger on `table.column` (see `enum_renames`): like
/// [`sync_name`], hashing the renamed values.
pub fn rewrite_sync_name(table: &str, column: &str, values: &[(String, String)]) -> String {
    let hash = short_hash(&rewrite_definition(column, values));
    format!("_ruin_sync_{}_{hash}", sync_stem(table, column))
}

/// `s` cut to at most `max` bytes on a character boundary.
fn cut(s: &str, max: usize) -> &str {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// `<table>_<column>`, within 40 bytes so sync trigger names stay within identifier limits (63
/// bytes on Postgres, 64 on MySQL) even for non-ASCII names. Longer, it is
/// [`qualified_sync_stem`]: the table is no longer in the hash, so a cut stem alone would give
/// the same name to the same sync on two tables sharing a long prefix.
pub fn sync_stem(table: &str, column: &str) -> String {
    let stem = format!("{table}_{column}");
    if stem.len() <= 40 { stem } else { qualified_sync_stem(table, column) }
}

/// `<table>_<column>` cut to 31 bytes, then a hash of the table and column: 40 bytes at most,
/// distinct for every table, and naming the column even where the cut leaves none of it. Also names a sync whose plain name a trigger on another table already has
/// (one made before that table was renamed, see [`adopt_sync_names`]).
fn qualified_sync_stem(table: &str, column: &str) -> String {
    let stem = format!("{table}_{column}");
    format!("{}_{}", cut(&stem, 31), short_hash(&serde_json::json!([table, column])))
}

/// [`qualified_sync_stem`] salted: the stem a desired sync on a long-named table takes when a
/// trigger on another table holds the qualified one already (made there while that table had
/// this one's name), as the qualified stem is then the same.
fn held_sync_stem(table: &str, column: &str) -> String {
    let stem = format!("{table}_{column}");
    format!("{}_{}", cut(&stem, 31), short_hash(&serde_json::json!([table, column, "held"])))
}

/// The stem names had before #64: `<table>_<column>` cut to 40 bytes.
fn legacy_sync_stem(table: &str, column: &str) -> String {
    cut(&format!("{table}_{column}"), 40).to_string()
}

/// Name for a cross-table sync trigger on `table` (a table split or merge, see
/// `table_moves`): like [`sync_name`], `column` being the first moved column of `table`, hashing
/// the link.
pub fn link_sync_name(table: &str, column: &str, link: &crate::schema::TableLink) -> String {
    let hash = short_hash(&link_definition(column, link, LINK_RULES));
    format!("_ruin_sync_{}_{hash}", sync_stem(table, column))
}

/// Name for a column group's trigger on `table` (a split or merge, see
/// [`crate::schema::SyncGroup`]): like [`sync_name`], `column` being the group's first new
/// column, hashing the group (its transforms as [`hashed_transform`] gives them, so a group's
/// name survives a table rename like any other sync's).
pub fn group_sync_name(table: &str, column: &str, group: &crate::schema::SyncGroup) -> String {
    let hash = short_hash(&group_definition(table, column, group, SAME_TABLE_RULES));
    format!("_ruin_sync_{}_{hash}", sync_stem(table, column))
}

/// The name `sync` had before #64, when the hash covered the table too, had it been made on
/// `table`. Recognised so that upgrading replaces no trigger (on MySQL, a replacement leaves a
/// window where writes are not synced).
pub fn legacy_sync_name(sync: &crate::schema::SyncTrigger, table: &str) -> Option<String> {
    if sync.group.is_some() {
        return None; // groups came after #64
    }
    let definition = if let Some(link) = &sync.link {
        link_definition(&sync.column, link, SYNC_RULES)
    } else if let Some(rewrite) = &sync.rewrite {
        rewrite_definition(&sync.column, &rewrite.values)
    } else {
        // Without the `qualified` flag (#62), which names before #64 never had.
        copy_parts(sync, SYNC_RULES)?.0
    };
    // serde_json sorts object keys (its `preserve_order` feature is off), so where `table` is
    // added makes no difference to the text hashed; `legacy_names_hash_as_before` pins it.
    let hash = short_hash(&with_table(definition, table));
    Some(format!("_ruin_sync_{}_{hash}", legacy_sync_stem(table, &sync.column)))
}

/// A sync trigger's name split into its stem and hash.
fn split_sync_name(name: &str) -> Option<(&str, &str)> {
    let rest = name.strip_prefix("_ruin_sync_")?;
    let (stem, hash) = rest.rsplit_once('_')?;
    (hash.len() == 8 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then_some((stem, hash))
}

/// `name` is a sync trigger's for `column`, made while its table was named one of `tables`:
/// its stem is one ruin gives (or gave before #64) that table and column.
pub fn sync_name_for_column<'a>(name: &str, tables: impl IntoIterator<Item = &'a str>, column: &str) -> bool {
    let Some((stem, _)) = split_sync_name(name) else { return false };
    tables.into_iter().any(|t| {
        stem == sync_stem(t, column)
            || stem == qualified_sync_stem(t, column)
            || stem == held_sync_stem(t, column)
            || stem == legacy_sync_stem(t, column)
    })
}

/// Lines up the sync triggers of `current` with those of `desired`, so the differ keeps every
/// trigger that already does what a desired one would (#64):
///
/// - A trigger is filed under the desired sync it matches, keeping the name it has in the
///   database (`SyncTrigger::name`, which drops use). It matches when it is on the same table
///   (after renames) and either has the same hash, whatever its stem shows (it was made before
///   its table was renamed, or under the other stem form), or has the name the same definition
///   got before #64, when the hash covered the table.
/// - A desired sync whose name a trigger on another table has (made there before that table was
///   renamed) takes its [`qualified_sync_stem`] instead, or [`held_sync_stem`] where the held
///   name is the qualified one already (a long table name), which no other table's trigger has.
/// - A desired sync whose transform keeps the table's name for a column a lookup's table
///   shadows (the `qualified` flag of [`sync_name`], #62) also matches the names its definition
///   got without the flag: from #64 on (same hash, flag left out) and before it (with the
///   table). Not on SQLite (`dialect`), whose triggers of that time read the lookup table's
///   column there: they are replaced.
/// - A trigger read back knows only its name and table: its column is filled in where its name
///   shows one of the table's columns, under the table's name or one it was renamed from, for
///   plan labels.
pub fn adopt_sync_names(
    current: &mut crate::schema::Schema,
    desired: &mut crate::schema::Schema,
    dialect: &str,
) {
    let names_of = |desired: &crate::schema::Schema, table: &str| -> Vec<String> {
        let mut names = vec![table.to_string()];
        if let Some(t) = desired.tables.get(table) {
            names.extend(t.renamed_from.iter().cloned());
        }
        names
    };

    // Names a trigger on another table holds: the desired sync is named apart, and the trigger
    // filed under a key no desired sync has, to be matched (or dropped) like any other.
    let held: Vec<String> = current
        .syncs
        .iter()
        .filter(|(key, have)| desired.syncs.get(*key).is_some_and(|want| want.table != have.table))
        .map(|(key, _)| key.clone())
        .collect();
    for key in held {
        let (Some(have), Some(mut want)) = (current.syncs.remove(&key), desired.syncs.remove(&key)) else {
            continue;
        };
        if let Some(hash) = split_sync_name(&want.name).map(|(_, h)| h.to_string()) {
            want.name = format!("_ruin_sync_{}_{hash}", qualified_sync_stem(&want.table, &want.column));
            if want.name == key {
                // A long name: the plain stem was the qualified one already.
                want.name = format!("_ruin_sync_{}_{hash}", held_sync_stem(&want.table, &want.column));
            }
        }
        current.syncs.insert(format!("{key} on {}", have.table), have);
        desired.syncs.insert(want.name.clone(), want);
    }

    for want in desired.syncs.values() {
        if current.syncs.contains_key(&want.name) {
            continue;
        }
        let Some((_, hash)) = split_sync_name(&want.name) else { continue };
        let pg = dialect == "postgres";
        let parts = copy_parts(want, SYNC_RULES);
        // Triggers made before #62 for a transform it qualifies read the lookup table's column
        // on SQLite: not kept there.
        let stale = dialect == "sqlite" && parts.as_ref().is_some_and(|(_, q)| *q);
        // Triggers made under the rules before the current ones, which changed only what
        // Postgres' triggers do (#89): kept elsewhere. A column's: with its `qualified` flag, or
        // (from #64 on, where SQLite's aren't stale) without; a group's, a table move's (link
        // rules 2) and a rebuild's copy trigger (copy rules 3).
        let mut older: Vec<String> = Vec::new();
        if !pg {
            if let Some((definition, qualified)) = &parts {
                older.push(short_hash(&flag_qualified(definition.clone(), *qualified)));
                if *qualified && !stale {
                    older.push(short_hash(definition));
                }
            }
            if let Some(group) = &want.group {
                older.push(short_hash(&group_definition(&want.table, &want.column, group, SYNC_RULES)));
            }
            if let Some(link) = &want.link {
                older.push(short_hash(&link_definition(&want.column, link, SYNC_RULES)));
            }
            if let Some(copy) = &want.copy {
                older.push(crate::table_copy::copy_hash(copy, crate::table_copy::COPY_RULES_BEFORE_4));
            }
        }
        // Nor, on Postgres, a trigger under its name from before #64 (its rules are older too),
        // but an enum rename's, which didn't change.
        let legacy: Vec<String> = if stale || (pg && want.rewrite.is_none()) {
            Vec::new()
        } else {
            names_of(desired, &want.table).iter().filter_map(|t| legacy_sync_name(want, t)).collect()
        };
        let found = current.syncs.iter().find_map(|(key, have)| {
            let ours = !desired.syncs.contains_key(key)
                && have.table == want.table
                && (split_sync_name(&have.name)
                    .is_some_and(|(_, h)| h == hash || older.iter().any(|o| o == h))
                    || legacy.contains(&have.name));
            ours.then(|| key.clone())
        });
        if let Some(key) = found
            && let Some(have) = current.syncs.remove(&key)
        {
            current.syncs.insert(want.name.clone(), have);
        }
    }

    for (key, have) in current.syncs.iter_mut() {
        if !have.column.is_empty() {
            continue;
        }
        if let Some(want) = desired.syncs.get(key) {
            have.column = want.column.clone();
            continue;
        }
        let names = names_of(desired, &have.table);
        let Some(table) = current.tables.get(&have.table) else { continue };
        // Only where one column fits: names made before #64 cut the stem at 40 bytes, which can
        // leave two columns (`email`, `email_address`) looking alike.
        let fits: Vec<&String> = table
            .columns
            .keys()
            .filter(|c| sync_name_for_column(&have.name, names.iter().map(String::as_str), c))
            .collect();
        if let [column] = fits.as_slice() {
            have.column = (*column).clone();
        }
    }
}

/// Longest name [`carried_name`] produces: Postgres' 63-byte identifier limit, which is also
/// within MySQL's 64 characters.
pub const MAX_CARRIED_NAME_BYTES: usize = 63;

/// Name for a constraint `replaces` carries from column `old` to column `new`: `name` with the
/// last `_`-delimited occurrence of `old` replaced by `new` (`users_email_key` ->
/// `users_email_address_key`), or `<name>_<new>` when `old` does not appear as a whole word.
/// Deterministic, so every environment and stage agrees. A result that is too long, or that
/// `taken` says is in use (compare case-insensitively), is cut and given a hash suffix of the
/// original name and the new column, within [`MAX_CARRIED_NAME_BYTES`].
pub fn carried_name(name: &str, old: &str, new: &str, taken: impl Fn(&str) -> bool) -> String {
    let word_at = |i: usize| {
        let before = i == 0 || name.as_bytes()[i - 1] == b'_';
        let end = i + old.len();
        let after = end == name.len() || name.as_bytes()[end] == b'_';
        before && after
    };
    let candidate = match name.match_indices(old).map(|(i, _)| i).filter(|&i| word_at(i)).last() {
        Some(i) if !old.is_empty() => format!("{}{new}{}", &name[..i], &name[i + old.len()..]),
        _ => format!("{name}_{new}"),
    };
    if candidate.len() <= MAX_CARRIED_NAME_BYTES && !taken(&candidate) {
        return candidate;
    }
    use sha2::{Digest, Sha256};
    let hash: String =
        Sha256::digest(format!("{name}\0{new}")).iter().take(4).map(|b| format!("{b:02x}")).collect();
    let mut cut = (MAX_CARRIED_NAME_BYTES - hash.len() - 1).min(candidate.len());
    while !candidate.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}_{hash}", &candidate[..cut])
}

/// Rows per backfill batch unless `from { batch_size = ... }` says otherwise.
pub const DEFAULT_BATCH_SIZE: u32 = 1000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Backfill {
    pub feature: String,
    pub table: String,
    pub column: String,
    pub source: BackfillSource,
    #[serde(default)]
    pub batch_size: Option<u32>,
    /// Columns moved from another table (a table split or merge): the rows are copied across by
    /// key instead (`table`, `column` and `source` name the first moved column's destination and
    /// origin). See `table_moves`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub across: Option<crate::schema::TableLink>,
    /// Sync triggers keep the copy current from expand on, so there is no catch-up at migrate
    /// (which could only overwrite a NULL the new version wrote on purpose).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub synced: bool,
    /// A column group's backfill (a split or merge): every new column with its `using`, filled
    /// in one `UPDATE` for rows whose new columns are all NULL (`column` and `source` are the
    /// first's). Empty for a single column.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub group: Vec<(String, BackfillSource)>,
}

impl Backfill {
    /// Each column it fills, with its value: the group's members, or the one column.
    pub fn members(&self) -> Vec<(String, BackfillSource)> {
        if self.group.is_empty() {
            vec![(self.column.clone(), self.source.clone())]
        } else {
            self.group.clone()
        }
    }
}

/// A column that must have no NULL rows before its feature's contract tightens it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verification {
    pub feature: String,
    pub table: String,
    pub column: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transition<'a> {
    pub feature: &'a str,
    pub from: Stage,
    pub to: Stage,
}

/// How one of a feature's old/new pairs keeps the old structure current while both exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairSync {
    /// Triggers copy writes both ways: the old structure stays current whichever version writes.
    Bidirectional,
    /// Writes to the old structure reach the new one, not back.
    Forward,
    /// Nothing keeps the two in step after the backfill.
    None,
    /// An enum value rename: rows are rewritten to the new value at migrate, and back to the old
    /// one by a rollback to off (not by one to expand, where the old version may run again).
    Rewrite,
}

/// A pair of structures a lifecycle feature keeps side by side: a column and the one replacing
/// it, a column moving to another table, or an enum value and its new name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pair {
    pub feature: String,
    /// For messages: `users.email -> users.email_address`.
    pub what: String,
    pub sync: PairSync,
    /// Why the feature may not leave off while this pair is declared (a split into a table that
    /// already exists, #54). Checked only on leaving off, so a feature already past it keeps
    /// loading and moving.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refuses_expand: Option<String>,
}

impl Pair {
    /// Whether rolling this pair's feature back from `from` to `to` keeps every write the new
    /// app version made where the old version reads it.
    fn keeps_writes(&self, from: Stage, to: Stage) -> bool {
        match self.sync {
            PairSync::Bidirectional => true,
            PairSync::Rewrite => to == Stage::Off || from == Stage::Expand,
            PairSync::Forward | PairSync::None => false,
        }
    }
}

/// `requires = [feature.f.contract]` per feature: `g` may leave off only once each named feature
/// has reached the named stage.
pub type Requires = BTreeMap<String, Vec<(String, Stage)>>;

/// A view reading with `*` (or `TABLE t`) a table whose columns lifecycle features add or
/// remove: its output columns would change from stage to stage instead of being derived (see
/// docs/design/view-switching.md).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StarView {
    pub view: String,
    pub table: String,
    /// The features changing the table's columns.
    pub features: Vec<String>,
    /// The table's columns once every feature has finished, in declaration order: the list to
    /// write instead.
    pub columns: Vec<String>,
    /// The view's SQL could not be parsed, so ruin can't tell whether it selects `*` (it names
    /// the table): it is treated as one that does, since it can't be derived either.
    #[serde(default)]
    pub unparsed: bool,
}

impl StarView {
    /// The problem, and its fix.
    pub fn problem(&self) -> String {
        if self.unparsed {
            return format!(
                "view {}: ruin cannot parse its SQL, and it reads {}, whose columns lifecycle feature {} changes, \
                 so ruin can neither tell which columns it reads nor derive it at the stages before. Write it in \
                 SQL ruin parses, listing the columns as they are once every feature has finished:\n  {}",
                self.view,
                self.table,
                self.features.join(", "),
                self.columns.join(", ")
            );
        }
        format!(
            "view {}: selects * from {}, whose columns lifecycle feature {} changes, so the view's output \
             columns would change from stage to stage. List the columns instead, as they are once every feature \
             has finished (ruin derives the view at the stages before):\n  {}",
            self.view,
            self.table,
            self.features.join(", "),
            self.columns.join(", ")
        )
    }
}

/// Refuses moving a feature out of off, as the database records it, while a `*` view reads a
/// table the feature changes (#65). Features already past off (begun before this was refused)
/// go on, and moving back is always allowed: both only warn (at loading).
pub fn refuse_star_views(recorded: &Stages, target: &Stages, stars: &[StarView]) -> Result<()> {
    let leaving = |f: &str| {
        recorded.get(f).copied().unwrap_or(Stage::Off) == Stage::Off
            && target.get(f).copied().unwrap_or(Stage::Off) > Stage::Off
    };
    match stars.iter().find(|s| s.features.iter().any(|f| leaving(f))) {
        Some(star) => Err(Error::Schema(star.problem())),
        None => Ok(()),
    }
}

/// Requirements `stages` does not meet, as messages: a feature past off whose required feature
/// is short of the required stage.
pub fn unmet_requirements(stages: &Stages, requires: &Requires) -> Vec<String> {
    requirement_violations(&Stages::new(), stages, requires, false)
}

/// Requirements `after` does not meet that moving from `before` causes or deepens: the feature
/// requiring moved forward, or the one required moved backward. (With `moves_only` false, every
/// unmet requirement.) A move that leaves an existing violation as it was, or narrows it (setting
/// the requiring feature back towards off), is not one, so a set of files that already has
/// features out of order can still be put right.
pub fn requirement_violations(
    before: &Stages,
    after: &Stages,
    requires: &Requires,
    moves_only: bool,
) -> Vec<String> {
    let at = |stages: &Stages, f: &str| stages.get(f).copied().unwrap_or(Stage::Off);
    let mut out = Vec::new();
    for (feature, needs) in requires {
        let stage = at(after, feature);
        if stage == Stage::Off {
            continue;
        }
        for (other, needed) in needs {
            let have = at(after, other);
            if have >= *needed {
                continue;
            }
            let caused = stage > at(before, feature) || have < at(before, other);
            if moves_only && !caused {
                continue;
            }
            out.push(format!(
                "feature {feature} would be at {stage}, but it requires {other} at {needed} or later, and {other} \
                 would be at {have}: move {other} to {needed} first (or {feature} back to off)"
            ));
        }
    }
    out
}

/// The requirements `feature` does not have met at `stages`, as `f.contract`: what keeps it at
/// off, or, past off, what it is out of order with.
pub fn blocked_by(feature: &str, stages: &Stages, requires: &Requires) -> Vec<String> {
    let at = |f: &str| stages.get(f).copied().unwrap_or(Stage::Off);
    requires
        .get(feature)
        .into_iter()
        .flatten()
        .filter(|(other, needed)| at(other) < *needed)
        .map(|(other, needed)| format!("{other}.{needed}"))
        .collect()
}

/// Why [`transitions`] refuses a move, so callers can gate each kind with its own flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Forward by more than one stage.
    Skip,
    /// Backward where the feature's sync would lose the new app version's writes.
    LossyRollback,
    /// Backward from contract, where the old structures are gone.
    FromContract,
    /// The move breaks a `requires` (never overridable: put the features in order).
    Requirement,
    /// Leaving off with a pair that cannot run side by side with the old app version (a split
    /// into a table that already exists, #54). Never overridable; an empty database lifts it.
    Unsupported,
}

/// Which kinds of [`Refusal`] the caller lifts: `--allow-skip` and `--allow-backward`. A plain
/// `bool` lifts every kind but [`Refusal::Requirement`], which nothing lifts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Overrides {
    /// [`Refusal::Skip`] (`--allow-skip`).
    pub skip: bool,
    /// [`Refusal::LossyRollback`] and [`Refusal::FromContract`] (`--allow-backward`).
    pub backward: bool,
}

impl Overrides {
    pub fn lifts(self, kind: Refusal) -> bool {
        match kind {
            Refusal::Skip => self.skip,
            Refusal::LossyRollback | Refusal::FromContract => self.backward,
            Refusal::Requirement | Refusal::Unsupported => false,
        }
    }
}

impl From<bool> for Overrides {
    fn from(all: bool) -> Self {
        Overrides { skip: all, backward: all }
    }
}

/// One refused move, with the message to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub feature: String,
    pub kind: Refusal,
    pub message: String,
}

/// Every reason the moves from `recorded` to `target` are refused (see [`transitions`]), before
/// any flag allows them. The messages name the flag that lifts each kind (see [`Overrides`]).
pub fn refusals(recorded: &Stages, target: &Stages, pairs: &[Pair], requires: &Requires) -> Vec<Refused> {
    let mut out = Vec::new();
    for (feature, &to) in target {
        let from = recorded.get(feature).copied().unwrap_or(Stage::Off);
        if from == to {
            continue;
        }
        let refuse = |kind, message| Refused { feature: feature.clone(), kind, message };
        if from == Stage::Off
            && let Some(why) =
                pairs.iter().filter(|p| p.feature == *feature).find_map(|p| p.refuses_expand.clone())
        {
            out.push(refuse(Refusal::Unsupported, why));
            continue;
        }
        if to < from && from == Stage::Contract {
            out.push(refuse(
                Refusal::FromContract,
                format!(
                    "feature {feature}: cannot move backwards from contract to {to}: the old structures were \
                     removed at contract, so going back would recreate them empty. Set {feature} back to \
                     \"contract\", or pass --allow-backward to force it"
                ),
            ));
        } else if to < from {
            let lossy: Vec<&Pair> =
                pairs.iter().filter(|p| p.feature == *feature && !p.keeps_writes(from, to)).collect();
            if !lossy.is_empty() {
                let why = if lossy.iter().all(|p| p.sync == PairSync::Rewrite) {
                    "rows were rewritten to the new enum value at migrate, which the old app version cannot read \
                     at expand; roll back to off instead (which rewrites them back)"
                } else {
                    "the new app version's writes reach only the new structures (sync is not \
                     \"bidirectional\"), so the old structures lack them and a rollback drops them"
                };
                let lossy: Vec<&str> = lossy.iter().map(|p| p.what.as_str()).collect();
                out.push(refuse(
                    Refusal::LossyRollback,
                    format!(
                        "feature {feature}: rolling back from {from} to {to} would lose writes: {}: {why}. A \
                         rollback is safe when every pair is synced both ways (sync = \"bidirectional\"). Set \
                         {feature} back to \"{from}\", or pass --allow-backward to roll back anyway",
                        lossy.join(", ")
                    ),
                ));
            }
        } else if from.next() != Some(to) {
            out.push(refuse(
                Refusal::Skip,
                format!(
                    "feature {feature}: cannot move from {from} to {to} in one apply. Stages advance one at a \
                     time (off -> expand -> migrate -> contract) so each step stays compatible with the app \
                     versions running. Pass --walk to apply each stage in turn now (as successive applies \
                     would: each stage's backfills, data steps and checks), or --allow-skip to jump straight \
                     to {to} (skipping the data steps of the stages in between)"
                ),
            ));
        }
    }
    for message in requirement_violations(recorded, target, requires, true) {
        let feature = message.split_whitespace().nth(1).unwrap_or_default().to_string();
        out.push(Refused { feature, kind: Refusal::Requirement, message });
    }
    out
}

/// Checks each feature's move from its recorded stage to its target. Allowed: staying put, one
/// step forward, and rolling back (from expand or migrate, to off or from migrate to expand)
/// where the feature's sync keeps every write of the new app version where the old one reads it
/// (see [`Stage::app_versions`]): every pair synced both ways, or an enum rename going to off.
/// Skips need `overrides.skip` and other rollbacks `overrides.backward`, except on an empty
/// database, where there is nothing to migrate or lose. A move breaking a `requires` is always
/// refused.
pub fn transitions<'a>(
    recorded: &Stages,
    target: &'a Stages,
    pairs: &[Pair],
    requires: &Requires,
    database_empty: bool,
    overrides: impl Into<Overrides>,
) -> Result<Vec<Transition<'a>>> {
    let overrides = overrides.into();
    let lifted = |kind: Refusal| overrides.lifts(kind) || (database_empty && kind != Refusal::Requirement);
    if let Some(r) = refusals(recorded, target, pairs, requires).into_iter().find(|r| !lifted(r.kind)) {
        return Err(Error::Schema(r.message));
    }
    Ok(target
        .iter()
        .map(|(feature, &to)| Transition {
            feature: feature.as_str(),
            from: recorded.get(feature).copied().unwrap_or(Stage::Off),
            to,
        })
        .filter(|t| t.from != t.to)
        .collect())
}

/// The stage targets to apply in turn to bring `recorded` to `target` one stage at a time, when
/// some feature is more than one stage behind its target: each step moves every such feature one
/// stage forward (and every other feature straight to its target, which is at most one step),
/// the last step is `target` itself. A feature whose `requires` the step would not meet waits at
/// its stage until it does. `None` when one apply suffices, or when no order of steps gets there
/// (a feature moving backwards is not walked: [`transitions`] says whether it may go in one).
///
/// Walking is what successive applies would do, minus the time between them: every stage's
/// backfills, data steps, gates and checks run in order, and a failing gate or check stops the
/// walk at a stage the database can stay at.
pub fn walk(recorded: &Stages, target: &Stages, requires: &Requires) -> Option<Vec<Stages>> {
    let behind = |from: Stage, to: Stage| to > from && from.next() != Some(to);
    let at = |stages: &Stages, f: &str| stages.get(f).copied().unwrap_or(Stage::Off);
    if !target.iter().any(|(feature, &to)| behind(at(recorded, feature), to)) {
        return None;
    }
    let mut steps = Vec::new();
    let mut now = recorded.clone();
    loop {
        let mut step: Stages = target
            .iter()
            .map(|(feature, &to)| {
                let from = at(&now, feature);
                let next = if behind(from, to) { from.next().unwrap_or(to) } else { to };
                (feature.clone(), next)
            })
            .collect();
        // Hold back features whose requirements this step would not meet, until it does.
        loop {
            let held: Vec<String> = step
                .keys()
                .filter(|f| at(&step, f) > at(&now, f) && !blocked_by(f, &step, requires).is_empty())
                .cloned()
                .collect();
            if held.is_empty() {
                break;
            }
            for f in held {
                step.insert(f.clone(), at(&now, &f));
            }
        }
        if step == now {
            return None;
        }
        let done = &step == target;
        now = step.clone();
        steps.push(step);
        if done {
            return Some(steps);
        }
    }
}

/// Backfills to run for these transitions: on entering `expand` (fill existing rows as soon as
/// the column exists) and, without sync triggers, on entering `migrate` (catch up rows old app
/// instances wrote since; a synced copy has none to catch up). Each runs at most once per plan.
pub fn due_backfills<'a>(transitions: &[Transition<'_>], backfills: &'a [Backfill]) -> Vec<&'a Backfill> {
    let crosses = |t: &Transition<'_>, stage: Stage| t.from < stage && t.to >= stage;
    backfills
        .iter()
        .filter(|b| {
            transitions.iter().any(|t| {
                t.feature == b.feature
                    && (crosses(t, Stage::Expand) || (crosses(t, Stage::Migrate) && !b.synced))
            })
        })
        .collect()
}

/// Columns a lifecycle copy fills that the database holds with a default while the schema, before
/// contract, has none: added by a ruin from before #27, which gave them their default when it
/// added them, so the expand copy skipped every row (#21), and synced copies get no catch-up at
/// migrate any more. One warning per column, for plans to show.
pub fn stale_copy_defaults(
    current: &crate::schema::Schema,
    desired: &crate::schema::Schema,
    backfills: &[Backfill],
) -> Vec<String> {
    let mut out = Vec::new();
    for b in backfills {
        let columns: Vec<(&str, &str)> = match &b.across {
            Some(link) => link.columns.iter().map(|(_, to)| (link.to.as_str(), to.as_str())).collect(),
            None if !b.group.is_empty() => {
                b.group.iter().map(|(c, _)| (b.table.as_str(), c.as_str())).collect()
            }
            None => vec![(b.table.as_str(), b.column.as_str())],
        };
        for (table, column) in columns {
            let now = current.tables.get(table).and_then(|t| t.columns.get(column));
            let want = desired.tables.get(table).and_then(|t| t.columns.get(column));
            if let (Some(now), Some(want)) = (now, want)
                && now.default.is_some()
                && want.default.is_none()
            {
                out.push(format!(
                    "{table}.{column} has default {} in the database while {} copies into it: an older ruin added it \
                     with its default, which filled the rows the copy was to fill, so their values may never have been \
                     copied. Compare it with its source and fix the rows still holding the default before contract \
                     (the plan drops the default until then)",
                    now.default.as_deref().unwrap_or_default(),
                    b.feature
                ));
            }
        }
    }
    out
}

/// Checks to run when features move into `contract`, or roll back to `off`: every column the
/// feature binds that is `NOT NULL` in the target shape (at contract the columns it added, at off
/// the old ones) must already be filled, or tightening it would fail midway. Only for features
/// coming from expand or migrate, where those columns exist and were relaxed.
pub fn due_verifications(
    transitions: &[Transition<'_>],
    desired: &crate::schema::Schema,
    bindings: &[Binding],
) -> Vec<Verification> {
    // Moving into contract tightens the columns the feature added; rolling back to off re-tightens
    // the old ones, which the new app may have left NULL. Either way the columns exist beforehand.
    let contracting: BTreeSet<&str> = transitions
        .iter()
        .filter(|t| {
            t.from >= Stage::Expand
                && t.from < Stage::Contract
                && (t.to >= Stage::Contract || t.to == Stage::Off)
        })
        .map(|t| t.feature)
        .collect();
    bindings
        .iter()
        .filter(|b| contracting.contains(b.feature.as_str()))
        .filter_map(|b| match &b.element {
            Element::Column { table, column } => {
                let col = desired.tables.get(table)?.columns.get(column)?;
                (!col.nullable).then(|| Verification {
                    feature: b.feature.clone(),
                    table: table.clone(),
                    column: column.clone(),
                })
            }
            _ => None,
        })
        .collect()
}

/// The feature(s) an operation belongs to, from the bindings of the elements it touches. Table-
/// level operations (create, drop, rebuild) pick up every binding on their table.
pub fn label(op: &LogicalOp, bindings: &[Binding]) -> Option<String> {
    // Data steps name their feature themselves.
    match op {
        LogicalOp::RunStep { step, .. } => return step.when.as_ref().map(|w| w.feature().to_string()),
        LogicalOp::VerifyStep { gate, .. } => return gate.as_ref().map(|(f, _)| f.clone()),
        // So do enum value rewrites, and the triggers translating renamed values belong to the
        // enum's renames.
        LogicalOp::RewriteValues { feature, .. } => return feature.clone(),
        // So do a table-level `replaces`' renames and its compatibility view.
        LogicalOp::RenameToView { view, .. }
        | LogicalOp::RenameFromView { view, .. }
        | LogicalOp::CreateView { view }
        | LogicalOp::DropView { view }
        | LogicalOp::ReplaceView { to: view, .. }
            if view.compat.is_some() =>
        {
            return view.compat.as_ref().map(|c| c.feature.clone());
        }
        LogicalOp::FinishSwap { started, .. } => return Some(started.feature.clone()),
        // A table rebuild's operations and copy triggers.
        LogicalOp::CopyRows { copy, .. }
        | LogicalOp::CopyGaps { copy }
        | LogicalOp::VerifyCopied { copy } => {
            return Some(copy.feature.clone());
        }
        LogicalOp::CheckRebuild { feature, .. }
        | LogicalOp::ValidateForeignKeys { feature, .. }
        | LogicalOp::ForgetSwap { feature, .. } => return Some(feature.clone()),
        LogicalOp::ForgetCopy { feature, .. } => return feature.clone(),
        LogicalOp::SwapTables { swap } => return Some(swap.feature.clone()),
        LogicalOp::CreateSync { sync } | LogicalOp::DropSync { sync } if sync.copy.is_some() => {
            return sync.copy.as_ref().map(|c| c.feature.clone());
        }
        LogicalOp::CreateSync { sync } | LogicalOp::DropSync { sync } if sync.rewrite.is_some() => {
            let e = &sync.rewrite.as_ref().expect("checked").r#enum;
            let features: BTreeSet<&str> = bindings
                .iter()
                .filter(|b| matches!(&b.element, Element::Enum { name } if name == e))
                .map(|b| b.feature.as_str())
                .collect();
            return (!features.is_empty()).then(|| features.into_iter().collect::<Vec<_>>().join(", "));
        }
        _ => {}
    }
    let table = op.table_name();
    let column: Option<&str> = match op {
        LogicalOp::AddColumn { column, .. } | LogicalOp::DropColumn { column, .. } => Some(&column.name),
        LogicalOp::AlterColumn { to, .. } => Some(&to.name),
        LogicalOp::RenameColumn { to, .. } => Some(to),
        LogicalOp::Backfill { column, .. } | LogicalOp::VerifyFilled { column, .. } => Some(column),
        LogicalOp::CopyAcross { link, .. } => link.columns.first().map(|(_, to)| to.as_str()),
        LogicalOp::CreateSync { sync } | LogicalOp::DropSync { sync } => Some(&sync.column),
        _ => None,
    };
    let constraint: Option<String> = match op {
        LogicalOp::CreateIndex { index, .. } | LogicalOp::DropIndex { index, .. } => Some(index.name.clone()),
        LogicalOp::AddUnique { unique, .. } | LogicalOp::DropUnique { unique, .. } => {
            Some(unique.name.clone())
        }
        LogicalOp::AddCheck { check, .. }
        | LogicalOp::DropCheck { check, .. }
        | LogicalOp::ReplaceCheck { to: check, .. } => Some(check.name.clone()),
        LogicalOp::AddForeignKey { fk, .. }
        | LogicalOp::DropForeignKey { fk, .. }
        | LogicalOp::RenameForeignKey { fk, .. } => Some(fk.display_name(table)),
        _ => None,
    };
    // Creating, dropping or renaming a table belongs to features bound to the table itself; a
    // rebuild also to those bound to the columns and constraints it actually changes.
    let changed: Option<(BTreeSet<&str>, BTreeSet<String>)> = match op {
        LogicalOp::RebuildTable { from, to } => {
            let columns = from
                .columns
                .keys()
                .chain(to.columns.keys())
                .filter(|c| from.columns.get(*c) != to.columns.get(*c))
                .map(String::as_str)
                .collect();
            let constraints = constraint_defs(from)
                .into_iter()
                .chain(constraint_defs(to))
                .filter(|(name, def)| {
                    constraint_defs(from).get(name) != Some(def) || constraint_defs(to).get(name) != Some(def)
                })
                .map(|(name, _)| name)
                .collect();
            Some((columns, constraints))
        }
        _ => None,
    };
    let is_view = matches!(
        op,
        LogicalOp::CreateView { .. } | LogicalOp::DropView { .. } | LogicalOp::ReplaceView { .. }
    );
    let is_enum = matches!(
        op,
        LogicalOp::CreateEnum { .. }
            | LogicalOp::DropEnum { .. }
            | LogicalOp::AddEnumValue { .. }
            | LogicalOp::RecreateEnum { .. }
            | LogicalOp::RenameEnumValue { .. }
    );

    let features: BTreeSet<&str> = bindings
        .iter()
        .filter(|b| match &b.element {
            Element::Table { table: t } => !is_view && !is_enum && t == table,
            Element::Column { table: t, column: c } => {
                t == table
                    && (column == Some(c.as_str())
                        || introspected_sync_for(op, t, c)
                        || changed.as_ref().is_some_and(|(cols, _)| cols.contains(c.as_str())))
            }
            Element::Constraint { table: t, name } => {
                t == table
                    && (constraint.as_deref() == Some(name.as_str())
                        || changed.as_ref().is_some_and(|(_, cons)| cons.contains(name)))
            }
            Element::View { view } => is_view && view == table,
            Element::Enum { name } => is_enum && name == table,
        })
        .map(|b| b.feature.as_str())
        .collect();
    (!features.is_empty()).then(|| features.into_iter().collect::<Vec<_>>().join(", "))
}

/// A sync trigger read back from the database knows only its name and table, unless planning
/// worked out its column (see [`adopt_sync_names`]); otherwise its name may show it.
fn introspected_sync_for(op: &LogicalOp, table: &str, column: &str) -> bool {
    match op {
        LogicalOp::DropSync { sync } if sync.column.is_empty() => {
            sync.table == table && sync_name_for_column(&sync.name, [table], column)
        }
        _ => false,
    }
}

/// Each constraint of a table by name, with a comparable rendering of its definition.
fn constraint_defs(table: &crate::schema::Table) -> BTreeMap<String, String> {
    let mut defs = BTreeMap::new();
    for (name, i) in &table.indexes {
        defs.insert(name.clone(), format!("{i:?}"));
    }
    for (name, u) in &table.uniques {
        defs.insert(name.clone(), format!("{u:?}"));
    }
    for (name, c) in &table.checks {
        defs.insert(name.clone(), format!("{c:?}"));
    }
    for fk in &table.foreign_keys {
        defs.insert(fk.display_name(&table.name), format!("{fk:?}"));
    }
    defs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn star_views_stop_features_leaving_off_only() {
        let star = StarView {
            view: "v".into(),
            table: "users".into(),
            features: vec!["f".into()],
            columns: vec!["id".into(), "email_address".into()],
            unparsed: false,
        };
        let at = |stage| -> Stages { [("f".to_string(), stage)].into() };
        let refused = |from, to| refuse_star_views(&at(from), &at(to), std::slice::from_ref(&star)).is_err();
        assert!(refused(Stage::Off, Stage::Expand));
        assert!(refused(Stage::Off, Stage::Contract));
        assert!(!refused(Stage::Off, Stage::Off));
        assert!(!refused(Stage::Expand, Stage::Migrate));
        assert!(!refused(Stage::Expand, Stage::Off));
        assert!(!refused(Stage::Contract, Stage::Off));
        let err = refuse_star_views(&Stages::new(), &at(Stage::Expand), std::slice::from_ref(&star))
            .unwrap_err()
            .to_string();
        assert!(err.contains("view v: selects * from users") && err.ends_with("id, email_address"), "{err}");
        let unparsed = StarView { unparsed: true, ..star };
        let err = refuse_star_views(&Stages::new(), &at(Stage::Expand), &[unparsed]).unwrap_err().to_string();
        assert!(err.contains("view v: ruin cannot parse its SQL, and it reads users"), "{err}");
        assert!(!err.contains("selects *"), "{err}");
    }

    /// A lookup keeping the table's name for a shadowed column (#62) hashes as the same
    /// definition did without it, plus a flag. MySQL keeps a trigger under the name that
    /// definition got from #64 on or before it (with the table); SQLite replaces it, and so does
    /// Postgres, whose triggers changed since (same-table rules 3, #89).
    #[test]
    fn shadowed_lookups_keep_their_old_names_except_on_sqlite() {
        use crate::schema::{Schema, SyncTrigger, Table};
        let before = BackfillSource::Sql("(SELECT s.label FROM statuses s WHERE s.code = code)".into());
        let now = BackfillSource::Sql("(SELECT s.label FROM statuses s WHERE s.code = orders.code)".into());
        // Nothing qualified: the name #64 gave (under the rules of the time), and gives now.
        let unflagged = format!(
            "_ruin_sync_orders_label_{}",
            short_hash(&copy_definition("label", &before, None, None, SYNC_RULES))
        );
        let current_rules = format!(
            "_ruin_sync_orders_label_{}",
            short_hash(&copy_definition("label", &before, None, None, SAME_TABLE_RULES))
        );
        assert_eq!(sync_name("orders", "label", &before, None, None), current_rules);
        let name = sync_name("orders", "label", &now, None, None);
        assert_ne!(name, unflagged);
        // Renamed, the transform names the new table: same hash.
        let renamed =
            BackfillSource::Sql("(SELECT s.label FROM statuses s WHERE s.code = accounts.code)".into());
        assert_eq!(name, sync_name("accounts", "label", &renamed, None, None).replace("accounts", "orders"));
        let want = SyncTrigger {
            column: "label".into(),
            source: Some(now.clone()),
            ..SyncTrigger::named(name.clone(), "orders")
        };
        // Before #64: the same definition with the table, no flag.
        let pre64 = format!(
            "_ruin_sync_orders_label_{}",
            short_hash(&with_table(copy_definition("label", &before, None, None, SYNC_RULES), "orders"))
        );
        assert_eq!(legacy_sync_name(&want, "orders").as_deref(), Some(pre64.as_str()));

        for (held, dialect, kept) in [
            (&unflagged, "mysql", true),
            (&pre64, "mysql", true),
            (&unflagged, "postgres", false),
            (&pre64, "postgres", false),
            (&unflagged, "sqlite", false),
            (&pre64, "sqlite", false),
        ] {
            let mut current = Schema::default();
            current.tables.insert("orders".into(), Table::new("orders"));
            current.syncs.insert(held.clone(), SyncTrigger::named(held.clone(), "orders"));
            let mut desired = Schema::default();
            desired.tables.insert("orders".into(), Table::new("orders"));
            desired.syncs.insert(name.clone(), want.clone());
            adopt_sync_names(&mut current, &mut desired, dialect);
            let filed = current.syncs.get(&name).map(|s| s.name.clone());
            assert_eq!(filed.as_ref() == Some(held), kept, "{dialect}, {held}: {:?}", current.syncs.keys());
        }
    }

    fn stages(pairs: &[(&str, Stage)]) -> Stages {
        pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }

    #[test]
    fn one_step_at_a_time() {
        let recorded = stages(&[("f", Stage::Expand)]);
        assert!(
            transitions(&recorded, &stages(&[("f", Stage::Migrate)]), &[], &Requires::new(), false, false)
                .is_ok()
        );
        assert!(
            transitions(&recorded, &stages(&[("f", Stage::Off)]), &[], &Requires::new(), false, false)
                .is_ok()
        );
        let err =
            transitions(&recorded, &stages(&[("f", Stage::Contract)]), &[], &Requires::new(), false, false)
                .unwrap_err();
        assert!(err.to_string().contains("cannot move from expand to contract"), "{err}");
        assert!(
            transitions(&recorded, &stages(&[("f", Stage::Contract)]), &[], &Requires::new(), false, true)
                .is_ok()
        );
    }

    #[test]
    fn walks_go_one_stage_at_a_time() {
        let recorded = stages(&[("f", Stage::Off), ("g", Stage::Migrate), ("h", Stage::Expand)]);
        // Within one step of the target everywhere: no walk.
        let target = stages(&[("f", Stage::Expand), ("g", Stage::Contract), ("h", Stage::Off)]);
        assert_eq!(walk(&recorded, &target, &Requires::new()), None);
        // f is three stages behind: three steps, g and h moving in the first.
        let target = stages(&[("f", Stage::Contract), ("g", Stage::Contract), ("h", Stage::Off)]);
        let steps = walk(&recorded, &target, &Requires::new()).unwrap();
        assert_eq!(
            steps,
            vec![
                stages(&[("f", Stage::Expand), ("g", Stage::Contract), ("h", Stage::Off)]),
                stages(&[("f", Stage::Migrate), ("g", Stage::Contract), ("h", Stage::Off)]),
                target.clone(),
            ]
        );
        for pair in std::iter::once(&recorded).chain(&steps).collect::<Vec<_>>().windows(2) {
            assert!(transitions(pair[0], pair[1], &[], &Requires::new(), false, false).is_ok());
        }
        // A feature not recorded at all starts from off.
        let steps = walk(&Stages::new(), &stages(&[("f", Stage::Migrate)]), &Requires::new()).unwrap();
        assert_eq!(steps.len(), 2);
        // A feature moving backwards goes in the first step; transitions() says whether it may.
        let recorded = stages(&[("f", Stage::Off), ("g", Stage::Contract)]);
        let steps =
            walk(&recorded, &stages(&[("f", Stage::Contract), ("g", Stage::Expand)]), &Requires::new());
        assert_eq!(steps.unwrap()[0], stages(&[("f", Stage::Expand), ("g", Stage::Expand)]));
        let err =
            transitions(&recorded, &stages(&[("f", Stage::Migrate)]), &[], &Requires::new(), false, false)
                .unwrap_err();
        assert!(err.to_string().contains("--walk"), "{err}");
    }

    fn pair(feature: &str, sync: PairSync) -> Pair {
        Pair { feature: feature.into(), what: "t.a -> t.b".into(), sync, refuses_expand: None }
    }

    /// A pair that cannot run beside the old version (#54) stops the feature leaving off, with
    /// no override, except on an empty database; a feature already past off moves as before.
    #[test]
    fn unsupported_pairs_refuse_leaving_off_only() {
        let pairs = [Pair { refuses_expand: Some("no split into t".into()), ..pair("f", PairSync::Forward) }];
        let go = |from: Stage, to: Stage, empty: bool, overrides: bool| {
            transitions(
                &stages(&[("f", from)]),
                &stages(&[("f", to)]),
                &pairs,
                &Requires::new(),
                empty,
                overrides,
            )
            .map(|_| ())
        };
        for to in [Stage::Expand, Stage::Migrate, Stage::Contract] {
            let err = go(Stage::Off, to, false, true).unwrap_err().to_string();
            assert!(err.ends_with("no split into t"), "off -> {to}: {err}");
            assert!(go(Stage::Off, to, true, false).is_ok(), "an empty database: off -> {to}");
        }
        assert!(go(Stage::Expand, Stage::Migrate, false, false).is_ok());
        assert!(go(Stage::Migrate, Stage::Contract, false, false).is_ok());
        assert!(go(Stage::Off, Stage::Off, false, false).is_ok());
        let refused = refusals(&stages(&[]), &stages(&[("f", Stage::Expand)]), &pairs, &Requires::new());
        assert_eq!(refused.iter().map(|r| r.kind).collect::<Vec<_>>(), [Refusal::Unsupported]);
    }

    #[test]
    fn rollbacks_follow_the_sync_mode() {
        let both = [pair("f", PairSync::Bidirectional)];
        let forward = [pair("f", PairSync::Forward), pair("f", PairSync::Bidirectional)];
        let none = [pair("f", PairSync::None)];
        let rewrite = [pair("f", PairSync::Rewrite)];
        let back = |from: Stage, to: Stage, pairs: &[Pair]| {
            transitions(&stages(&[("f", from)]), &stages(&[("f", to)]), pairs, &Requires::new(), false, false)
                .map(|_| ())
        };
        // Bidirectional sync keeps the old structures current: back from expand or migrate.
        for (from, to) in
            [(Stage::Expand, Stage::Off), (Stage::Migrate, Stage::Expand), (Stage::Migrate, Stage::Off)]
        {
            assert!(back(from, to, &both).is_ok(), "{from} -> {to}");
            // So does a feature without pairs (tighten, until alone, new tables).
            assert!(back(from, to, &[]).is_ok(), "{from} -> {to}");
            for lossy in [&forward[..], &none[..]] {
                let err = back(from, to, lossy).unwrap_err().to_string();
                assert!(err.contains("would lose writes: t.a -> t.b"), "{err}");
                assert!(err.contains("--allow-backward"), "{err}");
            }
        }
        // --allow-backward lifts a lossy rollback; --allow-skip alone does not, nor a skip.
        let lossy = |o: Overrides| {
            transitions(
                &stages(&[("f", Stage::Migrate)]),
                &stages(&[("f", Stage::Off)]),
                &forward,
                &Requires::new(),
                false,
                o,
            )
            .is_ok()
        };
        assert!(lossy(Overrides { backward: true, skip: false }));
        assert!(!lossy(Overrides { backward: false, skip: true }));
        let skip = |o: Overrides| {
            transitions(
                &stages(&[("f", Stage::Off)]),
                &stages(&[("f", Stage::Contract)]),
                &[],
                &Requires::new(),
                false,
                o,
            )
            .is_ok()
        };
        assert!(skip(Overrides { skip: true, backward: false }));
        assert!(!skip(Overrides { skip: false, backward: true }));
        // Other features' pairs don't count.
        assert!(back(Stage::Expand, Stage::Off, &[pair("g", PairSync::Forward)]).is_ok());
        // An enum rename rewrites rows back on the way to off, but not to expand.
        assert!(back(Stage::Expand, Stage::Off, &rewrite).is_ok());
        assert!(back(Stage::Migrate, Stage::Off, &rewrite).is_ok());
        let err = back(Stage::Migrate, Stage::Expand, &rewrite).unwrap_err().to_string();
        assert!(err.contains("roll back to off instead"), "{err}");
        // Forced, or on an empty database.
        let off = stages(&[("f", Stage::Off)]);
        assert!(
            transitions(&stages(&[("f", Stage::Migrate)]), &off, &none, &Requires::new(), false, true)
                .is_ok()
        );
        assert!(
            transitions(&stages(&[("f", Stage::Migrate)]), &off, &none, &Requires::new(), true, false)
                .is_ok()
        );
        // Never back from contract.
        let err = back(Stage::Contract, Stage::Migrate, &both).unwrap_err();
        assert!(err.to_string().contains("removed at contract"), "{err}");
        assert!(Stage::Off.guidance_after(Stage::Expand, "f", "").starts_with("rolled back from expand"));
    }

    #[test]
    fn requirements_hold_features_at_off() {
        let requires: Requires = [("g".to_string(), vec![("f".to_string(), Stage::Contract)])].into();
        let unmet = unmet_requirements(&stages(&[("f", Stage::Migrate), ("g", Stage::Expand)]), &requires);
        assert_eq!(unmet.len(), 1);
        assert!(unmet[0].contains("requires f at contract"), "{}", unmet[0]);
        assert!(
            unmet_requirements(&stages(&[("f", Stage::Migrate), ("g", Stage::Off)]), &requires).is_empty()
        );
        assert!(
            unmet_requirements(&stages(&[("f", Stage::Contract), ("g", Stage::Migrate)]), &requires)
                .is_empty()
        );
        assert_eq!(blocked_by("g", &stages(&[("f", Stage::Expand)]), &requires), vec!["f.contract"]);

        // A walk moves f to contract before g leaves off.
        let target = stages(&[("f", Stage::Contract), ("g", Stage::Migrate)]);
        let steps = walk(&Stages::new(), &target, &requires).unwrap();
        assert_eq!(
            steps,
            vec![
                stages(&[("f", Stage::Expand), ("g", Stage::Off)]),
                stages(&[("f", Stage::Migrate), ("g", Stage::Off)]),
                stages(&[("f", Stage::Contract), ("g", Stage::Expand)]),
                target.clone(),
            ]
        );
        for s in &steps {
            assert!(unmet_requirements(s, &requires).is_empty());
        }
        // Moves are refused when they break a requirement, whatever the flags; moves that leave an
        // existing violation alone or narrow it are not, so out-of-order files can be put right.
        let out_of_order = stages(&[("f", Stage::Expand), ("g", Stage::Expand)]);
        let go = |target: &[(&str, Stage)], skip: bool| {
            transitions(&out_of_order, &stages(target), &[], &requires, false, skip).map(|_| ())
        };
        assert!(go(&[("f", Stage::Expand), ("g", Stage::Off)], false).is_ok());
        assert!(go(&[("f", Stage::Migrate), ("g", Stage::Expand)], false).is_ok());
        assert!(go(&[("f", Stage::Expand), ("g", Stage::Expand)], false).is_ok());
        let err = go(&[("f", Stage::Expand), ("g", Stage::Migrate)], true).unwrap_err().to_string();
        assert!(err.contains("requires f at contract"), "{err}");
        let by_migrate: Requires = [("g".to_string(), vec![("f".to_string(), Stage::Migrate)])].into();
        let refused = refusals(
            &stages(&[("f", Stage::Migrate), ("g", Stage::Expand)]),
            &stages(&[("f", Stage::Expand), ("g", Stage::Expand)]),
            &[],
            &by_migrate,
        );
        assert_eq!(
            refused.iter().map(|r| (r.feature.as_str(), r.kind)).collect::<Vec<_>>(),
            [("g", Refusal::Requirement)]
        );

        // No order gets there when the target itself does not meet them.
        let bad = stages(&[("f", Stage::Migrate), ("g", Stage::Migrate)]);
        assert_eq!(walk(&Stages::new(), &bad, &requires), None);
    }

    #[test]
    fn rolling_back_to_off_verifies_the_old_columns() {
        let mut desired = crate::schema::Schema::default();
        let mut users = crate::schema::Table::new("users");
        let mut email = crate::schema::Column::new("email", crate::types::LogicalType::Text);
        email.nullable = false;
        users.columns.insert("email".into(), email);
        desired.tables.insert("users".into(), users);
        let bindings = [
            Binding {
                feature: "f".into(),
                element: Element::Column { table: "users".into(), column: "email".into() },
            },
            Binding {
                feature: "f".into(),
                element: Element::Column { table: "users".into(), column: "email_address".into() },
            },
        ];
        let back = [Transition { feature: "f", from: Stage::Expand, to: Stage::Off }];
        let checks = due_verifications(&back, &desired, &bindings);
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].column, "email");
        // Nothing to check when the columns were never relaxed.
        let start = [Transition { feature: "f", from: Stage::Off, to: Stage::Expand }];
        assert!(due_verifications(&start, &desired, &bindings).is_empty());
    }

    #[test]
    fn carried_names_replace_the_old_column_as_a_word() {
        let free = |_: &str| false;
        assert_eq!(
            carried_name("users_email_key", "email", "email_address", free),
            "users_email_address_key"
        );
        assert_eq!(carried_name("email_has_at", "email", "email_address", free), "email_address_has_at");
        // The last whole-word occurrence; parts of other words are left alone.
        assert_eq!(carried_name("email_to_email", "email", "mail", free), "email_to_mail");
        assert_eq!(carried_name("users_emails_idx", "email", "mail", free), "users_emails_idx_mail");
        assert_eq!(carried_name("uq", "code", "slug", free), "uq_slug");

        // Too long, or taken: cut on a character boundary, with a stable hash suffix.
        let long = format!("{}_é_code", "x".repeat(50));
        let name = carried_name(&long, "code", "a_much_longer_column_name", free);
        assert!(name.len() <= MAX_CARRIED_NAME_BYTES, "{name}");
        assert_eq!(name, carried_name(&long, "code", "a_much_longer_column_name", free));
        let taken = carried_name("t_code_key", "code", "slug", |n| n.eq_ignore_ascii_case("T_SLUG_KEY"));
        assert!(taken.starts_with("t_slug_key_") && taken.len() == "t_slug_key_".len() + 8, "{taken}");
    }

    use crate::schema::{Schema, SyncTrigger, Table};

    /// The names sync triggers got before #64, which hashed the table too.
    fn old_sync_name(definition: serde_json::Value, table: &str, column: &str) -> String {
        use sha2::{Digest, Sha256};
        let hash: String = Sha256::digest(definition.to_string().as_bytes())
            .iter()
            .take(4)
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("_ruin_sync_{}_{hash}", sync_stem(table, column))
    }

    #[test]
    fn legacy_names_hash_as_before() {
        use crate::schema::{SyncReverse, ValueRewrite};
        let source = BackfillSource::Column("email".into());
        let reverse = ("email".to_string(), BackfillSource::Column("email_address".into()));
        let name = sync_name("users", "email_address", &source, Some(&reverse), Some("'x'"));
        let renamed = sync_name("accounts", "email_address", &source, Some(&reverse), Some("'x'"));
        assert_eq!(split_sync_name(&name).unwrap().1, split_sync_name(&renamed).unwrap().1);
        let copy = SyncTrigger {
            column: "email_address".into(),
            source: Some(source.clone()),
            reverse: Some(SyncReverse { column: reverse.0.clone(), value: reverse.1.clone() }),
            default: Some("'x'".into()),
            ..SyncTrigger::named(name, "users")
        };
        let old = old_sync_name(
            serde_json::json!({
                "table": "users", "column": "email_address", "source": source, "reverse": Some(&reverse),
                "default": Some("'x'"), "rules": SYNC_RULES,
            }),
            "users",
            "email_address",
        );
        assert_eq!(legacy_sync_name(&copy, "users").as_deref(), Some(old.as_str()));

        let values = vec![("a".to_string(), "b".to_string())];
        let rewrite = SyncTrigger {
            column: "status".into(),
            rewrite: Some(ValueRewrite { r#enum: "s".into(), values: values.clone() }),
            ..SyncTrigger::named(rewrite_sync_name("t", "status", &values), "t")
        };
        let old = old_sync_name(
            serde_json::json!({ "table": "t", "column": "status", "rewrite": values }),
            "t",
            "status",
        );
        assert_eq!(legacy_sync_name(&rewrite, "t").as_deref(), Some(old.as_str()));
    }

    #[test]
    fn sync_names_match_their_column_under_any_table_name() {
        let name = sync_name("users", "email", &BackfillSource::Column("mail".into()), None, None);
        assert!(sync_name_for_column(&name, ["users"], "email"));
        assert!(sync_name_for_column(&name, ["accounts", "users"], "email"));
        assert!(!sync_name_for_column(&name, ["accounts"], "email"));
        assert!(!sync_name_for_column(&name, ["users"], "mail"));
        assert!(!sync_name_for_column(&name, ["users_email"], "email"));
        // `name_email` is not `email`'s, as a guess at where the column starts would have it.
        let other = sync_name("users", "name_email", &BackfillSource::Column("x".into()), None, None);
        assert!(!sync_name_for_column(&other, ["users"], "email"));
        // A cut stem shows only part of the column, and a hash of the table.
        let table = "t".repeat(45);
        let long = sync_name(&table, "a_long_column_name", &BackfillSource::Column("x".into()), None, None);
        assert!(long.len() <= 63, "{long}");
        assert!(sync_name_for_column(&long, [table.as_str()], "a_long_column_name"));
        assert!(!sync_name_for_column(&long, [table.as_str()], "other"));
        assert!(!sync_name_for_column("_ruin_sync_users_email_nothex!", ["users"], "email"));
    }

    /// Two tables sharing a long prefix, with the same sync: the names differ (the table is not
    /// in the hash, so a cut stem alone would make them the same, and one would replace the other).
    #[test]
    fn cut_stems_keep_tables_apart() {
        let source = BackfillSource::Column("email".into());
        let eu = sync_name(
            "customer_subscription_billing_events_archive_eu",
            "email_address",
            &source,
            None,
            None,
        );
        let us = sync_name(
            "customer_subscription_billing_events_archive_us",
            "email_address",
            &source,
            None,
            None,
        );
        assert_ne!(eu, us);
        assert!(eu.len() <= 63 && us.len() <= 63, "{eu} {us}");
    }

    fn desired_with(table: &str, renamed_from: &[&str], column: &str) -> (Schema, SyncTrigger) {
        let source = BackfillSource::Column("email".into());
        let sync = SyncTrigger {
            column: column.into(),
            source: Some(source.clone()),
            ..SyncTrigger::named(sync_name(table, column, &source, None, None), table)
        };
        let mut desired = Schema::default();
        let mut t = Table::new(table);
        t.renamed_from = renamed_from.iter().map(|s| s.to_string()).collect();
        desired.tables.insert(table.into(), t);
        desired.syncs.insert(sync.name.clone(), sync.clone());
        (desired, sync)
    }

    fn introspected(name: &str, table: &str) -> Schema {
        let mut current = Schema::default();
        current.syncs.insert(name.into(), SyncTrigger::named(name, table));
        current
    }

    /// A table move's triggers made under link rules 2 are kept where only Postgres' triggers
    /// changed (MySQL, SQLite), and replaced once on Postgres (#88, #89).
    #[test]
    fn link_triggers_under_older_rules_are_replaced_on_postgres_only() {
        let link = crate::schema::TableLink {
            feature: "split".into(),
            from: "users".into(),
            to: "user_profiles".into(),
            key: vec![("id".into(), "user_id".into())],
            columns: vec![("bio".into(), "bio".into())],
            to_child: true,
            both_ways: false,
            back: false,
            defaults: vec![None],
        };
        let want = crate::table_moves::syncs(&link, false).remove(0);
        let old = format!(
            "_ruin_sync_{}_{}",
            sync_stem("users", "bio"),
            short_hash(&link_definition("bio", want.link.as_ref().unwrap(), SYNC_RULES))
        );
        assert_ne!(old, want.name);
        for (dialect, kept) in [("mysql", true), ("sqlite", true), ("postgres", false)] {
            let mut desired = Schema::default();
            desired.syncs.insert(want.name.clone(), want.clone());
            let mut current = introspected(&old, "users");
            adopt_sync_names(&mut current, &mut desired, dialect);
            assert_eq!(current.syncs.contains_key(&want.name), kept, "{dialect}: {:?}", current.syncs.keys());
        }
    }

    #[test]
    fn renamed_tables_keep_their_sync_triggers() {
        for (old_table, new_table) in
            [("users", "accounts"), (&*"u".repeat(45), &*"a".repeat(45)), ("users", &*"a".repeat(45))]
        {
            let (mut desired, sync) = desired_with(new_table, &[old_table], "email_address");
            let source = sync.source.clone().unwrap();
            let make = |t: &str| SyncTrigger {
                column: "email_address".into(),
                source: Some(source.clone()),
                ..SyncTrigger::named(sync_name(t, "email_address", &source, None, None), t)
            };

            // Made before the rename (and the rename applied to `current`): kept under its name,
            // with its column worked out.
            let old = make(old_table).name;
            let mut current = introspected(&old, new_table);
            adopt_sync_names(&mut current, &mut desired, "postgres");
            let kept = current.syncs.get(&sync.name).unwrap();
            assert_eq!((kept.name.as_str(), kept.column.as_str()), (old.as_str(), "email_address"));

            // Made by an older ruin, before or after the rename: kept on MySQL; on Postgres its
            // body is older than the same-table rules (#89), so it is replaced.
            for table in [old_table, new_table] {
                let legacy = legacy_sync_name(&make(table), table).unwrap();
                for (dialect, kept) in [("mysql", true), ("postgres", false)] {
                    let mut current = introspected(&legacy, new_table);
                    let mut desired = desired.clone();
                    adopt_sync_names(&mut current, &mut desired, dialect);
                    assert_eq!(
                        current.syncs.get(&sync.name).map(|s| s.name.as_str()) == Some(legacy.as_str()),
                        kept,
                        "{table}, {dialect}"
                    );
                }
            }

            // On another table, or for another definition: not ours.
            let other_column = sync_name(new_table, "email", &source, None, None);
            for (name, table) in [(old.clone(), "other"), (other_column, new_table)] {
                let mut current = introspected(&name, table);
                adopt_sync_names(&mut current, &mut desired, "postgres");
                assert!(current.syncs.contains_key(&name), "{name} on {table}");
            }
        }
    }

    /// `users` renamed to `accounts` mid-sync keeps `_ruin_sync_users_..._H`; a new `users` with
    /// the same sync is named apart rather than taking that trigger for its own.
    #[test]
    fn a_name_another_table_holds_is_not_taken() {
        let (mut desired, users) = desired_with("users", &[], "email_address");
        let (accounts_schema, accounts) = desired_with("accounts", &["users"], "email_address");
        desired.tables.extend(accounts_schema.tables);
        desired.syncs.extend(accounts_schema.syncs);
        let mut current = introspected(&users.name, "accounts");

        adopt_sync_names(&mut current, &mut desired, "postgres");
        let kept = current.syncs.get(&accounts.name).unwrap();
        assert_eq!(kept.name, users.name, "the accounts trigger is kept");
        assert!(!desired.syncs.contains_key(&users.name));
        let renamed = desired.syncs.values().find(|s| s.table == "users").unwrap();
        assert_ne!(renamed.name, users.name);
        assert!(!current.syncs.contains_key(&renamed.name), "the users trigger is made");

        // Once made, it is found again; and once the accounts one is gone, still kept.
        let (mut desired2, _) = desired_with("users", &[], "email_address");
        desired2.tables.extend(desired.tables.clone().into_iter().filter(|(t, _)| t == "accounts"));
        desired2.syncs.insert(accounts.name.clone(), accounts.clone());
        let mut current = introspected(&users.name, "accounts");
        current.syncs.insert(renamed.name.clone(), SyncTrigger::named(renamed.name.clone(), "users"));
        adopt_sync_names(&mut current, &mut desired2, "postgres");
        assert!(desired2.syncs.keys().all(|k| current.syncs.contains_key(k)), "{:?}", current.syncs.keys());
        let (mut desired3, users3) = desired_with("users", &[], "email_address");
        let mut current = introspected(&renamed.name, "users");
        adopt_sync_names(&mut current, &mut desired3, "postgres");
        assert_eq!(current.syncs.get(&users3.name).map(|s| s.name.as_str()), Some(renamed.name.as_str()));
    }

    /// [`a_name_another_table_holds_is_not_taken`] with long names: the held name is the
    /// qualified one already, so the new table's sync takes a salted stem.
    #[test]
    fn a_long_name_another_table_holds_is_not_taken() {
        let old = "customer_subscription_billing_events_archive_eu";
        let new = "customer_subscription_billing_events_archive_emea";
        let (mut desired, reused) = desired_with(old, &[], "email_address");
        let (renamed_schema, renamed) = desired_with(new, &[], "email_address");
        desired.tables.extend(renamed_schema.tables);
        desired.syncs.extend(renamed_schema.syncs);
        let mut current = introspected(&reused.name, new);

        adopt_sync_names(&mut current, &mut desired, "postgres");
        assert_eq!(current.syncs.get(&renamed.name).map(|s| s.name.as_str()), Some(reused.name.as_str()));
        let salted = desired.syncs.values().find(|s| s.table == old).unwrap().name.clone();
        assert_ne!(salted, reused.name);
        assert!(!current.syncs.values().any(|s| s.name == salted), "made, not taken");
        assert!(salted.len() <= 63 && sync_name_for_column(&salted, [old], "email_address"), "{salted}");
    }

    /// A name made before #64 on a long table cut the stem at 40 bytes: `email` and
    /// `email_address` both fit it, so no column is guessed.
    #[test]
    fn ambiguous_old_names_get_no_column() {
        let table = "customer_subscription_billing_events";
        let (mut desired, _) = desired_with("other", &[], "x");
        let mut t = Table::new(table);
        for c in ["email", "email_address"] {
            t.columns.insert(c.into(), crate::schema::Column::new(c, crate::types::LogicalType::Text));
        }
        let mut current =
            introspected(&format!("_ruin_sync_{}_0123abcd", legacy_sync_stem(table, "email")), table);
        current.tables.insert(table.into(), t);
        assert!(legacy_sync_stem(table, "email") == legacy_sync_stem(table, "email_address"));
        adopt_sync_names(&mut current, &mut desired, "postgres");
        assert!(current.syncs.values().all(|s| s.column.is_empty()), "{:?}", current.syncs);
    }

    #[test]
    fn sync_names_cut_on_character_boundaries() {
        let table = format!("{}é", "a".repeat(39));
        let name = sync_name(&table, "mail", &BackfillSource::Column("email".into()), None, None);
        assert!(name.len() <= 63, "{name}");
        assert!(name.starts_with(&format!("_ruin_sync_{}_", "a".repeat(31))), "{name}");
    }

    #[test]
    fn unrecorded_features_start_off_and_empty_databases_may_skip() {
        let target = stages(&[("f", Stage::Contract)]);
        assert!(transitions(&Stages::new(), &target, &[], &Requires::new(), false, false).is_err());
        assert!(transitions(&Stages::new(), &target, &[], &Requires::new(), true, false).is_ok());
    }

    #[test]
    fn backfills_run_when_crossing_into_expand_or_migrate() {
        let fill = Backfill {
            feature: "f".into(),
            table: "t".into(),
            column: "new".into(),
            source: BackfillSource::Column("old".into()),
            batch_size: None,
            across: None,
            synced: false,
            group: Vec::new(),
        };
        let backfills = [fill.clone()];
        let start = [Transition { feature: "f", from: Stage::Off, to: Stage::Expand }];
        assert_eq!(due_backfills(&start, &backfills).len(), 1);
        let catch_up = [Transition { feature: "f", from: Stage::Expand, to: Stage::Migrate }];
        assert_eq!(due_backfills(&catch_up, &backfills).len(), 1);
        let later = [Transition { feature: "f", from: Stage::Migrate, to: Stage::Contract }];
        assert!(due_backfills(&later, &backfills).is_empty());
        // A synced copy is filled at expand only, also when skipping straight to migrate.
        let synced = [Backfill { synced: true, ..fill }];
        assert!(due_backfills(&catch_up, &synced).is_empty());
        let skip = [Transition { feature: "f", from: Stage::Off, to: Stage::Migrate }];
        assert_eq!(due_backfills(&skip, &synced).len(), 1);
    }

    #[test]
    fn parses_stage_names() {
        assert_eq!("Migrate".parse::<Stage>(), Ok(Stage::Migrate));
        assert!("done".parse::<Stage>().is_err());
    }
}
