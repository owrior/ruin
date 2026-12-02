use std::path::Path;

use ruin_core::{
    Database, Dialect, Error, ExecReport, PhysicalPlan, Result, Schema, StepKind, Version, state,
    steps::{StepUnit, data_step_error},
};
use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags, OptionalExtension};

use crate::dialect::SqliteDialect;
use crate::introspect::introspect;

pub struct SqliteDatabase {
    conn: Connection,
    dialect: SqliteDialect,
    /// How many times the apply lock is taken (see `lock_apply`): while it is, the connection
    /// is in a write transaction, which the plan's own transactions nest in as savepoints.
    apply_locks: u32,
    /// `PRAGMA foreign_keys` before the apply lock was taken, restored when it is released.
    foreign_keys: bool,
}

fn db_err(e: rusqlite::Error) -> Error {
    Error::Database(e.to_string())
}

fn value_text(value: Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::Integer(i) => Some(i.to_string()),
        Value::Real(f) => Some(f.to_string()),
        Value::Text(s) => Some(s),
        Value::Blob(b) => Some(String::from_utf8_lossy(&b).into_owned()),
    }
}

/// A batched step's connection: the plan's transaction.
struct Batches<'a> {
    conn: &'a Connection,
    node: ruin_core::NodeId,
}

impl Batches<'_> {
    fn fail(&self, sql: &str) -> impl Fn(rusqlite::Error) -> Error + use<> {
        let (node, sql) = (self.node, sql.to_string());
        move |e| Error::Database(format!("{e}\n  while running step #{node}: {sql}"))
    }
}

impl ruin_core::batching::BatchConn for Batches<'_> {
    fn rows(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        let mut stmt = self.conn.prepare(sql).map_err(self.fail(sql))?;
        let n = stmt.column_count();
        let rows = stmt
            .query_map([], |r| (0..n).map(|i| r.get::<_, Value>(i).map(value_text)).collect())
            .map_err(self.fail(sql))?;
        rows.collect::<std::result::Result<_, _>>().map_err(self.fail(sql))
    }

    fn exec(&mut self, sql: &str) -> Result<u64> {
        Ok(self.conn.execute(sql, []).map_err(self.fail(sql))? as u64)
    }
}

