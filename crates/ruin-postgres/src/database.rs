use postgres::error::SqlState;
use postgres::{Client, GenericClient, SimpleQueryMessage};
use ruin_core::locks::LockTimeout;
use ruin_core::{
    Database, Dialect, Error, ExecReport, PhysicalPlan, Result, Schema, Step, StepKind, Version, state,
    steps::StepUnit,
};

use crate::dialect::PostgresDialect;
use crate::introspect::introspect;

pub struct PostgresDatabase {
    client: Client,
    dialect: PostgresDialect,
    lock_timeout: LockTimeout,
}

/// The apply lock's keys (see `Database::lock_apply`): ruin's own class (`ruin` in ASCII) and the
/// schema the connection works in.
const APPLY_LOCK: &str = "1920298350, hashtext(current_schema())";

/// Why a run of steps failed: waiting for a lock longer than `lock_timeout` (worth trying again)
/// or anything else.
enum StepError {
    LockTimeout(Error),
    Other(Error),
}

impl From<Error> for StepError {
    fn from(e: Error) -> Self {
        StepError::Other(e)
    }
}

impl StepError {
    fn into_error(self) -> Error {
        match self {
            StepError::LockTimeout(e) | StepError::Other(e) => e,
        }
    }
}

/// Postgres errors render as a bare "db error"; surface the server's message, detail and hint.
pub(crate) fn pg_err(e: postgres::Error) -> Error {
    match e.as_db_error() {
        Some(db) => {
            let mut msg = format!("{}: {}", db.severity(), db.message());
            if let Some(detail) = db.detail() {
                msg.push_str(&format!("\n  detail: {detail}"));
            }
            if let Some(hint) = db.hint() {
                msg.push_str(&format!("\n  hint: {hint}"));
            }
            Error::Database(msg)
        }
        // Connection and TLS failures keep the reason in the source chain.
        None => {
            let mut msg = e.to_string();
            let mut source = std::error::Error::source(&e);
            while let Some(cause) = source {
                msg.push_str(&format!(": {cause}"));
                source = cause.source();
            }
            Error::Database(msg)
        }
    }
}

fn run_step(
    client: &mut impl GenericClient,
    step: &Step,
    report: &mut ExecReport,
) -> std::result::Result<(), StepError> {
    let fail = |e: postgres::Error| {
        let timed_out = e.code() == Some(&SqlState::LOCK_NOT_AVAILABLE);
        let Error::Database(msg) = pg_err(e) else { unreachable!() };
        let e = Error::Database(format!("{msg}\n  while running step #{}: {}", step.node, step.sql));
        if timed_out { StepError::LockTimeout(e) } else { StepError::Other(e) }
    };
    match &step.kind {
        StepKind::Exec => client.batch_execute(&step.sql).map_err(fail),
        StepKind::Batched => loop {
            // Outside a transaction each execution commits on its own.
            let changed = client.execute(step.sql.as_str(), &[]).map_err(fail)?;
            if changed == 0 {
                return Ok(());
            }
            report.batches += 1;
            report.rows += changed;
        },
        StepKind::Check { expect, message } => {
            let got = client
                .simple_query(&step.sql)
                .map_err(fail)?
                .into_iter()
                .find_map(|m| match m {
                    SimpleQueryMessage::Row(row) => Some(row.get(0).unwrap_or_default().to_string()),
                    _ => None,
                })
                .unwrap_or_default();
            if got == *expect {
                Ok(())
            } else {
                Err(Error::Database(format!("{message} (check returned {got})")).into())
            }
        }
        StepKind::Data { .. } => Err(ruin_core::steps::data_step_error(step.node).into()),
    }
}

/// First value of the first row of a simple-protocol query, as text.
fn first_value(client: &mut impl GenericClient, sql: &str) -> std::result::Result<String, postgres::Error> {
    Ok(client
        .simple_query(sql)?
        .into_iter()
        .find_map(|m| match m {
            SimpleQueryMessage::Row(row) => Some(row.get(0).unwrap_or_default().to_string()),
            _ => None,
        })
        .unwrap_or_default())
}

impl PostgresDatabase {
    /// Connects and builds the dialect for the server's reported version.
    pub fn connect(url: &str) -> Result<Self> {
        let (url, tls) = crate::tls::connector(url)?;
        let mut client = Client::connect(&url, tls).map_err(pg_err)?;
        let reported: String = client.query_one("SHOW server_version", &[]).map_err(pg_err)?.get(0);
        let version = Version::parse(&reported)
            .ok_or_else(|| Error::Database(format!("unrecognised postgres version `{reported}`")))?;
        Ok(PostgresDatabase {
            client,
            dialect: PostgresDialect::new(version)?,
            lock_timeout: LockTimeout::default(),
        })
    }

