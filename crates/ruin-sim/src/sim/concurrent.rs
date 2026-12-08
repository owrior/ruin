//! Application writes while a plan runs: at every point where the plan has committed and is
//! about to continue, the application inserts, updates and deletes rows, as one still running
//! against the old schema (and soon the new one) would.
//!
//! Only writes valid under both schemas are made, so they must succeed whatever state between
//! the two the plan has reached: an old application that keeps working through a migration is
//! the promise. The model takes each write; after the apply its rows must equal the database's,
//! so a write lost or changed by a statement racing it (a copy, a rebuild, a default set after
//! a column was added) fails the run.

use std::fmt::Write as _;

use ruin_core::{Database, LogicalType, Schema, Table};

use super::{Model, Row, is_text, literal_value, mentions, upper_bound};
use crate::prng::{Prng, ratio};
use crate::recorder::Between;

pub(super) struct Writer<'a> {
    pub prng: &'a mut Prng,
    pub old: &'a Schema,
    pub cand: &'a mut Model,
    pub counter: &'a mut u64,
    pub next_id: &'a mut i64,
    /// Writes at each point, at most.
    pub max: u64,
    pub writes: u64,
    /// What ran, after which statement, for a failure's report.
    pub log: Vec<String>,
    /// The rows this writer may touch: ids with `id % owners.0 == owners.1` (writer threads own
    /// disjoint rows, so the outcome doesn't depend on how they interleave). New ids step by
    /// `owners.0`.
    pub owners: (i64, i64),
    /// Rows written, by table and id.
    pub touched: Vec<(String, i64)>,
}

impl Between for Writer<'_> {
    fn between(&mut self, db: &mut dyn Database, after: &str) -> Result<(), String> {
        let n = self.prng.int_inclusive(self.max);
        let mut sql = String::new();
        for _ in 0..n {
            if let Some(s) = self.write() {
                let _ = writeln!(sql, "{s};");
                self.writes += 1;
            }
        }
        if sql.is_empty() {
            return Ok(());
        }
        self.log.push(format!("after: {after}\n{sql}"));
        if self.log.len() > 6 {
            self.log.remove(0);
        }
        db.execute_script(&sql).map_err(|e| format!("{e}\nafter: {after}\n{sql}"))
    }
}

