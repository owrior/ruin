use postgres::{Client, GenericClient, SimpleQueryMessage};
use ruin_core::{
    Database, Dialect, Error, ExecReport, PhysicalPlan, Result, Schema, Step, StepKind, Version, state,
    steps::StepUnit,
};

use crate::dialect::PostgresDialect;
use crate::introspect::introspect;

pub struct PostgresDatabase {
    client: Client,
    dialect: PostgresDialect,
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

/// A batched step's connection: the client, or the plan's transaction.
struct Batches<'a, C> {
    client: &'a mut C,
    node: ruin_core::NodeId,
}

fn batch_fail(node: ruin_core::NodeId, sql: &str) -> impl Fn(postgres::Error) -> Error + use<> {
    let sql = sql.to_string();
    move |e| {
        let Error::Database(msg) = pg_err(e) else { unreachable!() };
        Error::Database(format!("{msg}\n  while running step #{node}: {sql}"))
    }
}

impl<C: GenericClient> ruin_core::batching::BatchConn for Batches<'_, C> {
    fn rows(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        let fail = batch_fail(self.node, sql);
        // The simple protocol returns every value as text, whatever its type.
        Ok(self
            .client
            .simple_query(sql)
            .map_err(fail)?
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
        let fail = batch_fail(self.node, sql);
        // Outside a transaction each execution commits on its own.
        self.client.execute(sql, &[]).map_err(fail)
    }
}

fn run_step(
    client: &mut impl GenericClient,
    dialect: &dyn Dialect,
    step: &Step,
    report: &mut ExecReport,
) -> Result<()> {
    let fail = |e: postgres::Error| {
        let Error::Database(msg) = pg_err(e) else { unreachable!() };
        Error::Database(format!("{msg}\n  while running step #{}: {}", step.node, step.sql))
    };
    match &step.kind {
        StepKind::Exec => client.batch_execute(&step.sql).map_err(fail),
        StepKind::Batched { .. } | StepKind::Keyset { .. } => {
            let pause = !step.transactional;
            ruin_core::batching::run(dialect, &mut Batches { client, node: step.node }, step, report, pause)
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
                Err(Error::Database(format!("{message} (check returned {got})")))
            }
        }
        StepKind::Data { .. } => Err(ruin_core::steps::data_step_error(step.node)),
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
        Ok(PostgresDatabase { client, dialect: PostgresDialect::new(version)? })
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
    fn execute(&mut self, plan: &PhysicalPlan) -> Result<ExecReport> {
        let mut report = ExecReport::default();
        let mut steps = plan.steps.iter().peekable();
        while let Some(step) = steps.next() {
            if !step.transactional {
                run_step(&mut self.client, &self.dialect, step, &mut report)?;
                continue;
            }
            let mut tx = self.client.transaction().map_err(pg_err)?;
            run_step(&mut tx, &self.dialect, step, &mut report)?;
            while let Some(next) = steps.next_if(|s| s.transactional) {
                run_step(&mut tx, &self.dialect, next, &mut report)?;
            }
            tx.commit().map_err(pg_err)?;
        }
        Ok(report)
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
