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

fn driver_for(url: &str) -> Result<&'static dyn Driver> {
    match drivers().into_iter().find(|d| d.handles_url(url)) {
        Some(driver) => Ok(driver),
        // Only the scheme: the rest of a URL may hold a password.
        None => bail!(
            "no driver for `{}` URLs (compiled in: {})",
            url.split_once("://").map_or(url, |(scheme, _)| scheme),
            names()
        ),
    }
}

/// Connects to an existing database (a missing SQLite file is an error).
pub fn connect(url: &str) -> Result<Box<dyn Database>> {
    Ok(driver_for(url)?.connect(url)?)
}

/// Connects for planning. A database that doesn't exist yet but that `apply` would create (a
/// SQLite file) is planned against as empty, with a note saying so; nothing is created.
pub fn connect_for_plan(url: &str) -> Result<(Box<dyn Database>, Option<String>)> {
    let driver = driver_for(url)?;
    match driver.stand_in_if_missing(url)? {
        Some((db, note)) => Ok((db, Some(note))),
        None => Ok((driver.connect(url)?, None)),
    }
}

/// Whether `url` names a database that doesn't exist yet but that `apply` would create.
pub fn is_missing(url: &str) -> Result<bool> {
    Ok(driver_for(url)?.stand_in_if_missing(url)?.is_some())
}

/// Connects, creating the database first where the engine can (a SQLite file). For `apply`.
pub fn connect_or_create(url: &str) -> Result<Box<dyn Database>> {
    Ok(driver_for(url)?.connect_or_create(url)?)
}

/// The dialect of a URL's engine, at the newest version ruin knows, without connecting.
pub fn dialect_for_url(url: &str) -> Result<Box<dyn Dialect>> {
    Ok(driver_for(url)?.dialect(None)?)
}

/// Resolves `postgres`, `postgres@14` or `sqlite@3.40` to a dialect for offline planning.
pub fn dialect(spec: &str) -> Result<Box<dyn Dialect>> {
    let (name, version) = match spec.split_once('@') {
        Some((name, v)) => (name, Some(v.parse::<Version>().map_err(anyhow::Error::msg)?)),
        None => (spec, None),
    };
    let name = if name == "postgresql" { "postgres" } else { name };
    let Some(driver) = drivers().into_iter().find(|d| d.name() == name) else {
        bail!("unknown dialect `{name}` (compiled in: {})", names());
    };
    // A newer major version may change SQL or hazards in ways ruin doesn't know; planning for
    // it as if it were the newest known version would be guesswork.
    let newest = driver.dialect(None)?.version();
    if let Some(v) = version
        && v.major > newest.major
    {
        bail!(
            "{name} {v} is newer than ruin knows (newest: {newest}); use --dialect {name}@{} or leave the \
             version out",
            newest.major
        );
    }
    Ok(driver.dialect(version)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(feature = "postgres")]
    fn refuses_versions_newer_than_known() {
        let err = dialect("postgres@99").err().expect("refused").to_string();
        assert!(err.contains("newer than ruin knows"), "{err}");
        assert!(dialect("postgres@14").is_ok());
        assert!(dialect("postgresql").is_ok());
    }

    #[test]
    #[cfg(feature = "sqlite")]
    fn dialect_from_url_needs_no_connection() {
        assert_eq!(dialect_for_url("sqlite://nowhere/x.db").unwrap().name(), "sqlite");
        assert!(dialect_for_url("oracle://x").is_err());
    }
}
