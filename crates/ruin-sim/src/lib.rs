//! Seeded randomized simulation testing for ruin, in the style of TigerBeetle's VOPR: a seed
//! determines a whole run (its shape, every schema edit, every row written), assertions check
//! ruin's invariants after each round, and a failing seed replays exactly at the same commit.
//! See `docs/design/simulation.md`.

pub mod prng;
pub mod recorder;
pub mod sim;

use ruin_core::Database;

pub use sim::{Failure, Options, Summary};

/// The commit this binary was built from (`-dirty` with uncommitted changes).
pub const COMMIT: &str = env!("RUIN_SIM_COMMIT");

/// How a run ended. The exit codes separate ruin crashing from ruin being wrong.
pub enum Outcome {
    Passed(Summary),
    /// An assertion of the simulator failed: ruin did something wrong.
    Incorrect(Failure),
    /// ruin panicked.
    Crashed(String),
}

impl Outcome {
    pub fn exit_code(&self) -> i32 {
        match self {
            Outcome::Passed(_) => 0,
            Outcome::Crashed(_) => 127,
            Outcome::Incorrect(_) => 129,
        }
    }
}

/// A fresh SQLite database, as applications use it (foreign keys enforced).
pub fn sqlite() -> Box<dyn Database> {
    let mut db = ruin_sqlite::SqliteDatabase::open_in_memory().expect("in-memory SQLite");
    db.execute_script("PRAGMA foreign_keys = ON").expect("enable foreign keys");
    Box::new(db)
}

/// Runs one seed against a fresh database, catching failures.
pub fn run_seed(opts: &Options, describe: impl FnOnce(&str)) -> Outcome {
    let mut db = sqlite();
    let sim = sim::Sim::new(&mut *db, opts);
    describe(&sim.describe());
    let events = opts.events_max;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || sim.run(events)));
    match result {
        Ok(summary) => Outcome::Passed(summary),
        Err(payload) => match payload.downcast::<Failure>() {
            Ok(f) => Outcome::Incorrect(*f),
            Err(payload) => {
                let msg = payload
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_else(|| "panic".into());
                Outcome::Crashed(msg)
            }
        },
    }
}
