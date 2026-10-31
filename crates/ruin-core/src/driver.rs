use crate::dialect::{Database, Dialect};
use crate::error::Result;
use crate::version::Version;

/// Entry point for one database engine: recognises its URLs, connects, and builds dialects for
/// offline planning. Front ends discover engines through a registry of drivers, so adding an
/// engine never touches the core or the CLI's command logic.
pub trait Driver: Sync {
    /// Dialect name, as used in `--dialect` and plan files.
    fn name(&self) -> &'static str;

    fn handles_url(&self, url: &str) -> bool;

    /// Opens a connection to an existing database. The returned database's dialect matches the
    /// server's version. Engines whose databases are files must not create one here: a mistyped
    /// path should be an error, not a new empty database.
    fn connect(&self, url: &str) -> Result<Box<dyn Database>>;

    /// Like [`Driver::connect`], but creates the database first if the engine can and it is
    /// missing (a SQLite file). Used by commands that write, such as `apply`.
    fn connect_or_create(&self, url: &str) -> Result<Box<dyn Database>> {
        self.connect(url)
    }

    /// When `url` names a database that does not exist yet but [`Driver::connect_or_create`]
    /// would create (a SQLite file), an empty stand-in to plan against and a note saying so, so
    /// `ruin plan` works on a brand-new project. Creates nothing. `None` otherwise.
    fn stand_in_if_missing(&self, _url: &str) -> Result<Option<(Box<dyn Database>, String)>> {
        Ok(None)
    }

    /// A dialect for offline planning. `None` targets the newest version the driver knows.
    fn dialect(&self, version: Option<Version>) -> Result<Box<dyn Dialect>>;
}
