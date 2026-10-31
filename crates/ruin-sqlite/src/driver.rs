use ruin_core::{Database, Dialect, Driver, Result, Version};

use crate::{SqliteDatabase, SqliteDialect};

pub struct SqliteDriver;

impl Driver for SqliteDriver {
    fn name(&self) -> &'static str {
        "sqlite"
    }

    fn handles_url(&self, url: &str) -> bool {
        url.starts_with("sqlite:") || url.ends_with(".db") || url.ends_with(".sqlite")
    }

    fn connect(&self, url: &str) -> Result<Box<dyn Database>> {
        Ok(Box::new(SqliteDatabase::from_url_existing(url)?))
    }

    fn connect_or_create(&self, url: &str) -> Result<Box<dyn Database>> {
        Ok(Box::new(SqliteDatabase::from_url(url)?))
    }

    fn stand_in_if_missing(&self, url: &str) -> Result<Option<(Box<dyn Database>, String)>> {
        let Some(path) = SqliteDatabase::missing_file(url) else { return Ok(None) };
        let note =
            format!("database file {} does not exist yet; `ruin apply` will create it.", path.display());
        Ok(Some((Box::new(SqliteDatabase::open_in_memory()?), note)))
    }

    fn dialect(&self, version: Option<Version>) -> Result<Box<dyn Dialect>> {
        Ok(Box::new(match version {
            Some(v) => SqliteDialect::new(v)?,
            None => SqliteDialect::default(),
        }))
    }
}
