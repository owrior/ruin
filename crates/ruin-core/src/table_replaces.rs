//! Table-level `replaces`: renaming a table while old and new app versions both run (see
//! `docs/design/table-replaces.md`).
//!
//! At expand the table gets its new name, and a *compatibility view* under the old name serves
//! the old app version until contract, which drops the view. The view is *derived*: ruin
//! generates it into the desired schema (it is never in the schema files), so normal diffing
//! keeps it in step with the table's columns, and drops it at contract.
//!
//! The rename itself is [`LogicalOp::RenameToView`] (and [`LogicalOp::RenameFromView`] for a
//! rollback to off), which each dialect lowers its own way: Postgres and SQLite in the plan's
//! transaction; MySQL, whose DDL commits statement by statement, through a placeholder table
//! swapped in with one `RENAME TABLE`, with a progress record in `_ruin_meta` that lets the next
//! plan finish (or undo) a sequence an apply was interrupted in ([`resolve`]).

use serde::{Deserialize, Serialize};

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::lifecycle::Stage;
use crate::logical::LogicalOp;
use crate::schema::{Schema, Table, View};

/// `table "<new>" { replaces { table = table.<old>, feature = <feature> } }`, with the stage
/// the feature is at (desired state, every stage).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableReplace {
    pub feature: String,
    pub old: String,
    pub new: String,
    pub stage: Stage,
}

impl TableReplace {
    /// Whether the compatibility view exists at this stage.
    pub fn has_view(&self) -> bool {
        matches!(self.stage, Stage::Expand | Stage::Migrate)
    }
}

/// What a compatibility view stands in for: the table it reads, the feature it belongs to, and
/// what engines writing through it with triggers (SQLite) need of the table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Compat {
    /// The renamed table (the new name).
    pub table: String,
    pub feature: String,
    /// The table's columns, in order.
    #[serde(default)]
    pub columns: Vec<CompatColumn>,
    /// The table's primary key.
    #[serde(default)]
    pub key: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompatColumn {
    pub name: String,
    /// The column's default, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default)]
    pub nullable: bool,
    /// Computed by the engine: never written.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub generated: bool,
}

/// A rename an apply started on an engine whose DDL commits statement by statement (MySQL), as
/// `_ruin_meta` records it before the first statement and clears it after the last.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Started {
    pub feature: String,
    pub old: String,
    pub new: String,
    /// A rollback (the view swapped out, the table back under its old name), not an expand.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rollback: bool,
}

impl Started {
    /// As `_ruin_meta` stores it.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("record serializes")
    }
}

/// Where a MySQL expand starts: from the beginning, or with the placeholder table already there
/// (an earlier apply stopped after creating it).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwapResume {
    #[default]
    Start,
    Placeholder,
}

impl SwapResume {
    pub fn is_start(&self) -> bool {
        *self == SwapResume::Start
    }
}

/// The `_ruin_meta` key of the progress record for the table named `old` before the rename.
pub fn meta_key(old: &str) -> String {
    format!("{META_PREFIX}{old}")
}

/// Prefix of the progress records' keys.
pub const META_PREFIX: &str = "table_replace:";

/// `<prefix><name>`, cut and given a hash where it would pass 64 bytes (MySQL's identifier
/// limit), so every name gets its own.
pub(crate) fn reserved(prefix: &str, name: &str) -> String {
    let full = format!("{prefix}{name}");
    if full.len() <= 64 {
        return full;
    }
    use sha2::{Digest, Sha256};
    let hash: String = Sha256::digest(name.as_bytes()).iter().take(4).map(|b| format!("{b:02x}")).collect();
    let mut cut = 64 - hash.len() - 1;
    while !full.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}_{hash}", &full[..cut])
}

/// The name a MySQL expand creates the view under before swapping it in.
pub fn compat_name(old: &str) -> String {
    reserved("_ruin_compat_", old)
}

/// The name the placeholder table is swapped out to on MySQL.
pub fn placeholder_name(new: &str) -> String {
    reserved("_ruin_placeholder_", new)
}

/// The name the view is swapped out to by a MySQL rollback.
pub fn drop_name(old: &str) -> String {
    reserved("_ruin_drop_", old)
}

