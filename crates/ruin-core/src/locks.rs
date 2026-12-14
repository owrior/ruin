//! What each statement of a plan locks, what that blocks and for how long (see
//! `docs/design/plan-explanations.md`).
//!
//! Dialects fill these in while lowering (`Dialect::locks`, or explicitly in their own
//! lowerings): the engine's name for the lock, whether other sessions' reads and writes wait
//! for it, and whether the statement's time is constant or grows with the table. Locks on tables
//! the plan creates are left out: nobody else uses those yet.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::logical::NodeId;
use crate::physical::{PhysicalPlan, Step, StepKind};

/// One lock a statement takes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lock {
    /// The table (or view) the statement works on, and locks unless `database` is set.
    pub table: String,
    /// The lock covers the whole database (SQLite's write lock), not only `table`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub database: bool,
    /// The engine's name for it: `ACCESS EXCLUSIVE`, `ALGORITHM=INSTANT`, `write lock`.
    pub mode: String,
    /// What other sessions' statements wait for.
    pub blocks: Blocks,
    /// How long the statement holds it (inside a transaction, the lock is held until commit).
    pub duration: Duration,
    /// Where the engine may do otherwise, and why: "rewrites the table if the default is volatile".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The table whose size the statement's time grows with, when not `table` (a foreign key's
    /// referenced table stays locked while the referencing table is scanned).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub during: Option<String>,
}

/// What other sessions must wait for while a lock is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Blocks {
    /// Reads and writes continue (other schema changes wait).
    Nothing,
    /// Writes wait; reads continue.
    Writes,
    /// Reads and writes wait.
    ReadsAndWrites,
}

/// How long a statement holds its lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Duration {
    /// A catalog or metadata change: constant time, whatever the table's size.
    Brief,
    /// Changes the rows it touches (a batch, a reference row), holding their row locks.
    Rows,
    /// Reads every row (validating a constraint, checking a column): grows with the table.
    Scan,
    /// Builds an index from every row: grows with the table.
    Build,
    /// Writes a new copy of the table (and its indexes): grows with the table.
    Rewrite,
}

impl Duration {
    /// Time grows with the table's size.
    pub fn is_long(self) -> bool {
        !matches!(self, Duration::Brief)
    }
}

impl Lock {
    /// A lock on `table` itself.
    pub fn table(table: &str, mode: &str, blocks: Blocks, duration: Duration) -> Self {
        Lock {
            table: table.to_string(),
            database: false,
            mode: mode.to_string(),
            blocks,
            duration,
            note: None,
            during: None,
        }
    }

    /// A lock on the whole database, taken by a statement working on `table`.
    pub fn database(table: &str, mode: &str, blocks: Blocks, duration: Duration) -> Self {
        Lock { database: true, ..Lock::table(table, mode, blocks, duration) }
    }

    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.note = Some(note.into());
        self
    }

    /// Held while the statement works through `table` rather than the locked one.
    pub fn during(mut self, table: &str) -> Self {
        self.during = Some(table.to_string());
        self
    }

    /// What is locked: the database, or a table.
    fn object(&self) -> Option<&str> {
        (!self.database).then_some(self.table.as_str())
    }

    /// `ACCESS EXCLUSIVE on orders` / `write lock on the database`.
    pub fn target(&self) -> String {
        if self.database {
            format!("{} on the database", self.mode)
        } else {
            format!("{} on {}", self.mode, self.table)
        }
    }

    /// What the statement does for its duration, as a clause: `while it rewrites orders`.
    fn activity(&self) -> String {
        let t = self.during.as_ref().unwrap_or(&self.table);
        match self.duration {
            Duration::Brief => String::new(),
            Duration::Rows => format!("while it changes rows of {t}"),
            Duration::Scan => format!("while it scans {t}"),
            Duration::Build => format!("while it builds an index on {t}"),
            Duration::Rewrite => format!("while it rewrites {t}"),
        }
    }
}

