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

    fn dialect(&self, version: Option<Version>) -> Result<Box<dyn Dialect>> {
        Ok(Box::new(match version {
            Some(v) => SqliteDialect::new(v)?,
            None => SqliteDialect::default(),
        }))
    }
}
