use mysql::prelude::Queryable;
use mysql::{Conn, Opts, Row, TxOpts, Value};
use ruin_core::locks::{LockTimeout, Retries, Transient};
use ruin_core::steps::StepUnit;
use ruin_core::{Database, Dialect, Error, ExecReport, PhysicalPlan, Result, Schema, StepKind, Version};

use crate::dialect::MysqlDialect;

/// Runs every statement of `sql`, failing on the first error. (`query_drop` reports only the
/// first statement's: dropping its result discards the errors of the rest.)
fn run_all(conn: &mut impl Queryable, sql: &str) -> std::result::Result<(), mysql::Error> {
    run_counted(conn, sql).map(|_| ()).map_err(|(_, e)| e)
}

/// [`run_all`], with the rows the statements changed, or how many statements had finished (each
/// committed, where DDL commits on its own) before the one that failed.
fn run_counted(conn: &mut impl Queryable, sql: &str) -> std::result::Result<u64, (usize, mysql::Error)> {
    let mut result = conn.query_iter(sql).map_err(|e| (0, e))?;
    let (mut done, mut rows) = (0, 0);
    while let Some(set) = result.iter() {
        rows += set.affected_rows();
        for row in set {
            row.map_err(|e| (done, e))?;
        }
        done += 1;
    }
    Ok(rows)
}

/// `1213 ER_LOCK_DEADLOCK`: InnoDB (or the metadata lock manager) chose this statement's
/// transaction as a deadlock's victim and rolled it back whole, or, in autocommit, the statement.
const ER_LOCK_DEADLOCK: u16 = 1213;

fn transient(e: &mysql::Error) -> Option<Transient> {
    match e {
        mysql::Error::MySqlError(e) if e.code == ER_LOCK_DEADLOCK => Some(Transient::Deadlock),
        _ => None,
    }
}

/// Whether `sql`'s first statement may have committed something before failing: a stored
/// procedure (`CALL`, or `EXECUTE` of a prepared statement, which may be one) can commit or run
/// DDL inside, so a deadlock after that would, on a retry, repeat what it committed. Any other
/// statement that fails changed nothing: DDL is atomic (8.0), and DML, triggers and functions
/// can't commit. An executable comment (`/*!80000 CALL p() */`) is content, not a comment: one
/// at the start counts as possibly committing, whatever it holds.
fn may_commit_inside(sql: &str) -> bool {
    let mut rest = sql;
    loop {
        rest = rest.trim_start();
        if rest.starts_with("/*!") {
            return true;
        }
        if let Some(r) = rest.strip_prefix("--").or_else(|| rest.strip_prefix('#')) {
            rest = r.split_once('\n').map_or("", |(_, r)| r);
        } else if let Some(r) = rest.strip_prefix("/*") {
            rest = r.split_once("*/").map_or("", |(_, r)| r);
        } else {
            break;
        }
    }
    let word: String = rest.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
    word.eq_ignore_ascii_case("CALL") || word.eq_ignore_ascii_case("EXECUTE")
}

/// The error once the retry budget is spent.
fn give_up(retries: &Retries, e: Error) -> Error {
    let Error::Database(msg) = e else { return e };
    Error::Database(format!(
        "{msg}\n  gave up after {} attempt(s), the last one deadlocked with another transaction (SHOW ENGINE \
         INNODB STATUS names it): something takes these rows' or tables' locks in another order. Apply again, \
         or raise --lock-retries",
        retries.attempt + 1
    ))
}
use crate::introspect::introspect;

pub struct MysqlDatabase {
    conn: Conn,
    dialect: MysqlDialect,
    /// Its retries (and backoff) bound deadlock retries; its timeout isn't used (MySQL's
    /// `lock_wait_timeout` is left as the server has it).
    lock_timeout: LockTimeout,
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
        Ok(MysqlDatabase { conn, dialect: MysqlDialect::new(version)?, lock_timeout: LockTimeout::default() })
    }

    fn meta_exists(&mut self) -> Result<bool> {
        let exists: Option<i64> = self
            .conn
            .query_first(
                "SELECT count(*) FROM information_schema.TABLES \
                 WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '_ruin_meta'",
            )
            .map_err(my_err)?;
        Ok(exists.unwrap_or(0) > 0)
    }
}

