use ruin_core::{Database, Dialect, Driver, Result, Version};

use crate::{PostgresDatabase, PostgresDialect};

pub struct PostgresDriver;

impl Driver for PostgresDriver {
    fn name(&self) -> &'static str {
        "postgres"
    }

    fn handles_url(&self, url: &str) -> bool {
        url.starts_with("postgres://") || url.starts_with("postgresql://")
    }

    fn connect(&self, url: &str) -> Result<Box<dyn Database>> {
        Ok(Box::new(PostgresDatabase::connect(url)?))
    }

    fn dialect(&self, version: Option<Version>) -> Result<Box<dyn Dialect>> {
        Ok(Box::new(match version {
            Some(v) => PostgresDialect::new(v)?,
            None => PostgresDialect::default(),
        }))
    }
}
