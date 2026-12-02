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
                "deploy the app version that uses the new structures, then `ruin feature advance \
                 {feature}{env_flag}` (migrate: without sync, a catch-up backfill for rows old app instances wrote since)"
            ),
            Stage::Migrate => format!(
                "once no old app instances remain, `ruin feature advance {feature}{env_flag} \
                 --allow-destructive={feature}` (contract: removes the old structures)"
            ),
            Stage::Contract => {
                format!(
                    "done here; once every environment is at contract, run `ruin feature finish {feature}`"
                )
            }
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

/// Name for a sync trigger: `_ruin_sync_<table>_<column>_<hash of the definition>`, within
/// Postgres' 63-byte identifier limit (leaving room for SQLite's per-event suffixes). `default`
/// is the new column's declared default.
pub fn sync_name(
    table: &str,
    column: &str,
    source: &BackfillSource,
    reverse: Option<&(String, BackfillSource)>,
    default: Option<&str>,
) -> String {
    use sha2::{Digest, Sha256};
    let definition = serde_json::json!({
        "table": table, "column": column, "source": source, "reverse": reverse, "default": default,
        "rules": SYNC_RULES,
    });
    let hash: String = Sha256::digest(definition.to_string().as_bytes())
        .iter()
        .take(4)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("_ruin_sync_{}_{hash}", sync_stem(table, column))
}

/// Name for an enum value rename's trigger on `table.column` (see `enum_renames`): like
/// [`sync_name`], hashing the renamed values.
pub fn rewrite_sync_name(table: &str, column: &str, values: &[(String, String)]) -> String {
    use sha2::{Digest, Sha256};
    let definition = serde_json::json!({ "table": table, "column": column, "rewrite": values });
    let hash: String = Sha256::digest(definition.to_string().as_bytes())
        .iter()
        .take(4)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("_ruin_sync_{}_{hash}", sync_stem(table, column))
}

/// `<table>_<column>`, cut to at most 40 bytes on a character boundary, so sync trigger names
/// stay within identifier limits (63 bytes on Postgres, 64 on MySQL) even for non-ASCII names.
pub fn sync_stem(table: &str, column: &str) -> String {
    let mut stem = format!("{table}_{column}");
    let mut end = stem.len().min(40);
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    stem.truncate(end);
    stem
}

/// Name for a cross-table sync trigger on `table` (a table split or merge, see
/// `table_moves`): like [`sync_name`], `column` being the first moved column of `table`, hashing
/// the link.
pub fn link_sync_name(table: &str, column: &str, link: &crate::schema::TableLink) -> String {
    use sha2::{Digest, Sha256};
    let definition =
        serde_json::json!({ "table": table, "column": column, "link": link, "rules": SYNC_RULES });
    let hash: String = Sha256::digest(definition.to_string().as_bytes())
        .iter()
        .take(4)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("_ruin_sync_{}_{hash}", sync_stem(table, column))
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
    /// What a row whose source is NULL gets: the new column's declared default, matching what
    /// the sync trigger gives an insert leaving both columns unset (see `SyncTrigger::default`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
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

/// Checks each feature's move from its recorded stage to its target. Allowed: staying put, one
/// step forward, and expand → off (abandoning before anything was migrated). Anything else needs
/// `allow_skip`, except on an empty database, where there is nothing to migrate.
pub fn transitions<'a>(
    recorded: &Stages,
    target: &'a Stages,
    database_empty: bool,
    allow_skip: bool,
) -> Result<Vec<Transition<'a>>> {
    let mut out = Vec::new();
    for (feature, &to) in target {
        let from = recorded.get(feature).copied().unwrap_or(Stage::Off);
        if from == to {
            continue;
        }
        let one_step = from.next() == Some(to) || (from == Stage::Expand && to == Stage::Off);
        if !one_step && !allow_skip && !database_empty {
            if to < from {
                let why = if from == Stage::Contract {
                    "the old structures were removed at contract, so going back would recreate them empty"
                } else {
                    "rows written since expand may exist only in the new structures, which a rollback drops"
                };
                return Err(Error::Schema(format!(
                    "feature {feature}: cannot move backwards from {from} to {to}. The supported rollback is \
                     expand -> off (abandoning the migration before migrate); {why}. Set {feature} back to \
                     \"{from}\", or pass --allow-skip to force it"
                )));
            }
            return Err(Error::Schema(format!(
                "feature {feature}: cannot move from {from} to {to} in one apply. Stages advance one at a \
                 time (off -> expand -> migrate -> contract) so each step stays compatible with the app \
                 versions running. Pass --walk to apply each stage in turn now (as successive applies \
                 would: each stage's backfills, data steps and checks), or --allow-skip to jump straight \
                 to {to} (skipping the data steps of the stages in between)"
            )));
        }
        out.push(Transition { feature, from, to });
    }
    Ok(out)
}