/// A batched step's connection (autocommit: each batch commits on its own). A statement that
/// deadlocks is rolled back alone (the batches before it stay committed), so it runs again in
/// place, within the step's retries.
struct Batches<'a> {
    conn: &'a mut Conn,
    node: ruin_core::NodeId,
    retries: &'a mut Retries,
}

impl Batches<'_> {
    fn fail(&self, sql: &str) -> impl Fn(mysql::Error) -> Error + use<> {
        let (node, sql) = (self.node, sql.to_string());
        move |e| Error::Database(format!("{}\n  while running step #{node}: {sql}", error_text(&e)))
    }

    /// Runs `run` (one statement), again in place after a deadlock while the budget allows;
    /// each statement that succeeds resets it (see `Retries::statement`).
    fn statement<T>(
        &mut self,
        sql: &str,
        mut run: impl FnMut(&mut Conn) -> std::result::Result<T, mysql::Error>,
    ) -> Result<T> {
        let conn = &mut *self.conn;
        let what = format_args!("step #{}", self.node);
        self.retries.statement(&what, transient, || run(conn)).map_err(|(cause, e)| match cause {
            Some(_) => give_up(self.retries, self.fail(sql)(e)),
            None => self.fail(sql)(e),
        })
    }
}

impl ruin_core::batching::BatchConn for Batches<'_> {
    fn rows(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        let rows: Vec<Row> = self.statement(sql, |c| c.query(sql))?;
        Ok(rows.iter().map(|r| (0..r.len()).map(|i| r.as_ref(i).and_then(value_text)).collect()).collect())
    }

    fn exec(&mut self, sql: &str) -> Result<u64> {
        self.statement(sql, |c| {
            c.query_drop(sql)?;
            Ok(c.affected_rows())
        })
    }
}

/// `key` is reserved in MySQL, hence this driver's own (quoted) DDL.
const META_DDL: &str = "CREATE TABLE IF NOT EXISTS `_ruin_meta` (`key` VARCHAR(255) NOT NULL PRIMARY KEY, `value` LONGTEXT NOT NULL)";
/// The apply lock's name (see `Database::lock_apply`): `GET_LOCK` names are server-wide, so it
/// names the database (hashed: names are at most 64 characters).
const APPLY_LOCK: &str = "CONCAT('ruin_apply:', MD5(DATABASE()))";
const META_UPSERT: &str = "INSERT INTO `_ruin_meta` (`key`, `value`) VALUES (?, ?) ON DUPLICATE KEY UPDATE `value` = VALUES(`value`)";

impl Database for MysqlDatabase {
    fn dialect(&self) -> &dyn Dialect {
        &self.dialect
    }

    fn introspect(&mut self) -> Result<Schema> {
        introspect(&mut self.conn, &self.dialect)
    }

    fn table_sizes(&mut self, tables: &[String]) -> Result<std::collections::BTreeMap<String, u64>> {
        let mut out = std::collections::BTreeMap::new();
        for table in tables {
            let size: Option<Option<u64>> = self
                .conn
                .exec_first(
                    "SELECT DATA_LENGTH + INDEX_LENGTH FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() \
                     AND TABLE_NAME = ?",
                    (table,),
                )
                .map_err(my_err)?;
            if let Some(Some(size)) = size {
                out.insert(table.clone(), size);
            }
        }
        Ok(out)
    }