/// `ACCESS EXCLUSIVE on orders: reads and writes wait while it rewrites orders (grows with the
/// table)`.
impl fmt::Display for Lock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let who = match (self.blocks, self.duration) {
            (Blocks::Nothing, _) => "reads and writes continue",
            (Blocks::Writes, Duration::Rows) if !self.database => "writes to those rows wait",
            (Blocks::Writes, _) => "writes wait",
            (Blocks::ReadsAndWrites, _) => "reads and writes wait",
        };
        write!(f, "{}: {who}", self.target())?;
        match self.duration {
            Duration::Brief if self.blocks == Blocks::Nothing => {}
            Duration::Brief => write!(f, ", briefly")?,
            Duration::Rows => write!(f, " {}", self.activity())?,
            _ => write!(f, " {} (time grows with the table)", self.activity())?,
        }
        if let Some(note) = &self.note {
            write!(f, "; {note}")?;
        }
        Ok(())
    }
}

/// How an apply bounds each wait for a lock that makes other sessions wait, on engines whose
/// waiting lock request queues everyone else behind it (Postgres: `lock_timeout`), and how often
/// it tries again after giving up (see `docs/design/lock-safety.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockTimeout {
    /// The longest one wait lasts; zero waits as long as it takes (no timeout).
    pub timeout: std::time::Duration,
    /// How many times a statement (or the transaction it belongs to) that timed out runs again.
    pub retries: u32,
}

impl Default for LockTimeout {
    fn default() -> Self {
        LockTimeout { timeout: std::time::Duration::from_secs(2), retries: 5 }
    }
}

impl LockTimeout {
    /// The pause before attempt `attempt` (1 for the first retry): 1s, 2s, 4s, ..., at most 30s,
    /// so the transaction in the way can finish while the table serves its queries.
    pub fn backoff(&self, attempt: u32) -> std::time::Duration {
        std::time::Duration::from_secs(1u64 << attempt.saturating_sub(1).min(5))
            .min(std::time::Duration::from_secs(30))
    }

    /// Whether `step` runs under the timeout: it takes a lock that makes reads or writes wait for
    /// more than the rows it changes. A lock that lets them through (`CREATE INDEX CONCURRENTLY`,
    /// `VALIDATE CONSTRAINT`) queues nobody behind it while it waits, so it waits as long as it
    /// takes.
    pub fn bounds(step: &Step) -> bool {
        step.locks.iter().any(|l| l.blocks != Blocks::Nothing && l.duration != Duration::Rows)
    }

    /// Whether `step` makes others wait for longer than a moment (a rewrite, a scan or an index
    /// build under a lock that blocks reads or writes). In a transaction the locks of it and of
    /// every statement after it are taken just before it (see `Capabilities::locks_up_front`):
    /// a timeout after it would run it again, multiplying the wait.
    pub fn holds_up(step: &Step) -> bool {
        step.locks
            .iter()
            .any(|l| l.blocks != Blocks::Nothing && l.duration.is_long() && l.duration != Duration::Rows)
    }
}

/// A failure an apply tries again: whatever the statement (or its transaction) did is rolled back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transient {
    /// Waited longer than the lock timeout for a lock (Postgres `55P03 lock_not_available`).
    LockTimeout,
    /// Chosen as the victim of a deadlock with another transaction (Postgres `40P01
    /// deadlock_detected`, MySQL `1213 ER_LOCK_DEADLOCK`), typically an application transaction
    /// taking the same tables' locks in another order.
    Deadlock,
}

/// How many times something was run again, by cause.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Retried {
    pub lock_timeouts: u64,
    pub deadlocks: u64,
}

