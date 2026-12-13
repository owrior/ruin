//! `_ruin_features`: the value of every feature, as applied to this database, for applications
//! to read (see `docs/design/feature-flags.md`).
//!
//! One row per declared feature: on/off features (`flag`, `on`/`off`), and lifecycle features
//! (`lifecycle`, the stage the database is at). `apply` writes the rows in one transaction with
//! ruin's own record of the stages (`_ruin_meta`), after the plan's schema changes, data steps and
//! backfills; flags turning off and lifecycle features moving back are written first, before the
//! schema changes, so an app stops using what the DDL removes before it goes. `updated_at` changes only when the value does.
//!
//! The table is a public contract: its columns are only ever added to, and values keep their
//! spelling. Rows of features no longer declared are left as they were (a finished lifecycle
//! feature stays at `contract`), so removing a declaration never flips what a running app sees.
//!
//! The table is also read back for planning (a row changed by hand is put back, and shows in the
//! plan), and its rows are part of the current schema's fingerprint, so a saved plan goes stale
//! when a flag is flipped in between.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::dialect::{Database, Dialect};
use crate::error::{Error, Result};
use crate::lifecycle::{Stage, Stages};

pub const TABLE: &str = "_ruin_features";

/// Portable DDL (SQLite, Postgres and MySQL all accept it). Text throughout, so the contract
/// reads the same on every engine: `updated_at` is ISO 8601 in UTC (`2026-11-02T10:15:00Z`).
pub const DDL: &str = "CREATE TABLE IF NOT EXISTS _ruin_features (\
name VARCHAR(255) NOT NULL PRIMARY KEY, \
kind VARCHAR(16) NOT NULL, \
value VARCHAR(16) NOT NULL, \
updated_at VARCHAR(32) NOT NULL)";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// On/off: `on` or `off`.
    Flag,
    /// Expand/migrate/contract: `off`, `expand`, `migrate` or `contract`.
    Lifecycle,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Flag => "flag",
            Kind::Lifecycle => "lifecycle",
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A feature's value as the table holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Value {
    pub kind: Kind,
    pub value: String,
}

impl Value {
    pub fn flag(on: bool) -> Self {
        Value { kind: Kind::Flag, value: if on { "on" } else { "off" }.to_string() }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.value)
    }
}

/// A row as read from the table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub kind: Kind,
    pub value: String,
    pub updated_at: String,
}

/// What the table should hold for the declared features: each flag's value, and each lifecycle
/// feature's stage (as the plan records it).
pub fn desired(flags: &BTreeMap<String, bool>, stages: &Stages) -> BTreeMap<String, Value> {
    let mut out: BTreeMap<String, Value> =
        flags.iter().map(|(n, on)| (n.clone(), Value::flag(*on))).collect();
    for (name, stage) in stages {
        out.insert(name.clone(), Value { kind: Kind::Lifecycle, value: stage.to_string() });
    }
    out
}

/// One row to write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub name: String,
    /// The row as it is (`None`: no row yet).
    pub from: Option<Value>,
    pub to: Value,
}

impl Change {
    /// Written before the schema changes, so apps stop using what the DDL removes before it goes:
    /// a flag going from on to off, or a lifecycle feature moving back a stage (or more). A new
    /// row is never one: no app saw a value before.
    pub fn before_ddl(&self) -> bool {
        let Some(from) = &self.from else { return false };
        match (from.kind, self.to.kind) {
            (Kind::Flag, Kind::Flag) => from.value == "on" && self.to.value == "off",
            (Kind::Lifecycle, Kind::Lifecycle) => {
                match (from.value.parse::<Stage>(), self.to.value.parse::<Stage>()) {
                    (Ok(from), Ok(to)) => to < from,
                    _ => false,
                }
            }
            _ => false,
        }
    }
}

impl fmt::Display for Change {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.from {
            None => write!(f, "+ {} ({}) = {}", self.name, self.to.kind, self.to),
            Some(from) if from.kind != self.to.kind => {
                write!(f, "~ {}: {} {} -> {} {}", self.name, from.kind, from, self.to.kind, self.to)
            }
            Some(from) => write!(f, "~ {} ({}): {} -> {}", self.name, self.to.kind, from, self.to),
        }
    }
}

/// The rows to write so the table holds `desired` (rows of other features are left alone).
pub fn changes(desired: &BTreeMap<String, Value>, recorded: &BTreeMap<String, Record>) -> Vec<Change> {
    desired
        .iter()
        .filter_map(|(name, want)| {
            let from = recorded.get(name).map(|r| Value { kind: r.kind, value: r.value.clone() });
            (from.as_ref() != Some(want)).then(|| Change { name: name.clone(), from, to: want.clone() })
        })
        .collect()
}

