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
use crate::steps::{KeyColumn, key_literals};

/// The connection a driver runs a batched step on (a client, or the plan's transaction).
pub trait BatchConn {
    /// Every row the query returns, values as text.
    fn rows(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>>;
    /// Runs a change, returning the rows it changed. Outside a transaction it commits.
    fn exec(&mut self, sql: &str) -> Result<u64>;
}

/// How far a batched change has got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchProgress<'a> {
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

type Sink = Box<dyn FnMut(&BatchProgress<'_>)>;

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
pub fn report_progress(progress: &BatchProgress<'_>) {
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

/// `cols op lits` for a key of one or more columns, `strict` being the operator for the columns
/// before the last (`>` for `>`, `<` for `<=`). As a row value (`(a, b) > (1, 'x')`) where the
/// engine walks an index for one; spelled out (`a > 1 OR (a = 1 AND b > 'x')`) where it does not
/// (MySQL: a row value comparison gets no range scan, so every batch would read the whole table).
#[cfg(test)]
fn compare(cols: &[String], lits: &[String], strict: &str, op: &str, row_values: bool) -> String {
    compare_with(cols, lits, strict, op, row_values, None)
}

/// [`compare`], each operator taken from schema `ops` where given (`OPERATOR(pg_catalog.>)`).
fn compare_with(
    cols: &[String],
    lits: &[String],
    strict: &str,
    op: &str,
    row_values: bool,
    ops: Option<&str>,
) -> String {
    let qualify = |o: &str| match ops {
        Some(schema) => format!("OPERATOR({schema}.{o})"),
        None => o.to_string(),
    };
    let (strict, op, eq) = (qualify(strict), qualify(op), qualify("="));
    let (strict, op) = (strict.as_str(), op.as_str());
    if cols.len() == 1 {
        return format!("{} {op} {}", cols[0], lits[0]);
    }
    if row_values {
        return format!("({}) {op} ({})", cols.join(", "), lits.join(", "));
    }
    let terms: Vec<String> = (0..cols.len())
        .map(|i| {
            let mut parts: Vec<String> = (0..i).map(|j| format!("{} {eq} {}", cols[j], lits[j])).collect();
            let o = if i + 1 == cols.len() { op } else { strict };
            parts.push(format!("{} {o} {}", cols[i], lits[i]));
            if parts.len() == 1 { parts.remove(0) } else { format!("({})", parts.join(" AND ")) }
        })
        .collect();
    format!("({})", terms.join(" OR "))
}

/// How a keyset step names its key: the columns to order and compare by, what to select to read
/// them back, and whether to compare them as a row value.
#[derive(Debug, Clone, Copy)]
pub struct Walk<'a> {
    pub table: &'a str,
    pub columns: &'a [String],
    pub reads: &'a [String],
    pub row_values: bool,
    pub limit: u32,
    /// See `StepKind::Keyset::operators`.
    pub operators: Option<&'a str>,
}

impl Walk<'_> {
    /// The query for the keys of the batch after `after` (`None` for the first).
    pub fn select_keys(&self, after: Option<&[String]>) -> String {
        let from = after
            .map(|a| {
                format!(" WHERE {}", compare_with(self.columns, a, ">", ">", self.row_values, self.operators))
            })
            .unwrap_or_default();
        format!(
            "SELECT {} FROM {}{from} ORDER BY {} LIMIT {}",
            self.reads.join(", "),
            self.table,
            self.columns.join(", "),
            self.limit
        )
    }
}

/// The step's change for the rows after `after` up to `last` (each bound `None` for none: the
/// first batch has no lower one, the last no upper one, so rows written past the end while the
/// walk ran are included). `range` is the key as the change names it.
pub fn change(
    sql: &str,
    range: &[String],
    row_values: bool,
    after: Option<&[String]>,
    last: Option<&[String]>,
) -> String {
    change_with(sql, range, row_values, after, last, None)
}

/// [`change`], its operators taken from schema `ops` where given.
pub fn change_with(
    sql: &str,
    range: &[String],
    row_values: bool,
    after: Option<&[String]>,
    last: Option<&[String]>,
    ops: Option<&str>,
) -> String {
    let mut conditions = String::new();
    if let Some(a) = after {
        conditions.push_str(&format!(" AND {}", compare_with(range, a, ">", ">", row_values, ops)));
    }
    if let Some(l) = last {
        conditions.push_str(&format!(" AND {}", compare_with(range, l, "<", "<=", row_values, ops)));
    }
    // Inside the statement where it says so (a copy whose batch is a CTE), else at the end.
    if sql.contains(crate::physical::RANGE_MARK) {
        sql.replace(crate::physical::RANGE_MARK, &conditions)
    } else {
        format!("{sql}{conditions}")
    }
}

/// A cursor record (see [`crate::physical::Cursor`]) as JSON: the last key walked, or `done`.
pub fn cursor_record(after: Option<&[String]>) -> String {
    match after {
        Some(values) => serde_json::json!({ "after": values }).to_string(),
        None => serde_json::json!({ "done": true }).to_string(),
    }
}

/// `sql` with [`crate::physical::CURSOR_MARK`] replaced by `record` as a string literal.
fn with_record(dialect: &dyn Dialect, sql: &str, record: &str) -> String {
    sql.replace(crate::physical::CURSOR_MARK, &dialect.quote_literal(record))
}

/// A keyset step's two statements as the plan shows them, with `:after` and `:last` standing
/// for the previous batch's last key and this batch's (numbered per column for a composite key).
pub fn templates(step: &Step) -> Option<(String, String)> {
    let StepKind::Keyset { table, columns, reads, range, row_values, limit, catalog_operators, .. } =
        &step.kind
    else {
        return None;
    };
    let operators = catalog_operators.then_some("pg_catalog");
    let walk = Walk { table, columns, reads, row_values: *row_values, limit: *limit, operators };
    let holders = |name: &str| -> Vec<String> {
        if columns.len() == 1 {
            vec![format!(":{name}")]
        } else {
            (1..=columns.len()).map(|i| format!(":{name}{i}")).collect()
        }
    };
    let (after, last) = (holders("after"), holders("last"));
    let change = change_with(&step.sql, range, *row_values, Some(&after), Some(&last), operators);
    Some((walk.select_keys(Some(&after)), change.replace(crate::physical::CURSOR_MARK, ":cursor")))
}

/// After how long a running change reads its table's estimated size for progress output
/// (sooner would cost a `count(*)` on SQLite for changes too short to report on).
const ESTIMATE_AFTER: std::time::Duration = std::time::Duration::from_secs(2);

fn has_sink() -> bool {
    SINK.with(|s| s.borrow().is_some())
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
        StepKind::Batched { label, pending } => {
            let label = if label.is_empty() { format!("#{}", step.node) } else { label.clone() };
            repeat(conn, &step.sql, pending.as_deref(), &label, report, pause)?;
            Ok(())
        }
        StepKind::Keyset {
            label,
            table,
            columns,
            reads,
            key,
            range,
            row_values,
            limit,
            estimate,
            pending,
            catch_up,
            cursor,
            catalog_operators,
        } => {
            let operators = catalog_operators.then_some("pg_catalog");
            let walk = Walk { table, columns, reads, row_values: *row_values, limit: *limit, operators };
            let started = std::time::Instant::now();
            // Read once the change has run a while, and only for show: a failure to read one does
            // not stop the change.
            let mut total: Option<Option<u64>> = None;
            // A walk that keeps its place starts where the last one stopped.
            let mut after: Option<Vec<String>> = match cursor.as_ref().and_then(|c| c.start.as_ref()) {
                Some(start) => {
                    Some(literals(dialect, key, &start.iter().cloned().map(Some).collect::<Vec<_>>(), label)?)
                }
                None => None,
            };
            let (mut changed, mut batches, mut scanned) = (0, 0, 0);
            loop {
                let found = conn.rows(&walk.select_keys(after.as_deref()))?;
                let Some(end) = found.last() else { break };
                let more = found.len() as u64 >= u64::from(*limit);
                let last = literals(dialect, key, end, label)?;
                // The engine compares keys differently from how they read back: walking on would
                // repeat this batch forever.
                if after.as_ref() == Some(&last) {
                    return Err(Error::Database(format!(
                        "{label}: the walk by key did not advance past ({}) (step #{}); where batches \
                         commit on their own, those before it are kept",
                        last.join(", "),
                        step.node
                    )));
                }
                // The last batch has no upper bound.
                let upto = more.then_some(last.as_slice());
                let mut sql = change_with(&step.sql, range, *row_values, after.as_deref(), upto, operators);
                // The batch's place, recorded in the same statement where it holds the mark
                // (Postgres: one transaction), else right after it.
                let raw: Vec<String> = end.iter().map(|v| v.clone().unwrap_or_default()).collect();
                let record = cursor_record(Some(&raw));
                if cursor.is_some() {
                    sql = with_record(dialect, &sql, &record);
                }
                let n = conn.exec(&sql)?;
                if let Some(rec) = cursor.as_ref().and_then(|c| c.record.as_deref()) {
                    conn.exec(&with_record(dialect, rec, &record))?;
                }
                changed += n;
                batches += 1;
                scanned += found.len() as u64;
                report.rows += n;
                report.batches += 1;
                if total.is_none() && has_sink() && started.elapsed() >= ESTIMATE_AFTER {
                    total = Some(estimate.as_deref().and_then(|q| read_estimate(conn, q)));
                }
                report_progress(&BatchProgress {
                    label,
                    batches,
                    changed,
                    scanned: Some(scanned),
                    total: total.flatten(),
                    done: !more,
                });
                if !more {
                    break;
                }
                after = Some(last);
                sleep_between(pause);
            }
            if let Some(c) = cursor {
                conn.exec(&with_record(dialect, &c.done, &cursor_record(None)))?;
            }
            // Rows still pending after the walk: written behind it, or put back by something (a
            // trigger) undoing the change. The keyless form takes them, under the guard against a
            // change that never finishes.
            if let Some(count) = pending.as_deref()
                && count_rows(conn, count)? > 0
            {
                let Some(sql) = catch_up.as_deref() else {
                    return Err(Error::Database(format!(
                        "{label}: rows are still pending after the walk: {count}"
                    )));
                };
                repeat(conn, sql, Some(count), label, report, pause)?;
            }
            Ok(())
        }
        _ => Err(Error::Database(format!("step #{} is not a batched step", step.node))),
    }
}