/// The compatibility view for `table` under `old`: every column, in table order, quoted for the
/// dialect.
pub fn derive_view(dialect: &dyn Dialect, table: &Table, old: &str, feature: &str) -> View {
    let columns: Vec<String> = table.columns.keys().map(|c| dialect.quote_ident(c)).collect();
    View {
        name: old.to_string(),
        sql: format!("SELECT {} FROM {}", columns.join(", "), dialect.quote_ident(&table.name)),
        depends_on: vec![table.name.clone()],
        casts: Vec::new(),
        attributes: None,
        compat: Some(Compat {
            table: table.name.clone(),
            feature: feature.to_string(),
            columns: table
                .columns
                .values()
                .map(|c| CompatColumn {
                    name: c.name.clone(),
                    default: c.default.clone(),
                    nullable: c.nullable,
                    generated: c.is_generated(),
                })
                .collect(),
            key: table.primary_key.as_ref().map(|pk| pk.columns.clone()).unwrap_or_default(),
        }),
    }
}

/// What [`resolve`] found to do.
#[derive(Debug, Default)]
pub struct Resolved {
    /// To run first, with the renames.
    pub ops: Vec<LogicalOp>,
    /// For plan output.
    pub notes: Vec<String>,
}

/// Lines up the tables a table-level `replaces` renames, before diffing (as `renames` does for
/// `renamed_from`): adds each compatibility view to `desired` where its stage has one, applies
/// the rename (or its rollback) to `current`, so the differ sees matching names, and returns the
/// operations that make it. An apply interrupted mid-rename (MySQL) is finished, or undone where
/// the feature is now at off.
pub fn resolve(current: &mut Schema, desired: &mut Schema, dialect: &dyn Dialect) -> Result<Resolved> {
    let mut out = Resolved::default();
    let transactional = dialect.capabilities().transactional_ddl;
    let follow = dialect.capabilities().grants_follow_objects;
    for r in desired.table_replaces.clone() {
        // Under either name, or switched off: nothing to rename.
        if !desired.tables.contains_key(&r.new) && !desired.tables.contains_key(&r.old) {
            continue;
        }
        if r.has_view() {
            let Some(table) = desired.tables.get(&r.new) else { continue };
            if desired.views.get(&r.old).is_some_and(|v| v.compat.is_none()) {
                return Err(Error::Schema(format!(
                    "view {}: {} replaces table {} (feature {}), whose compatibility view takes that name; \
                     rename the view",
                    r.old, r.new, r.old, r.feature
                )));
            }
            if dialect.name() == "sqlite" && table.primary_key.is_none() {
                return Err(Error::Schema(format!(
                    "table {}: replaces table {} (feature {}), but has no primary key: on SQLite writes go \
                     through the compatibility view's INSTEAD OF triggers, which find the row to update or \
                     delete by its primary key. Declare one first",
                    r.new, r.old, r.feature
                )));
            }
            for kind in [crate::ignore::ObjectKind::Table, crate::ignore::ObjectKind::View] {
                if desired.ignore.matches(kind, &r.old) {
                    return Err(Error::Schema(format!(
                        "an ignore rule matches {}, the compatibility view of feature {} while it is in flight; \
                         narrow the rule",
                        r.old, r.feature
                    )));
                }
            }
            let view = derive_view(dialect, table, &r.old, &r.feature);
            desired.views.insert(r.old.clone(), view);
        }

        // Views naming the table qualified with the managed schema (`public.users`): the schema
        // files' loading rewrote the unqualified names, but only the database knows which
        // qualifier is this schema's.
        if let Some(ns) = current.namespace.clone() {
            let (from, to) = if r.stage >= Stage::Expand { (&r.old, &r.new) } else { (&r.new, &r.old) };
            for view in desired.views.values_mut().filter(|v| v.compat.is_none()) {
                if let Some(sql) = crate::views::rename_table_in_view(
                    &view.sql,
                    from,
                    to,
                    crate::views::InSchema::Named(&ns, crate::views::Fold::of(dialect.name())),
                ) {
                    view.sql = sql;
                }
            }
        }
        let has_table = |s: &Schema, n: &str| s.tables.contains_key(n);
        let has_view = |s: &Schema, n: &str| s.views.contains_key(n);
        let forward = r.stage >= Stage::Expand;
        let started = current.table_replaces_started.iter().find(|s| s.old == r.old).cloned();
        let mut resumed = false;
        if let Some(st) = started.filter(|_| !transactional) {
            let finish = |drop_view: Option<String>, drop_table: Option<String>| LogicalOp::FinishSwap {
                started: st.clone(),
                drop_view,
                drop_table,
            };
            let (old_t, new_t, old_v) =
                (has_table(current, &r.old), has_table(current, &r.new), has_view(current, &r.old));
            if !st.rollback && old_t && !new_t {
                // Stopped before the placeholder: start again, or just forget it.
                if !forward {
                    out.ops.push(finish(Some(compat_name(&r.old)), None));
                    resumed = true;
                }
            } else if !st.rollback && old_t && new_t {
                // The placeholder is there, not swapped in yet.
                let (old_cols, new_cols) = (columns_of(current, &r.old), columns_of(current, &r.new));
                if old_cols != new_cols {
                    return Err(Error::Schema(format!(
                        "feature {}: _ruin_meta records a rename of {} to {} in progress, but table {} is not \
                         shaped like {} (columns {} against {}), so it is not the placeholder ruin created; \
                         inspect it, then drop it or the record ({}) by hand",
                        r.feature,
                        r.old,
                        r.new,
                        r.new,
                        r.old,
                        new_cols.join(", "),
                        old_cols.join(", "),
                        meta_key(&r.old)
                    )));
                }
                current.tables.remove(&r.new);
                resumed = true;
                if forward {
                    let Some(view) = swap_view(current, desired, &r, dialect) else {
                        return Err(Error::Schema(format!(
                            "feature {}: an interrupted rename of {} to {} must finish at expand first; set the \
                             feature to expand",
                            r.feature, r.old, r.new
                        )));
                    };
                    out.ops.push(LogicalOp::RenameToView {
                        from: r.old.clone(),
                        to: r.new.clone(),
                        view: view.clone(),
                        resume: SwapResume::Placeholder,
                    });
                    rename_table(current, &r.old, &r.new, follow);
                    current.views.insert(r.old.clone(), view);
                } else {
                    out.ops.push(finish(Some(compat_name(&r.old)), Some(r.new.clone())));
                }
            } else if !st.rollback && new_t && old_v && !old_t {
                // Swapped in: what is left is the placeholder and the record.
                out.ops.push(finish(None, Some(placeholder_name(&r.new))));
            } else if st.rollback && new_t && old_v && !old_t {
                // Not swapped out yet: a rollback to off does it again; otherwise forget it.
                if forward {
                    out.ops.push(finish(None, None));
                }
            } else if st.rollback && old_t && !new_t {
                out.ops.push(finish(Some(drop_name(&r.old)), None));
            } else {
                return Err(Error::Schema(format!(
                    "feature {}: _ruin_meta records a rename of {} to {} in progress ({}), but the database has \
                     neither stage of it (table {}: {}, table {}: {}, view {}: {}); inspect it, then delete the \
                     record by hand",
                    r.feature,
                    r.old,
                    r.new,
                    meta_key(&r.old),
                    r.old,
                    old_t,
                    r.new,
                    new_t,
                    r.old,
                    old_v
                )));
            }
        }
        if resumed {
            continue;
        }

        let (old_t, new_t) = (has_table(current, &r.old), has_table(current, &r.new));
        match (old_t, new_t) {
            (true, true) => {
                return Err(Error::Schema(format!(
                    "feature {}: table {} replaces table {}, but the database has both; drop or rename one",
                    r.feature, r.new, r.old
                )));
            }
            (false, false) if !current.tables.is_empty() => {
                return Err(Error::Schema(format!(
                    "feature {}: table {} replaces table {}, but the database has neither. Check `replaces {{ \
                     table = table.<name> }}` names the existing table",
                    r.feature, r.new, r.old
                )));
            }
            (true, false) if forward => {
                if !dialect.capabilities().grants_follow_objects {
                    let unmanaged: Vec<&str> = current
                        .grants
                        .iter()
                        .filter(|g| g.object == r.old && !desired.roles.contains_key(&g.role))
                        .filter(|g| current.roles.get(&g.role).is_none_or(|role| !role.managed))
                        .map(|g| g.role.as_str())
                        .collect::<std::collections::BTreeSet<_>>()
                        .into_iter()
                        .collect();
                    if !unmanaged.is_empty() {
                        out.notes.push(format!(
                            "feature {}: {} hold privileges on {}, which stay with the name (the compatibility \
                             view), and {} won't have them; ruin doesn't manage these roles, so if the new app \
                             version connects as one of them, grant it on {} too",
                            r.feature,
                            unmanaged.join(", "),
                            r.old,
                            r.new,
                            r.new
                        ));
                    }
                }
                match swap_view(current, desired, &r, dialect) {
                    Some(view) => {
                        out.ops.push(LogicalOp::RenameToView {
                            from: r.old.clone(),
                            to: r.new.clone(),
                            view: view.clone(),
                            resume: SwapResume::Start,
                        });
                        rename_table(current, &r.old, &r.new, follow);
                        current.views.insert(r.old.clone(), view);
                    }
                    // Straight to contract (an empty database, or forced): no view to make.
                    None => {
                        out.ops.push(LogicalOp::RenameTable { from: r.old.clone(), to: r.new.clone() });
                        // A plain rename: `roles::plan` puts privileges back on the name.
                        rename_table(current, &r.old, &r.new, true);
                    }
                }
            }
            (false, true) if !forward => match current.views.remove(&r.old) {
                Some(mut view) => {
                    view.compat.get_or_insert_with(|| compat_of(current, &r, dialect));
                    out.ops.push(LogicalOp::RenameFromView {
                        from: r.new.clone(),
                        to: r.old.clone(),
                        view,
                        views_first: !transactional,
                    });
                    rename_table(current, &r.new, &r.old, follow);
                }
                None => {
                    out.ops.push(LogicalOp::RenameTable { from: r.new.clone(), to: r.old.clone() });
                    rename_table(current, &r.new, &r.old, true);
                }
            },
            _ => {}
        }
        // A view under the old name next to the renamed table is the compatibility view.
        if has_table(current, &r.new) && current.views.get(&r.old).is_some_and(|v| v.compat.is_none()) {
            let compat = compat_of(current, &r, dialect);
            if let Some(view) = current.views.get_mut(&r.old) {
                view.compat = Some(compat);
            }
        }
    }
    Ok(out)
}

