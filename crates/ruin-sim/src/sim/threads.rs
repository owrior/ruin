//! Application writer threads running while a plan applies: each on its own connection, writing
//! continuously (the writes of [`super::concurrent`], valid under both schemas) until the apply
//! returns, so they land during statements, not only between them.
//!
//! Each thread owns the rows with `id % threads == k` and creates ids of that form, so threads
//! never write the same row and the final rows don't depend on how they interleaved: after the
//! apply each thread's rows are copied into the model. What the threads managed to write before
//! the apply finished does vary from run to run, so a failure here may need a few reruns of the
//! seed to show again.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use ruin_core::{Database, Schema};

use super::Model;
use super::concurrent::Writer;
use crate::prng::Prng;

/// Opens another connection to the run's database.
/// Text values each thread may use before reaching the next one's: far more than one apply
/// writes, and short enough for the narrowest `varchar` the simulator makes.
const STRIDE: u64 = 1_000_000_000;

pub type Connect = Arc<dyn Fn() -> Result<Box<dyn Database>, String> + Send + Sync>;

/// What one thread did.
pub(super) struct ThreadOutcome {
    model: Model,
    touched: Vec<(String, i64)>,
    pub writes: u64,
    pub max_id: i64,
    /// The text counter it reached.
    counter: u64,
    /// A write that failed for a reason other than a deadlock or lock timeout.
    pub error: Option<String>,
    /// The last statements it ran.
    pub log: Vec<String>,
}

pub(super) struct Running {
    stop: Arc<AtomicBool>,
    handles: Vec<JoinHandle<ThreadOutcome>>,
}

/// Starts `threads` writers on snapshots of `old` and `cand`.
pub(super) fn spawn(
    connect: &Connect,
    threads: usize,
    seed: u64,
    old: &Schema,
    cand: &Model,
    next_id: i64,
    counter: u64,
) -> Running {
    let stop = Arc::new(AtomicBool::new(false));
    let n = threads as i64;
    let handles = (0..threads)
        .map(|k| {
            let (connect, stop) = (connect.clone(), stop.clone());
            let (old, mut model) = (old.clone(), cand.clone());
            // Ids of the form `k + n*i`, above every id so far.
            let mut next = next_id + (k as i64 - next_id).rem_euclid(n);
            // Text values apart from each other's and the main run's.
            let mut counter = counter + (k as u64 + 1) * STRIDE;
            let mut prng = Prng::from_seed(seed ^ (0x7468_7265_6164 + k as u64));
            std::thread::spawn(move || {
                let mut out = ThreadOutcome {
                    model: Model::default(),
                    touched: Vec::new(),
                    writes: 0,
                    max_id: 0,
                    counter: 0,
                    error: None,
                    log: Vec::new(),
                };
                let mut db = match connect() {
                    Ok(db) => db,
                    Err(e) => {
                        out.error = Some(format!("thread {k}: could not connect: {e}"));
                        return out;
                    }
                };
                let mut w = Writer {
                    prng: &mut prng,
                    old: &old,
                    cand: &mut model,
                    counter: &mut counter,
                    next_id: &mut next,
                    max: 0,
                    writes: 0,
                    log: Vec::new(),
                    owners: (n, k as i64),
                    touched: Vec::new(),
                };
                let mut idle = 0;
                while !stop.load(Ordering::Relaxed) {
                    let Some(sql) = w.write() else {
                        idle += 1;
                        if idle > 100 {
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                        continue;
                    };
                    idle = 0;
                    out.log.push(sql.clone());
                    if out.log.len() > 8 {
                        out.log.remove(0);
                    }
                    if let Err(e) = run_retrying(&mut *db, &sql) {
                        out.error = Some(format!("thread {k}: {e}\n{sql}"));
                        break;
                    }
                    out.writes += 1;
                }
                out.touched = std::mem::take(&mut w.touched);
                drop(w);
                out.max_id = next - n;
                out.counter = counter;
                out.model = model;
                out
            })
        })
        .collect();
    Running { stop, handles }
}

/// Runs a write, retrying what a live application retries: deadlocks, lock wait timeouts and
/// serialization failures.
fn run_retrying(db: &mut dyn Database, sql: &str) -> Result<(), String> {
    let mut tries = 0;
    loop {
        match db.execute_script(sql) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let text = e.to_string();
                let transient = [
                    "Deadlock",
                    "deadlock detected",
                    "Lock wait timeout",
                    "could not serialize",
                    "lock timeout",
                ]
                .iter()
                .any(|t| text.contains(t));
                tries += 1;
                if !transient || tries > 50 {
                    return Err(text);
                }
                std::thread::sleep(std::time::Duration::from_millis(5 * tries));
            }
        }
    }
}

impl Running {
    /// Stops the threads, and copies each one's rows into `cand`.
    pub fn finish(self, cand: &mut Model, next_id: &mut i64, counter: &mut u64) -> Finished {
        self.stop.store(true, Ordering::Relaxed);
        let mut done = Finished { writes: 0, errors: Vec::new(), log: Vec::new() };
        for h in self.handles {
            let out = match h.join() {
                Ok(o) => o,
                Err(_) => {
                    done.errors.push("a writer thread panicked".into());
                    continue;
                }
            };
            done.writes += out.writes;
            *next_id = (*next_id).max(out.max_id + 1);
            // Later rounds' threads start past every value used here.
            *counter = (*counter).max(out.counter);
            if let Some(e) = out.error {
                done.errors.push(e);
            }
            done.log.extend(out.log);
            for (table, id) in out.touched {
                match out.model.rows.get(&table).and_then(|r| r.get(&id)) {
                    Some(row) => {
                        cand.rows.entry(table).or_default().insert(id, row.clone());
                    }
                    None => {
                        if let Some(rows) = cand.rows.get_mut(&table) {
                            rows.remove(&id);
                        }
                    }
                }
            }
        }
        done
    }
}

pub(super) struct Finished {
    pub writes: u64,
    pub errors: Vec<String>,
    pub log: Vec<String>,
}