/// Runs `sql` until it changes no rows. With `pending` (a query counting the rows still to
/// change), stops with an error once it has changed far more rows than were pending without their
/// number falling: something undoes each batch, so it would never finish (`physical::Progress`).
/// And counts them once more when a statement changes none: an engine that counts only rows whose
/// values changed (MySQL) reports 0 when a `BEFORE` trigger puts each row back as it was, which
/// would otherwise end the loop with the rows unfilled and no error. Rows still pending get one
/// more statement (they may have been written since the last one); if it changes none either,
/// that is an error.
fn repeat(
    conn: &mut dyn BatchConn,
    sql: &str,
    pending: Option<&str>,
    label: &str,
    report: &mut ExecReport,
    pause: bool,
) -> Result<()> {
    let mut guard = match pending {
        Some(q) => Some(crate::physical::Progress::new(count_rows(conn, q)?)),
        None => None,
    };
    let (mut changed, mut batches) = (0, 0);
    // Rows counted as pending after a statement changed none: the next statement must change
    // some (rows written in between it takes, and goes on), or, if they are still pending once
    // counted again, they are being put back.
    let mut stuck: Option<u64> = None;
    loop {
        let n = conn.exec(sql)?;
        if n == 0 {
            if stuck.is_some()
                && let Some(q) = pending
            {
                // Counted again: another writer may have filled or deleted them meanwhile.
                let left = count_rows(conn, q)?;
                if left == 0 {
                    break;
                }
                return Err(Error::Database(format!(
                    "{label}: a batched step stopped changing rows after {changed}, yet {left} rows are \
                     still pending: something undoes each batch (a trigger?), so it would never finish. \
                     Stopped: {sql}"
                )));
            }
            match pending {
                Some(q) => match count_rows(conn, q)? {
                    0 => break,
                    left => {
                        stuck = Some(left);
                        continue;
                    }
                },
                None => break,
            }
        }
        stuck = None;
        changed += n;
        batches += 1;
        report.rows += n;
        report.batches += 1;
        if let (Some(g), Some(q)) = (&mut guard, pending)
            && g.batch(n)
        {
            let now = count_rows(conn, q)?;
            g.recount(now, sql)?;
        }
        report_progress(&BatchProgress { label, batches, changed, scanned: None, total: None, done: false });
        sleep_between(pause);
    }
    if batches > 0 {
        report_progress(&BatchProgress { label, batches, changed, scanned: None, total: None, done: true });
    }
    Ok(())
}