/// The view a rename puts under the old name: the table's columns as they are when it runs
/// (the plan's other changes come after it; a column one adds then replaces the view).
fn swap_view(current: &Schema, desired: &Schema, r: &TableReplace, dialect: &dyn Dialect) -> Option<View> {
    if !r.has_view() || !desired.views.contains_key(&r.old) {
        return None;
    }
    let mut table = current.tables.get(&r.old)?.clone();
    table.name = r.new.clone();
    Some(derive_view(dialect, &table, &r.old, &r.feature))
}

fn compat_of(current: &Schema, r: &TableReplace, dialect: &dyn Dialect) -> Compat {
    match current.tables.get(&r.new) {
        Some(t) => derive_view(dialect, t, &r.old, &r.feature).compat.expect("derived"),
        None => {
            Compat { table: r.new.clone(), feature: r.feature.clone(), columns: Vec::new(), key: Vec::new() }
        }
    }
}

fn columns_of(schema: &Schema, table: &str) -> Vec<String> {
    schema.tables.get(table).map(|t| t.columns.keys().cloned().collect()).unwrap_or_default()
}

fn rename_table(schema: &mut Schema, old: &str, new: &str, follow: bool) {
    let grants = schema.grants.clone();
    crate::renames::rename_table(schema, old, new);
    // Where privileges stay on a name (MySQL), the old name's now apply to the view (or, back,
    // the table), and the new name keeps its own.
    if !follow {
        schema.grants = grants;
    }
}

