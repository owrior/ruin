use thiserror::Error;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("schema error: {0}")]
    Schema(String),

    #[error("dependency cycle in plan involving: {0}")]
    Cycle(String),

    #[error("{dialect} cannot lower operation: {op}")]
    Unsupported { dialect: &'static str, op: String },

    #[error("{dialect} {version} is not supported (minimum {minimum})")]
    UnsupportedVersion { dialect: &'static str, version: String, minimum: String },

    #[error("plan is stale: database changed since the plan was made (expected {expected}, found {found})")]
    StalePlan { expected: String, found: String },

    /// The database has objects ruin cannot represent and no `ignore` rule covers.
    #[error("{0}")]
    Unmodelled(String),

    #[error("database error: {0}")]
    Database(String),
}
