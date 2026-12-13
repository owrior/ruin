use postgres::error::SqlState;
use postgres::{Client, GenericClient, SimpleQueryMessage};
use ruin_core::locks::{LockTimeout, Retries, Transient};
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

/// Whether `e` rolled back what it stopped in a way worth trying again: a lock timeout
/// (`55P03`) or a deadlock (`40P01`).
fn transient(e: &postgres::Error) -> Option<Transient> {
    match e.code() {
        Some(c) if *c == SqlState::LOCK_NOT_AVAILABLE => Some(Transient::LockTimeout),
        Some(c) if *c == SqlState::T_R_DEADLOCK_DETECTED => Some(Transient::Deadlock),
        _ => None,
    }
}

/// Why a run of steps failed: in a way worth trying again (see [`Transient`]) or any other.
enum StepError {
    Transient(Transient, Error),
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
            StepError::Transient(_, e) | StepError::Other(e) => e,
        }
    }
}

/// The error once the budget is spent: the server's message, how many attempts were made and what
/// to do.
fn give_up(retries: &Retries, cause: Transient, e: Error) -> Error {
    let Error::Database(msg) = e else { return e };
    let attempts = retries.attempt + 1;
    Error::Database(match cause {
        Transient::LockTimeout if retries.bounded => format!(
            "{msg}\n  gave up after {attempts} attempt(s), each waiting at most lock_timeout ({}ms): a long \
             transaction holds a lock this step needs (see pg_stat_activity). Apply again once it ends, or \
             raise --lock-timeout / --lock-retries",
            retries.policy.timeout.as_millis()
        ),
        Transient::LockTimeout => format!(
            "{msg}\n  gave up after {attempts} attempt(s), each stopped by the role's or database's own \
             lock_timeout (ruin sets none here): a long transaction holds a lock this step needs (see \
             pg_stat_activity). Apply again once it ends, or raise --lock-retries"
        ),
        Transient::Deadlock => format!(
            "{msg}\n  gave up after {attempts} attempt(s), the last one deadlocked with another transaction \
             (the server log names it): something takes these tables' locks in another order than this plan. \
             Everything that attempt did is rolled back; apply again, or raise --lock-retries"
        ),
    })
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

/// A failed statement of step `node`, classified (see [`Transient`]).
fn step_error(e: postgres::Error, node: ruin_core::NodeId, sql: &str) -> StepError {
    let cause = transient(&e);
    let Error::Database(msg) = pg_err(e) else { unreachable!() };
    let e = Error::Database(format!("{msg}\n  while running step #{node}: {sql}"));
    match cause {
        Some(cause) => StepError::Transient(cause, e),
        None => StepError::Other(e),
    }
}

/// One statement taking, in plan order, every table and view lock `steps` declare on relations
/// that exist when the transaction starts (a table the plan renames is locked under its old name;
/// one it creates doesn't exist yet). `None` when they declare none.
///
/// A view is found by its OID and locked without what it reads: `LOCK TABLE` on a view locks the
/// relations it reads in the same mode too, which for `ACCESS EXCLUSIVE` (a `DROP VIEW`) would
/// stop reads of tables the plan doesn't touch. `ACCESS EXCLUSIVE` on a view alone is taken by
/// `ALTER VIEW ... OWNER TO` its current owner, which changes nothing (Postgres skips an owner
/// change to the same role) but takes the lock any `ALTER VIEW` does, on the view only. It is a
/// DDL command all the same: event triggers fire for it (an audit log or DDL replication sees an
/// `ALTER VIEW` on every attempt). Refused (not the view's owner, or an event trigger raising),
/// the view is left to its own statement, as before: the refusal rolls back only its
/// subtransaction. A lock timeout is not caught. Weaker view locks (`ACCESS SHARE`, a `GRANT` on 18)
/// use `LOCK TABLE`: the same mode on what the view reads makes nothing wait but `ACCESS
/// EXCLUSIVE`.
fn up_front_locks(d: &PostgresDialect, steps: &[Step]) -> Option<String> {
    use ruin_core::sql::SqlWriter;
    let mut taken: Vec<(&str, &str)> = Vec::new();
    for lock in steps.iter().flat_map(|s| &s.locks).filter(|l| !l.database) {
        if !taken.contains(&(lock.table.as_str(), lock.mode.as_str())) {
            taken.push((&lock.table, &lock.mode));
        }
    }
    if taken.is_empty() {
        return None;
    }
    let body: String = taken
        .iter()
        .map(|(table, mode)| {
            let t = d.quote_ident(table);
            let view = if *mode == "ACCESS EXCLUSIVE" {
                "BEGIN EXECUTE format('ALTER VIEW %s OWNER TO %I', r.oid::regclass, pg_get_userbyid(r.relowner)); \
                 EXCEPTION WHEN insufficient_privilege OR raise_exception THEN NULL; END;"
                    .to_string()
            } else {
                format!("LOCK TABLE {t} IN {mode} MODE;")
            };
            format!(
                " SELECT oid, relkind, relowner INTO r FROM pg_class WHERE oid = to_regclass({}); \
                 IF r.relkind IN ('r', 'p') THEN LOCK TABLE {t} IN {mode} MODE; \
                 ELSIF r.relkind = 'v' THEN {view} END IF;",
                d.quote_literal(&t)
            )
        })
        .collect();
    Some(format!("DO $ruin$ DECLARE r record; BEGIN{body} END $ruin$"))
}

/// Where trying non-transactional step `i` again starts after a lock timeout or a deadlock, or
/// `None` when it can't be.
///
/// Outside a transaction, a statement stopped that way changed nothing: one statement (several
/// in one simple query run as one implicit transaction) is rolled back whole, and a batched
/// step's batches are retried in place, one statement each (see [`Batches`]). `DROP INDEX
/// CONCURRENTLY` stopped part-way leaves the index (INVALID) behind, which it drops when run
/// again. Not so `CREATE INDEX CONCURRENTLY`: stopped, it leaves an INVALID index of its name
/// behind, so running it again would fail on the name. Its retry starts at the drop of that
/// leftover the dialect puts right before it (`DROP INDEX CONCURRENTLY IF EXISTS`, same
/// operation, same name); one without it is not retried.
fn retry_from(steps: &[Step], i: usize) -> Option<usize> {
    let step = &steps[i];
    let sql = step.sql.trim_start();
    let builds = ["CREATE INDEX CONCURRENTLY ", "CREATE UNIQUE INDEX CONCURRENTLY "]
        .iter()
        .any(|p| sql.len() >= p.len() && sql[..p.len()].eq_ignore_ascii_case(p));
    if !builds {
        return Some(i);
    }
    let prev = i.checked_sub(1)?;
    let drop = &steps[prev];
    let name = drop.sql.strip_prefix("DROP INDEX CONCURRENTLY IF EXISTS ")?;
    let same =
        drop.node == step.node && !drop.transactional && sql.contains(&format!("CONCURRENTLY {name} ON "));
    same.then_some(prev)
}

/// A batched step's connection: the client, or the plan's transaction.
struct Batches<'a, C> {
    client: &'a mut C,
    node: ruin_core::NodeId,
    /// Outside a transaction, where each statement commits on its own: a statement stopped by a
    /// lock timeout or a deadlock is rolled back alone (the batches before it stay committed), so
    /// it runs again in place, within the unit's retries. `None` in a transaction, which the
    /// failure aborts: the whole unit runs again.
    retries: Option<&'a mut Retries>,
    /// Why the last statement failed, if worth trying again (see [`StepError`]).
    transient: Option<Transient>,
}