/// The retries of one commit unit (a transaction, one statement outside one, or a statement of a
/// batched step): lock timeouts and deadlocks share the policy's budget (`--lock-retries`) and
/// its backoff. Which failures are safe to retry, and from where, is the driver's to say.
#[derive(Debug, Clone)]
pub struct Retries {
    pub policy: LockTimeout,
    /// Retries so far of the unit being run.
    pub attempt: u32,
    /// Retries in the whole run, by cause (for `ExecReport`).
    pub lock_timeouts: u64,
    pub deadlocks: u64,
    /// Whether waits run under the policy's timeout. Where the driver sets none (Postgres data
    /// steps), a lock timeout is the role's or database's own, and messages don't quote the
    /// policy's.
    pub bounded: bool,
    /// How [`Retries::again`] pauses (`std::thread::sleep`; tests skip it).
    pub sleep: fn(std::time::Duration),
}

impl Retries {
    pub fn new(policy: LockTimeout) -> Self {
        Retries {
            policy,
            attempt: 0,
            lock_timeouts: 0,
            deadlocks: 0,
            bounded: true,
            sleep: std::thread::sleep,
        }
    }

    /// Runs `run`, one statement that commits (or rolls back) on its own, again in place after a
    /// failure `classify` calls [`Transient`], while the budget allows. Each statement that
    /// succeeds resets the budget: it is per statement, so a long backfill that deadlocks now
    /// and then, hours apart, retries each time with a fresh budget and backoff. On failure, the
    /// error with its cause, if transient (the budget is then spent).
    pub fn statement<T, E>(
        &mut self,
        what: &dyn fmt::Display,
        classify: impl Fn(&E) -> Option<Transient>,
        mut run: impl FnMut() -> std::result::Result<T, E>,
    ) -> std::result::Result<T, (Option<Transient>, E)> {
        loop {
            match run() {
                Ok(v) => {
                    self.attempt = 0;
                    return Ok(v);
                }
                Err(e) => {
                    let cause = classify(&e);
                    if let Some(c) = cause
                        && self.again(c, what)
                    {
                        continue;
                    }
                    return Err((cause, e));
                }
            }
        }
    }

    /// The retries so far, by cause.
    pub fn retried(&self) -> Retried {
        Retried { lock_timeouts: self.lock_timeouts, deadlocks: self.deadlocks }
    }

    /// After `cause` stopped `what` (`step #3`), which was rolled back: whether to try again. If
    /// so, says so on stderr and pauses first ([`LockTimeout::backoff`]), letting the transaction
    /// in the way finish; once the budget is spent, nothing happens and the caller gives up.
    pub fn again(&mut self, cause: Transient, what: &dyn fmt::Display) -> bool {
        if self.attempt >= self.policy.retries {
            return false;
        }
        self.attempt += 1;
        let pause = self.policy.backoff(self.attempt);
        let why = match cause {
            Transient::LockTimeout => {
                self.lock_timeouts += 1;
                if self.bounded {
                    format!(
                        "waited longer than lock_timeout ({}ms) for a lock",
                        self.policy.timeout.as_millis()
                    )
                } else {
                    "waited longer than its role's or database's lock_timeout for a lock".to_string()
                }
            }
            Transient::Deadlock => {
                self.deadlocks += 1;
                "deadlocked with another transaction and was rolled back".to_string()
            }
        };
        eprintln!(
            "ruin: {what} {why}; trying again in {}s (retry {} of {})",
            pause.as_secs(),
            self.attempt,
            self.policy.retries
        );
        (self.sleep)(pause);
        true
    }

    /// Adds the run's retries to `report`.
    pub fn report(&self, report: &mut crate::physical::ExecReport) {
        report.lock_retries += self.lock_timeouts;
        report.deadlock_retries += self.deadlocks;
    }
}