/// The rows of the table; empty when it doesn't exist yet. Rows ruin can't read (a kind it
/// doesn't know, edited by hand) are reported as an error naming the row.
pub fn read(db: &mut dyn Database) -> Result<BTreeMap<String, Record>> {
    if !db.has_table(TABLE)? {
        return Ok(BTreeMap::new());
    }
    let rows = db.query_rows("SELECT name, kind, value, updated_at FROM _ruin_features")?;
    let mut out = BTreeMap::new();
    for row in rows {
        let cell = |i: usize| row.get(i).cloned().flatten().unwrap_or_default();
        let name = cell(0);
        let kind = match cell(1).as_str() {
            "flag" => Kind::Flag,
            "lifecycle" => Kind::Lifecycle,
            other => {
                return Err(Error::Database(format!(
                    "{TABLE}: row {name} has kind `{other}` (ruin writes `flag` or `lifecycle`); fix or delete \
                     the row and apply again"
                )));
            }
        };
        out.insert(name, Record { kind, value: cell(2), updated_at: cell(3) });
    }
    Ok(out)
}

/// SQL writing `changes` at time `now`: one statement per row, for one transaction. The table
/// must exist ([`DDL`]).
pub fn write_sql(dialect: &dyn Dialect, changes: &[&Change], now: &str) -> String {
    let lit = |s: &str| dialect.quote_literal(s);
    let mut sql = String::new();
    for c in changes {
        let (name, kind, value, at) = (lit(&c.name), lit(c.to.kind.as_str()), lit(&c.to.value), lit(now));
        sql.push_str(&match c.from {
            None => format!(
                "INSERT INTO _ruin_features (name, kind, value, updated_at) VALUES ({name}, {kind}, {value}, {at});\n"
            ),
            Some(_) => format!(
                "UPDATE _ruin_features SET kind = {kind}, value = {value}, updated_at = {at} WHERE name {} {name};\n",
                dialect.catalog_op("=")
            ),
        });
    }
    sql
}

/// Writes `changes` in one transaction with ruin's own record of the lifecycle stages
/// (`_ruin_meta`, `stages` as JSON), which the lifecycle rows mirror.
pub fn write(db: &mut dyn Database, changes: &[&Change], stages: &str) -> Result<()> {
    // Outside the transaction: MySQL commits DDL on its own.
    db.execute_script(DDL)?;
    let sql = write_sql(db.dialect(), changes, &now());
    let record = |_| stages.to_string();
    db.run_step_unit(&crate::steps::StepUnit {
        sql: (!sql.is_empty()).then_some(sql.as_str()),
        single: false,
        check: None,
        key: crate::state::FEATURES_KEY,
        record: &record,
        retried: Default::default(),
    })?;
    Ok(())
}

fn now() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    crate::identity::rfc3339(secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(kind: Kind, value: &str) -> Record {
        Record { kind, value: value.into(), updated_at: "2026-11-01T10:00:00Z".into() }
    }

    #[test]
    fn desired_holds_flags_and_stages() {
        let flags = BTreeMap::from([("continuity".to_string(), true), ("async_vat".to_string(), false)]);
        let stages = BTreeMap::from([("email_rename".to_string(), Stage::Migrate)]);
        let d = desired(&flags, &stages);
        assert_eq!(d["continuity"], Value::flag(true));
        assert_eq!(d["async_vat"].value, "off");
        assert_eq!(d["email_rename"], Value { kind: Kind::Lifecycle, value: "migrate".into() });
    }

    #[test]
    fn only_differing_rows_change_and_undeclared_rows_stay() {
        let flags =
            BTreeMap::from([("a".to_string(), true), ("b".to_string(), false), ("c".to_string(), false)]);
        let d = desired(&flags, &Stages::new());
        let recorded = BTreeMap::from([
            ("a".to_string(), record(Kind::Flag, "off")),
            ("b".to_string(), record(Kind::Flag, "off")),
            ("finished".to_string(), record(Kind::Lifecycle, "contract")),
        ]);
        let changes = changes(&d, &recorded);
        let shown: Vec<String> = changes.iter().map(ToString::to_string).collect();
        assert_eq!(shown, ["~ a (flag): off -> on", "+ c (flag) = off"]);
        assert!(!changes[0].before_ddl() && !changes[1].before_ddl());
    }

    #[test]
    fn turning_a_flag_off_is_marked() {
        let d = desired(&BTreeMap::from([("a".to_string(), false)]), &Stages::new());
        let recorded = BTreeMap::from([("a".to_string(), record(Kind::Flag, "on"))]);
        assert!(changes(&d, &recorded)[0].before_ddl());
    }

    #[test]
    fn moving_a_lifecycle_feature_back_is_marked() {
        let at = |stage| desired(&BTreeMap::new(), &BTreeMap::from([("f".to_string(), stage)]));
        let recorded = BTreeMap::from([("f".to_string(), record(Kind::Lifecycle, "expand"))]);
        assert!(changes(&at(Stage::Off), &recorded)[0].before_ddl());
        assert!(!changes(&at(Stage::Migrate), &recorded)[0].before_ddl());
        // A new row, even at off, was never seen by an app.
        assert!(!changes(&at(Stage::Off), &BTreeMap::new())[0].before_ddl());
    }

    #[test]
    fn a_kind_change_says_so() {
        let d = desired(&BTreeMap::new(), &BTreeMap::from([("a".to_string(), Stage::Off)]));
        let recorded = BTreeMap::from([("a".to_string(), record(Kind::Flag, "off"))]);
        assert_eq!(changes(&d, &recorded)[0].to_string(), "~ a: flag off -> lifecycle off");
    }
}
