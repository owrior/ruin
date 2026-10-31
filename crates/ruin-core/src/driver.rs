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

    /// Opens a connection. The returned database's dialect matches the server's version.
    fn connect(&self, url: &str) -> Result<Box<dyn Database>>;

    /// A dialect for offline planning. `None` targets the newest version the driver knows.
    fn dialect(&self, version: Option<Version>) -> Result<Box<dyn Dialect>>;
}
