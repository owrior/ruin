//! A `Database` that records the statements of every plan it executes, so the simulator can
//! assert that what ruin runs is exactly what the plan showed.

use ruin_core::steps::StepUnit;
use ruin_core::{Database, Dialect, ExecReport, PhysicalPlan, Result, Schema};

pub struct Recorder<'a> {
    inner: &'a mut dyn Database,
    pub executed: Vec<String>,
}

impl<'a> Recorder<'a> {
    pub fn new(inner: &'a mut dyn Database) -> Self {
        Recorder { inner, executed: Vec::new() }
    }
}

impl Database for Recorder<'_> {
    fn dialect(&self) -> &dyn Dialect {
        self.inner.dialect()
    }
    fn introspect(&mut self) -> Result<Schema> {
        self.inner.introspect()
    }
    fn normalize_recorded_view(&mut self, sql: &str) -> Result<String> {
        self.inner.normalize_recorded_view(sql)
    }
    fn execute(&mut self, plan: &PhysicalPlan) -> Result<ExecReport> {
        self.executed.extend(plan.steps.iter().map(|s| s.sql.clone()));
        self.inner.execute(plan)
    }
    fn execute_script(&mut self, sql: &str) -> Result<()> {
        self.inner.execute_script(sql)
    }
    fn query_scalar(&mut self, sql: &str) -> Result<Option<String>> {
        self.inner.query_scalar(sql)
    }
    fn query_rows(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        self.inner.query_rows(sql)
    }
    fn has_table(&mut self, name: &str) -> Result<bool> {
        self.inner.has_table(name)
    }
    fn read_meta(&mut self, key: &str) -> Result<Option<String>> {
        self.inner.read_meta(key)
    }
    fn write_meta(&mut self, key: &str, value: &str) -> Result<()> {
        self.inner.write_meta(key, value)
    }
    fn read_meta_prefix(&mut self, prefix: &str) -> Result<Vec<(String, String)>> {
        self.inner.read_meta_prefix(prefix)
    }
    fn run_step_unit(&mut self, unit: &StepUnit<'_>) -> Result<u64> {
        self.inner.run_step_unit(unit)
    }
    fn read_roles(&mut self, managed: &[String]) -> Result<ruin_core::roles::RoleState> {
        self.inner.read_roles(managed)
    }
}
