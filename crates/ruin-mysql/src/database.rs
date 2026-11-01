use mysql::prelude::Queryable;
use mysql::{Conn, Opts, Row, Value};
use ruin_core::{Database, Dialect, Error, ExecReport, PhysicalPlan, Result, Schema, StepKind, Version};

use crate::dialect::MysqlDialect;
use crate::introspect::introspect;

pub struct MysqlDatabase {
    conn: Conn,
    dialect: MysqlDialect,
}

pub(crate) fn my_err(e: mysql::Error) -> Error {
    Error::Database(error_text(&e))
}

/// The server's own wording (`ERROR 3822 (HY000): ...`); the driver's `Display` wraps it in
/// `MySqlError { ... }`.
fn error_text(e: &mysql::Error) -> String {
    match e {
        mysql::Error::MySqlError(e) => format!("ERROR {} ({}): {}", e.code, e.state, e.message),
        other => other.to_string(),
    }
}

pub(crate) fn value_text(value: &Value) -> Option<String> {
    match value {
        Value::NULL => None,
        Value::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
        Value::Int(i) => Some(i.to_string()),
        Value::UInt(u) => Some(u.to_string()),
        Value::Float(f) => Some(f.to_string()),
        Value::Double(d) => Some(d.to_string()),
        other => Some(other.as_sql(true).trim_matches('\'').to_string()),
    }
}

impl MysqlDatabase {
    /// Connects and builds the dialect for the server's reported version. MariaDB is refused:
    /// its catalog and DDL differ in ways this dialect does not handle.
    pub fn connect(url: &str) -> Result<Self> {
        let opts =
            Opts::from_url(url).map_err(|e| Error::Database(format!("invalid connection URL: {e}")))?;
        let mut conn = Conn::new(opts).map_err(my_err)?;
        let reported: String = conn.query_first("SELECT VERSION()").map_err(my_err)?.unwrap_or_default();
        if reported.to_ascii_lowercase().contains("mariadb") {
            return Err(Error::Database(format!("MariaDB is not supported (server reports {reported})")));
        }
        let version = Version::parse(&reported)
            .ok_or_else(|| Error::Database(format!("unrecognised mysql version `{reported}`")))?;
        Ok(MysqlDatabase { conn, dialect: MysqlDialect::new(version)? })
    }
}

impl Database for MysqlDatabase {
    fn dialect(&self) -> &dyn Dialect {
        &self.dialect
    }

    fn introspect(&mut self) -> Result<Schema> {
        introspect(&mut self.conn, &self.dialect)
    }

    /// Views were once recorded with every table qualified by the database name.
    fn normalize_recorded_view(&mut self, sql: &str) -> Result<String> {
        let database: Option<String> = self.conn.query_first("SELECT DATABASE()").map_err(my_err)?;
        Ok(match database {
            Some(db) => crate::introspect::strip_database_qualifier(sql, &db),
            None => sql.to_string(),
        })
    }

    /// Steps run one by one: MySQL commits each DDL statement on its own.
    fn execute(&mut self, plan: &PhysicalPlan) -> Result<ExecReport> {
        let mut report = ExecReport::default();
        for step in &plan.steps {
            let fail = |e: mysql::Error| {
                Error::Database(format!(
                    "{}\n  while running step #{}: {}",
                    error_text(&e),
                    step.node,
                    step.sql
                ))
            };
            match &step.kind {
                StepKind::Exec => self.conn.query_drop(&step.sql).map_err(fail)?,
                StepKind::Batched => loop {
                    self.conn.query_drop(&step.sql).map_err(fail)?;
                    let changed = self.conn.affected_rows();
                    if changed == 0 {
                        break;
                    }
                    report.batches += 1;
                    report.rows += changed;
                },
                StepKind::Check { expect, message } => {
                    let row: Option<Row> = self.conn.query_first(&step.sql).map_err(fail)?;
                    let got = row.and_then(|r| r.as_ref(0).and_then(value_text)).unwrap_or_default();
                    if got != *expect {
                        return Err(Error::Database(format!("{message} (check returned {got})")));
                    }
                }
            }
        }
        Ok(report)
    }

    fn execute_script(&mut self, sql: &str) -> Result<()> {
        self.conn.query_drop(sql).map_err(my_err)
    }

    fn query_rows(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        let rows: Vec<Row> = self.conn.query(sql).map_err(my_err)?;
        Ok(rows.iter().map(|r| (0..r.len()).map(|i| r.as_ref(i).and_then(value_text)).collect()).collect())
    }

    fn query_scalar(&mut self, sql: &str) -> Result<Option<String>> {
        let row: Option<Row> = self.conn.query_first(sql).map_err(my_err)?;
        Ok(row.and_then(|r| r.as_ref(0).and_then(value_text)))
    }

    fn read_meta(&mut self, key: &str) -> Result<Option<String>> {
        let exists: Option<i64> = self
            .conn
            .query_first(
                "SELECT count(*) FROM information_schema.TABLES \
                 WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '_ruin_meta'",
            )
            .map_err(my_err)?;
        if exists.unwrap_or(0) == 0 {
            return Ok(None);
        }
        self.conn.exec_first("SELECT `value` FROM `_ruin_meta` WHERE `key` = ?", (key,)).map_err(my_err)
    }

    /// `key` is reserved in MySQL, hence this driver's own (quoted) DDL.
    fn write_meta(&mut self, key: &str, value: &str) -> Result<()> {
        self.conn
            .query_drop(
                "CREATE TABLE IF NOT EXISTS `_ruin_meta` (`key` VARCHAR(255) NOT NULL PRIMARY KEY, `value` LONGTEXT NOT NULL)",
            )
            .map_err(my_err)?;
        self.conn
            .exec_drop(
                "INSERT INTO `_ruin_meta` (`key`, `value`) VALUES (?, ?) ON DUPLICATE KEY UPDATE `value` = VALUES(`value`)",
                (key, value),
            )
            .map_err(my_err)
    }
}
