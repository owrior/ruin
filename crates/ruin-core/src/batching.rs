//! Running batched changes (backfills, rows copied across a table move, enum value rewrites):
//! the loop every driver shares, the pause between batches and progress reports.
//!
//! A [`StepKind::Keyset`] step walks its table in key order, `limit` keys at a time: it reads the
//! next batch's last key, then changes the rows between the previous batch's last key and it.
//! Each batch reads at most `limit` rows, rows the change skips (already filled, or whose
//! transform is NULL) are not read again, and so the whole run is linear in the table's size.
//! A [`StepKind::Batched`] step is the fallback for a table with nothing to order by (no primary
//! key, and no stable row id): one statement changing at most a batch of rows, run until it
//! changes none.
//!
//! The pause between batches ([`set_pause`]) and where progress goes ([`set_progress`]) are
//! settings of the running apply, not of the plan: the same plan can run quickly against a
//! development database and gently against production.

use std::cell::{Cell, RefCell};
use std::time::Duration;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::physical::{ExecReport, Step, StepKind};
use crate::steps::{KeyColumn, key_literal};

/// The connection a driver runs a batched step on (a client, or the plan's transaction).
pub trait BatchConn {
    /// Every row the query returns, values as text.
    fn rows(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>>;
    /// Runs a change, returning the rows it changed. Outside a transaction it commits.
    fn exec(&mut self, sql: &str) -> Result<u64>;
}

/// How far a batched change has got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress<'a> {
    /// What runs (`backfill orders.total`), or the plan node for a fallback batch (`#4`).
    pub label: &'a str,
    pub batches: u64,
    /// Rows changed so far.
    pub changed: u64,
    /// Rows walked so far (keyset batches only).
    pub scanned: Option<u64>,
    /// The walked table's estimated row count, when the engine has one.
    pub total: Option<u64>,
    /// The last report for this change.
    pub done: bool,
}