/// The stage targets to apply in turn to bring `recorded` to `target` one stage at a time, when
/// some feature is more than one stage behind its target: each step moves every such feature one
/// stage forward (and every other feature straight to its target, which is at most one step),
/// the last step is `target` itself. `None` when one apply suffices, or when a feature would have
/// to move backwards more than one step, which no walk makes safe (see [`transitions`]).
///
/// Walking is what successive applies would do, minus the time between them: every stage's
/// backfills, data steps, gates and checks run in order, and a failing gate or check stops the
/// walk at a stage the database can stay at.
pub fn walk(recorded: &Stages, target: &Stages) -> Option<Vec<Stages>> {
    let behind = |from: Stage, to: Stage| to > from && from.next() != Some(to);
    let at = |stages: &Stages, f: &str| stages.get(f).copied().unwrap_or(Stage::Off);
    let mut needed = false;
    for (feature, &to) in target {
        let from = at(recorded, feature);
        if behind(from, to) {
            needed = true;
        } else if to < from && !(from == Stage::Expand && to == Stage::Off) {
            return None;
        }
    }
    if !needed {
        return None;
    }
    let mut steps = Vec::new();
    let mut now = recorded.clone();
    loop {
        let step: Stages = target
            .iter()
            .map(|(feature, &to)| {
                let from = at(&now, feature);
                let next = if behind(from, to) { from.next().unwrap_or(to) } else { to };
                (feature.clone(), next)
            })
            .collect();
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
    let is_view = matches!(op, LogicalOp::CreateView { .. } | LogicalOp::DropView { .. });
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

/// A sync trigger read back from the database knows only its name and table; its name starts
/// with `_ruin_sync_<table>_<column>_`.
fn introspected_sync_for(op: &LogicalOp, table: &str, column: &str) -> bool {
    match op {
        LogicalOp::DropSync { sync } if sync.column.is_empty() => {
            sync.name.starts_with(&format!("_ruin_sync_{}_", sync_stem(table, column)))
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

    fn stages(pairs: &[(&str, Stage)]) -> Stages {
        pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }

    #[test]
    fn one_step_at_a_time() {
        let recorded = stages(&[("f", Stage::Expand)]);
        assert!(transitions(&recorded, &stages(&[("f", Stage::Migrate)]), false, false).is_ok());
        assert!(transitions(&recorded, &stages(&[("f", Stage::Off)]), false, false).is_ok());
        let err = transitions(&recorded, &stages(&[("f", Stage::Contract)]), false, false).unwrap_err();
        assert!(err.to_string().contains("cannot move from expand to contract"), "{err}");
        assert!(transitions(&recorded, &stages(&[("f", Stage::Contract)]), false, true).is_ok());
    }

    #[test]
    fn walks_go_one_stage_at_a_time() {
        let recorded = stages(&[("f", Stage::Off), ("g", Stage::Migrate), ("h", Stage::Expand)]);
        // Within one step of the target everywhere: no walk.
        let target = stages(&[("f", Stage::Expand), ("g", Stage::Contract), ("h", Stage::Off)]);
        assert_eq!(walk(&recorded, &target), None);
        // f is three stages behind: three steps, g and h moving in the first.
        let target = stages(&[("f", Stage::Contract), ("g", Stage::Contract), ("h", Stage::Off)]);
        let steps = walk(&recorded, &target).unwrap();
        assert_eq!(
            steps,
            vec![
                stages(&[("f", Stage::Expand), ("g", Stage::Contract), ("h", Stage::Off)]),
                stages(&[("f", Stage::Migrate), ("g", Stage::Contract), ("h", Stage::Off)]),
                target.clone(),
            ]
        );
        for pair in std::iter::once(&recorded).chain(&steps).collect::<Vec<_>>().windows(2) {
            assert!(transitions(pair[0], pair[1], false, false).is_ok());
        }
        // A feature not recorded at all starts from off.
        let steps = walk(&Stages::new(), &stages(&[("f", Stage::Migrate)])).unwrap();
        assert_eq!(steps.len(), 2);
        // Backwards past expand -> off is never walked.
        let recorded = stages(&[("f", Stage::Off), ("g", Stage::Contract)]);
        assert_eq!(walk(&recorded, &stages(&[("f", Stage::Contract), ("g", Stage::Expand)])), None);
        let err = transitions(&recorded, &stages(&[("f", Stage::Migrate)]), false, false).unwrap_err();
        assert!(err.to_string().contains("--walk"), "{err}");
    }

    #[test]
    fn backwards_moves_are_not_called_skips() {
        let recorded = stages(&[("f", Stage::Migrate)]);
        let err = transitions(&recorded, &stages(&[("f", Stage::Expand)]), false, false).unwrap_err();
        let err = err.to_string();
        assert!(err.contains("cannot move backwards from migrate to expand"), "{err}");
        assert!(err.contains("expand -> off"), "{err}");
        let recorded = stages(&[("f", Stage::Contract)]);
        let err = transitions(&recorded, &stages(&[("f", Stage::Migrate)]), false, false).unwrap_err();
        assert!(err.to_string().contains("removed at contract"), "{err}");
        assert!(Stage::Off.guidance_after(Stage::Expand, "f", "").starts_with("rolled back from expand"));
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

    #[test]
    fn sync_names_cut_on_character_boundaries() {
        let table = format!("{}é", "a".repeat(39));
        let name = sync_name(&table, "mail", &BackfillSource::Column("email".into()), None, None);
        assert!(name.len() <= 63, "{name}");
        assert!(name.starts_with(&format!("_ruin_sync_{}_", "a".repeat(39))), "{name}");
    }

    #[test]
    fn unrecorded_features_start_off_and_empty_databases_may_skip() {
        let target = stages(&[("f", Stage::Contract)]);
        assert!(transitions(&Stages::new(), &target, false, false).is_err());
        assert!(transitions(&Stages::new(), &target, true, false).is_ok());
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
            default: None,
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
