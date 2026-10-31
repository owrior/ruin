//! MySQL dialect and database driver (MySQL 8.0.19+).
//!
//! Introspection covers the connection's current database. MySQL commits DDL implicitly, so a
//! plan cannot roll back as a whole: plans say so, and a failed apply leaves earlier steps done.
//! TLS is configured with the driver's URL options (`root_cert_path=...`, or
//! `danger_accept_invalid_certs=true` for self-signed test servers).

mod database;
mod dialect;
mod driver;
mod introspect;

pub use database::MysqlDatabase;
pub use dialect::{LATEST_VERSION, MIN_VERSION, MysqlDialect};
pub use driver::MysqlDriver;