type Sink = Box<dyn FnMut(&Progress<'_>)>;

thread_local! {
    static PAUSE: Cell<Duration> = const { Cell::new(Duration::ZERO) };
    static SINK: RefCell<Option<Sink>> = const { RefCell::new(None) };
}

/// Sleep this long between batches (default none), to leave room for replication to catch up
/// and for other writers. Batches that run inside a plan's transaction (SQLite) do not pause:
/// that would only hold the write lock longer.
pub fn set_pause(pause: Duration) {
    PAUSE.with(|p| p.set(pause));
}

pub fn pause() -> Duration {
    PAUSE.with(Cell::get)
}

/// Where progress reports go: after every batch, and once when a change is done.
pub fn set_progress(sink: Option<Sink>) {
    SINK.with(|s| *s.borrow_mut() = sink);
}

/// Sends a progress report to the sink, if any.
pub fn report_progress(progress: &Progress<'_>) {
    SINK.with(|s| {
        if let Some(sink) = s.borrow_mut().as_mut() {
            sink(progress);
        }
    });
}

/// Sleeps for the configured pause, unless `allowed` is false.
pub fn sleep_between(allowed: bool) {
    let p = pause();
    if allowed && !p.is_zero() {
        std::thread::sleep(p);
    }
}

/// The key as a single comparable value: the column, or a row value of the columns.
fn tuple(columns: &[String]) -> String {
    if columns.len() == 1 { columns[0].clone() } else { format!("({})", columns.join(", ")) }
}

/// The query for the keys of the batch after `after` (a key literal; `None` for the first).
pub fn select_keys(table: &str, columns: &[String], after: Option<&str>, limit: u32) -> String {
    let cols = columns.join(", ");
    let from = after.map(|a| format!(" WHERE {} > {a}", tuple(columns))).unwrap_or_default();
    format!("SELECT {cols} FROM {table}{from} ORDER BY {cols} LIMIT {limit}")
}

/// The step's change for the rows in `(after, last]` (`after` `None` for the first batch).
pub fn change_upto(sql: &str, range: &str, after: Option<&str>, last: &str) -> String {
    let lower = after.map(|a| format!(" AND {range} > {a}")).unwrap_or_default();
    format!("{sql}{lower} AND {range} <= {last}")
}

/// A keyset step's two statements as the plan shows them, with `:after` and `:last` standing
/// for the previous batch's last key and this batch's.
pub fn templates(step: &Step) -> Option<(String, String)> {
    let StepKind::Keyset { table, columns, range, limit, .. } = &step.kind else { return None };
    Some((
        select_keys(table, columns, Some(":after"), *limit),
        change_upto(&step.sql, range, Some(":after"), ":last"),
    ))
}

/// Runs a [`StepKind::Batched`] or [`StepKind::Keyset`] step to completion on `conn`, adding
/// its rows and batches to `report`. `pause` is whether to pause between batches (false inside a
/// transaction).
pub fn run(
    dialect: &dyn Dialect,
    conn: &mut dyn BatchConn,
    step: &Step,
    report: &mut ExecReport,
    pause: bool,
) -> Result<()> {
    match &step.kind {
        StepKind::Batched => {
            let label = format!("#{}", step.node);
            let (mut changed, mut batches) = (0, 0);
            loop {
                let n = conn.exec(&step.sql)?;
                if n == 0 {
                    break;
                }
                changed += n;
                batches += 1;
                report.rows += n;
                report.batches += 1;
                report_progress(&Progress {
                    label: &label,
                    batches,
                    changed,
                    scanned: None,
                    total: None,
                    done: false,
                });
                sleep_between(pause);
            }
            if batches > 0 {
                report_progress(&Progress {
                    label: &label,
                    batches,
                    changed,
                    scanned: None,
                    total: None,
                    done: true,
                });
            }
            Ok(())
        }
        StepKind::Keyset { label, table, columns, key, range, limit, estimate } => {
            // An estimate is only for show: a failure to read one does not stop the change.
            let total = estimate
                .as_deref()
                .and_then(|q| conn.rows(q).ok())
                .and_then(|rows| rows.into_iter().next())
                .and_then(|row| row.into_iter().next().flatten())
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|n| *n > 0.0)
                .map(|n| n as u64);
            let mut after: Option<String> = None;
            let (mut changed, mut batches, mut scanned) = (0, 0, 0);
            loop {
                let found = conn.rows(&select_keys(table, columns, after.as_deref(), *limit))?;
                let Some(end) = found.last() else { break };
                let last = literal(dialect, key, end, label)?;
                // The engine compares keys differently from how they read back (a collation, a
                // rounded float): walking on would repeat this batch forever.
                if after.as_deref() == Some(last.as_str()) {
                    return Err(Error::Database(format!(
                        "{label}: the walk by key did not advance past {last} (step #{}); \
                         the batches before it are committed",
                        step.node
                    )));
                }
                let n = conn.exec(&change_upto(&step.sql, range, after.as_deref(), &last))?;
                changed += n;
                batches += 1;
                scanned += found.len() as u64;
                report.rows += n;
                report.batches += 1;
                let more = found.len() as u64 >= u64::from(*limit);
                report_progress(&Progress {
                    label,
                    batches,
                    changed,
                    scanned: Some(scanned),
                    total,
                    done: !more,
                });
                if !more {
                    break;
                }
                after = Some(last);
                sleep_between(pause);
            }
            Ok(())
        }
        _ => Err(Error::Database(format!("step #{} is not a batched step", step.node))),
    }
}

/// A key read back from the database as a literal; a NULL in a key column cannot be walked past.
fn literal(dialect: &dyn Dialect, key: &[KeyColumn], row: &[Option<String>], label: &str) -> Result<String> {
    let values: Vec<String> = row
        .iter()
        .map(|v| v.clone().ok_or_else(|| Error::Database(format!("{label}: a row has a NULL key"))))
        .collect::<Result<_>>()?;
    Ok(key_literal(dialect, key, &values))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyset_statements() {
        let cols = vec!["\"a\"".to_string(), "\"b\"".to_string()];
        assert_eq!(
            select_keys("\"t\"", &cols, None, 10),
            "SELECT \"a\", \"b\" FROM \"t\" ORDER BY \"a\", \"b\" LIMIT 10"
        );
        assert_eq!(
            select_keys("\"t\"", &cols, Some("(1, 'x')"), 10),
            "SELECT \"a\", \"b\" FROM \"t\" WHERE (\"a\", \"b\") > (1, 'x') ORDER BY \"a\", \"b\" LIMIT 10"
        );
        assert_eq!(
            change_upto("UPDATE \"t\" SET \"c\" = 1 WHERE \"c\" IS NULL", "\"id\"", None, "5"),
            "UPDATE \"t\" SET \"c\" = 1 WHERE \"c\" IS NULL AND \"id\" <= 5"
        );
        assert_eq!(
            change_upto("UPDATE \"t\" SET \"c\" = 1 WHERE \"c\" IS NULL", "\"id\"", Some("2"), "5"),
            "UPDATE \"t\" SET \"c\" = 1 WHERE \"c\" IS NULL AND \"id\" > 2 AND \"id\" <= 5"
        );
    }
}
