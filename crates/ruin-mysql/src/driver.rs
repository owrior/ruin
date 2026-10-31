use ruin_core::{Database, Dialect, Driver, Result, Version};

use crate::{MysqlDatabase, MysqlDialect};

pub struct MysqlDriver;

impl Driver for MysqlDriver {
    fn name(&self) -> &'static str {
        "mysql"
    }

    fn handles_url(&self, url: &str) -> bool {
        url.starts_with("mysql://")
    }

    fn connect(&self, url: &str) -> Result<Box<dyn Database>> {
        Ok(Box::new(MysqlDatabase::connect(url)?))
    }

    fn dialect(&self, version: Option<Version>) -> Result<Box<dyn Dialect>> {
        Ok(Box::new(match version {
            Some(v) => MysqlDialect::new(v)?,
            None => MysqlDialect::default(),
        }))
    }
}
