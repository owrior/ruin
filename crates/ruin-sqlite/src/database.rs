use std::path::Path;

use ruin_core::{Database, Dialect, Error, PhysicalPlan, Result, Schema, Version, state};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension};

use crate::dialect::SqliteDialect;
use crate::introspect::introspect;

pub struct SqliteDatabase {
    conn: Connection,
    dialect: SqliteDialect,
}

fn db_err(e: rusqlite::Error) -> Error {
    Error::Database(e.to_string())
}

impl SqliteDatabase {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::from_connection(Connection::open(path).map_err(db_err)?)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::from_connection(Connection::open_in_memory().map_err(db_err)?)
    }

    /// Accepts `sqlite://path/to.db`, `sqlite::memory:`, or a bare path.
    pub fn from_url(url: &str) -> Result<Self> {
        match url {
            "sqlite::memory:" | "sqlite://:memory:" => Self::open_in_memory(),
            _ => Self::open(url.strip_prefix("sqlite://").unwrap_or(url)),
        }
    }

    /// Wraps a connection, building the dialect for the library version it reports.
    pub fn from_connection(conn: Connection) -> Result<Self> {
        let reported: String = conn.query_row("SELECT sqlite_version()", [], |r| r.get(0)).map_err(db_err)?;
        let version = Version::parse(&reported)
            .ok_or_else(|| Error::Database(format!("unrecognised sqlite version `{reported}`")))?;
        Ok(SqliteDatabase { conn, dialect: SqliteDialect::new(version)? })
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }
}

impl Database for SqliteDatabase {
    fn dialect(&self) -> &dyn Dialect {
        &self.dialect
    }

    fn introspect(&mut self) -> Result<Schema> {
        introspect(&self.conn, &self.dialect)
    }

    /// Runs the whole plan in one transaction with foreign key enforcement suspended, as SQLite's
    /// table-rebuild procedure requires, then verifies referential integrity before committing.
    fn execute(&mut self, plan: &PhysicalPlan) -> Result<()> {
        let fk_enabled: bool =
            self.conn.query_row("PRAGMA foreign_keys", [], |r| r.get(0)).map_err(db_err)?;
        // Must be set outside a transaction to take effect.
        self.conn.execute_batch("PRAGMA foreign_keys = OFF").map_err(db_err)?;

        let result = (|| {
            let tx = self.conn.transaction().map_err(db_err)?;
            for step in &plan.steps {
                tx.execute_batch(&step.sql).map_err(|e| {
                    Error::Database(format!("{e}\n  while running step #{}: {}", step.node, step.sql))
                })?;
            }
            let violations: i64 = tx
                .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r.get(0))
                .map_err(db_err)?;
            if violations > 0 {
                return Err(Error::Database(format!(
                    "plan would leave {violations} foreign key violation(s); rolled back"
                )));
            }
            tx.commit().map_err(db_err)
        })();

        let restore = if fk_enabled { "PRAGMA foreign_keys = ON" } else { "PRAGMA foreign_keys = OFF" };
        self.conn.execute_batch(restore).map_err(db_err)?;
        result
    }

    fn execute_script(&mut self, sql: &str) -> Result<()> {
        self.conn.execute_batch(sql).map_err(db_err)
    }

    fn read_meta(&mut self, key: &str) -> Result<Option<String>> {
        let exists: bool = self
            .conn
            .query_row(
                "SELECT count(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [state::META_TABLE],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        if !exists {
            return Ok(None);
        }
        self.conn
            .query_row("SELECT value FROM _ruin_meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()
            .map_err(db_err)
    }

    fn write_meta(&mut self, key: &str, value: &str) -> Result<()> {
        self.conn.execute_batch(state::META_DDL).map_err(db_err)?;
        self.conn
            .execute(
                "INSERT INTO _ruin_meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                [key, value],
            )
            .map_err(db_err)?;
        Ok(())
    }

    fn query_scalar(&mut self, sql: &str) -> Result<Option<String>> {
        let value: Option<Value> = self.conn.query_row(sql, [], |r| r.get(0)).optional().map_err(db_err)?;
        Ok(match value {
            None | Some(Value::Null) => None,
            Some(Value::Integer(i)) => Some(i.to_string()),
            Some(Value::Real(f)) => Some(f.to_string()),
            Some(Value::Text(s)) => Some(s),
            Some(Value::Blob(b)) => Some(String::from_utf8_lossy(&b).into_owned()),
        })
    }
}