/// The number a counting query returns.
fn count_rows(conn: &mut dyn BatchConn, query: &str) -> Result<u64> {
    let value = conn.rows(query)?.into_iter().next().and_then(|r| r.into_iter().next().flatten());
    value
        .as_deref()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .ok_or_else(|| Error::Database(format!("expected a count from: {query}")))
}

fn read_estimate(conn: &mut dyn BatchConn, query: &str) -> Option<u64> {
    let rows = conn.rows(query).ok()?;
    let value = rows.into_iter().next()?.into_iter().next().flatten()?;
    let n = value.trim().parse::<f64>().ok()?;
    (n > 0.0).then_some(n as u64)
}

/// A key read back from the database, as one literal per column; a NULL in a key column cannot
/// be walked past.
fn literals(
    dialect: &dyn Dialect,
    key: &[KeyColumn],
    row: &[Option<String>],
    label: &str,
) -> Result<Vec<String>> {
    let values: Vec<String> = row
        .iter()
        .map(|v| v.clone().ok_or_else(|| Error::Database(format!("{label}: a row has a NULL key"))))
        .collect::<Result<_>>()?;
    Ok(key_literals(dialect, key, &values))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDialect;

    impl crate::sql::SqlWriter for TestDialect {
        fn render_type(&self, ty: &crate::types::LogicalType) -> String {
            ty.to_string()
        }
    }

    impl Dialect for TestDialect {
        fn name(&self) -> &'static str {
            "test"
        }
        fn version(&self) -> crate::version::Version {
            crate::version::Version::new(1, 0, 0)
        }
        fn capabilities(&self) -> crate::dialect::Capabilities {
            crate::dialect::Capabilities {
                transactional_ddl: true,
                concurrent_index: false,
                native_enums: false,
                rename_rewrites_checks: true,
                rename_constraint: true,
                validate_constraints_separately: false,
                locks_up_front: false,
                roles: false,
                grants_follow_objects: true,
            }
        }
        fn parse_native_type(&self, native: &str) -> crate::types::LogicalType {
            crate::types::LogicalType::Native(native.into())
        }
        fn supports_in_place(&self, _: &crate::logical::LogicalOp, _: &crate::schema::Schema) -> bool {
            true
        }
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn keyset_statements() {
        let cols = s(&["a", "b"]);
        let walk =
            Walk { table: "t", columns: &cols, reads: &cols, row_values: true, limit: 10, operators: None };
        assert_eq!(walk.select_keys(None), "SELECT a, b FROM t ORDER BY a, b LIMIT 10");
        assert_eq!(
            walk.select_keys(Some(&s(&["1", "'x'"]))),
            "SELECT a, b FROM t WHERE (a, b) > (1, 'x') ORDER BY a, b LIMIT 10"
        );
        let id = s(&["id"]);
        let sql = "UPDATE t SET c = 1 WHERE c IS NULL";
        assert_eq!(change(sql, &id, true, None, Some(&s(&["5"]))), format!("{sql} AND id <= 5"));
        assert_eq!(
            change(sql, &id, true, Some(&s(&["2"])), Some(&s(&["5"]))),
            format!("{sql} AND id > 2 AND id <= 5")
        );
        // The last batch: no upper bound.
        assert_eq!(change(sql, &id, true, Some(&s(&["2"])), None), format!("{sql} AND id > 2"));
    }

    #[test]
    fn composite_keys_spelled_out() {
        let cols = s(&["a", "b", "c"]);
        let lits = s(&["1", "2", "3"]);
        assert_eq!(
            compare(&cols, &lits, ">", ">", false),
            "(a > 1 OR (a = 1 AND b > 2) OR (a = 1 AND b = 2 AND c > 3))"
        );
        assert_eq!(
            compare(&cols, &lits, "<", "<=", false),
            "(a < 1 OR (a = 1 AND b < 2) OR (a = 1 AND b = 2 AND c <= 3))"
        );
        assert_eq!(compare(&cols[..1], &lits[..1], "<", "<=", false), "a <= 1");
    }

    /// Serves keys from a fixed list, as a table walked by `id` would; counts from `counts`, and
    /// each change changes `changed` rows (1 when empty).
    #[derive(Default)]
    struct Fake {
        selects: Vec<String>,
        changes: Vec<String>,
        keys: Vec<Vec<Vec<Option<String>>>>,
        counts: Vec<u64>,
        changed: Vec<u64>,
    }

    impl BatchConn for Fake {
        fn rows(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
            self.selects.push(sql.to_string());
            if sql.starts_with("SELECT count(*)") {
                let n = if self.counts.len() > 1 { self.counts.remove(0) } else { self.counts[0] };
                return Ok(vec![vec![Some(n.to_string())]]);
            }
            Ok(if self.keys.is_empty() { Vec::new() } else { self.keys.remove(0) })
        }
        fn exec(&mut self, sql: &str) -> Result<u64> {
            self.changes.push(sql.to_string());
            Ok(if self.changed.is_empty() { 1 } else { self.changed.remove(0) })
        }
    }

    fn keyset_step(limit: u32) -> Step {
        let id = s(&["id"]);
        Step {
            node: Default::default(),
            sql: "UPDATE t SET c = 1 WHERE c IS NULL".into(),
            transactional: false,
            kind: StepKind::Keyset {
                label: "backfill t.c".into(),
                table: "t".into(),
                columns: id.clone(),
                reads: id.clone(),
                key: vec![KeyColumn {
                    name: "id".into(),
                    numeric: true,
                    hex: false,
                    locator: false,
                    foreign: false,
                }],
                range: id,
                row_values: true,
                limit,
                estimate: None,
                pending: None,
                catch_up: None,
                cursor: None,
                catalog_operators: false,
            },
            locks: Vec::new(),
            writes: Vec::new(),
        }
    }

    fn keys(v: &[&str]) -> Vec<Vec<Option<String>>> {
        v.iter().map(|k| vec![Some(k.to_string())]).collect()
    }

    #[test]
    fn walk_ends_unbounded() {
        let dialect = TestDialect;
        let mut conn = Fake { keys: vec![keys(&["1", "2"]), keys(&["3"])], ..Fake::default() };
        let mut report = ExecReport::default();
        run(&dialect, &mut conn, &keyset_step(2), &mut report, false).unwrap();
        assert_eq!(
            conn.changes,
            [
                "UPDATE t SET c = 1 WHERE c IS NULL AND id <= 2",
                "UPDATE t SET c = 1 WHERE c IS NULL AND id > 2"
            ]
        );
        assert_eq!((report.batches, report.rows), (2, 2));
    }

    /// A walk keeping its place starts after the recorded key, records each batch's last key
    /// (here after the batch: the cursor's own statement), and records `done` at the end; a mark
    /// in the batch's SQL takes the range there instead of at the end.
    #[test]
    fn walk_with_a_cursor() {
        let dialect = TestDialect;
        let mut step = keyset_step(2);
        step.sql =
            format!("INSERT INTO s SELECT * FROM t WHERE TRUE{} FOR SHARE", crate::physical::RANGE_MARK);
        if let StepKind::Keyset { cursor, .. } = &mut step.kind {
            *cursor = Some(Box::new(crate::physical::Cursor {
                start: Some(vec!["4".into()]),
                record: Some(format!("RECORD {}", crate::physical::CURSOR_MARK)),
                done: format!("DONE {}", crate::physical::CURSOR_MARK),
            }));
        }
        let mut conn = Fake { keys: vec![keys(&["5", "6"]), keys(&["7"])], ..Fake::default() };
        run(&dialect, &mut conn, &step, &mut ExecReport::default(), false).unwrap();
        assert_eq!(conn.selects[0], "SELECT id FROM t WHERE id > 4 ORDER BY id LIMIT 2");
        assert_eq!(
            conn.changes,
            vec![
                "INSERT INTO s SELECT * FROM t WHERE TRUE AND id > 4 AND id <= 6 FOR SHARE".to_string(),
                r#"RECORD '{"after":["6"]}'"#.to_string(),
                "INSERT INTO s SELECT * FROM t WHERE TRUE AND id > 6 FOR SHARE".to_string(),
                r#"RECORD '{"after":["7"]}'"#.to_string(),
                r#"DONE '{"done":true}'"#.to_string(),
            ]
        );
    }

    #[test]
    fn walk_that_does_not_advance_stops() {
        let dialect = TestDialect;
        let mut conn = Fake { keys: vec![keys(&["1", "2"]), keys(&["1", "2"])], ..Fake::default() };
        let err = run(&dialect, &mut conn, &keyset_step(2), &mut ExecReport::default(), false).unwrap_err();
        assert!(err.to_string().contains("did not advance past (2)"), "{err}");
        assert_eq!(conn.changes.len(), 1);
    }

    #[test]
    fn null_key_is_an_error() {
        let dialect = TestDialect;
        let mut conn = Fake { keys: vec![vec![vec![None]]], ..Fake::default() };
        let err = run(&dialect, &mut conn, &keyset_step(2), &mut ExecReport::default(), false).unwrap_err();
        assert!(err.to_string().contains("NULL key"), "{err}");
    }

    fn with_catch_up(mut step: Step) -> Step {
        if let StepKind::Keyset { pending, catch_up, .. } = &mut step.kind {
            *pending = Some("SELECT count(*) FROM t WHERE c IS NULL".into());
            *catch_up = Some("UPDATE t SET c = 1 WHERE c IS NULL LIMIT 2".into());
        }
        step
    }

    #[test]
    fn rows_left_after_the_walk_are_caught_up() {
        // The walk (one short batch), 3 rows still pending, the catch-up takes 2 + 1.
        let mut conn = Fake {
            keys: vec![keys(&["1"])],
            counts: vec![3, 3, 0],
            changed: vec![1, 2, 1, 0],
            ..Fake::default()
        };
        let mut report = ExecReport::default();
        run(&TestDialect, &mut conn, &with_catch_up(keyset_step(2)), &mut report, false).unwrap();
        assert_eq!(conn.changes.len(), 4, "{:?}", conn.changes);
        assert!(conn.changes[1..].iter().all(|c| c.ends_with("LIMIT 2")));
        assert_eq!((report.rows, report.batches), (4, 3));
        // Nothing left: no catch-up.
        let mut conn = Fake { keys: vec![keys(&["1"])], counts: vec![0], ..Fake::default() };
        run(&TestDialect, &mut conn, &with_catch_up(keyset_step(2)), &mut ExecReport::default(), false)
            .unwrap();
        assert_eq!(conn.changes.len(), 1);
    }

    #[test]
    fn rows_still_pending_when_nothing_changes_fail() {
        // MySQL counts only rows whose values changed: a BEFORE trigger putting each row back
        // makes the catch-up's first statement report 0, with the rows still pending.
        let mut conn = Fake {
            keys: vec![keys(&["1"])],
            counts: vec![3, 3, 3],
            changed: vec![1, 0, 0],
            ..Fake::default()
        };
        let err =
            run(&TestDialect, &mut conn, &with_catch_up(keyset_step(2)), &mut ExecReport::default(), false)
                .unwrap_err();
        assert!(err.to_string().contains("something undoes each batch"), "{err}");
        assert!(err.to_string().contains("3 rows are still pending"), "{err}");
        assert_eq!(conn.changes.len(), 3, "{:?}", conn.changes);

        // Rows another writer fills after they were counted: the extra statement changes none,
        // and the count after it finds nothing left.
        let mut conn = Fake {
            keys: vec![keys(&["1"])],
            counts: vec![3, 3, 2, 0],
            changed: vec![1, 1, 0, 0],
            ..Fake::default()
        };
        run(&TestDialect, &mut conn, &with_catch_up(keyset_step(2)), &mut ExecReport::default(), false)
            .unwrap();

        // Rows written after the statement that changed none: the next one takes them.
        let mut conn = Fake {
            keys: vec![keys(&["1"])],
            counts: vec![3, 3, 2, 0],
            changed: vec![1, 3, 0, 2, 0],
            ..Fake::default()
        };
        let mut report = ExecReport::default();
        run(&TestDialect, &mut conn, &with_catch_up(keyset_step(2)), &mut report, false).unwrap();
        assert_eq!((report.rows, report.batches), (6, 3));
    }

    #[test]
    fn a_change_undone_each_batch_is_stopped() {
        // The rows stay pending however many are changed (a trigger puts them back).
        let mut conn = Fake { keys: vec![keys(&["1"])], counts: vec![5], changed: vec![], ..Fake::default() };
        conn.changed = std::iter::repeat_n(400, 100).collect();
        let err =
            run(&TestDialect, &mut conn, &with_catch_up(keyset_step(2)), &mut ExecReport::default(), false)
                .unwrap_err();
        assert!(err.to_string().contains("something undoes each batch"), "{err}");
    }
}