impl SqliteDatabase {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::from_connection(Connection::open(path).map_err(db_err)?)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::from_connection(Connection::open_in_memory().map_err(db_err)?)
    }

    /// Opens an existing database file; fails, rather than creating an empty one, if the file is
    /// missing.
    pub fn open_existing(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if !path.exists() {
            return Err(Error::Database(format!(
                "database file not found: {} (`ruin apply` creates it)",
                path.display()
            )));
        }
        let flags =
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        Self::from_connection(Connection::open_with_flags(path, flags).map_err(db_err)?)
    }

    /// Accepts `sqlite://path/to.db`, `sqlite::memory:`, or a bare path. Creates the file if
    /// it is missing.
    pub fn from_url(url: &str) -> Result<Self> {
        match Self::url_path(url) {
            None => Self::open_in_memory(),
            Some(path) => Self::open(path),
        }
    }

    /// Like [`SqliteDatabase::from_url`], but a missing file is an error.
    pub fn from_url_existing(url: &str) -> Result<Self> {
        match Self::url_path(url) {
            None => Self::open_in_memory(),
            Some(path) => Self::open_existing(path),
        }
    }

    /// The file a URL names, when it does not exist.
    pub fn missing_file(url: &str) -> Option<&Path> {
        Self::url_path(url).map(Path::new).filter(|p| !p.exists())
    }

    /// The file a URL names, or `None` for an in-memory database.
    fn url_path(url: &str) -> Option<&str> {
        match url {
            "sqlite::memory:" | "sqlite://:memory:" => None,
            _ => Some(url.strip_prefix("sqlite://").unwrap_or(url)),
        }
    }

    /// Wraps a connection, building the dialect for the library version it reports.
    pub fn from_connection(conn: Connection) -> Result<Self> {
        let reported: String = conn.query_row("SELECT sqlite_version()", [], |r| r.get(0)).map_err(db_err)?;
        let version = Version::parse(&reported)
            .ok_or_else(|| Error::Database(format!("unrecognised sqlite version `{reported}`")))?;
        Ok(SqliteDatabase {
            conn,
            dialect: SqliteDialect::new(version)?,
            apply_locks: 0,
            foreign_keys: false,
        })
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    fn meta_exists(&self) -> Result<bool> {
        self.conn
            .query_row(
                "SELECT count(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [state::META_TABLE],
                |r| r.get(0),
            )
            .map_err(db_err)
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
    /// Batched steps also run inside the plan's transaction: SQLite has a single writer either
    /// way, and table rebuilds need the whole plan in one transaction. Under the apply lock the
    /// transaction is a savepoint in the lock's (`foreign_keys` was turned off before it began).
    fn execute(&mut self, plan: &PhysicalPlan) -> Result<ExecReport> {
        let fk_enabled: bool =
            self.conn.query_row("PRAGMA foreign_keys", [], |r| r.get(0)).map_err(db_err)?;
        // Must be set outside a transaction to take effect.
        self.conn.execute_batch("PRAGMA foreign_keys = OFF").map_err(db_err)?;

        let result = (|| {
            let tx = self.conn.savepoint().map_err(db_err)?;
            let mut report = ExecReport::default();
            for step in &plan.steps {
                let fail = |e: rusqlite::Error| {
                    Error::Database(format!("{e}\n  while running step #{}: {}", step.node, step.sql))
                };
                match &step.kind {
                    StepKind::Exec => tx.execute_batch(&step.sql).map_err(fail)?,
                    // Inside the plan's transaction: no pause between batches, which would only
                    // hold the write lock longer.
                    StepKind::Batched { .. } | StepKind::Keyset { .. } => ruin_core::batching::run(
                        &self.dialect,
                        &mut Batches { conn: &tx, node: step.node },
                        step,
                        &mut report,
                        false,
                    )?,
                    StepKind::Check { expect, message } => {
                        let got: Option<Value> =
                            tx.query_row(&step.sql, [], |r| r.get(0)).optional().map_err(fail)?;
                        let got = got.and_then(value_text).unwrap_or_default();
                        if got != *expect {
                            return Err(Error::Database(format!("{message} (check returned {got})")));
                        }
                    }
                    StepKind::Data { .. } => return Err(data_step_error(step.node)),
                }
            }
            let violations: i64 = tx
                .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r.get(0))
                .map_err(db_err)?;
            if violations > 0 {
                // Which keys, as `table(columns) -> parent`, so the error says what failed.
                let keys: Vec<String> = {
                    let mut stmt = tx
                        .prepare(
                            "SELECT DISTINCT c.\"table\", c.parent, \
                             (SELECT group_concat(l.\"from\", ', ') FROM \
                              (SELECT \"from\" FROM pragma_foreign_key_list(c.\"table\") \
                               WHERE id = c.fkid ORDER BY seq) l) \
                             FROM pragma_foreign_key_check c ORDER BY 1, 2, 3",
                        )
                        .map_err(db_err)?;
                    let rows = stmt
                        .query_map([], |r| {
                            Ok(format!(
                                "{}({}) -> {}",
                                r.get::<_, String>(0)?,
                                r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                                r.get::<_, String>(1)?
                            ))
                        })
                        .map_err(db_err)?;
                    rows.collect::<rusqlite::Result<_>>().map_err(db_err)?
                };
                return Err(Error::Database(format!(
                    "plan would leave {violations} foreign key violation(s) in {}; rolled back",
                    keys.join(", ")
                )));
            }
            tx.commit().map_err(db_err)?;
            Ok(report)
        })();

        let restore = if fk_enabled { "PRAGMA foreign_keys = ON" } else { "PRAGMA foreign_keys = OFF" };
        self.conn.execute_batch(restore).map_err(db_err)?;
        result
    }

    fn execute_script(&mut self, sql: &str) -> Result<()> {
        self.conn.execute_batch(sql).map_err(db_err)
    }

    /// SQLite's write lock (`BEGIN IMMEDIATE`), held in a transaction the apply's own commit
    /// units nest in as savepoints, committed when the lock is released: other connections'
    /// writes wait (reads continue), and so does another apply. `foreign_keys` is turned off
    /// first, as table rebuilds need, which can only be done outside a transaction.
    fn lock_apply(&mut self) -> Result<()> {
        if self.apply_locks == 0 {
            let foreign_keys: bool =
                self.conn.query_row("PRAGMA foreign_keys", [], |r| r.get(0)).map_err(db_err)?;
            self.conn.execute_batch("PRAGMA foreign_keys = OFF").map_err(db_err)?;
            let mut said = false;
            loop {
                match self.conn.execute_batch("BEGIN IMMEDIATE") {
                    Ok(()) => break,
                    Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) => {
                        if !said {
                            eprintln!(
                                "ruin: another connection is writing to this database (another ruin apply?); \
                                 waiting for it to finish (write lock)"
                            );
                            said = true;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    Err(e) => {
                        let _ = self.conn.execute_batch(if foreign_keys {
                            "PRAGMA foreign_keys = ON"
                        } else {
                            "PRAGMA foreign_keys = OFF"
                        });
                        return Err(db_err(e));
                    }
                }
            }
            self.foreign_keys = foreign_keys;
        }
        self.apply_locks += 1;
        Ok(())
    }

    fn unlock_apply(&mut self) -> Result<()> {
        match self.apply_locks {
            0 => Ok(()),
            1 => {
                self.apply_locks = 0;
                let committed = self.conn.execute_batch("COMMIT").map_err(db_err);
                if committed.is_err() {
                    let _ = self.conn.execute_batch("ROLLBACK");
                }
                let restore =
                    if self.foreign_keys { "PRAGMA foreign_keys = ON" } else { "PRAGMA foreign_keys = OFF" };
                self.conn.execute_batch(restore).map_err(db_err)?;
                committed
            }
            _ => {
                self.apply_locks -= 1;
                Ok(())
            }
        }
    }

    fn has_table(&mut self, name: &str) -> Result<bool> {
        self.conn
            .query_row(
                "SELECT count(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [name],
                |r| r.get(0),
            )
            .map_err(db_err)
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

    fn read_meta_prefix(&mut self, prefix: &str) -> Result<Vec<(String, String)>> {
        if !self.meta_exists()? {
            return Ok(Vec::new());
        }
        let mut stmt = self
            .conn
            .prepare("SELECT key, value FROM _ruin_meta WHERE substr(key, 1, length(?1)) = ?1 ORDER BY key")
            .map_err(db_err)?;
        let rows = stmt.query_map([prefix], |r| Ok((r.get(0)?, r.get(1)?))).map_err(db_err)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)
    }

    /// A data step run ahead of the schema changes runs under the apply lock, where
    /// `foreign_keys` is off (see [`Database::lock_apply`]): where it was on, a unit that leaves
    /// more foreign key violations than it found fails, as a statement breaking a key would
    /// have. `ON DELETE` actions don't fire there, so a delete they would follow fails rather
    /// than leaving orphans. Steps after the schema changes run outside the lock, as always.
    fn run_step_unit(&mut self, unit: &StepUnit<'_>) -> Result<u64> {
        self.conn.execute_batch(state::META_DDL).map_err(db_err)?;
        let enforce = self.apply_locks > 0 && self.foreign_keys;
        let tx = self.conn.savepoint().map_err(db_err)?;
        let violations = |tx: &rusqlite::Savepoint<'_>| -> Result<i64> {
            tx.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r.get(0)).map_err(db_err)
        };
        let before = if enforce { violations(&tx)? } else { 0 };
        let fail = |sql: &str| {
            let sql = sql.to_string();
            move |e: rusqlite::Error| Error::Database(format!("{e}\n  while running: {sql}"))
        };
        let rows = match unit.sql {
            None => 0,
            Some(sql) if unit.single => tx.execute(sql, []).map_err(fail(sql))? as u64,
            Some(sql) => {
                let before = tx.total_changes();
                tx.execute_batch(sql).map_err(fail(sql))?;
                tx.total_changes() - before
            }
        };
        if enforce {
            let after = violations(&tx)?;
            if after > before {
                return Err(Error::Database(format!(
                    "FOREIGN KEY constraint failed: the step's SQL leaves {} more foreign key violation(s) (it runs \
                     ahead of the schema changes, under the apply lock, where SQLite's ON DELETE actions don't \
                     fire); rolled back\n  while running: {}",
                    after - before,
                    unit.sql.unwrap_or_default()
                )));
            }
        }
        if let Some((query, message)) = unit.check {
            let got: Option<Value> = tx.query_row(query, [], |r| r.get(0)).optional().map_err(fail(query))?;
            let got = got.and_then(value_text).unwrap_or_default();
            if got != "1" {
                return Err(Error::Database(format!("{message} (verify returned {got})")));
            }
        }
        tx.execute(
            "INSERT INTO _ruin_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [unit.key, (unit.record)(rows).as_str()],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(rows)
    }

    fn query_rows(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        let mut stmt = self.conn.prepare(sql).map_err(db_err)?;
        let n = stmt.column_count();
        let rows = stmt
            .query_map([], |r| {
                (0..n).map(|i| r.get::<_, Value>(i).map(value_text)).collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(db_err)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)
    }

    fn query_scalar(&mut self, sql: &str) -> Result<Option<String>> {
        let value: Option<Value> = self.conn.query_row(sql, [], |r| r.get(0)).optional().map_err(db_err)?;
        Ok(value.and_then(value_text))
    }
}