/// The locks of one operation's statements, for a one-line-per-lock summary: one per lock mode
/// and target, with the longest duration any of the statements holds it for, leaving out what
/// another of them already says (a lock on the same target that lets no more through and is held
/// at least as long), and locks that let everything through on a table other than the one being
/// worked through (a foreign key's referenced table while the referencing table is scanned).
pub fn summarize<'a>(steps: impl IntoIterator<Item = &'a Step>) -> Vec<Lock> {
    let mut out: Vec<Lock> = Vec::new();
    for lock in steps.into_iter().flat_map(|s| &s.locks) {
        let same = |l: &&mut Lock| {
            l.mode == lock.mode
                && l.table == lock.table
                && l.database == lock.database
                && l.blocks == lock.blocks
        };
        match out.iter_mut().find(same) {
            Some(have) if lock.duration > have.duration => *have = lock.clone(),
            Some(_) => {}
            None => out.push(lock.clone()),
        }
    }
    let dominated = |l: &Lock| {
        out.iter().any(|m| {
            m != l
                && m.object() == l.object()
                && m.blocks >= l.blocks
                && m.duration >= l.duration
                && (m.blocks > l.blocks || m.duration > l.duration)
        })
    };
    out.iter()
        .filter(|l| !dominated(l) && (l.blocks != Blocks::Nothing || l.during.is_none()))
        .cloned()
        .collect()
}

/// Adds the locks each operation takes because of the schema it runs against (see
/// `Dialect::schema_locks`) to the operation's longest statement.
pub fn add_schema_locks(
    physical: &mut PhysicalPlan,
    logical: &crate::logical::LogicalPlan,
    dialect: &dyn crate::dialect::Dialect,
    current: &crate::schema::Schema,
) {
    for (i, node) in logical.nodes.iter().enumerate() {
        let extra = dialect.schema_locks(&node.op, current);
        if extra.is_empty() {
            continue;
        }
        let longest = |s: &Step| s.locks.iter().map(|l| l.duration).max();
        let Some(step) = physical.steps.iter_mut().filter(|s| s.node == i).max_by_key(|s| longest(s)) else {
            continue;
        };
        for lock in extra {
            if !step.locks.contains(&lock) {
                step.locks.push(lock);
            }
        }
    }
}

/// Locks held longer than their own statement takes, because a transaction keeps them until it
/// commits: in each run of statements sharing a transaction, the blocking locks earlier
/// operations took stay held through later long ones (a scan, index build, rewrite or batch of
/// rows), unless the long one takes as strong a lock on the same target itself. With
/// `up_front` (apply takes the locks of a transaction's statements from its first that holds
/// others up, see [`LockTimeout::holds_up`], just before that one) later operations' locks are
/// held through long ones from that point too. One line per such transaction. Only for
/// engines whose DDL is transactional (`transactional_ddl`); elsewhere each statement commits
/// on its own.
pub fn held_through(physical: &PhysicalPlan, transactional_ddl: bool, up_front: bool) -> Vec<String> {
    if !transactional_ddl {
        return Vec::new();
    }
    let mut out = Vec::new();
    let steps: Vec<&Step> =
        physical.steps.iter().filter(|s| !matches!(s.kind, StepKind::Data { .. })).collect();
    let mut start = 0;
    while start < steps.len() {
        if !steps[start].transactional {
            start += 1;
            continue;
        }
        let end = (start..steps.len()).find(|&i| !steps[i].transactional).unwrap_or(steps.len());
        let segment = &steps[start..end];
        if let Some(line) = segment_line(segment, up_front) {
            out.push(line);
        }
        start = end;
    }
    out
}