impl Writer<'_> {
    /// One write valid under both schemas, applied to the model; `None` if none was possible.
    pub(super) fn write(&mut self) -> Option<String> {
        let tables: Vec<String> = self
            .cand
            .schema
            .tables
            .values()
            .filter(|t| self.old.tables.contains_key(&t.name))
            .map(|t| t.name.clone())
            .collect();
        if tables.is_empty() {
            return None;
        }
        // Mostly the tables the plan changes: writes elsewhere race nothing.
        let changed: Vec<String> =
            tables.iter().filter(|t| self.old.tables[*t] != self.cand.schema.tables[*t]).cloned().collect();
        let pool = if !changed.is_empty() && self.prng.chance(ratio(3, 4)) { &changed } else { &tables };
        let table = self.prng.pick(pool).clone();
        match self.prng.index(4) {
            0 | 1 => self.insert(&table),
            2 => self.update(&table),
            _ => self.delete(&table),
        }
    }

    fn tables(&self, name: &str) -> (&Table, &Table) {
        (&self.old.tables[name], &self.cand.schema.tables[name])
    }

    /// Columns in both schemas under the same name: the ones the application writes. (A table or
    /// column renamed this round is in one schema under each name; `renamed_from` itself stays.)
    fn shared(&self, table: &str) -> Vec<String> {
        let (old, new) = self.tables(table);
        new.columns
            .values()
            .filter(|c| c.name != "id" && old.columns.get(&c.name).is_some_and(|o| !o.is_generated()))
            .filter(|c| !c.is_generated())
            .map(|c| c.name.clone())
            .collect()
    }

    /// An insert gives the shared columns and leaves the rest to the engine: possible when every
    /// column only one schema has takes a default every check (in either schema) admits, or NULL,
    /// renames don't move a default between columns, and no unique index (in either schema)
    /// covers a column the insert leaves out: every new row would get the same default.
    fn insertable(&self, table: &str) -> bool {
        let (old, new) = self.tables(table);
        // A check can reject a default (`c < 1` with `DEFAULT 5`): the schema allows it, and only
        // inserts that leave the column out find out.
        let fills = |c: &ruin_core::Column| match &c.default {
            None => c.nullable,
            Some(d) => [old, new].iter().all(|t| default_admitted(t, &c.name, d)),
        };
        let old_only: Vec<_> = old.columns.values().filter(|c| !new.columns.contains_key(&c.name)).collect();
        let new_only: Vec<_> = new.columns.values().filter(|c| !old.columns.contains_key(&c.name)).collect();
        let omitted = |name: &str| old_only.iter().chain(&new_only).any(|c| c.name == name);
        // A table keyed by its parent's id (a split's child) takes its parents' ids, not fresh ones.
        let keyed_by_parent = [old, new].iter().any(|t| t.foreign_keys.iter().any(|fk| fk.columns == ["id"]));
        !keyed_by_parent
            && old_only.iter().all(|c| fills(c))
            && new_only.iter().all(|c| fills(c) && c.renamed_from.is_empty())
            && ![old, new].iter().any(|t| {
                t.indexes.values().any(|i| i.unique && i.referenced_columns().iter().any(|r| omitted(r)))
                    || t.uniques.values().any(|u| u.columns.iter().any(|r| omitted(r)))
            })
    }

    /// A value for a shared column valid under both schemas, as the database reads it back
    /// (`Some(None)` is NULL); `None` if there is none.
    fn value(&mut self, table: &str, col: &str) -> Option<Option<String>> {
        let (old, new) = self.tables(table);
        let nullable = old.columns[col].nullable && new.columns[col].nullable;
        let ty = new.columns[col].ty.clone();
        // A column whose type the plan changes: no value is sure to suit both while it runs.
        if old.columns[col].ty != ty {
            return nullable.then_some(None);
        }
        let bound = [old, new]
            .iter()
            .flat_map(|t| t.checks.values())
            .filter_map(|ck| upper_bound(&ck.expr, col))
            .min();
        let refs: Vec<String> = [old, new]
            .iter()
            .flat_map(|t| &t.foreign_keys)
            .filter(|fk| fk.columns.iter().any(|c| c == col))
            .map(|fk| fk.ref_table.clone())
            .collect();
        if !refs.is_empty() {
            // A parent in every referenced table (in both schemas), within the checks.
            let in_both =
                |r: &String| self.old.tables.contains_key(r) && self.cand.schema.tables.contains_key(r);
            let parents: Vec<i64> = if refs.iter().all(in_both) {
                let first: Vec<i64> =
                    self.cand.rows.get(&refs[0]).map(|r| r.keys().copied().collect()).unwrap_or_default();
                first
                    .into_iter()
                    .filter(|id: &i64| {
                        refs.iter().all(|r| self.cand.rows.get(r).is_some_and(|rows| rows.contains_key(id)))
                    })
                    .filter(|id| bound.is_none_or(|k| *id < k))
                    .collect()
            } else {
                Vec::new()
            };
            if parents.is_empty() || (nullable && self.prng.chance(ratio(1, 4))) {
                return nullable.then_some(None);
            }
            return Some(Some(self.prng.pick(&parents).to_string()));
        }
        if nullable && self.prng.chance(ratio(1, 5)) {
            return Some(None);
        }
        // An enum value both schemas admit (renamed and removed values aren't).
        if let LogicalType::Enum { name } = &ty {
            let values: Vec<String> = match (self.old.enums.get(name), self.cand.schema.enums.get(name)) {
                (Some(a), Some(b)) => a.values.iter().filter(|v| b.values.contains(v)).cloned().collect(),
                _ => Vec::new(),
            };
            if values.is_empty() {
                return nullable.then_some(None);
            }
            return Some(Some(self.prng.pick(&values).clone()));
        }
        if matches!(ty, LogicalType::Int { .. }) {
            let max = bound.unwrap_or(1000);
            if max <= 0 {
                return nullable.then_some(None);
            }
            return Some(Some(self.prng.int_inclusive((max - 1) as u64).to_string()));
        }
        debug_assert!(is_text(&ty));
        *self.counter += 1;
        Some(Some(super::text_value(&ty, *self.counter)))
    }

    fn sql_value(&self, table: &str, col: &str, v: &Option<String>) -> String {
        match v {
            None => "NULL".into(),
            Some(s) if matches!(self.cand.schema.tables[table].columns[col].ty, LogicalType::Int { .. }) => {
                s.clone()
            }
            Some(s) => format!("'{}'", s.replace('\'', "''")),
        }
    }

    fn insert(&mut self, table: &str) -> Option<String> {
        if !self.insertable(table) {
            return None;
        }
        let id = *self.next_id;
        let mut row = Row::new();
        row.insert("id".into(), Some(id.to_string()));
        for col in self.shared(table) {
            let v = self.value(table, &col)?;
            row.insert(col, v);
        }
        let cols: Vec<String> = row.keys().cloned().collect();
        let vals: Vec<String> = row.iter().map(|(c, v)| self.sql_value(table, c, v)).collect();
        let sql = format!("INSERT INTO {table} ({}) VALUES ({})", cols.join(", "), vals.join(", "));
        // Columns new to the table hold their default, whether the row came before or after the
        // plan added them.
        let (old, new) = self.tables(table);
        for c in new.columns.values().filter(|c| !old.columns.contains_key(&c.name)) {
            row.insert(c.name.clone(), c.default.as_deref().map(literal_value));
        }
        *self.next_id += self.owners.0;
        self.touched.push((table.to_string(), id));
        self.cand.rows.entry(table.to_string()).or_default().insert(id, row);
        Some(sql)
    }

    /// The table's rows this writer owns.
    fn owned(&self, table: &str) -> Vec<i64> {
        let (n, k) = self.owners;
        self.cand
            .rows
            .get(table)
            .map(|r| r.keys().copied().filter(|id| id.rem_euclid(n) == k).collect())
            .unwrap_or_default()
    }

    fn update(&mut self, table: &str) -> Option<String> {
        let ids = self.owned(table);
        let cols = self.shared(table);
        if ids.is_empty() || cols.is_empty() {
            return None;
        }
        let id = *self.prng.pick(&ids);
        let col = self.prng.pick(&cols).clone();
        let v = self.value(table, &col)?;
        let sql = format!("UPDATE {table} SET {col} = {} WHERE id = {id}", self.sql_value(table, &col, &v));
        self.cand.rows.get_mut(table).expect("has rows").get_mut(&id).expect("has row").insert(col, v);
        self.touched.push((table.to_string(), id));
        Some(sql)
    }

    /// Deletes only from tables no foreign key references in either schema, so no referential
    /// action has to be modelled mid-plan.
    fn delete(&mut self, table: &str) -> Option<String> {
        let referenced = [self.old, &self.cand.schema]
            .iter()
            .flat_map(|s| s.tables.values())
            .flat_map(|t| &t.foreign_keys)
            .any(|fk| fk.ref_table == table);
        let ids = self.owned(table);
        if referenced || ids.is_empty() {
            return None;
        }
        let id = *self.prng.pick(&ids);
        self.cand.rows.get_mut(table).expect("has rows").remove(&id);
        self.touched.push((table.to_string(), id));
        Some(format!("DELETE FROM {table} WHERE id = {id}"))
    }
}

/// Whether every check of `t` on `col` admits the default `default`: the simulator's checks are
/// `col >= 0` and `col < k`; any other check reading the column counts as rejecting it.
fn default_admitted(t: &Table, col: &str, default: &str) -> bool {
    let value = literal_value(default).parse::<i64>().ok();
    t.checks.values().filter(|ck| mentions(&ck.expr, col)).all(|ck| {
        let Some(v) = value else { return false };
        if ck.expr == format!("{col} >= 0") {
            v >= 0
        } else {
            upper_bound(&ck.expr, col).is_some_and(|k| v < k)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_can_reject_a_default() {
        let mut t = Table::new("t");
        assert!(default_admitted(&t, "c", "5"));
        t.checks.insert("a".into(), ruin_core::Check { name: "a".into(), expr: "c >= 0".into() });
        assert!(default_admitted(&t, "c", "5"));
        assert!(!default_admitted(&t, "c", "-1"));
        t.checks.insert("b".into(), ruin_core::Check { name: "b".into(), expr: "c < 1".into() });
        assert!(!default_admitted(&t, "c", "5"));
        assert!(default_admitted(&t, "c", "0"));
        assert!(default_admitted(&t, "d", "'x'"));
    }
}
