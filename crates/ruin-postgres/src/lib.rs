//! Postgres dialect and database driver.
//!
//! Introspection covers the connection's `current_schema()`. TLS follows libpq's `sslmode`
//! (see the `tls` module).

mod catalog;
mod database;
mod dialect;
mod driver;
mod introspect;
mod tls;

pub use database::PostgresDatabase;
pub use dialect::{LATEST_VERSION, MIN_VERSION, PostgresDialect};
pub use driver::PostgresDriver;