/// Refuses a plan that takes a name away (contract's drop of a compatibility view, a rollback's
/// rename back to the old name) while a view it leaves or creates still reads that name: the view
/// would break (on MySQL, be lost, the plan having committed its drops). The schema files'
/// views are rewritten to the name the table has at each stage; this catches any they missed.
pub fn refuse_stranded_views(
    logical: &crate::logical::LogicalPlan,
    desired: &Schema,
    namespace: crate::views::InSchema<'_>,
) -> Result<()> {
    let recreated: std::collections::BTreeSet<&str> = logical
        .ops()
        .filter_map(|op| match op {
            LogicalOp::CreateView { view } => Some(view.name.as_str()),
            _ => None,
        })
        .collect();
    let gone: Vec<(&str, &str)> = logical
        .ops()
        .filter_map(|op| match op {
            LogicalOp::DropView { view }
                if view.compat.is_some() && !recreated.contains(view.name.as_str()) =>
            {
                Some((view.name.as_str(), view.compat.as_ref().map_or("", |c| c.feature.as_str())))
            }
            LogicalOp::RenameFromView { from, view, .. } => {
                Some((from.as_str(), view.compat.as_ref().map_or("", |c| c.feature.as_str())))
            }
            // A forced rollback from contract renames the table straight back.
            LogicalOp::RenameTable { from, to } => desired
                .table_replaces
                .iter()
                .find(|r| r.new == *from && r.old == *to)
                .map(|r| (from.as_str(), r.feature.as_str())),
            _ => None,
        })
        .collect();
    // A rebuild's swap takes the shadow's name away (a swap back the old table's), and the old
    // table goes after `feature finish`.
    let taken: Vec<(String, String)> =
        logical.ops().filter_map(crate::table_copy::names_taken_away).collect();
    let gone: Vec<(&str, &str)> =
        gone.into_iter().chain(taken.iter().map(|(n, f)| (n.as_str(), f.as_str()))).collect();
    for (name, feature) in gone {
        for view in desired.views.values().filter(|v| v.compat.is_none()) {
            let reads = match crate::views::reads_table(&view.sql, name, namespace) {
                Some(reads) => reads,
                None => crate::views::names_word(&view.sql, name),
            };
            if reads {
                return Err(Error::Schema(format!(
                    "view {}: still reads {name}, which this plan takes away (feature {feature}), so the view would \
                     break; write it against the name the table has at this stage (unparseable SQL is matched by \
                     word, so a column alias or string spelled like the table counts too)",
                    view.name
                )));
            }
        }
    }
    Ok(())
}

