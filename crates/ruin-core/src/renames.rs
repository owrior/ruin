//! Resolves `renamed_from` hints before diffing.
//!
//! Renames are applied to a copy of the current schema (tables, columns, and every key, index
//! and foreign key that mentions them), so the differ then sees matching names. Without this a
//! rename would diff as drop + create, losing data, and foreign keys pointing at a renamed table
//! would churn.

use indexmap::IndexMap;

use crate::error::{Error, Result};
use crate::logical::LogicalOp;
use crate::schema::Schema;

/// Returns the current schema with renames applied, and the rename operations to run first.
pub fn resolve_renames(current: &Schema, desired: &Schema) -> Result<(Schema, Vec<LogicalOp>)> {
    let mut renamed = current.clone();
    let mut ops = Vec::new();

    for want in desired.tables.values() {
        if renamed.tables.contains_key(&want.name) {
            continue;
        }
        let candidates: Vec<&String> = want
            .renamed_from
            .iter()
            .filter(|old| renamed.tables.contains_key(*old) && !desired.tables.contains_key(*old))
            .collect();
        match candidates.as_slice() {
            [] => {}
            [old] => {
                rename_table(&mut renamed, old, &want.name);
                ops.push(LogicalOp::RenameTable { from: (*old).clone(), to: want.name.clone() });
            }
            _ => return Err(ambiguous(&want.name, &candidates)),
        }
    }

    for want in desired.tables.values() {
        let Some(have) = renamed.tables.get(&want.name) else { continue };
        let mut column_renames = Vec::new();
        for col in want.columns.values() {
            if have.columns.contains_key(&col.name) {
                continue;
            }
            let candidates: Vec<&String> = col
                .renamed_from
                .iter()
                .filter(|old| have.columns.contains_key(*old) && !want.columns.contains_key(*old))
                .collect();
            match candidates.as_slice() {
                [] => {}
                [old] => column_renames.push(((*old).clone(), col.name.clone())),
                _ => return Err(ambiguous(&format!("{}.{}", want.name, col.name), &candidates)),
            }
        }
        for (old, new) in column_renames {
            rename_column(&mut renamed, &want.name, &old, &new);
            ops.push(LogicalOp::RenameColumn { table: want.name.clone(), from: old, to: new });
        }
    }

    Ok((renamed, ops))
}

fn ambiguous(target: &str, candidates: &[&String]) -> Error {
    let names: Vec<_> = candidates.iter().map(|s| s.as_str()).collect();
    Error::Schema(format!("{target}: renamed_from matches several existing names: {}", names.join(", ")))
}

pub fn rename_table(schema: &mut Schema, old: &str, new: &str) {
    if let Some(mut table) = schema.tables.remove(old) {
        table.name = new.to_string();
        schema.tables.insert(new.to_string(), table);
    }
    for fk in schema.tables.values_mut().flat_map(|t| t.foreign_keys.iter_mut()) {
        if fk.ref_table == old {
            fk.ref_table = new.to_string();
        }
    }
    // Triggers follow the table, keeping their names (see `lifecycle::adopt_sync_names`).
    for sync in schema.syncs.values_mut().filter(|s| s.table == old) {
        sync.table = new.to_string();
    }
    for dep in schema.views.values_mut().flat_map(|v| v.depends_on.iter_mut()) {
        if dep == old {
            *dep = new.to_string();
        }
    }
    // As on Postgres, where privileges follow the table (`roles::plan` puts them back on the old
    // name where they don't).
    schema.grants = std::mem::take(&mut schema.grants)
        .into_iter()
        .map(|g| if g.object == old { crate::schema::Grant { object: new.to_string(), ..g } } else { g })
        .collect();
}

fn rename_column(schema: &mut Schema, table_name: &str, old: &str, new: &str) {
    let swap = |cols: &mut Vec<String>| {
        for c in cols.iter_mut().filter(|c| *c == old) {
            *c = new.to_string();
        }
    };
    if let Some(table) = schema.tables.get_mut(table_name) {
        let columns = std::mem::take(&mut table.columns);
        table.columns = columns
            .into_iter()
            .map(|(name, mut col)| {
                if name == old {
                    col.name = new.to_string();
                    (new.to_string(), col)
                } else {
                    (name, col)
                }
            })
            .collect::<IndexMap<_, _>>();
        if let Some(pk) = &mut table.primary_key {
            swap(&mut pk.columns);
        }
        // Engines rewrite index expressions on RENAME COLUMN too; an expression ruin can't
        // rewrite is left as written, and the index is rebuilt.
        for index in table.indexes.values_mut() {
            *index = index.rename_column(old, new).unwrap_or_else(|| {
                index.map_columns(|c| if c == old { new.to_string() } else { c.to_string() })
            });
        }
        for unique in table.uniques.values_mut() {
            swap(&mut unique.columns);
        }
        // Engines rewrite check expressions on RENAME COLUMN; mirror that so checks don't churn.
        for check in table.checks.values_mut() {
            if let Some(renamed) = crate::views::rename_column_in_expr(&check.expr, old, new) {
                check.expr = renamed;
            }
        }
        // Likewise generation expressions.
        for g in table.columns.values_mut().filter_map(|c| c.generated.as_mut()) {
            if let Some(renamed) = crate::views::rename_column_in_expr(&g.expr, old, new) {
                g.expr = renamed;
            }
        }
        for fk in &mut table.foreign_keys {
            swap(&mut fk.columns);
        }
    }
    for fk in schema.tables.values_mut().flat_map(|t| t.foreign_keys.iter_mut()) {
        if fk.ref_table == table_name {
            swap(&mut fk.ref_columns);
        }
    }
}