fn segment_line(segment: &[&Step], up_front: bool) -> Option<String> {
    // Where locks are taken ahead (see `held_through`): from the first statement holding others up.
    let ahead_from =
        if up_front { segment.iter().find(|s| LockTimeout::holds_up(s)).map(|s| s.node) } else { None };
    // The longest thing each operation in the transaction does, in plan order.
    let mut long: Vec<(NodeId, &Lock)> = Vec::new();
    for step in segment {
        for lock in step.locks.iter().filter(|l| l.duration.is_long()) {
            match long.iter_mut().find(|(n, _)| *n == step.node) {
                Some(entry) if lock.duration > entry.1.duration => entry.1 = lock,
                Some(_) => {}
                None => long.push((step.node, lock)),
            }
        }
    }
    let last_long = long.last()?.0;
    // Locks that make others wait, taken by earlier operations (any, up front): strongest per
    // target.
    let mut held: Vec<(&Lock, NodeId)> = Vec::new();
    for step in segment.iter().filter(|s| up_front || s.node < last_long) {
        for lock in step.locks.iter().filter(|l| l.blocks != Blocks::Nothing && l.duration != Duration::Rows)
        {
            match held.iter_mut().find(|(h, _)| h.object() == lock.object()) {
                Some((h, _)) if lock.blocks > h.blocks => *h = lock,
                Some(_) => {}
                None => held.push((lock, step.node)),
            }
        }
    }
    // A long operation that locks the same target at least as strongly itself extends nothing.
    let extends = |node: NodeId, held: &Lock, taken: NodeId| {
        (node > taken || ahead_from.is_some_and(|k| taken > k && node >= k && node != taken))
            && !segment
                .iter()
                .filter(|s| s.node == node)
                .flat_map(|s| &s.locks)
                .any(|l| l.object() == held.object() && l.blocks >= held.blocks)
    };
    held.retain(|(h, taken)| long.iter().any(|(n, _)| extends(*n, h, *taken)));
    if held.is_empty() {
        return None;
    }
    let through: Vec<String> = long
        .iter()
        .filter(|(n, _)| held.iter().any(|(h, taken)| extends(*n, h, *taken)))
        .map(|(n, l)| format!("#{n} {}", l.activity().trim_start_matches("while it ")))
        .collect();
    let (first, last) = (segment[0].node, segment[segment.len() - 1].node);
    let verb = if held.len() == 1 { "is" } else { "are" };
    let held: Vec<String> = held
        .iter()
        .map(|(l, node)| {
            let who = match l.blocks {
                Blocks::Writes => "writes",
                _ => "reads and writes",
            };
            format!("{} (from #{node}; {who} wait)", l.target())
        })
        .collect();
    Some(format!(
        "#{first}-#{last} share a transaction: {} {verb} held while {}",
        join_and(&held),
        join_and(&through)
    ))
}