    /// Runs `steps` once: in one transaction if they are transactional (then there may be any
    /// number), else the one step on its own. Under the lock timeout (see [`LockTimeout::bounds`]),
    /// all of a transaction's statements, or a step outside one that takes a lock that makes
    /// others wait. What a step outside a transaction changed is committed even when it fails
    /// (the batches a backfill finished), so its rows count either way.
    fn run_unit(&mut self, steps: &[Step], report: &mut ExecReport) -> std::result::Result<(), StepError> {
        let ms = self.lock_timeout.timeout.as_millis();
        if steps[0].transactional {
            let mut tx = self.client.transaction().map_err(pg_err)?;
            if ms > 0 {
                tx.batch_execute(&format!("SET LOCAL lock_timeout = '{ms}ms'")).map_err(pg_err)?;
            }
            let mut unit = ExecReport::default();
            for step in steps {
                run_step(&mut tx, step, &mut unit)?;
            }
            tx.commit().map_err(pg_err)?;
            report.rows += unit.rows;
            report.batches += unit.batches;
            return Ok(());
        }
        let bounded = ms > 0 && LockTimeout::bounds(&steps[0]);
        if bounded {
            self.client.batch_execute(&format!("SET lock_timeout = '{ms}ms'")).map_err(pg_err)?;
        }
        let result = run_step(&mut self.client, &steps[0], report);
        if bounded {
            self.client.batch_execute("RESET lock_timeout").map_err(pg_err)?;
        }
        result
    }

    pub fn client(&mut self) -> &mut Client {
        &mut self.client
    }
}

impl Database for PostgresDatabase {
    fn dialect(&self) -> &dyn Dialect {
        &self.dialect
    }

    fn introspect(&mut self) -> Result<Schema> {
        introspect(&mut self.client, &self.dialect)
    }

    fn read_roles(&mut self, managed: &[String]) -> Result<ruin_core::roles::RoleState> {
        crate::introspect::read_roles(&mut self.client, managed)
    }

    /// Runs consecutive transactional steps in one transaction each run; a non-transactional
    /// step (e.g. `CREATE INDEX CONCURRENTLY`, or a batched backfill whose batches commit one at a
    /// time) commits what came before and runs on its own.
    ///
    /// A wait for a lock longer than the lock timeout (see [`Database::set_lock_timeout`]) rolls
    /// the transaction back (or stops the step), so the queries queued behind the request run;
    /// after a pause it runs again, up to the policy's retries.
    fn execute(&mut self, plan: &PhysicalPlan) -> Result<ExecReport> {
        let mut report = ExecReport::default();
        let mut start = 0;
        while start < plan.steps.len() {
            let end = if plan.steps[start].transactional {
                (start..plan.steps.len()).find(|&i| !plan.steps[i].transactional).unwrap_or(plan.steps.len())
            } else {
                start + 1
            };
            let unit = &plan.steps[start..end];
            let mut attempt = 0;
            loop {
                match self.run_unit(unit, &mut report) {
                    Ok(()) => break,
                    Err(StepError::LockTimeout(_)) if attempt < self.lock_timeout.retries => {
                        attempt += 1;
                        report.lock_retries += 1;
                        let pause = self.lock_timeout.backoff(attempt);
                        eprintln!(
                            "ruin: step #{} waited longer than lock_timeout ({}ms) for a lock; trying again in {}s \
                             (retry {attempt} of {})",
                            unit[0].node,
                            self.lock_timeout.timeout.as_millis(),
                            pause.as_secs(),
                            self.lock_timeout.retries
                        );
                        std::thread::sleep(pause);
                    }
                    Err(StepError::LockTimeout(Error::Database(msg))) => {
                        return Err(Error::Database(format!(
                            "{msg}\n  gave up after {} attempt(s), each waiting at most lock_timeout ({}ms): a \
                             long transaction holds a lock this step needs (see pg_stat_activity). Apply again \
                             once it ends, or raise --lock-timeout / --lock-retries",
                            attempt + 1,
                            self.lock_timeout.timeout.as_millis()
                        )));
                    }
                    Err(e) => return Err(e.into_error()),
                }
            }
            start = end;
        }
        Ok(report)
    }

    fn set_lock_timeout(&mut self, policy: LockTimeout) {
        self.lock_timeout = policy;
    }

    /// A session-level advisory lock on this schema (advisory locks belong to the database already):
    /// other sessions taking it wait, nothing else does.
    fn lock_apply(&mut self) -> Result<()> {
        let got: bool = self
            .client
            .query_one(&format!("SELECT pg_try_advisory_lock({APPLY_LOCK})"), &[])
            .map_err(pg_err)?
            .get(0);
        if !got {
            eprintln!(
                "ruin: another ruin apply is running on this schema; waiting for it to finish (pg_advisory_lock)"
            );
            self.client.batch_execute(&format!("SELECT pg_advisory_lock({APPLY_LOCK})")).map_err(pg_err)?;
        }
        Ok(())
    }

