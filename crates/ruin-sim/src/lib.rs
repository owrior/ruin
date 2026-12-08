//! Seeded randomized simulation testing for ruin, in the style of TigerBeetle's VOPR: a seed
//! determines a whole run (its shape, every schema edit, every row written), assertions check
//! ruin's invariants after each round, and a failing seed replays exactly at the same commit.
//! See `docs/design/simulation.md`.

pub mod prng;
pub mod recorder;
pub mod sim;

use ruin_core::Database;

pub use sim::{Failure, Options, Summary, Watch};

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

/// Where runs happen: SQLite in memory, or a fresh database per seed on a server.
#[derive(Debug, Clone)]
pub enum Target {
    Sqlite,
    /// An admin URL (`postgres://...` or `mysql://...`): each seed creates its own database.
    Server(String),
}

impl Target {
    pub fn describe(&self) -> String {
        match self {
            Target::Sqlite => "sqlite (in memory)".into(),
            Target::Server(url) => redact(url),
        }
    }
}

/// `scheme://user:***@host/...`
fn redact(url: &str) -> String {
    match (url.find("://"), url.find('@')) {
        (Some(s), Some(at)) if at > s => {
            let creds = &url[s + 3..at];
            let user = creds.split(':').next().unwrap_or("");
            format!("{}{user}:***{}", &url[..s + 3], &url[at..])
        }
        _ => url.to_string(),
    }
}

/// A database for one seed, dropped afterwards unless the seed failed (then it is kept, and
/// named in the report, for inspection).
pub struct Opened {
    pub db: Box<dyn Database>,
    cleanup: Option<Cleanup>,
    /// The seed's database URL (server targets), for more connections.
    url: Option<String>,
}

struct Cleanup {
    admin_url: String,
    name: String,
}

static NEXT_DB: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A fresh database on `target` for `seed`.
pub fn open(target: &Target, seed: u64) -> Result<Opened, String> {
    match target {
        Target::Sqlite => {
            let mut db = ruin_sqlite::SqliteDatabase::open_in_memory().map_err(|e| e.to_string())?;
            // As applications use it: foreign keys enforced.
            db.execute_script("PRAGMA foreign_keys = ON").map_err(|e| e.to_string())?;
            Ok(Opened { db: Box::new(db), cleanup: None, url: None })
        }
        Target::Server(admin_url) => {
            let n = NEXT_DB.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let name = format!("ruin_sim_{seed:016x}_{}_{n}", std::process::id());
            let mut admin = connect(admin_url)?;
            let quoted = admin.dialect().quote_ident(&name);
            admin.execute_script(&format!("CREATE DATABASE {quoted}")).map_err(|e| e.to_string())?;
            let url = with_database(admin_url, &name);
            let db = connect(&url)?;
            Ok(Opened { db, cleanup: Some(Cleanup { admin_url: admin_url.clone(), name }), url: Some(url) })
        }
    }
}

impl Opened {
    /// Drops the seed's database (server targets), or keeps it and returns its name.
    pub fn finish(self, keep: bool) -> Option<String> {
        let Opened { db, cleanup, .. } = self;
        drop(db);
        let c = cleanup?;
        if keep {
            return Some(c.name);
        }
        if let Ok(mut admin) = connect(&c.admin_url) {
            let quoted = admin.dialect().quote_ident(&c.name);
            let force = if c.admin_url.starts_with("postgres") { " WITH (FORCE)" } else { "" };
            let _ = admin.execute_script(&format!("DROP DATABASE IF EXISTS {quoted}{force}"));
        }
        None
    }
}

fn connect(url: &str) -> Result<Box<dyn Database>, String> {
    #[cfg(feature = "postgres")]
    if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        return ruin_postgres::PostgresDatabase::connect(url)
            .map(|d| Box::new(d) as Box<dyn Database>)
            .map_err(|e| e.to_string());
    }
    #[cfg(feature = "mysql")]
    if url.starts_with("mysql://") {
        return ruin_mysql::MysqlDatabase::connect(url)
            .map(|d| Box::new(d) as Box<dyn Database>)
            .map_err(|e| e.to_string());
    }
    Err(format!("unsupported URL (postgres:// or mysql://, if built with that feature): {}", redact(url)))
}

/// Replaces the database name in a connection URL, keeping any query parameters.
fn with_database(url: &str, name: &str) -> String {
    let authority = url.find("://").map_or(0, |i| i + 3);
    let (head, tail) = match url[authority..].find('/') {
        Some(i) => url.split_at(authority + i),
        None => (url, ""),
    };
    let query = tail.find('?').map_or("", |i| &tail[i..]);
    format!("{head}/{name}{query}")
}

/// Runs one seed against a fresh database on `target`, catching failures. A failed seed's
/// server database is kept, and its name returned.
pub fn run_seed(target: &Target, opts: &Options, describe: impl FnOnce(&str)) -> (Outcome, Option<String>) {
    let mut opened = match open(target, opts.seed) {
        Ok(o) => o,
        Err(e) => return (Outcome::Crashed(format!("could not open a database: {e}")), None),
    };
    let more: Option<sim::threads::Connect> =
        opened.url.clone().map(|url| std::sync::Arc::new(move || connect(&url)) as sim::threads::Connect);
    let sim = sim::Sim::new(&mut *opened.db, opts, more);
    describe(&sim.describe());
    let events = opts.events_max;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || sim.run(events)));
    let outcome = match result {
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
    };
    let kept = opened.finish(!matches!(outcome, Outcome::Passed(_)));
    (outcome, kept)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_redacted_and_retargeted() {
        assert_eq!(redact("postgres://u:secret@h:5432/db"), "postgres://u:***@h:5432/db");
        assert_eq!(with_database("mysql://u:p@h:3306/x?ssl=1", "y"), "mysql://u:p@h:3306/y?ssl=1");
        assert_eq!(with_database("postgres://u:p@h:5432", "y"), "postgres://u:p@h:5432/y");
    }
}