fn join_and(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(node: usize, transactional: bool, locks: Vec<Lock>) -> Step {
        Step { node, sql: String::new(), transactional, kind: StepKind::Exec, locks, writes: Vec::new() }
    }

    /// Each statement that succeeds resets the budget: deadlocks far apart in one long
    /// backfill are each retried, with the backoff starting over.
    #[test]
    fn statement_retries_reset_after_each_success() {
        let mut retries =
            Retries::new(LockTimeout { timeout: std::time::Duration::from_secs(1), retries: 1 });
        retries.sleep = |_| {};
        let classify = |e: &&str| (*e == "deadlock").then_some(Transient::Deadlock);
        // Each statement deadlocks once, then goes through: one retry each, never more.
        for _ in 0..6 {
            let mut failed = false;
            let got = retries.statement(&"step #0", classify, || {
                if failed {
                    Ok(1)
                } else {
                    failed = true;
                    Err("deadlock")
                }
            });
            assert_eq!(got, Ok(1));
            assert_eq!(retries.attempt, 0);
        }
        assert_eq!(retries.retried(), Retried { lock_timeouts: 0, deadlocks: 6 });
        // Twice in a row spends the budget of one.
        let got: std::result::Result<u8, _> = retries.statement(&"step #0", classify, || Err("deadlock"));
        assert_eq!(got, Err((Some(Transient::Deadlock), "deadlock")));
        // Other failures are not retried.
        let got: std::result::Result<u8, _> = retries.statement(&"step #0", classify, || Err("syntax"));
        assert_eq!(got, Err((None, "syntax")));
    }

    #[test]
    fn renders_what_waits_and_for_how_long() {
        let l = Lock::table("orders", "ACCESS EXCLUSIVE", Blocks::ReadsAndWrites, Duration::Brief);
        assert_eq!(l.to_string(), "ACCESS EXCLUSIVE on orders: reads and writes wait, briefly");
        let l = Lock::table("orders", "SHARE UPDATE EXCLUSIVE", Blocks::Nothing, Duration::Scan);
        assert_eq!(
            l.to_string(),
            "SHARE UPDATE EXCLUSIVE on orders: reads and writes continue while it scans orders (time grows with \
             the table)"
        );
        let l = Lock::database("posts", "write lock", Blocks::Writes, Duration::Rewrite).with_note("a note");
        assert_eq!(
            l.to_string(),
            "write lock on the database: writes wait while it rewrites posts (time grows with the table); a note"
        );
    }

    #[test]
    fn summary_keeps_the_longest_hold_per_lock() {
        let ae = |d| Lock::table("t", "ACCESS EXCLUSIVE", Blocks::ReadsAndWrites, d);
        let steps = [
            step(0, true, vec![ae(Duration::Brief)]),
            step(0, true, vec![ae(Duration::Rewrite)]),
            step(0, true, vec![Lock::table("t", "SHARE", Blocks::Writes, Duration::Build)]),
        ];
        // SHARE while building says nothing ACCESS EXCLUSIVE through a longer rewrite doesn't.
        assert_eq!(summarize(&steps), vec![ae(Duration::Rewrite)]);
        let scan = Lock::table("t", "SHARE UPDATE EXCLUSIVE", Blocks::Nothing, Duration::Scan);
        let steps = [step(0, true, vec![ae(Duration::Brief)]), step(0, false, vec![scan.clone()])];
        assert_eq!(summarize(&steps), vec![ae(Duration::Brief), scan]);
    }

    #[test]
    fn a_transaction_holds_earlier_locks_through_later_scans() {
        let ae = Lock::table("users", "ACCESS EXCLUSIVE", Blocks::ReadsAndWrites, Duration::Brief);
        let scan = Lock::table("orders", "ACCESS SHARE", Blocks::Nothing, Duration::Scan);
        let plan = PhysicalPlan {
            dialect: "postgres".into(),
            steps: vec![
                step(0, true, vec![ae.clone()]),
                step(1, true, vec![scan.clone()]),
                // Outside the transaction: its own.
                step(
                    2,
                    false,
                    vec![Lock::table("users", "SHARE UPDATE EXCLUSIVE", Blocks::Nothing, Duration::Scan)],
                ),
                step(3, true, vec![scan]),
            ],
        };
        assert_eq!(
            held_through(&plan, true, false),
            vec![
                "#0-#1 share a transaction: ACCESS EXCLUSIVE on users (from #0; reads and writes wait) is held while \
                 #1 scans orders"
                    .to_string()
            ]
        );
        assert!(held_through(&plan, false, false).is_empty());
    }

    #[test]
    fn locks_taken_up_front_are_held_through_earlier_scans() {
        let plan = PhysicalPlan {
            dialect: "postgres".into(),
            steps: vec![
                step(
                    0,
                    true,
                    vec![Lock::table("a", "ACCESS EXCLUSIVE", Blocks::ReadsAndWrites, Duration::Rewrite)],
                ),
                step(
                    1,
                    true,
                    vec![Lock::table("b", "ACCESS EXCLUSIVE", Blocks::ReadsAndWrites, Duration::Brief)],
                ),
            ],
        };
        assert!(held_through(&plan, true, false).is_empty());
        assert_eq!(
            held_through(&plan, true, true),
            vec![
                "#0-#1 share a transaction: ACCESS EXCLUSIVE on b (from #1; reads and writes wait) is held while #0 \
                 rewrites a"
                    .to_string()
            ]
        );
        // A scan that lets writes through (a NOT NULL verification) goes first, on its own:
        // what comes after it is locked after it.
        let plan = PhysicalPlan {
            dialect: "postgres".into(),
            steps: vec![
                step(0, true, vec![Lock::table("p", "ACCESS SHARE", Blocks::Nothing, Duration::Scan)]),
                step(
                    1,
                    true,
                    vec![Lock::table("p", "ACCESS EXCLUSIVE", Blocks::ReadsAndWrites, Duration::Brief)],
                ),
            ],
        };
        assert!(held_through(&plan, true, true).is_empty());
    }
}