    fn unlock_apply(&mut self) -> Result<()> {
        self.client.batch_execute(&format!("SELECT pg_advisory_unlock({APPLY_LOCK})")).map_err(pg_err)
    }

    fn execute_script(&mut self, sql: &str) -> Result<()> {
        self.client.batch_execute(sql).map_err(pg_err)
    }

    fn has_table(&mut self, name: &str) -> Result<bool> {
        // A literal, not a parameter: to_regclass takes `cstring` on older servers. Quoted as an
        // identifier inside, so the name is taken as written.
        let ident = format!("\"{}\"", name.replace('"', "\"\""));
        let sql = format!("SELECT to_regclass('{}') IS NOT NULL", ident.replace('\'', "''"));
        Ok(self.client.query_one(sql.as_str(), &[]).map_err(pg_err)?.get(0))
    }

    fn read_meta(&mut self, key: &str) -> Result<Option<String>> {
        let exists: bool = self
            .client
            // A literal, not a parameter: to_regclass takes `cstring` on older servers.
            .query_one("SELECT to_regclass('_ruin_meta') IS NOT NULL", &[])
            .map_err(pg_err)?
            .get(0);
        if !exists {
            return Ok(None);
        }
        let row =
            self.client.query_opt("SELECT value FROM _ruin_meta WHERE key = $1", &[&key]).map_err(pg_err)?;
        Ok(row.map(|r| r.get(0)))
    }

    fn write_meta(&mut self, key: &str, value: &str) -> Result<()> {
        self.client.batch_execute(state::META_DDL).map_err(pg_err)?;
        self.client
            .execute(
                "INSERT INTO _ruin_meta (key, value) VALUES ($1, $2)
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                &[&key, &value],
            )
            .map_err(pg_err)?;
        Ok(())
    }

    fn read_meta_prefix(&mut self, prefix: &str) -> Result<Vec<(String, String)>> {
        let exists: bool = self
            .client
            .query_one("SELECT to_regclass('_ruin_meta') IS NOT NULL", &[])
            .map_err(pg_err)?
            .get(0);
        if !exists {
            return Ok(Vec::new());
        }
        let rows = self
            .client
            .query(
                "SELECT key, value FROM _ruin_meta WHERE substr(key, 1, length($1)) = $1 ORDER BY key",
                &[&prefix],
            )
            .map_err(pg_err)?;
        Ok(rows.into_iter().map(|r| (r.get(0), r.get(1))).collect())
    }

    fn run_step_unit(&mut self, unit: &StepUnit<'_>) -> Result<u64> {
        self.client.batch_execute(state::META_DDL).map_err(pg_err)?;
        let mut tx = self.client.transaction().map_err(pg_err)?;
        let fail = |sql: &str| {
            let sql = sql.to_string();
            move |e: postgres::Error| {
                let Error::Database(msg) = pg_err(e) else { unreachable!() };
                Error::Database(format!("{msg}\n  while running: {sql}"))
            }
        };
        let rows = match unit.sql {
            None => 0,
            // The simple protocol runs any number of statements and reports each one's rows.
            Some(sql) => tx
                .simple_query(sql)
                .map_err(fail(sql))?
                .iter()
                .map(|m| match m {
                    SimpleQueryMessage::CommandComplete(n) => *n,
                    _ => 0,
                })
                .sum(),
        };
        if let Some((query, message)) = unit.check {
            let got = first_value(&mut tx, query).map_err(fail(query))?;
            if got != "1" {
                return Err(Error::Database(format!("{message} (verify returned {got})")));
            }
        }
        tx.execute(
            "INSERT INTO _ruin_meta (key, value) VALUES ($1, $2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            &[&unit.key, &(unit.record)(rows)],
        )
        .map_err(pg_err)?;
        tx.commit().map_err(pg_err)?;
        Ok(rows)
    }

    fn query_rows(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        // The simple protocol returns every value as text, whatever its type.
        Ok(self
            .client
            .simple_query(sql)
            .map_err(pg_err)?
            .into_iter()
            .filter_map(|m| match m {
                SimpleQueryMessage::Row(row) => {
                    Some((0..row.len()).map(|i| row.get(i).map(str::to_string)).collect())
                }
                _ => None,
            })
            .collect())
    }

    fn query_scalar(&mut self, sql: &str) -> Result<Option<String>> {
        // The simple protocol returns every value as text, whatever its type.
        for message in self.client.simple_query(sql).map_err(pg_err)? {
            if let SimpleQueryMessage::Row(row) = message {
                return Ok(row.get(0).map(str::to_string));
            }
        }
        Ok(None)
    }
}