fn batch_fail(node: ruin_core::NodeId, sql: &str) -> impl Fn(postgres::Error) -> Error + use<> {
    let sql = sql.to_string();
    move |e| {
        let Error::Database(msg) = pg_err(e) else { unreachable!() };
        Error::Database(format!("{msg}\n  while running step #{node}: {sql}"))
    }
}

impl<C: GenericClient> Batches<'_, C> {
    /// Runs `run` (one statement), again in place after a lock timeout or a deadlock where that
    /// is safe (see `retries`) and the budget allows.
    fn statement<T>(
        &mut self,
        sql: &str,
        mut run: impl FnMut(&mut C) -> std::result::Result<T, postgres::Error>,
    ) -> Result<T> {
        let client = &mut *self.client;
        let result = match self.retries.as_deref_mut() {
            // Each statement that succeeds resets the budget (see `Retries::statement`).
            Some(retries) => {
                retries.statement(&format_args!("step #{}", self.node), transient, || run(client))
            }
            None => run(client).map_err(|e| (transient(&e), e)),
        };
        // Only the last statement's cause counts: a transient failure swallowed by the caller
        // (an estimate read for show) must not make a later, other error look transient.
        self.transient = result.as_ref().err().and_then(|(cause, _)| *cause);
        result.map_err(|(_, e)| batch_fail(self.node, sql)(e))
    }
}