    fn read_roles(&mut self, managed: &[String]) -> Result<ruin_core::roles::RoleState> {
        crate::introspect::read_roles(&mut self.conn, managed)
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
    ///
    /// A statement chosen as a deadlock's victim (`1213`) is rolled back (DDL is atomic from
    /// 8.0), and runs again after a pause, within the lock retries (`--lock-retries`), only where
    /// nothing before it has committed that running again would repeat: a step's first statement
    /// (a step of several statements that fails in a later one fails the apply, as before; the
    /// next plan picks up from what committed), each statement of a batched step in place, and
    /// checks, which only read.
    fn execute(&mut self, plan: &PhysicalPlan) -> Result<ExecReport> {
        let mut report = ExecReport::default();
        let mut retries = Retries::new(self.lock_timeout);
        for step in &plan.steps {
            retries.attempt = 0;
            let fail = |e: &mysql::Error| {
                Error::Database(format!(
                    "{}\n  while running step #{}: {}",
                    error_text(e),
                    step.node,
                    step.sql
                ))
            };
            let what = format_args!("step #{}", step.node);
            match &step.kind {
                StepKind::Exec => loop {
                    match run_counted(&mut self.conn, &step.sql) {
                        Ok(_) => break,
                        Err((0, e)) if transient(&e).is_some() && !may_commit_inside(&step.sql) => {
                            if !retries.again(Transient::Deadlock, &what) {
                                return Err(give_up(&retries, fail(&e)));
                            }
                        }
                        Err((_, e)) => return Err(fail(&e)),
                    }
                },
                StepKind::Batched { .. } | StepKind::Keyset { .. } => ruin_core::batching::run(
                    &self.dialect,
                    &mut Batches { conn: &mut self.conn, node: step.node, retries: &mut retries },
                    step,
                    &mut report,
                    true,
                )?,
                StepKind::Check { expect, message } => {
                    let row: Option<Row> = loop {
                        match self.conn.query_first(&step.sql) {
                            Ok(row) => break row,
                            Err(e) if transient(&e).is_some() => {
                                if !retries.again(Transient::Deadlock, &what) {
                                    return Err(give_up(&retries, fail(&e)));
                                }
                            }
                            Err(e) => return Err(fail(&e)),
                        }
                    };
                    let got = row.and_then(|r| r.as_ref(0).and_then(value_text)).unwrap_or_default();
                    if got != *expect {
                        return Err(Error::Database(format!("{message} (check returned {got})")));
                    }
                }
                StepKind::Data { .. } => return Err(ruin_core::steps::data_step_error(step.node)),
            }
        }
        retries.report(&mut report);
        Ok(report)
    }

    fn set_lock_timeout(&mut self, policy: LockTimeout) {
        self.lock_timeout = policy;
    }

    fn execute_script(&mut self, sql: &str) -> Result<()> {
        run_all(&mut self.conn, sql).map_err(my_err)
    }

    /// `GET_LOCK` on a name for this database: other sessions wait for it, nothing else does.
    fn lock_apply(&mut self) -> Result<()> {
        let mut get = |timeout: i64| -> Result<bool> {
            let got: Option<Option<i64>> =
                self.conn.query_first(format!("SELECT GET_LOCK({APPLY_LOCK}, {timeout})")).map_err(my_err)?;
            match got.flatten() {
                Some(got) => Ok(got == 1),
                None => Err(Error::Database("GET_LOCK failed taking the apply lock".into())),
            }
        };
        if get(0)? {
            return Ok(());
        }
        eprintln!(
            "ruin: another ruin apply is running on this database; waiting for it to finish (GET_LOCK)"
        );
        if get(-1)? { Ok(()) } else { Err(Error::Database("GET_LOCK gave up taking the apply lock".into())) }
    }

    fn unlock_apply(&mut self) -> Result<()> {
        self.conn.query_drop(format!("DO RELEASE_LOCK({APPLY_LOCK})")).map_err(my_err)
    }

    fn query_rows(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        let rows: Vec<Row> = self.conn.query(sql).map_err(my_err)?;
        Ok(rows.iter().map(|r| (0..r.len()).map(|i| r.as_ref(i).and_then(value_text)).collect()).collect())
    }

    fn query_scalar(&mut self, sql: &str) -> Result<Option<String>> {
        let row: Option<Row> = self.conn.query_first(sql).map_err(my_err)?;
        Ok(row.and_then(|r| r.as_ref(0).and_then(value_text)))
    }

    fn has_table(&mut self, name: &str) -> Result<bool> {
        let exists: Option<i64> = self
            .conn
            .exec_first(
                "SELECT count(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?",
                (name,),
            )
            .map_err(my_err)?;
        Ok(exists.unwrap_or(0) > 0)
    }

    fn read_meta(&mut self, key: &str) -> Result<Option<String>> {
        if !self.meta_exists()? {
            return Ok(None);
        }
        self.conn.exec_first("SELECT `value` FROM `_ruin_meta` WHERE `key` = ?", (key,)).map_err(my_err)
    }

    /// `key` is reserved in MySQL, hence this driver's own (quoted) DDL.
    fn write_meta(&mut self, key: &str, value: &str) -> Result<()> {
        self.conn.query_drop(META_DDL).map_err(my_err)?;
        self.conn.exec_drop(META_UPSERT, (key, value)).map_err(my_err)
    }

    fn read_meta_prefix(&mut self, prefix: &str) -> Result<Vec<(String, String)>> {
        if !self.meta_exists()? {
            return Ok(Vec::new());
        }
        self.conn
            .exec(
                "SELECT `key`, `value` FROM `_ruin_meta` WHERE LEFT(`key`, CHAR_LENGTH(?)) = ? ORDER BY `key`",
                (prefix, prefix),
            )
            .map_err(my_err)
    }

    /// DML in the unit is transactional (InnoDB); DDL in a step's SQL commits on its own.
    ///
    /// A deadlock rolls the transaction back; it runs again (within the lock retries) when it
    /// struck the SQL's first statement, before anything could have committed, unless that
    /// statement is a procedure call (see [`may_commit_inside`]). Later on, DDL in the SQL may
    /// have committed part of it, so it fails as before.
    fn run_step_unit(&mut self, unit: &StepUnit<'_>) -> Result<u64> {
        self.conn.query_drop(META_DDL).map_err(my_err)?;
        let mut retries = Retries::new(self.lock_timeout);
        let what = format_args!("data step unit ({})", unit.key);
        let result = loop {
            match self.try_step_unit(unit) {
                Ok(rows) => break Ok(rows),
                Err((true, e)) => {
                    if !retries.again(Transient::Deadlock, &what) {
                        break Err(give_up(&retries, e));
                    }
                }
                Err((false, e)) => break Err(e),
            }
        };
        unit.retried.set(retries.retried());
        result
    }
}

impl MysqlDatabase {
    /// One attempt at [`Database::run_step_unit`]; on failure, whether it may run again (a
    /// deadlock in the SQL's first statement, not a procedure call).
    fn try_step_unit(&mut self, unit: &StepUnit<'_>) -> std::result::Result<u64, (bool, Error)> {
        let mut tx = self.conn.start_transaction(TxOpts::default()).map_err(|e| (false, my_err(e)))?;
        let fail = |sql: &str, e: &mysql::Error| {
            Error::Database(format!("{}\n  while running: {sql}", error_text(e)))
        };
        let mut rows = 0;
        if let Some(sql) = unit.sql {
            rows = run_counted(&mut tx, sql).map_err(|(done, e)| {
                let retry = done == 0 && transient(&e).is_some() && !may_commit_inside(sql);
                (retry, fail(sql, &e))
            })?;
        }
        if let Some((query, message)) = unit.check {
            let row: Option<Row> = tx.query_first(query).map_err(|e| (false, fail(query, &e)))?;
            let got = row.and_then(|r| r.as_ref(0).and_then(value_text)).unwrap_or_default();
            if got != "1" {
                return Err((false, Error::Database(format!("{message} (verify returned {got})"))));
            }
        }
        tx.exec_drop(META_UPSERT, (unit.key, (unit.record)(rows))).map_err(|e| (false, my_err(e)))?;
        tx.commit().map_err(|e| (false, my_err(e)))?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn procedure_calls_may_commit_inside() {
        for sql in [
            "CALL p()",
            "  call p(1); UPDATE t SET a = 1",
            "-- note\nCALL p()",
            "# note\n/* more */ Call p()",
            "EXECUTE stmt",
            "/*!80000 CALL p() */",
            "/* note */ /*! CALL p() */",
        ] {
            assert!(may_commit_inside(sql), "{sql}");
        }
        for sql in
            ["UPDATE t SET a = 1; CALL p()", "/* CALL */ INSERT INTO t VALUES (1)", "CALLS", "DELETE FROM t"]
        {
            assert!(!may_commit_inside(sql), "{sql}");
        }
    }
}
