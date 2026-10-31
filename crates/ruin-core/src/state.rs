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
use crate::lifecycle::Stages;
use crate::physical::ExecReport;
use crate::planner::Plan;
use crate::schema::Schema;

pub const META_TABLE: &str = "_ruin_meta";

/// Portable DDL for the metadata table (SQLite, Postgres and MySQL all accept it).
pub const META_DDL: &str =
    "CREATE TABLE IF NOT EXISTS _ruin_meta (key VARCHAR(255) PRIMARY KEY, value TEXT NOT NULL)";

const EXPRESSIONS_KEY: &str = "expressions";
const FEATURES_KEY: &str = "features";

/// Expressions as written in HCL: column defaults keyed by `table.column`, checks keyed by
/// `table.check_name`, view queries keyed by view name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpressionSources {
    #[serde(default)]
    pub defaults: BTreeMap<String, String>,
    #[serde(default)]
    pub checks: BTreeMap<String, String>,
    /// Keyed by view name.
    #[serde(default)]
    pub views: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recorded {
    pub source: String,
    pub rendered: String,
}

/// Keyed like [`ExpressionSources`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpressionMeta {
    #[serde(default)]
    pub defaults: BTreeMap<String, Recorded>,
    #[serde(default)]
    pub checks: BTreeMap<String, Recorded>,
    #[serde(default)]
    pub views: BTreeMap<String, Recorded>,
}

fn key(table: &str, item: &str) -> String {
    format!("{table}.{item}")
}

/// Every default and check expression in `schema`, as written.
pub fn expression_sources(schema: &Schema) -> ExpressionSources {
    let mut sources = ExpressionSources::default();
    for t in schema.tables.values() {
        for c in t.columns.values() {
            if let Some(d) = &c.default {
                sources.defaults.insert(key(&t.name, &c.name), d.clone());
            }
        }
        for check in t.checks.values() {
            sources.checks.insert(key(&t.name, &check.name), check.expr.clone());
        }
    }
    for v in schema.views.values() {
        sources.views.insert(v.name.clone(), v.sql.clone());
    }
    sources
}

/// Replaces rendered expressions that still match their recording with the recorded source.
pub fn reconcile(schema: &mut Schema, meta: &ExpressionMeta) {
    let restore = |recorded: Option<&Recorded>, live: &mut String| {
        if let Some(rec) = recorded
            && *live == rec.rendered
        {
            *live = rec.source.clone();
        }
    };
    for table in schema.tables.values_mut() {
        for col in table.columns.values_mut() {
            if let Some(default) = &mut col.default {
                restore(meta.defaults.get(&key(&table.name, &col.name)), default);
            }
        }
        for check in table.checks.values_mut() {
            restore(meta.checks.get(&key(&table.name, &check.name)), &mut check.expr);
        }
    }
    for view in schema.views.values_mut() {
        restore(meta.views.get(&view.name), &mut view.sql);
    }
}

/// Pairs each source with how the engine rendered it in `introspected` (the raw, unreconciled
/// schema read right after applying).
pub fn record(sources: &ExpressionSources, introspected: &Schema) -> ExpressionMeta {
    let mut meta = ExpressionMeta::default();
    let pair =
        |source: &String, rendered: &String| Recorded { source: source.clone(), rendered: rendered.clone() };
    for table in introspected.tables.values() {
        for col in table.columns.values() {
            let k = key(&table.name, &col.name);
            if let (Some(source), Some(rendered)) = (sources.defaults.get(&k), &col.default) {
                meta.defaults.insert(k, pair(source, rendered));
            }
        }
        for check in table.checks.values() {
            let k = key(&table.name, &check.name);
            if let Some(source) = sources.checks.get(&k) {
                meta.checks.insert(k, pair(source, &check.expr));
            }
        }
    }
    for view in introspected.views.values() {
        if let Some(source) = sources.views.get(&view.name) {
            meta.views.insert(view.name.clone(), pair(source, &view.sql));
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

/// The lifecycle stage each feature has reached in this database (absent means `off`).
pub fn read_feature_stages(db: &mut dyn Database) -> Result<Stages> {
    match db.read_meta(FEATURES_KEY)? {
        None => Ok(Stages::new()),
        Some(json) => serde_json::from_str(&json)
            .map_err(|e| Error::Database(format!("corrupt {META_TABLE}.{FEATURES_KEY}: {e}"))),
    }
}

/// The live schema as ruin compares it: introspected, then reconciled with recorded expressions.
pub fn current_state(db: &mut dyn Database) -> Result<Schema> {
    let mut schema = db.introspect()?;
    let meta = read_expression_meta(db)?;
    reconcile(&mut schema, &meta);
    Ok(schema)
}

/// Executes a plan, then records how the engine rendered the plan's expressions and the
/// lifecycle stages it moved to.
///
/// The record is written after the DDL commits. If writing it fails, the schema change has still
/// happened; the next plan may show cosmetic default changes, and applying them re-records.
pub fn apply(db: &mut dyn Database, plan: &Plan) -> Result<ExecReport> {
    let report = db.execute(&plan.physical)?;
    let introspected = db.introspect()?;
    let meta = record(&plan.expression_sources, &introspected);
    let json = serde_json::to_string(&meta).expect("meta serializes");
    db.write_meta(EXPRESSIONS_KEY, &json)?;
    let stages = serde_json::to_string(&plan.feature_stages).expect("stages serialize");
    db.write_meta(FEATURES_KEY, &stages)?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{Column, Table};
    use crate::types::LogicalType;

    fn schema_with_default(default: &str) -> Schema {
        let col = Column { default: Some(default.into()), ..Column::new("code", LogicalType::Text) };
        let mut table = Table::new("t");
        table.columns.insert("code".to_string(), col);
        Schema { tables: BTreeMap::from([("t".to_string(), table)]), ..Default::default() }
    }

    #[test]
    fn recorded_rendering_maps_back_to_source() {
        let desired = schema_with_default("'a' || 'b'");
        let introspected = schema_with_default("('a'::text || 'b'::text)");
        let meta = record(&expression_sources(&desired), &introspected);

        let mut live = introspected.clone();
        reconcile(&mut live, &meta);
        assert_eq!(live, desired);
    }

    #[test]
    fn changed_rendering_is_left_alone() {
        let desired = schema_with_default("'a' || 'b'");
        let meta = record(&expression_sources(&desired), &schema_with_default("('a'::text || 'b'::text)"));

        let mut live = schema_with_default("'zz'::text");
        reconcile(&mut live, &meta);
        assert_eq!(live.tables["t"].columns["code"].default.as_deref(), Some("'zz'::text"));
    }
}
