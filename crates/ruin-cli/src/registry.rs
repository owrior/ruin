//! Database engines compiled into this binary. Each is behind a Cargo feature of the same name.

use anyhow::{Result, bail};
use ruin_core::{Database, Dialect, Driver, Version};

pub fn drivers() -> Vec<&'static dyn Driver> {
    vec![
        #[cfg(feature = "sqlite")]
        &ruin_sqlite::SqliteDriver,
        #[cfg(feature = "postgres")]
        &ruin_postgres::PostgresDriver,
        #[cfg(feature = "mysql")]
        &ruin_mysql::MysqlDriver,
    ]
}

fn names() -> String {
    drivers().iter().map(|d| d.name()).collect::<Vec<_>>().join(", ")
}

pub fn connect(url: &str) -> Result<Box<dyn Database>> {
    match drivers().into_iter().find(|d| d.handles_url(url)) {
        Some(driver) => Ok(driver.connect(url)?),
        None => bail!("no driver for `{url}` (compiled in: {})", names()),
    }
}

/// Resolves `postgres`, `postgres@14` or `sqlite@3.40` to a dialect for offline planning.
pub fn dialect(spec: &str) -> Result<Box<dyn Dialect>> {
    let (name, version) = match spec.split_once('@') {
        Some((name, v)) => (name, Some(v.parse::<Version>().map_err(anyhow::Error::msg)?)),
        None => (spec, None),
    };
    let name = if name == "postgresql" { "postgres" } else { name };
    match drivers().into_iter().find(|d| d.name() == name) {
        Some(driver) => Ok(driver.dialect(version)?),
        None => bail!("unknown dialect `{name}` (compiled in: {})", names()),
    }
}
