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

/// `cols op lits` for a key of one or more columns, `strict` being the operator for the columns
/// before the last (`>` for `>`, `<` for `<=`). As a row value (`(a, b) > (1, 'x')`) where the
/// engine walks an index for one; spelled out (`a > 1 OR (a = 1 AND b > 'x')`) where it does not
/// (MySQL: a row value comparison gets no range scan, so every batch would read the whole table).
fn compare(cols: &[String], lits: &[String], strict: &str, op: &str, row_values: bool) -> String {
    if cols.len() == 1 {
        return format!("{} {op} {}", cols[0], lits[0]);
    }
    if row_values {
        return format!("({}) {op} ({})", cols.join(", "), lits.join(", "));
    }
    let terms: Vec<String> = (0..cols.len())
        .map(|i| {
            let mut parts: Vec<String> = (0..i).map(|j| format!("{} = {}", cols[j], lits[j])).collect();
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
}

impl Walk<'_> {
    /// The query for the keys of the batch after `after` (`None` for the first).
    pub fn select_keys(&self, after: Option<&[String]>) -> String {
        let from = after
            .map(|a| format!(" WHERE {}", compare(self.columns, a, ">", ">", self.row_values)))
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
    let mut out = sql.to_string();
    if let Some(a) = after {
        out.push_str(&format!(" AND {}", compare(range, a, ">", ">", row_values)));
    }
    if let Some(l) = last {
        out.push_str(&format!(" AND {}", compare(range, l, "<", "<=", row_values)));
    }
    out
}

/// A keyset step's two statements as the plan shows them, with `:after` and `:last` standing
/// for the previous batch's last key and this batch's (numbered per column for a composite key).
pub fn templates(step: &Step) -> Option<(String, String)> {
    let StepKind::Keyset { table, columns, reads, range, row_values, limit, .. } = &step.kind else {
        return None;
    };
    let walk = Walk { table, columns, reads, row_values: *row_values, limit: *limit };
    let holders = |name: &str| -> Vec<String> {
        if columns.len() == 1 {
            vec![format!(":{name}")]
        } else {
            (1..=columns.len()).map(|i| format!(":{name}{i}")).collect()
        }
    };
    let (after, last) = (holders("after"), holders("last"));
    Some((walk.select_keys(Some(&after)), change(&step.sql, range, *row_values, Some(&after), Some(&last))))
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
        StepKind::Batched { label } => {
            let label = if label.is_empty() { format!("#{}", step.node) } else { label.clone() };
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
        StepKind::Keyset { label, table, columns, reads, key, range, row_values, limit, estimate } => {
            let walk = Walk { table, columns, reads, row_values: *row_values, limit: *limit };
            let started = std::time::Instant::now();
            // Read once the change has run a while, and only for show: a failure to read one does
            // not stop the change.
            let mut total: Option<Option<u64>> = None;
            let mut after: Option<Vec<String>> = None;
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
                let n = conn.exec(&change(&step.sql, range, *row_values, after.as_deref(), upto))?;
                changed += n;
                batches += 1;
                scanned += found.len() as u64;
                report.rows += n;
                report.batches += 1;
                if total.is_none() && has_sink() && started.elapsed() >= ESTIMATE_AFTER {
                    total = Some(estimate.as_deref().and_then(|q| read_estimate(conn, q)));
                }
                report_progress(&Progress {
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
            Ok(())
        }
        _ => Err(Error::Database(format!("step #{} is not a batched step", step.node))),
    }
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
        let walk = Walk { table: "t", columns: &cols, reads: &cols, row_values: true, limit: 10 };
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

    /// Serves keys from a fixed list, as a table walked by `id` would.
    struct Fake {
        selects: Vec<String>,
        changes: Vec<String>,
        keys: Vec<Vec<Vec<Option<String>>>>,
    }

    impl BatchConn for Fake {
        fn rows(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
            self.selects.push(sql.to_string());
            Ok(if self.keys.is_empty() { Vec::new() } else { self.keys.remove(0) })
        }
        fn exec(&mut self, sql: &str) -> Result<u64> {
            self.changes.push(sql.to_string());
            Ok(1)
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
                key: vec![KeyColumn { name: "id".into(), numeric: true, hex: false, locator: false }],
                range: id,
                row_values: true,
                limit,
                estimate: None,
            },
            locks: Vec::new(),
        }
    }

    fn keys(v: &[&str]) -> Vec<Vec<Option<String>>> {
        v.iter().map(|k| vec![Some(k.to_string())]).collect()
    }

    #[test]
    fn walk_ends_unbounded() {
        let dialect = TestDialect;
        let mut conn =
            Fake { selects: Vec::new(), changes: Vec::new(), keys: vec![keys(&["1", "2"]), keys(&["3"])] };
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

    #[test]
    fn walk_that_does_not_advance_stops() {
        let dialect = TestDialect;
        let mut conn = Fake {
            selects: Vec::new(),
            changes: Vec::new(),
            keys: vec![keys(&["1", "2"]), keys(&["1", "2"])],
        };
        let err = run(&dialect, &mut conn, &keyset_step(2), &mut ExecReport::default(), false).unwrap_err();
        assert!(err.to_string().contains("did not advance past (2)"), "{err}");
        assert_eq!(conn.changes.len(), 1);
    }

    #[test]
    fn null_key_is_an_error() {
        let dialect = TestDialect;
        let mut conn = Fake { selects: Vec::new(), changes: Vec::new(), keys: vec![vec![vec![None]]] };
        let err = run(&dialect, &mut conn, &keyset_step(2), &mut ExecReport::default(), false).unwrap_err();
        assert!(err.to_string().contains("NULL key"), "{err}");
    }
}