/// What writing through the compatibility view does differently from writing to the table, on
/// `dialect`, for the plan to list with the expand step.
pub fn limits(dialect: &str, view: &View) -> Vec<String> {
    let old = &view.name;
    let table = view.compat.as_ref().map(|c| c.table.as_str()).unwrap_or_default();
    match dialect {
        "postgres" => vec![format!(
            "through {old}: TRUNCATE fails (\"is not a table\"), and so does COPY {old} FROM (use INSERT, or COPY \
             {table})"
        )],
        "mysql" => {
            vec![format!("through {old}: TRUNCATE fails (ERROR 1146); use DELETE, or TRUNCATE {table}")]
        }
        "sqlite" => {
            let mut out = vec![format!(
                "sqlite: writes through {old} go through INSTEAD OF triggers: they report 0 changed rows (ORMs \
                 checking row counts see a stale row), RETURNING gives NULL and last_insert_rowid() isn't set, \
                 and UPSERT is refused (INSERT OR REPLACE works)"
            )];
            let compat = view.compat.as_ref();
            let defaulted: Vec<&str> = compat
                .into_iter()
                .flat_map(|c| &c.columns)
                .filter(|c| !c.generated && c.default.is_some() && c.nullable)
                .map(|c| c.name.as_str())
                .collect();
            if !defaulted.is_empty() {
                out.push(format!(
                    "sqlite: an insert through {old} that leaves out {} stores NULL, not the column's default (a \
                     trigger can't tell an omitted column from an explicit NULL)",
                    defaulted.join(", ")
                ));
            }
            if compat
                .into_iter()
                .flat_map(|c| &c.columns)
                .any(|c| !c.generated && c.default.is_some() && !c.nullable)
            {
                out.push(format!(
                    "sqlite: an explicit NULL inserted through {old} into a NOT NULL column with a default gets the \
                     default instead of an error"
                ));
            }
            out
        }
        _ => Vec::new(),
    }
}

/// The progress records `_ruin_meta` holds (see [`Started`]).
pub fn read_started(db: &mut dyn crate::dialect::Database) -> Result<Vec<Started>> {
    let mut out = Vec::new();
    for (key, json) in db.read_meta_prefix(META_PREFIX)? {
        // Cleared records are written empty where deleting isn't possible.
        if json.trim().is_empty() {
            continue;
        }
        out.push(
            serde_json::from_str(&json)
                .map_err(|e| Error::Database(format!("corrupt {}.{key}: {e}", crate::state::META_TABLE)))?,
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_names_fit_identifier_limits() {
        assert_eq!(compat_name("users"), "_ruin_compat_users");
        let long = "x".repeat(60);
        let a = placeholder_name(&long);
        assert!(a.len() <= 64, "{a}");
        assert_ne!(a, placeholder_name(&format!("{}y", "x".repeat(59))));
    }
}