impl<C: GenericClient> ruin_core::batching::BatchConn for Batches<'_, C> {
    fn rows(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        // The simple protocol returns every value as text, whatever its type.
        Ok(self
            .statement(sql, |c| c.simple_query(sql))?
            .into_iter()
            .filter_map(|m| match m {
                SimpleQueryMessage::Row(row) => {
                    Some((0..row.len()).map(|i| row.get(i).map(str::to_string)).collect())
                }
                _ => None,
            })
            .collect())
    }

    fn exec(&mut self, sql: &str) -> Result<u64> {
        // Outside a transaction each execution commits on its own.
        self.statement(sql, |c| c.execute(sql, &[]))
    }
}

/// Runs `step`. `retries` is for the batches of a step outside a transaction (see [`Batches`]).
fn run_step(
    client: &mut impl GenericClient,
    dialect: &dyn Dialect,
    step: &Step,
    report: &mut ExecReport,
    retries: Option<&mut Retries>,
) -> std::result::Result<(), StepError> {
    let fail = |e: postgres::Error| step_error(e, step.node, &step.sql);
    match &step.kind {
        StepKind::Exec => client.batch_execute(&step.sql).map_err(fail),
        StepKind::Batched { .. } | StepKind::Keyset { .. } => {
            let pause = !step.transactional;
            let mut conn = Batches { client, node: step.node, retries, transient: None };
            ruin_core::batching::run(dialect, &mut conn, step, report, pause).map_err(|e| {
                match conn.transient {
                    Some(cause) => StepError::Transient(cause, e),
                    None => StepError::Other(e),
                }
            })
        }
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
    /// number), else the one step on its own.
    ///
    /// The whole transaction runs under `lock_timeout`. Just before its first statement that
    /// holds others up (see [`LockTimeout::holds_up`]: a rewrite, scan or build under a lock that
    /// blocks reads or writes) it takes the table locks of that statement and every one after it
    /// (see [`up_front_locks`]): a timeout can then only strike before that statement, so trying
    /// again never repeats it, while a scan that lets writes through (a NOT NULL verification)
    /// still runs before the locks of what follows it are taken. A timeout after it means a lock
    /// no statement declares: rare, and still bounded. A step outside a transaction runs under
    /// the timeout if its lock makes others wait (see [`LockTimeout::bounds`]), else with none.
    /// The timeout is always set, so a role's or database's own `lock_timeout` doesn't apply
    /// instead. What a step outside a transaction changed is committed even when it fails (the
    /// batches a backfill finished), so its rows count either way; its batches are retried in
    /// place (see [`Batches`]).
    fn run_unit(
        &mut self,
        steps: &[Step],
        report: &mut ExecReport,
        retries: &mut Retries,
    ) -> std::result::Result<(), StepError> {
        let ms = self.lock_timeout.timeout.as_millis();
        if steps[0].transactional {
            let mut tx = self.client.transaction().map_err(pg_err)?;
            tx.batch_execute(&format!("SET LOCAL lock_timeout = '{ms}ms'")).map_err(pg_err)?;
            let ahead = steps.iter().position(LockTimeout::holds_up);
            let mut unit = ExecReport::default();
            for (i, step) in steps.iter().enumerate() {
                if Some(i) == ahead
                    && let Some(sql) = up_front_locks(&self.dialect, &steps[i..])
                {
                    tx.batch_execute(&sql).map_err(|e| step_error(e, step.node, &sql))?;
                }
                run_step(&mut tx, &self.dialect, step, &mut unit, None)?;
            }
            // Deferred constraint checks run at commit, and can deadlock there too: the commit
            // then rolls everything back, like any statement of the transaction.
            tx.commit().map_err(|e| step_error(e, steps[steps.len() - 1].node, "COMMIT"))?;
            report.rows += unit.rows;
            report.batches += unit.batches;
            return Ok(());
        }
        let ms = if LockTimeout::bounds(&steps[0]) { ms } else { 0 };
        self.client.batch_execute(&format!("SET lock_timeout = '{ms}ms'")).map_err(pg_err)?;
        let result = run_step(&mut self.client, &self.dialect, &steps[0], report, Some(retries));
        self.client.batch_execute("RESET lock_timeout").map_err(pg_err)?;
        result
    }

    /// One attempt at [`Database::run_step_unit`].
    fn try_step_unit(&mut self, unit: &StepUnit<'_>) -> std::result::Result<u64, StepError> {
        let mut tx = self.client.transaction().map_err(pg_err)?;
        let fail = |sql: &str| {
            let sql = sql.to_string();
            move |e: postgres::Error| {
                let cause = transient(&e);
                let Error::Database(msg) = pg_err(e) else { unreachable!() };
                let e = Error::Database(format!("{msg}\n  while running: {sql}"));
                match cause {
                    Some(cause) => StepError::Transient(cause, e),
                    None => StepError::Other(e),
                }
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
                return Err(Error::Database(format!("{message} (verify returned {got})")).into());
            }
        }
        tx.execute(
            "INSERT INTO _ruin_meta (key, value) VALUES ($1, $2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            &[&unit.key, &(unit.record)(rows)],
        )
        .map_err(fail("INSERT INTO _ruin_meta"))?;
        tx.commit().map_err(fail("COMMIT"))?;
        Ok(rows)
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

    fn table_sizes(&mut self, tables: &[String]) -> Result<std::collections::BTreeMap<String, u64>> {
        let rows = self
            .client
            .query(
                "SELECT c.relname::text, pg_total_relation_size(c.oid) FROM pg_class c WHERE c.relname = ANY($1) \
                 AND c.relnamespace = current_schema()::regnamespace AND c.relkind IN ('r', 'p')",
                &[&tables],
            )
            .map_err(pg_err)?;
        Ok(rows.iter().map(|r| (r.get::<_, String>(0), r.get::<_, i64>(1).max(0) as u64)).collect())
    }

    fn read_roles(&mut self, managed: &[String]) -> Result<ruin_core::roles::RoleState> {
        crate::introspect::read_roles(&mut self.client, managed)
    }

    /// Runs consecutive transactional steps in one transaction each run; a non-transactional
    /// step (e.g. `CREATE INDEX CONCURRENTLY`, or a batched backfill whose batches commit one at a
    /// time) commits what came before and runs on its own.
    ///
    /// A wait for a lock longer than the lock timeout (see [`Database::set_lock_timeout`]), or a
    /// deadlock with another transaction, rolls the transaction back (or stops the step), so the
    /// queries queued behind the request run; after a pause it runs again, up to the policy's
    /// retries (shared by both causes). Units before it stay committed and are not run again; a
    /// step outside a transaction starts again where [`retry_from`] says.
    fn execute(&mut self, plan: &PhysicalPlan) -> Result<ExecReport> {
        let mut report = ExecReport::default();
        let mut retries = Retries::new(self.lock_timeout);
        let steps = &plan.steps;
        // The end of the unit being retried: its budget lasts until it commits.
        let mut retrying_until = 0;
        let mut start = 0;
        while start < steps.len() {
            let end = if steps[start].transactional {
                (start..steps.len()).find(|&i| !steps[i].transactional).unwrap_or(steps.len())
            } else {
                start + 1
            };
            match self.run_unit(&steps[start..end], &mut report, &mut retries) {
                Ok(()) => {
                    if end >= retrying_until {
                        retries.attempt = 0;
                    }
                    start = end;
                }
                Err(StepError::Transient(cause, e)) => {
                    let from =
                        if steps[start].transactional { Some(start) } else { retry_from(steps, start) };
                    let Some(from) = from else { return Err(e) };
                    if !retries.again(cause, &format_args!("step #{}", steps[start].node)) {
                        return Err(give_up(&retries, cause, e));
                    }
                    retrying_until = retrying_until.max(end);
                    start = from;
                }
                Err(e) => return Err(e.into_error()),
            }
        }
        retries.report(&mut report);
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
            // As long as it takes, whatever the role's or database's own lock_timeout.
            self.client
                .batch_execute(&format!(
                    "SET lock_timeout = 0; SELECT pg_advisory_lock({APPLY_LOCK}); RESET lock_timeout"
                ))
                .map_err(pg_err)?;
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

    /// The unit's statements, its check and its record commit together, so a lock timeout or
    /// deadlock rolls all of them back: the unit runs again, within the lock retries (a batch of
    /// a batched step is one unit; those before it stay committed with their progress).
    fn run_step_unit(&mut self, unit: &StepUnit<'_>) -> Result<u64> {
        self.client.batch_execute(state::META_DDL).map_err(pg_err)?;
        let mut retries = Retries::new(self.lock_timeout);
        // Data steps take row locks, which queue only writers of the same rows: ruin sets no
        // lock_timeout for them, so one that times out is the role's or database's own.
        retries.bounded = false;
        let result = loop {
            match self.try_step_unit(unit) {
                Ok(rows) => break Ok(rows),
                Err(StepError::Transient(cause, e)) => {
                    if !retries.again(cause, &format_args!("data step unit ({})", unit.key)) {
                        break Err(give_up(&retries, cause, e));
                    }
                }
                Err(e) => break Err(e.into_error()),
            }
        };
        unit.retried.set(retries.retried());
        result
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

#[cfg(test)]
mod tests {
    use super::*;
    use ruin_core::logical::LogicalOp;
    use ruin_core::schema::Index;

    fn steps(op: LogicalOp) -> Vec<Step> {
        let d = PostgresDialect::new(Version::new(17, 0, 0)).unwrap();
        d.lower_op(&op)
            .unwrap()
            .into_iter()
            .map(|s| Step {
                node: 4,
                sql: s.sql,
                transactional: s.transactional,
                kind: s.kind,
                locks: s.locks,
            })
            .collect()
    }

    /// A concurrent build stopped by a deadlock runs again from the drop of the INVALID index it
    /// leaves behind; any other statement outside a transaction from itself.
    #[test]
    fn concurrent_builds_retry_from_the_leftover_drop() {
        for unique in [false, true] {
            let index = Index::on_columns("t_a_idx", vec!["a".into()], unique);
            let built =
                steps(LogicalOp::CreateIndex { table: "t".into(), index: index.clone(), concurrently: true });
            assert_eq!(built.len(), 2, "{built:?}");
            assert_eq!(retry_from(&built, 1), Some(0), "{built:?}");
            assert_eq!(retry_from(&built, 0), Some(0));
            // Not without its drop, nor after another index's.
            assert_eq!(retry_from(&built[1..], 0), None);
            let other = Index::on_columns("t_b_idx", vec!["b".into()], unique);
            let mut mixed =
                steps(LogicalOp::CreateIndex { table: "t".into(), index: other, concurrently: true });
            mixed.truncate(1);
            mixed.push(built[1].clone());
            assert_eq!(retry_from(&mixed, 1), None, "{mixed:?}");
            let dropped = steps(LogicalOp::DropIndex { table: "t".into(), index, concurrently: true });
            assert_eq!(retry_from(&dropped, 0), Some(0));
        }
    }
}
