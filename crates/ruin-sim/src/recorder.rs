//! A `Database` that records the statements of every plan it executes, so the simulator can
//! assert that what ruin runs is exactly what the plan showed. With a [`Between`] hook it runs
//! the plan one commit unit at a time and lets the application write in between, as a live
//! application would.

use ruin_core::steps::StepUnit;
use ruin_core::{Database, Dialect, Error, ExecReport, PhysicalPlan, Result, Schema};

/// Application writes made while a plan runs, at the points where nothing of the plan is open.
pub trait Between {
    /// Called after a commit unit ended with statement `after`; the plan continues after it.
    fn between(&mut self, db: &mut dyn Database, after: &str) -> std::result::Result<(), String>;
}

pub struct Recorder<'a> {
    inner: &'a mut dyn Database,
    between: Option<&'a mut dyn Between>,
    pub executed: Vec<String>,
    /// The application write that failed between two statements, if one did.
    pub write_error: Option<String>,
    /// Stop with a simulated crash once this many commit units have run (a crash inside a
    /// unit rolls it back, so stopping between units covers every outcome).
    pub crash_after: Option<usize>,
}

/// The error a simulated crash returns.
pub const CRASH: &str = "ruin-sim: simulated crash";

impl<'a> Recorder<'a> {
    pub fn new(inner: &'a mut dyn Database, between: Option<&'a mut dyn Between>) -> Self {
        Recorder { inner, between, executed: Vec::new(), write_error: None, crash_after: None }
    }
}

/// A plan split where it commits: each statement where DDL isn't transactional (MySQL), else
/// each run of transactional statements and each statement that runs outside a transaction
/// (Postgres' concurrent index builds, batched backfills). Executing the units in order is
/// executing the plan.
pub fn commit_units(plan: &PhysicalPlan, transactional_ddl: bool) -> Vec<PhysicalPlan> {
    let mut units: Vec<PhysicalPlan> = Vec::new();
    let mut joinable = false;
    for step in &plan.steps {
        let joins = transactional_ddl && step.transactional;
        match units.last_mut() {
            Some(unit) if joins && joinable => unit.steps.push(step.clone()),
            _ => units.push(PhysicalPlan { dialect: plan.dialect.clone(), steps: vec![step.clone()] }),
        }
        joinable = joins;
    }
    units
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
        if self.between.is_none() && self.crash_after.is_none() {
            return self.inner.execute(plan);
        }
        let units = commit_units(plan, self.inner.dialect().capabilities().transactional_ddl);
        let mut report = ExecReport::default();
        for (i, unit) in units.iter().enumerate() {
            if self.crash_after == Some(i) {
                return Err(Error::Database(CRASH.into()));
            }
            if i > 0
                && let Some(between) = self.between.as_mut()
            {
                let after = &units[i - 1].steps.last().expect("units aren't empty").sql;
                if let Err(e) = between.between(&mut *self.inner, after) {
                    self.write_error = Some(e);
                    return Err(Error::Database("an application write failed between statements".into()));
                }
            }
            let r = self.inner.execute(unit)?;
            report.rows += r.rows;
            report.batches += r.batches;
            report.lock_retries += r.lock_retries;
            report.deadlock_retries += r.deadlock_retries;
            report.steps.extend(r.steps);
        }
        Ok(report)
    }
    fn execute_script(&mut self, sql: &str) -> Result<()> {
        self.inner.execute_script(sql)
    }
    fn set_lock_timeout(&mut self, policy: ruin_core::locks::LockTimeout) {
        self.inner.set_lock_timeout(policy)
    }
    fn lock_apply(&mut self) -> Result<()> {
        self.inner.lock_apply()
    }
    fn unlock_apply(&mut self) -> Result<()> {
        self.inner.unlock_apply()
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

    fn table_sizes(&mut self, tables: &[String]) -> Result<std::collections::BTreeMap<String, u64>> {
        self.inner.table_sizes(tables)
    }

    fn untrusted_roles(&mut self, relations: Option<&[String]>) -> Result<Vec<ruin_core::Untrusted>> {
        self.inner.untrusted_roles(relations)
    }

    fn set_trust(&mut self, trust: ruin_core::Trust) {
        self.inner.set_trust(trust)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruin_core::{Step, StepKind};

    fn step(sql: &str, transactional: bool) -> Step {
        Step {
            node: Default::default(),
            sql: sql.into(),
            transactional,
            kind: StepKind::Exec,
            locks: Vec::new(),
            writes: Vec::new(),
        }
    }

    #[test]
    fn units_split_where_the_plan_commits() {
        let plan = PhysicalPlan {
            dialect: "x".into(),
            steps: vec![step("a", true), step("b", true), step("c", false), step("d", true)],
        };
        let sqls = |units: Vec<PhysicalPlan>| -> Vec<Vec<String>> {
            units.into_iter().map(|u| u.steps.into_iter().map(|s| s.sql).collect()).collect()
        };
        assert_eq!(sqls(commit_units(&plan, true)), [vec!["a", "b"], vec!["c"], vec!["d"]]);
        assert_eq!(sqls(commit_units(&plan, false)), [vec!["a"], vec!["b"], vec!["c"], vec!["d"]]);
    }
}
