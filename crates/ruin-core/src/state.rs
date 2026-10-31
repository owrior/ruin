//! ruin's own bookkeeping, stored in the target database's `_ruin_meta` key/value table.
//!
//! **Expression tracking.** Engines rewrite expressions when storing them: Postgres turns
//! `'a' || 'b'` into `('a'::text || 'b'::text)`. Rather than teach ruin every engine's rewrite
//! rules (or spin up a shadow database), apply records each default twice: the *source* written
//! in HCL and the *rendered* form the engine reported back. When the live schema is read, a
//! default still matching its recorded rendering is replaced by its source, so desired and
//! current compare source to source. A default that no longer matches was changed outside ruin
//! and is left as-is, so it shows up as drift.
//!
//! Always read the database through [`current_state`] and apply plans through [`apply`] so this
//! stays consistent.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::dialect::Database;
use crate::error::{Error, Result};
use crate::planner::Plan;
use crate::schema::Schema;

pub const META_TABLE: &str = "_ruin_meta";

/// Portable DDL for the metadata table (SQLite, Postgres and MySQL all accept it).
pub const META_DDL: &str =
    "CREATE TABLE IF NOT EXISTS _ruin_meta (key VARCHAR(255) PRIMARY KEY, value TEXT NOT NULL)";

const EXPRESSIONS_KEY: &str = "expressions";

/// Column defaults as written in HCL, keyed by `table.column`.
pub type DefaultSources = BTreeMap<String, String>;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recorded {
    pub source: String,
    pub rendered: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpressionMeta {
    /// Keyed by `table.column`.
    pub defaults: BTreeMap<String, Recorded>,
}

fn key(table: &str, column: &str) -> String {
    format!("{table}.{column}")
}

/// Every column default in `schema`, as written.
pub fn default_sources(schema: &Schema) -> DefaultSources {
    schema
        .tables
        .values()
        .flat_map(|t| t.columns.values().filter_map(|c| Some((key(&t.name, &c.name), c.default.clone()?))))
        .collect()
}

/// Replaces rendered defaults that still match their recording with the recorded source.
pub fn reconcile(schema: &mut Schema, meta: &ExpressionMeta) {
    for table in schema.tables.values_mut() {
        for col in table.columns.values_mut() {
            let Some(rec) = meta.defaults.get(&key(&table.name, &col.name)) else { continue };
            if col.default.as_deref() == Some(rec.rendered.as_str()) {
                col.default = Some(rec.source.clone());
            }
        }
    }
}

/// Pairs each source with how the engine rendered it in `introspected` (the raw, unreconciled
/// schema read right after applying).
pub fn record(sources: &DefaultSources, introspected: &Schema) -> ExpressionMeta {
    let mut meta = ExpressionMeta::default();
    for table in introspected.tables.values() {
        for col in table.columns.values() {
            let k = key(&table.name, &col.name);
            if let (Some(source), Some(rendered)) = (sources.get(&k), &col.default) {
                meta.defaults.insert(k, Recorded { source: source.clone(), rendered: rendered.clone() });
            }
        }
    }
    meta
}

pub fn read_expression_meta(db: &mut dyn Database) -> Result<ExpressionMeta> {
    match db.read_meta(EXPRESSIONS_KEY)? {
        None => Ok(ExpressionMeta::default()),
        Some(json) => serde_json::from_str(&json)
            .map_err(|e| Error::Database(format!("corrupt {META_TABLE}.{EXPRESSIONS_KEY}: {e}"))),
    }
}

/// The live schema as ruin compares it: introspected, then reconciled with recorded expressions.
pub fn current_state(db: &mut dyn Database) -> Result<Schema> {
    let mut schema = db.introspect()?;
    let meta = read_expression_meta(db)?;
    reconcile(&mut schema, &meta);
    Ok(schema)
}

/// Executes a plan, then records how the engine rendered the plan's default expressions.
///
/// The record is written after the DDL commits. If writing it fails, the schema change has still
/// happened; the next plan may show cosmetic default changes, and applying them re-records.
pub fn apply(db: &mut dyn Database, plan: &Plan) -> Result<()> {
    db.execute(&plan.physical)?;
    let introspected = db.introspect()?;
    let meta = record(&plan.default_sources, &introspected);
    let json = serde_json::to_string(&meta).expect("meta serializes");
    db.write_meta(EXPRESSIONS_KEY, &json)
}

#[cfg(test)]
mod tests {
    use indexmap::IndexMap;

    use super::*;
    use crate::schema::{Column, Table};
    use crate::types::LogicalType;

    fn schema_with_default(default: &str) -> Schema {
        let col = Column {
            name: "code".into(),
            ty: LogicalType::Text,
            nullable: true,
            default: Some(default.into()),
            identity: false,
        };
        let table = Table {
            name: "t".into(),
            columns: IndexMap::from([("code".to_string(), col)]),
            primary_key: None,
            indexes: Default::default(),
            foreign_keys: Vec::new(),
        };
        Schema { tables: BTreeMap::from([("t".to_string(), table)]) }
    }

    #[test]
    fn recorded_rendering_maps_back_to_source() {
        let desired = schema_with_default("'a' || 'b'");
        let introspected = schema_with_default("('a'::text || 'b'::text)");
        let meta = record(&default_sources(&desired), &introspected);

        let mut live = introspected.clone();
        reconcile(&mut live, &meta);
        assert_eq!(live, desired);
    }

    #[test]
    fn changed_rendering_is_left_alone() {
        let desired = schema_with_default("'a' || 'b'");
        let meta = record(&default_sources(&desired), &schema_with_default("('a'::text || 'b'::text)"));

        let mut live = schema_with_default("'zz'::text");
        reconcile(&mut live, &meta);
        assert_eq!(live.tables["t"].columns["code"].default.as_deref(), Some("'zz'::text"));
    }
}
