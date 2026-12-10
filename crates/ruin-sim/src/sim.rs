//! One simulation run: a seed picks the run's shape (swarm options), then rounds of schema edits,
//! application writes and saved-plan checks are applied to a live database and to a model, with
//! assertions after every round. See `docs/design/simulation.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ruin_core::indexes::IndexSupport;
use ruin_core::state::{apply, current_state};
use ruin_core::{
    Check, Column, Database, ForeignKey, Index, IndexKey, LogicalType, PlanOptions, ReferentialAction,
    Schema, StepKind, Table, plan,
};

mod concurrent;
mod lifecycle;
pub mod threads;

use crate::prng::{Prng, ratio};
use crate::recorder::Recorder;

/// A failed assertion: what the simulator checked and what it found. Raised with
/// `std::panic::panic_any` so the binary can tell it from a crash inside ruin.
#[derive(Debug)]
pub struct Failure {
    pub round: u64,
    pub check: &'static str,
    pub detail: String,
}

pub struct Options {
    pub seed: u64,
    pub events_max: u64,
    pub verbose: bool,
    /// Writer threads running during every apply (servers; 0 for none). Not deterministic.
    pub threads: usize,
    /// Shared with whoever watches the run (the loop's watchdog), if anyone.
    pub watch: Option<Arc<Watch>>,
}

/// A running seed as its watcher sees it: rounds finished so far, and a request to stop.
#[derive(Debug, Default)]
pub struct Watch {
    /// Rounds finished: a watchdog that sees it stand still knows the seed is stuck, however
    /// long the seed has run.
    pub rounds: AtomicU64,
    /// Set to stop the run before its next round (a loop's time budget ran out); the run then
    /// passes with the rounds it finished.
    pub stop: AtomicBool,
}

/// Rows a table holds at most: workload rounds insert no more into a table that has them. Every
/// round compares every row with the model, so rows growing without end (tables kept for
/// hundreds of rounds) made long runs quadratic; past a few thousand rows, more rows only test
/// the same statements slower.
const ROWS_PER_TABLE_MAX: usize = 1_000;

/// What a run did, for the summary line.
#[derive(Debug, Default)]
pub struct Summary {
    pub rounds: u64,
    pub applies: u64,
    pub reverted: u64,
    pub statements: u64,
    pub rows_written: u64,
    /// Application writes made while plans ran.
    pub concurrent_writes: u64,
    /// Applies stopped by a simulated crash (and recovered).
    pub crashes: u64,
    /// Stopped before `events_max` rounds, at the watcher's request.
    pub stopped: bool,
    pub log: Vec<String>,
}

// ---------------------------------------------------------------------------------------------
// Swarm options

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoundKind {
    Edit,
    Workload,
    StaleSavedPlan,
    /// A lifecycle feature started, or moved a stage (see `sim/lifecycle.rs`).
    Lifecycle,
}

impl RoundKind {
    const ALL: [RoundKind; 4] =
        [RoundKind::Edit, RoundKind::Workload, RoundKind::StaleSavedPlan, RoundKind::Lifecycle];
}

/// Every kind of schema edit. Matched exhaustively in [`Sim::try_edit`], so a new kind can't be
/// added without generating it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditKind {
    AddTable,
    DropTable,
    RenameTable,
    AddColumn,
    DropColumn,
    RenameColumn,
    WidenColumn,
    SetNotNull,
    DropNotNull,
    ChangeDefault,
    AddIndex,
    DropIndex,
    AddCheck,
    DropCheck,
    AddForeignKey,
    DropForeignKey,
    AddUnique,
    DropUnique,
    ChangePrimaryKey,
    NarrowColumn,
    ConvertColumn,
    ChangeForeignKeyAction,
    AddView,
    DropView,
    ChangeView,
    AddEnumColumn,
    AddEnumValue,
    RemoveEnumValue,
    RenameEnumValue,
    AddGeneratedColumn,
}

impl EditKind {
    const ALL: [EditKind; 30] = [
        EditKind::AddTable,
        EditKind::DropTable,
        EditKind::RenameTable,
        EditKind::AddColumn,
        EditKind::DropColumn,
        EditKind::RenameColumn,
        EditKind::WidenColumn,
        EditKind::SetNotNull,
        EditKind::DropNotNull,
        EditKind::ChangeDefault,
        EditKind::AddIndex,
        EditKind::DropIndex,
        EditKind::AddCheck,
        EditKind::DropCheck,
        EditKind::AddForeignKey,
        EditKind::DropForeignKey,
        EditKind::AddUnique,
        EditKind::DropUnique,
        EditKind::ChangePrimaryKey,
        EditKind::NarrowColumn,
        EditKind::ConvertColumn,
        EditKind::ChangeForeignKeyAction,
        EditKind::AddView,
        EditKind::DropView,
        EditKind::ChangeView,
        EditKind::AddEnumColumn,
        EditKind::AddEnumValue,
        EditKind::RemoveEnumValue,
        EditKind::RenameEnumValue,
        EditKind::AddGeneratedColumn,
    ];
}

/// The run's shape, all drawn from the seed and printed before the first round.
#[derive(Debug)]
struct Swarm {
    round_weights: Vec<u64>,
    edit_weights: Vec<u64>,
    /// Tables the run tends towards: adding is likelier below it, dropping above.
    tables_target: usize,
    rows_per_table_max: u64,
    edits_per_round_max: u64,
    /// Application writes at each point a plan commits and continues, at most (servers only;
    /// 0 turns them off for the run).
    concurrent_writes_max: u64,
    /// Applies (in percent) stopped part-way by a simulated crash; 0 turns crashes off.
    crash_percent: u64,
}

impl Swarm {
    fn generate(prng: &mut Prng) -> Swarm {
        let mut round_weights = prng.swarm_weights(RoundKind::ALL.len());
        // Every run edits the schema: it is what's under test.
        round_weights[0] = round_weights[0].max(prng.range_inclusive(20, 100));
        let mut edit_weights = prng.swarm_weights(EditKind::ALL.len());
        // A schema starts from nothing, so tables must be addable.
        edit_weights[0] = edit_weights[0].max(prng.range_inclusive(5, 40));
        Swarm {
            round_weights,
            edit_weights,
            tables_target: prng.range_inclusive(1, 6) as usize,
            rows_per_table_max: prng.int_skewed(8),
            edits_per_round_max: prng.range_inclusive(1, 8),
            concurrent_writes_max: if prng.chance(ratio(1, 4)) { 0 } else { prng.range_inclusive(1, 16) },
            crash_percent: if prng.chance(ratio(1, 4)) { 0 } else { prng.range_inclusive(1, 30) },
        }
    }

    fn describe(&self) -> String {
        let named = |names: Vec<String>, weights: &[u64]| -> String {
            names
                .iter()
                .zip(weights)
                .filter(|(_, w)| **w > 0)
                .map(|(n, w)| format!("{n}={w}"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        format!(
            "rounds[{}] edits[{}] tables_target={} rows_max={} edits_per_round_max={} concurrent_writes_max={} \
             crash_percent={}",
            named(RoundKind::ALL.iter().map(|k| format!("{k:?}")).collect(), &self.round_weights),
            named(EditKind::ALL.iter().map(|k| format!("{k:?}")).collect(), &self.edit_weights),
            self.tables_target,
            self.rows_per_table_max,
            self.edits_per_round_max,
            self.concurrent_writes_max,
            self.crash_percent,
        )
    }
}

// ---------------------------------------------------------------------------------------------
// The model

/// A row: column -> value as the database returns it as text (`None` for NULL).
type Row = BTreeMap<String, Option<String>>;

/// What the database should hold: the desired schema, and every row by table and id. Every
/// table has an `id bigint` primary key the simulator assigns.
#[derive(Debug, Clone, Default)]
struct Model {
    schema: Schema,
    rows: BTreeMap<String, BTreeMap<i64, Row>>,
    /// The views, as the simulator builds them; `schema.views` holds their SQL (see
    /// [`Model::sync`]).
    views: BTreeMap<String, ViewSpec>,
}

/// A view: `SELECT id, <columns> FROM <source> [WHERE <filter> IS NOT NULL]`, over a table or
/// another view. A view's columns keep their source's names, so a column renamed in a table is
/// renamed in every view over it, and in views over those; except where a lifecycle `replaces`
/// switched the view to the new column under the old name (`read`), as its contract does.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ViewSpec {
    source: String,
    columns: Vec<String>,
    /// Output column -> the source column it reads, where they differ (`new AS old`).
    read: BTreeMap<String, String>,
    /// A column of the source.
    filter: Option<String>,
    /// Source columns a split moved to another table, read from there by a subquery on `id`
    /// (as ruin derives the view from the split's contract, and `feature finish` writes it):
    /// source column -> (table, its column).
    moved: BTreeMap<String, (String, String)>,
}

impl ViewSpec {
    fn sql(&self) -> String {
        let read = |column: &str| match self.moved.get(column) {
            Some((table, c)) => format!("(SELECT _m.{c} FROM {table} _m WHERE _m.id = {}.id)", self.source),
            None => column.to_string(),
        };
        let mut cols = vec!["id".to_string()];
        cols.extend(self.columns.iter().map(|c| {
            match (self.read.get(c), self.moved.contains_key(self.reads(c))) {
                (_, true) => format!("{} AS {c}", read(self.reads(c))),
                (Some(source), false) => format!("{source} AS {c}"),
                (None, false) => c.clone(),
            }
        }));
        let filter =
            self.filter.as_ref().map(|c| format!(" WHERE {} IS NOT NULL", read(c))).unwrap_or_default();
        format!("SELECT {} FROM {}{filter}", cols.join(", "), self.source)
    }

    /// The source column an output column reads.
    fn reads<'a>(&'a self, column: &'a str) -> &'a str {
        self.read.get(column).map_or(column, String::as_str)
    }
}

impl Model {
    /// The columns (besides `id`) a table or view offers a view over it.
    fn relation_columns(&self, name: &str) -> Option<Vec<String>> {
        if let Some(t) = self.schema.tables.get(name) {
            return Some(t.columns.keys().filter(|c| *c != "id").cloned().collect());
        }
        self.views.get(name).map(|v| v.columns.clone())
    }

    /// A column renamed in `source` (a table or view): renamed in every view reading it, and in
    /// views over those.
    fn rename_column_in_views(&mut self, source: &str, old: &str, new: &str) {
        for v in self.views.values_mut() {
            for (table, c) in v.moved.values_mut() {
                if table == source && c == old {
                    *c = new.to_string();
                }
            }
        }
        let readers: Vec<String> =
            self.views.iter().filter(|(_, v)| v.source == source).map(|(n, _)| n.clone()).collect();
        for name in readers {
            let v = self.views.get_mut(&name).expect("listed");
            let mut exposed = false;
            for source in v.read.values_mut().filter(|s| *s == old) {
                *source = new.to_string();
            }
            for c in &mut v.columns {
                if c == old && !v.read.contains_key(old) {
                    *c = new.to_string();
                    exposed = true;
                }
            }
            if v.filter.as_deref() == Some(old) {
                v.filter = Some(new.to_string());
            }
            if exposed {
                self.rename_column_in_views(&name, old, new);
            }
        }
    }

    /// Brings derived objects in line after an edit: views lose columns their source no longer
    /// has, and go (with views over them) when their source does; enums no column uses go, since
    /// engines without enum types have nothing to keep them by. Then `schema.views` is rebuilt.
    fn sync(&mut self) {
        loop {
            let mut changed = false;
            let names: Vec<String> = self.views.keys().cloned().collect();
            for name in names {
                let source = self.views[&name].source.clone();
                let Some(available) = self.relation_columns(&source) else {
                    self.views.remove(&name);
                    changed = true;
                    continue;
                };
                // A moved column is there while the table it moved to has it.
                let tables = &self.schema.tables;
                let v = self.views.get_mut(&name).expect("listed");
                let before = v.clone();
                v.moved.retain(|_, (t, c)| tables.get(t).is_some_and(|t| t.columns.contains_key(c)));
                let (read, moved) = (v.read.clone(), v.moved.clone());
                let has = |c: &String| available.contains(c) || moved.contains_key(c);
                v.columns.retain(|c| has(read.get(c).unwrap_or(c)));
                v.read.retain(|c, _| v.columns.contains(c));
                if v.filter.as_ref().is_some_and(|f| !has(f)) {
                    v.filter = None;
                }
                let used: BTreeSet<String> =
                    v.columns.iter().map(|c| v.reads(c).to_string()).chain(v.filter.clone()).collect();
                v.moved.retain(|c, _| used.contains(c));
                changed |= *v != before;
            }
            if !changed {
                break;
            }
        }
        self.schema.views = self
            .views
            .iter()
            .map(|(n, v)| (n.clone(), ruin_core::View::new(n.clone(), v.sql(), Vec::new())))
            .collect();
        let used: BTreeSet<String> = self
            .schema
            .tables
            .values()
            .flat_map(|t| t.columns.values())
            .filter_map(|c| match &c.ty {
                LogicalType::Enum { name } => Some(name.clone()),
                _ => None,
            })
            .collect();
        self.schema.enums.retain(|n, _| used.contains(n));
    }

    /// The rows a view shows, by id.
    fn view_rows(&self, name: &str) -> BTreeMap<i64, Row> {
        let v = &self.views[name];
        let source = if let Some(t) = self.schema.tables.get(&v.source) {
            let rows = self.rows.get(&v.source).cloned().unwrap_or_default();
            rows.into_iter().map(|(id, r)| (id, fill_generated(t, &r))).collect()
        } else {
            self.view_rows(&v.source)
        };
        source
            .into_iter()
            .map(|(id, mut r)| {
                // Moved columns, read from their table's row of the same id.
                for (c, (table, moved)) in &v.moved {
                    let value =
                        self.rows.get(table).and_then(|rows| rows.get(&id)).and_then(|row| row.get(moved));
                    r.insert(c.clone(), value.cloned().flatten());
                }
                (id, r)
            })
            .filter(|(_, r)| v.filter.as_ref().is_none_or(|f| r.get(f).is_some_and(Option::is_some)))
            .map(|(id, r)| {
                let mut out = Row::new();
                out.insert("id".into(), r.get("id").cloned().flatten());
                for c in &v.columns {
                    out.insert(c.clone(), r.get(v.reads(c)).cloned().flatten());
                }
                (id, out)
            })
            .collect()
    }

    /// Columns of type `enum`, as (table, column).
    fn enum_columns(&self, name: &str) -> Vec<(String, String)> {
        self.schema
            .tables
            .values()
            .flat_map(|t| {
                t.columns
                    .values()
                    .filter(|c| matches!(&c.ty, LogicalType::Enum { name: n } if n == name))
                    .map(|c| (t.name.clone(), c.name.clone()))
            })
            .collect()
    }

    /// After a successful apply the user deletes one-shot `renamed_values` hints.
    fn forget_renames(&mut self) {
        for e in self.schema.enums.values_mut() {
            e.renamed_values.clear();
        }
    }
}

/// What an edit means beyond the new schema.
#[derive(Debug, Default)]
struct Effect {
    description: String,
    /// The constraint the model says existing rows violate: the pre-checks must report it and
    /// the edit is then not applied.
    violates: Option<String>,
    /// A type change the model says existing values don't survive, as (table, column): the
    /// pre-checks must report it, or say it is checked when applied (and then the apply fails).
    /// Such an edit is the round's last, so the column keeps its name.
    violates_column: Option<(String, String)>,
    /// Statements to run before planning (filling NULLs before `NOT NULL`), already applied to
    /// the candidate's rows.
    fills: Vec<String>,
    /// The same fills as (table, column, id, value), under the database's names, for the model:
    /// they stay whether or not the round's edits are applied.
    filled: Vec<(String, String, i64, String)>,
}

pub struct Sim<'a> {
    db: &'a mut dyn Database,
    prng: Prng,
    swarm: Swarm,
    support: IndexSupport,
    model: Model,
    counter: u64,
    next_id: i64,
    round: u64,
    verbose: bool,
    summary: Summary,
    threads: usize,
    connect: Option<threads::Connect>,
    seed: u64,
    /// The lifecycle feature in progress, if any. Edit rounds wait for it to finish.
    migration: Option<lifecycle::Migration>,
    watch: Option<Arc<Watch>>,
}

fn fail(round: u64, check: &'static str, detail: String) -> ! {
    std::panic::panic_any(Failure { round, check, detail })
}

impl<'a> Sim<'a> {
    pub fn new(db: &'a mut dyn Database, opts: &Options, connect: Option<threads::Connect>) -> Sim<'a> {
        let mut prng = Prng::from_seed(opts.seed);
        let swarm = Swarm::generate(&mut prng);
        let support = db.dialect().index_support();
        Sim {
            db,
            prng,
            swarm,
            support,
            model: Model::default(),
            counter: 0,
            next_id: 1,
            round: 0,
            verbose: opts.verbose,
            summary: Summary::default(),
            threads: opts.threads,
            connect,
            seed: opts.seed,
            migration: None,
            watch: opts.watch.clone(),
        }
    }

    pub fn describe(&self) -> String {
        self.swarm.describe()
    }

    pub fn run(mut self, events_max: u64) -> Summary {
        for round in 1..=events_max {
            if self.watch.as_ref().is_some_and(|w| w.stop.load(Ordering::Relaxed)) {
                self.summary.stopped = true;
                break;
            }
            self.round = round;
            match RoundKind::ALL[self.prng.weighted(&self.swarm.round_weights)] {
                RoundKind::Edit if self.migrating() => self.lifecycle_round(),
                RoundKind::Edit => self.edit_round(),
                RoundKind::Workload => self.workload_round(),
                RoundKind::StaleSavedPlan => self.stale_plan_round(),
                RoundKind::Lifecycle => self.lifecycle_round(),
            }
            self.summary.rounds = round;
            if let Some(w) = &self.watch {
                w.rounds.store(round, Ordering::Relaxed);
            }
        }
        self.summary
    }

    fn log(&mut self, line: String) {
        if self.verbose {
            eprintln!("{line}");
        }
        self.summary.log.push(line);
        if self.summary.log.len() > 40 {
            self.summary.log.remove(0);
        }
    }

    fn fresh(&mut self, prefix: &str) -> String {
        self.counter += 1;
        format!("{prefix}{}", self.counter)
    }

    // -----------------------------------------------------------------------------------------
    // Edit rounds

    fn edit_round(&mut self) {
        let mut cand = self.model.clone();
        let mut effects = Vec::new();
        let edits = self.prng.range_inclusive(1, self.swarm.edits_per_round_max);
        'edits: for _ in 0..edits {
            for _attempt in 0..8 {
                let kind = EditKind::ALL[self.prng.weighted(&self.edit_weights_now(&cand))];
                if let Some(effect) = self.try_edit(kind, &mut cand) {
                    cand.sync();
                    let last = effect.violates_column.is_some();
                    effects.push(effect);
                    if last {
                        break 'edits;
                    }
                    break;
                }
            }
        }
        if effects.is_empty() {
            return;
        }
        let description: Vec<&str> = effects.iter().map(|e| e.description.as_str()).collect();
        let description = description.join("; ");
        fill_new_columns(&self.model.schema, &mut cand);

        // Fills run now and stay, whether or not the edits do.
        for e in &effects {
            for sql in &e.fills {
                self.db
                    .execute_script(sql)
                    .unwrap_or_else(|err| fail(self.round, "fill", format!("{sql}: {err}")));
            }
        }
        for (table, col, id, value) in effects.iter().flat_map(|e| &e.filled) {
            if let Some(row) = self.model.rows.get_mut(table).and_then(|r| r.get_mut(id)) {
                row.insert(col.clone(), Some(value.clone()));
            }
        }

        self.check_hcl_round_trip(&cand.schema);
        let current =
            current_state(self.db).unwrap_or_else(|e| fail(self.round, "introspect", e.to_string()));
        let p =
            plan(&current, &cand.schema, self.db.dialect(), &PlanOptions::default()).unwrap_or_else(|e| {
                fail(
                    self.round,
                    "plan",
                    format!(
                        "{description}\nplanning refused the schema: {e}\n{}",
                        ruin_hcl::to_hcl(&cand.schema)
                    ),
                )
            });

        // Pre-checks report a violation exactly when the model has one.
        let report = ruin_core::prechecks::run(self.db, &p.logical, &current, 5)
            .unwrap_or_else(|e| fail(self.round, "prechecks", e.to_string()));
        // Only constraints still there after the round's later edits (a dropped table takes its
        // check with it).
        let present = |name: &String| {
            cand.schema.tables.values().any(|t| {
                t.checks.contains_key(name) || t.indexes.contains_key(name) || t.uniques.contains_key(name)
            })
        };
        let mut expected: Vec<&String> =
            effects.iter().filter_map(|e| e.violates.as_ref()).filter(|n| present(n)).collect();
        expected.extend(effects.iter().filter_map(|e| e.violates_column.as_ref()).map(|(_, c)| c));
        // A constraint on a column the plan adds is checked when applied, not before, and some
        // conversions can't be tested without running them: then the apply must fail and leave
        // the database exactly as it was.
        let later =
            |n: &String| report.at_apply.iter().chain(&report.unchecked).any(|c| mentions(&c.constraint, n));
        if !report.has_violations() && !expected.is_empty() && expected.iter().all(|n| later(n)) {
            // Where part of the plan commits on its own (MySQL DDL, Postgres concurrent index
            // builds), a failed apply leaves what ran before it: modelling that is the
            // crash-injection step (see the design doc). Until then such a round is skipped.
            let atomic = self.db.dialect().capabilities().transactional_ddl
                && p.physical.steps.iter().all(|s| s.transactional);
            if !atomic {
                self.summary.reverted += 1;
                self.log(format!(
                    "r{:<5} edit {description} -> would fail at apply in a plan that isn't atomic; skipped",
                    self.round
                ));
                return;
            }
            if let Ok(r) = apply(self.db, &p) {
                fail(
                    self.round,
                    "an apply the model says violates a constraint fails",
                    format!(
                        "{description}
expected {expected:?} to fail; applied: {r:?}"
                    ),
                );
            }
            self.check_converged(&description);
            self.check_rows("after a failed apply");
            self.summary.reverted += 1;
            self.log(format!(
                "r{:<5} edit {description} -> failed at apply and rolled back (as the model predicted)",
                self.round
            ));
            return;
        }
        if report.has_violations() == expected.is_empty() {
            fail(
                self.round,
                "prechecks agree with the model",
                format!(
                    "{description}\nmodel expects violations of {expected:?}; pre-checks report:\n{report}"
                ),
            );
        }
        if !expected.is_empty() {
            let text = report.to_string();
            for name in &expected {
                if !mentions(&text, name) {
                    fail(
                        self.round,
                        "prechecks name the constraint",
                        format!("{name} missing from:\n{text}"),
                    );
                }
            }
            self.summary.reverted += 1;
            self.log(format!(
                "r{:<5} edit {description} -> refused by pre-checks (as the model predicted)",
                self.round
            ));
            return;
        }

        // DATA LOSS is flagged exactly when the model loses a table or column.
        let loses = loses_data(&self.model.schema, &cand.schema, self.db.dialect().name());
        if p.is_destructive() == loses.is_empty() {
            fail(
                self.round,
                "data loss is flagged exactly when data is lost",
                format!("{description}\nmodel loses {loses:?}; plan:\n{}", p.logical.explain()),
            );
        }

        if self.prng.chance(ratio(self.swarm.crash_percent, 100)) {
            self.crash_round(&p, cand, &description);
            return;
        }

        // On servers, the application keeps writing while the plan runs (SQLite runs a plan in
        // one transaction: there is no point in between).
        let old = self.model.schema.clone();
        // With writer threads, they write instead: during statements, not only between them.
        let running = match (&self.connect, self.threads) {
            (Some(connect), n) if n > 0 => Some(threads::spawn(
                connect,
                n,
                self.seed ^ self.round,
                &old,
                &cand,
                self.next_id,
                self.counter,
            )),
            _ => None,
        };
        let concurrent =
            running.is_none() && self.swarm.concurrent_writes_max > 0 && self.db.dialect().name() != "sqlite";
        let mut writer = concurrent.then(|| concurrent::Writer {
            prng: &mut self.prng,
            old: &old,
            cand: &mut cand,
            counter: &mut self.counter,
            next_id: &mut self.next_id,
            max: self.swarm.concurrent_writes_max,
            writes: 0,
            log: Vec::new(),
            owners: (1, 0),
            touched: Vec::new(),
        });
        let mut rec =
            Recorder::new(&mut *self.db, writer.as_mut().map(|w| w as &mut dyn crate::recorder::Between));
        let result = apply(&mut rec, &p);
        let executed = std::mem::take(&mut rec.executed);
        let write_error = rec.write_error.take();
        drop(rec);
        let (mut writes, mut writes_log) = writer.map(|w| (w.writes, w.log)).unwrap_or_default();
        if let Some(running) = running {
            let done = running.finish(&mut cand, &mut self.next_id, &mut self.counter);
            writes += done.writes;
            writes_log.extend(done.log);
            if !done.errors.is_empty() {
                fail(
                    self.round,
                    "application writes valid under both schemas succeed while a plan runs",
                    format!(
                        "{description}\nwriter threads: {}\n{}",
                        done.errors.join("\n"),
                        p.logical.explain()
                    ),
                );
            }
        }
        if let Some(e) = write_error {
            fail(
                self.round,
                "application writes valid under both schemas succeed while a plan runs",
                format!("{description}\n{e}\n{}", p.logical.explain()),
            );
        }
        let report = result.unwrap_or_else(|e| {
            fail(self.round, "apply", format!("{description}\n{e}\n{}", p.logical.explain()))
        });
        let planned: Vec<String> = p
            .physical
            .steps
            .iter()
            .filter(|s| !matches!(s.kind, StepKind::Data { .. }))
            .map(|s| s.sql.clone())
            .collect();
        if executed != planned {
            fail(
                self.round,
                "the SQL run is the SQL shown",
                format!("planned {planned:#?}\nexecuted {executed:#?}"),
            );
        }
        self.summary.applies += 1;
        self.summary.statements += planned.len() as u64;
        let _ = report;

        self.summary.concurrent_writes += writes;

        self.model = cand;
        self.model.forget_renames();
        self.check_converged(&description);
        let after = if writes == 0 {
            description.clone()
        } else {
            format!(
                "{description}\nwith {writes} application writes while it ran; the last:\n{}",
                writes_log.join("\n")
            )
        };
        self.check_rows(&after);
        let during = if writes > 0 { format!(", {writes} writes during") } else { String::new() };
        self.log(format!("r{:<5} edit {description} -> {} statements{during}", self.round, planned.len()));
        if self.verbose {
            for s in &planned {
                eprintln!("        {s}");
            }
        }
    }

    /// The apply stops after a random commit unit, as if ruin or its connection died. A plan
    /// that is one unit must leave the database as it was; then, whatever state the database is
    /// in, planning again must apply cleanly and reach the round's schema and rows.
    fn crash_round(&mut self, p: &ruin_core::Plan, cand: Model, description: &str) {
        let units =
            crate::recorder::commit_units(&p.physical, self.db.dialect().capabilities().transactional_ddl);
        if units.is_empty() {
            return;
        }
        let k = self.prng.index(units.len());
        let mut rec = Recorder::new(&mut *self.db, None);
        rec.crash_after = Some(k);
        match apply(&mut rec, p) {
            Err(e) if e.to_string().contains(crate::recorder::CRASH) => {}
            other => fail(
                self.round,
                "a crashed apply reports the crash",
                format!(
                    "{description}
crash after unit {k} of {}: {other:?}",
                    units.len()
                ),
            ),
        }
        if units.len() == 1 {
            self.check_converged(&format!(
                "{description}
after a crash before the plan's only unit"
            ));
            self.check_rows("after a crash before the plan's only unit");
        }
        let check = "planning again after a crash applies cleanly";
        let current = current_state(self.db).unwrap_or_else(|e| fail(self.round, check, e.to_string()));
        let again =
            plan(&current, &cand.schema, self.db.dialect(), &PlanOptions::default()).unwrap_or_else(|e| {
                fail(
                    self.round,
                    check,
                    format!(
                        "{description}
crashed after unit {k} of {}
plan: {e}",
                        units.len()
                    ),
                )
            });
        if let Err(e) = apply(self.db, &again) {
            fail(
                self.round,
                check,
                format!(
                    "{description}
crashed after unit {k} of {}
{e}
{}",
                    units.len(),
                    again.logical.explain()
                ),
            );
        }
        self.summary.applies += 1;
        self.summary.crashes += 1;
        self.model = cand;
        self.model.forget_renames();
        let after = format!(
            "{description}
recovered after a crash after unit {k} of {}",
            units.len()
        );
        self.check_converged(&after);
        self.check_rows(&after);
        self.log(format!(
            "r{:<5} edit {description} -> crashed after unit {k} of {}, recovered in {} statements",
            self.round,
            units.len(),
            again.physical.steps.len()
        ));
    }

    /// Edit weights adjusted to the model: drops are impossible with no tables, adds are
    /// likelier below the target size.
    fn edit_weights_now(&self, cand: &Model) -> Vec<u64> {
        let tables = cand.schema.tables.len();
        let mut w = self.swarm.edit_weights.clone();
        if tables == 0 {
            for (i, k) in EditKind::ALL.iter().enumerate() {
                if *k != EditKind::AddTable {
                    w[i] = 0;
                }
            }
            w[0] = w[0].max(1);
        } else if tables < self.swarm.tables_target {
            w[0] = w[0].saturating_mul(3);
        } else if tables > self.swarm.tables_target {
            w[1] = w[1].saturating_mul(3).max(1);
        }
        w
    }

    /// Applies one edit of `kind` to `cand`, or `None` if nothing in the model fits it.
    fn try_edit(&mut self, kind: EditKind, cand: &mut Model) -> Option<Effect> {
        match kind {
            EditKind::AddTable => {
                let name = self.fresh("t");
                let mut t = Table::new(name.clone());
                let mut id = Column::new("id", LogicalType::Int { bits: 64 });
                id.nullable = false;
                t.columns.insert("id".into(), id);
                t.primary_key = Some(ruin_core::PrimaryKey { columns: vec!["id".into()] });
                for _ in 0..self.prng.range_inclusive(1, 3) {
                    let col = self.gen_column(false);
                    t.columns.insert(col.name.clone(), col);
                }
                cand.schema.tables.insert(name.clone(), t);
                cand.rows.insert(name.clone(), BTreeMap::new());
                Some(Effect { description: format!("add table {name}"), ..Default::default() })
            }
            EditKind::DropTable => {
                let name = self.pick_table(cand)?;
                cand.schema.tables.remove(&name);
                cand.rows.remove(&name);
                for t in cand.schema.tables.values_mut() {
                    t.foreign_keys.retain(|fk| fk.ref_table != name);
                }
                Some(Effect { description: format!("drop table {name}"), ..Default::default() })
            }
            EditKind::RenameTable => {
                let old = self.pick_table(cand)?;
                let new = self.fresh("t");
                let mut t = cand.schema.tables.remove(&old).expect("picked");
                t.name = new.clone();
                t.renamed_from.push(old.clone());
                cand.schema.tables.insert(new.clone(), t);
                for t in cand.schema.tables.values_mut() {
                    for fk in &mut t.foreign_keys {
                        if fk.ref_table == old {
                            fk.ref_table = new.clone();
                        }
                    }
                }
                let rows = cand.rows.remove(&old).unwrap_or_default();
                cand.rows.insert(new.clone(), rows);
                for v in cand.views.values_mut() {
                    if v.source == old {
                        v.source = new.clone();
                    }
                    for (table, _) in v.moved.values_mut() {
                        if *table == old {
                            *table = new.clone();
                        }
                    }
                }
                Some(Effect { description: format!("rename table {old} -> {new}"), ..Default::default() })
            }
            EditKind::AddColumn => {
                let table = self.pick_table(cand)?;
                let col = self.gen_column(true);
                let value = col.default.as_deref().map(literal_value);
                for row in cand.rows.get_mut(&table).into_iter().flat_map(|r| r.values_mut()) {
                    row.insert(col.name.clone(), value.clone());
                }
                let d = format!("add column {table}.{} {}", col.name, describe_column(&col));
                cand.schema.tables.get_mut(&table).expect("picked").columns.insert(col.name.clone(), col);
                Some(Effect { description: d, ..Default::default() })
            }
            EditKind::DropColumn => {
                let (table, col) = self.pick_column_with(cand, true, true, |_, _| true)?;
                // Generated columns reading it go with it.
                let mut gone = generated_reading(&cand.schema.tables[&table], &col);
                gone.push(col.clone());
                let t = cand.schema.tables.get_mut(&table).expect("picked");
                for col in &gone {
                    t.columns.shift_remove(col);
                    t.indexes.retain(|_, i| !i.referenced_columns().contains(col));
                    t.checks.retain(|_, c| !ruin_core::views::referenced_columns(&c.expr).contains(col));
                    t.foreign_keys.retain(|fk| !fk.columns.contains(col));
                    t.uniques.retain(|_, u| !u.columns.contains(col));
                    if let Some(pk) = &mut t.primary_key {
                        pk.columns.retain(|c| c != col);
                    }
                    for row in cand.rows.get_mut(&table).into_iter().flat_map(|r| r.values_mut()) {
                        row.remove(col);
                    }
                }
                Some(Effect {
                    description: format!("drop column {table}.{}", gone.join(", ")),
                    ..Default::default()
                })
            }
            EditKind::RenameColumn => {
                let (table, old) = self.pick_column_with(cand, true, true, |_, _| true)?;
                let new = self.fresh("c");
                let t = cand.schema.tables.get_mut(&table).expect("picked");
                let mut columns = std::mem::take(&mut t.columns);
                t.columns = columns
                    .drain(..)
                    .map(|(name, mut c)| {
                        if name == old {
                            c.name = new.clone();
                            c.renamed_from.push(old.clone());
                            (new.clone(), c)
                        } else {
                            (name, c)
                        }
                    })
                    .collect();
                for index in t.indexes.values_mut() {
                    *index = index.rename_column(&old, &new).unwrap_or_else(|| {
                        index.map_columns(|c| if c == old { new.clone() } else { c.to_string() })
                    });
                }
                for check in t.checks.values_mut() {
                    if let Some(e) = ruin_core::views::rename_column_in_expr(&check.expr, &old, &new) {
                        check.expr = e;
                    }
                }
                for g in t.columns.values_mut().filter_map(|c| c.generated.as_mut()) {
                    if let Some(e) = ruin_core::views::rename_column_in_expr(&g.expr, &old, &new) {
                        g.expr = e;
                    }
                }
                let named = t
                    .foreign_keys
                    .iter_mut()
                    .flat_map(|fk| fk.columns.iter_mut())
                    .chain(t.uniques.values_mut().flat_map(|u| u.columns.iter_mut()))
                    .chain(t.primary_key.iter_mut().flat_map(|pk| pk.columns.iter_mut()));
                for c in named {
                    if *c == old {
                        *c = new.clone();
                    }
                }
                for row in cand.rows.get_mut(&table).into_iter().flat_map(|r| r.values_mut()) {
                    if let Some(v) = row.remove(&old) {
                        row.insert(new.clone(), v);
                    }
                }
                cand.rename_column_in_views(&table, &old, &new);
                Some(Effect {
                    description: format!("rename column {table}.{old} -> {new}"),
                    ..Default::default()
                })
            }
            EditKind::WidenColumn => {
                // Not a column narrowed this round: the model truncated its values, but the plan
                // only sees the net change, which may not narrow at all.
                let model = self.model.schema.clone();
                let narrowed =
                    |t: &Table, c: &Column| live_column(&model, t, c).is_some_and(|m| m.ty != c.ty);
                // A column a generated column reads too: the generated column is replaced around
                // the change.
                let (table, col) = self.pick_column_with(cand, false, true, |t, c| {
                    matches!(c.ty, LogicalType::Int { bits: 32 } | LogicalType::Varchar { len: Some(_) })
                        && !narrowed(t, c)
                })?;
                // Not to TEXT where an index uses the column and the engine can't index TEXT whole.
                let t = &cand.schema.tables[&table];
                let indexed = self.support.prefix
                    && (t.indexes.values().any(|i| i.referenced_columns().contains(&col))
                        || t.uniques.values().any(|u| u.columns.contains(&col))
                        || pk_columns(t).contains(&col));
                let c = cand
                    .schema
                    .tables
                    .get_mut(&table)
                    .expect("picked")
                    .columns
                    .get_mut(&col)
                    .expect("picked");
                let from = c.ty.clone();
                c.ty = match c.ty {
                    LogicalType::Int { .. } => LogicalType::Int { bits: 64 },
                    // Indexed on MySQL: at most 300 characters, so two keys stay under InnoDB's
                    // 3072-byte limit (ruin refuses longer keys when planning).
                    LogicalType::Varchar { len: Some(n) } if indexed => LogicalType::Varchar {
                        len: Some((n + self.prng.range_inclusive(1, 64) as u32).min(n.max(300))),
                    },
                    LogicalType::Varchar { len: Some(n) } if self.prng.boolean() => {
                        LogicalType::Varchar { len: Some(n + self.prng.range_inclusive(1, 64) as u32) }
                    }
                    _ => LogicalType::Text,
                };
                Some(Effect {
                    description: format!("widen {table}.{col} {from} -> {}", c.ty),
                    ..Default::default()
                })
            }
            EditKind::SetNotNull => {
                let in_fk_or_unique = |t: &Table, c: &Column| {
                    t.foreign_keys.iter().any(|fk| fk.columns.contains(&c.name))
                        || t.indexes.values().any(|i| i.unique && i.referenced_columns().contains(&c.name))
                        || t.uniques.values().any(|u| u.columns.contains(&c.name))
                };
                // Only columns already in the database: their NULLs are filled before planning.
                let live: BTreeSet<(String, String)> = self
                    .model
                    .schema
                    .tables
                    .values()
                    .flat_map(|t| {
                        t.columns
                            .values()
                            .filter(|c| !in_fk_or_unique(t, c))
                            .map(|c| (t.name.clone(), c.name.clone()))
                    })
                    .collect();
                // Not a column whose type this round changes: the fill suits the type it has now.
                let model = self.model.schema.clone();
                let same_type = |t: &Table, c: &Column| model.tables[&t.name].columns[&c.name].ty == c.ty;
                let (table, col) = self.pick_column(cand, |t, c| {
                    c.nullable
                        && !in_fk_or_unique(t, c)
                        && !matches!(c.ty, LogicalType::Enum { .. })
                        && live.contains(&(t.name.clone(), c.name.clone()))
                        && same_type(t, c)
                })?;
                let c = cand
                    .schema
                    .tables
                    .get_mut(&table)
                    .expect("picked")
                    .columns
                    .get_mut(&col)
                    .expect("picked");
                c.nullable = false;
                // The fill runs now, so it suits the column's type in the database.
                let live_ty = self.model.schema.tables[&table].columns[&col].ty.clone();
                let (fill_sql, fill): (String, Box<dyn Fn(i64) -> String>) =
                    if matches!(live_ty, LogicalType::Int { .. }) {
                        ("0".into(), Box::new(|_| "0".to_string()))
                    } else if matches!(live_ty, LogicalType::Varchar { len: Some(m) } if m < 12) {
                        ("'f'".into(), Box::new(|_| "f".to_string()))
                    } else {
                        (concat_id(self.db.dialect().name()), Box::new(|id| format!("f{id}")))
                    };
                // The table and column are live under these names (see above), so the fill runs
                // against the database as it is now.
                let mut fills = Vec::new();
                let mut filled = Vec::new();
                for (id, row) in cand.rows.get_mut(&table).into_iter().flat_map(|r| r.iter_mut()) {
                    if row.get(&col).is_none_or(Option::is_none) {
                        row.insert(col.clone(), Some(fill(*id)));
                        filled.push((table.clone(), col.clone(), *id, fill(*id)));
                    }
                }
                if !filled.is_empty() {
                    fills.push(format!("UPDATE {table} SET {col} = {fill_sql} WHERE {col} IS NULL"));
                }
                Some(Effect {
                    description: format!("set not null {table}.{col}"),
                    fills,
                    filled,
                    ..Default::default()
                })
            }
            EditKind::DropNotNull => {
                let (table, col) =
                    self.pick_column(cand, |t, c| !c.nullable && !pk_columns(t).contains(&c.name))?;
                let c = cand
                    .schema
                    .tables
                    .get_mut(&table)
                    .expect("picked")
                    .columns
                    .get_mut(&col)
                    .expect("picked");
                c.nullable = true;
                Some(Effect { description: format!("drop not null {table}.{col}"), ..Default::default() })
            }
            // Not on foreign key columns: a default a parent doesn't have would fail on existing
            // rows (ruin's pre-checks don't predict that for a new column yet; see the design doc).
            EditKind::ChangeDefault => {
                let (table, col) = self.pick_column(cand, |t, c| {
                    !t.foreign_keys.iter().any(|fk| fk.columns.contains(&c.name))
                })?;
                let enum_values = match &cand.schema.tables[&table].columns[&col].ty {
                    LogicalType::Enum { name } => Some(cand.schema.enums[name].values.clone()),
                    _ => None,
                };
                let c = cand
                    .schema
                    .tables
                    .get_mut(&table)
                    .expect("picked")
                    .columns
                    .get_mut(&col)
                    .expect("picked");
                let new = if c.nullable && c.default.is_some() && self.prng.boolean() {
                    None
                } else if let Some(values) = &enum_values {
                    Some(format!("'{}'", self.prng.pick(values)))
                } else {
                    Some(default_for(&c.ty, self.prng.int_inclusive(9)))
                };
                c.default = new.clone();
                Some(Effect {
                    description: format!("default {table}.{col} = {}", new.as_deref().unwrap_or("none")),
                    ..Default::default()
                })
            }
            EditKind::AddIndex => self.add_index(cand),
            EditKind::DropIndex => {
                let table = self.pick_table_where(cand, |t| !t.indexes.is_empty())?;
                let t = cand.schema.tables.get_mut(&table).expect("picked");
                let names: Vec<String> = t.indexes.keys().cloned().collect();
                let name = self.prng.pick(&names).clone();
                t.indexes.remove(&name);
                Some(Effect { description: format!("drop index {table}.{name}"), ..Default::default() })
            }
            EditKind::AddCheck => {
                // MySQL refuses checks on columns a foreign key's action writes (ruin says so when
                // planning); the simulator's keys are all ON DELETE SET NULL.
                let mysql = self.db.dialect().name() == "mysql";
                let (table, col) = self.pick_column(cand, |t, c| {
                    matches!(c.ty, LogicalType::Int { .. })
                        && !(mysql && t.foreign_keys.iter().any(|fk| fk.columns.contains(&c.name)))
                })?;
                let name = self.fresh("ck");
                let (expr, bound) = if self.prng.boolean() {
                    (format!("{col} >= 0"), None)
                } else {
                    let k = self.prng.range_inclusive(1, 1000) as i64;
                    (format!("{col} < {k}"), Some(k))
                };
                let violated = bound.is_some_and(|k| {
                    cand.rows[&table].values().any(|r| {
                        r.get(&col)
                            .cloned()
                            .flatten()
                            .and_then(|v| v.parse::<i64>().ok())
                            .is_some_and(|v| v >= k)
                    })
                });
                let t = cand.schema.tables.get_mut(&table).expect("picked");
                t.checks.insert(name.clone(), Check { name: name.clone(), expr: expr.clone() });
                Some(Effect {
                    description: format!("add check {table}.{name} ({expr})"),
                    violates: violated.then(|| name.clone()),
                    ..Default::default()
                })
            }
            EditKind::DropCheck => {
                let table = self.pick_table_where(cand, |t| !t.checks.is_empty())?;
                let t = cand.schema.tables.get_mut(&table).expect("picked");
                let names: Vec<String> = t.checks.keys().cloned().collect();
                let name = self.prng.pick(&names).clone();
                t.checks.remove(&name);
                Some(Effect { description: format!("drop check {table}.{name}"), ..Default::default() })
            }
            EditKind::AddForeignKey => {
                // A new nullable column referencing a parent's id: existing rows hold NULL.
                let child = self.pick_table(cand)?;
                let parent = self.pick_table_where(cand, |t| pk_columns(t) == ["id"])?;
                let on_delete = self.pick_action();
                let col_name = self.fresh("c");
                let fk_name = self.fresh("fk");
                let t = cand.schema.tables.get_mut(&child).expect("picked");
                t.columns
                    .insert(col_name.clone(), Column::new(col_name.clone(), LogicalType::Int { bits: 64 }));
                t.foreign_keys.push(ForeignKey {
                    name: Some(fk_name.clone()),
                    columns: vec![col_name.clone()],
                    ref_table: parent.clone(),
                    ref_columns: vec!["id".into()],
                    on_delete,
                    on_update: ReferentialAction::NoAction,
                });
                for row in cand.rows.get_mut(&child).into_iter().flat_map(|r| r.values_mut()) {
                    row.insert(col_name.clone(), None);
                }
                Some(Effect {
                    description: format!(
                        "add {child}.{col_name} with foreign key {fk_name} -> {parent}(id) on delete {}",
                        on_delete.as_sql()
                    ),
                    ..Default::default()
                })
            }
            EditKind::AddUnique => {
                // On text columns the workload keeps distinct (long enough not to repeat), and
                // where keys need a prefix (MySQL), not TEXT: a constraint has no prefix.
                let s = self.support;
                let live = self.live_columns();
                let (table, col) = self.pick_column(cand, |t, c| {
                    unique_ok(&c.ty, s.prefix)
                        && live.contains(&(t.name.clone(), c.name.clone()))
                        && !t.uniques.values().any(|u| u.columns == [c.name.clone()])
                })?;
                let name = self.fresh("uq");
                let mut columns = vec![col.clone()];
                // Sometimes with a second column: still unique, since the first is.
                if let Some(other) = cand.schema.tables[&table]
                    .columns
                    .values()
                    .find(|c| c.name != col && matches!(c.ty, LogicalType::Int { .. }))
                    .filter(|_| self.prng.chance(ratio(1, 3)))
                {
                    columns.push(other.name.clone());
                }
                let violated =
                    has_duplicates(&cand.rows[&table], &Index::on_columns(&name, columns.clone(), true));
                let d = format!("add unique {table}.{name} ({})", columns.join(", "));
                let t = cand.schema.tables.get_mut(&table).expect("picked");
                t.uniques.insert(name.clone(), ruin_core::Unique { name: name.clone(), columns });
                Some(Effect { description: d, violates: violated.then_some(name), ..Default::default() })
            }
            EditKind::DropUnique => {
                let table = self.pick_table_where(cand, |t| !t.uniques.is_empty())?;
                let t = cand.schema.tables.get_mut(&table).expect("picked");
                let names: Vec<String> = t.uniques.keys().cloned().collect();
                let name = self.prng.pick(&names).clone();
                t.uniques.remove(&name);
                Some(Effect { description: format!("drop unique {table}.{name}"), ..Default::default() })
            }
            EditKind::ChangePrimaryKey => {
                // Between (id) and (id, c): never violated, since id is unique. Only on tables no
                // foreign key references (they reference id, which must stay a key).
                let referenced: BTreeSet<String> = cand
                    .schema
                    .tables
                    .values()
                    .flat_map(|t| t.foreign_keys.iter().map(|fk| fk.ref_table.clone()))
                    .collect();
                let s = self.support;
                let table = self.pick_table_where(cand, |t| {
                    !referenced.contains(&t.name)
                        && (pk_columns(t).len() > 1 || t.columns.values().any(|c| pk_ok(t, c, s.prefix)))
                })?;
                let t = cand.schema.tables.get_mut(&table).expect("picked");
                let to = if pk_columns(t).len() > 1 {
                    vec!["id".to_string()]
                } else {
                    let options: Vec<String> = t
                        .columns
                        .values()
                        .filter(|c| pk_ok(t, c, s.prefix))
                        .map(|c| c.name.clone())
                        .collect();
                    vec!["id".to_string(), self.prng.pick(&options).clone()]
                };
                let d = format!("primary key {table} ({}) -> ({})", pk_columns(t).join(", "), to.join(", "));
                t.primary_key = Some(ruin_core::PrimaryKey { columns: to });
                Some(Effect { description: d, ..Default::default() })
            }
            EditKind::NarrowColumn => {
                let s = self.support;
                let live = self.live_columns();
                let (table, col) = self.pick_column(cand, |t, c| {
                    narrow_ok(t, c, s.prefix) && live.contains(&(t.name.clone(), c.name.clone()))
                })?;
                let dialect = self.db.dialect().name();
                let c = &cand.schema.tables[&table].columns[&col];
                let from = c.ty.clone();
                let to = match from {
                    LogicalType::Int { .. } => LogicalType::Int { bits: 32 },
                    _ => LogicalType::Varchar { len: Some(self.prng.range_inclusive(2, 8) as u32) },
                };
                let rows = cand.rows.get_mut(&table).expect("table has rows");
                let mut violated = false;
                match &to {
                    // SQLite stores any integer whatever the declared type.
                    LogicalType::Int { .. } => {
                        violated = dialect != "sqlite"
                            && rows.values().any(|r| {
                                r.get(&col).cloned().flatten().is_some_and(|v| {
                                    v.parse::<i64>().map_or(true, |v| i32::try_from(v).is_err())
                                })
                            });
                    }
                    // Postgres casts (truncating), MySQL refuses longer values (strict mode),
                    // SQLite keeps them (it doesn't enforce lengths).
                    LogicalType::Varchar { len: Some(m) } => {
                        let m = *m as usize;
                        for r in rows.values_mut() {
                            if let Some(Some(v)) = r.get_mut(&col)
                                && v.chars().count() > m
                            {
                                match dialect {
                                    "postgres" => *v = v.chars().take(m).collect(),
                                    "mysql" => violated = true,
                                    _ => {}
                                }
                            }
                        }
                    }
                    _ => unreachable!(),
                }
                let c = cand
                    .schema
                    .tables
                    .get_mut(&table)
                    .expect("picked")
                    .columns
                    .get_mut(&col)
                    .expect("picked");
                c.ty = to.clone();
                Some(Effect {
                    description: format!("narrow {table}.{col} {from} -> {to}"),
                    violates_column: violated.then(|| (table.clone(), col.clone())),
                    ..Default::default()
                })
            }
            EditKind::ConvertColumn => {
                // Once per round: the type it converts from is the database's.
                let model = self.model.schema.clone();
                let (table, col) = self.pick_column(cand, |t, c| {
                    convert_ok(t, c)
                        && model
                            .tables
                            .get(&t.name)
                            .and_then(|m| m.columns.get(&c.name))
                            .is_some_and(|m| m.ty == c.ty)
                })?;
                let c = &cand.schema.tables[&table].columns[&col];
                let from = c.ty.clone();
                let to = if matches!(from, LogicalType::Int { .. }) {
                    LogicalType::Text
                } else {
                    LogicalType::Int { bits: 64 }
                };
                let rows = cand.rows.get_mut(&table).expect("table has rows");
                let mut violated = false;
                if matches!(to, LogicalType::Int { .. }) {
                    // Values that convert read back as numbers ('007' -> 7); the others must be
                    // refused (SQLite would keep them as text: ruin's pre-check refuses them).
                    for r in rows.values_mut() {
                        if let Some(Some(v)) = r.get_mut(&col) {
                            match v.parse::<i64>() {
                                Ok(n) => *v = n.to_string(),
                                Err(_) => violated = true,
                            }
                        }
                    }
                }
                let n = self.prng.int_inclusive(9);
                let c = cand
                    .schema
                    .tables
                    .get_mut(&table)
                    .expect("picked")
                    .columns
                    .get_mut(&col)
                    .expect("picked");
                c.ty = to.clone();
                // A default of the old type wouldn't be one of the new.
                if c.default.is_some() {
                    c.default = Some(default_for(&to, n));
                }
                Some(Effect {
                    description: format!("convert {table}.{col} {from} -> {to}"),
                    violates_column: violated.then(|| (table.clone(), col.clone())),
                    ..Default::default()
                })
            }
            EditKind::ChangeForeignKeyAction => {
                let table = self.pick_table_where(cand, |t| !t.foreign_keys.is_empty())?;
                let action = self.pick_action();
                let t = cand.schema.tables.get_mut(&table).expect("picked");
                let i = self.prng.index(t.foreign_keys.len());
                let pk = pk_columns(t);
                let not_null =
                    |c: &String| pk.contains(c) || t.columns.get(c).is_some_and(|col| !col.nullable);
                // SET NULL can't clear a NOT NULL column (a split's child is keyed by its parent's id).
                if action == ReferentialAction::SetNull && t.foreign_keys[i].columns.iter().any(not_null) {
                    return None;
                }
                let fk = &mut t.foreign_keys[i];
                if fk.on_delete == action {
                    return None;
                }
                let d = format!(
                    "foreign key {table}.{} on delete {} -> {}",
                    fk.name.clone().unwrap_or_default(),
                    fk.on_delete.as_sql(),
                    action.as_sql()
                );
                fk.on_delete = action;
                Some(Effect { description: d, ..Default::default() })
            }
            EditKind::AddView => {
                let mut sources: Vec<String> = cand.schema.tables.keys().cloned().collect();
                sources.extend(cand.views.keys().cloned());
                let source = self.prng.pick(&sources).clone();
                let name = self.fresh("v");
                let spec = self.gen_view(cand, source);
                let d = format!("add view {name} ({})", spec.sql());
                cand.views.insert(name, spec);
                Some(Effect { description: d, ..Default::default() })
            }
            EditKind::DropView => {
                let names: Vec<String> = cand.views.keys().cloned().collect();
                let name = self.prng.pick_opt(&names)?.clone();
                cand.views.remove(&name);
                Some(Effect { description: format!("drop view {name}"), ..Default::default() })
            }
            EditKind::ChangeView => {
                let names: Vec<String> = cand.views.keys().cloned().collect();
                let name = self.prng.pick_opt(&names)?.clone();
                let spec = self.gen_view(cand, cand.views[&name].source.clone());
                if spec == cand.views[&name] {
                    return None;
                }
                let d = format!("change view {name} ({})", spec.sql());
                cand.views.insert(name, spec);
                Some(Effect { description: d, ..Default::default() })
            }
            EditKind::AddGeneratedColumn => {
                // `<int column> + <n>`, as bigint: stored, or virtual where the engine has them.
                // Not over a foreign key column: MySQL refuses most referential actions on the
                // columns a stored generated column reads (ruin refuses them when planning).
                let ints = |t: &Table| -> Vec<String> {
                    t.columns
                        .values()
                        .filter(|c| matches!(c.ty, LogicalType::Int { .. }) && !c.is_generated())
                        .filter(|c| !t.foreign_keys.iter().any(|fk| fk.columns.contains(&c.name)))
                        .map(|c| c.name.clone())
                        .collect()
                };
                let table = self.pick_table_where(cand, |t| !ints(t).is_empty())?;
                let source = self.prng.pick(&ints(&cand.schema.tables[&table])).clone();
                let dialect = self.db.dialect();
                let has_virtual =
                    dialect.name() != "postgres" || dialect.version() >= ruin_core::Version::new(18, 0, 0);
                let stored = !has_virtual || self.prng.boolean();
                let name = self.fresh("g");
                let expr = format!("{source} + {}", self.prng.int_inclusive(100));
                let col = Column {
                    generated: Some(ruin_core::Generated { expr, stored }),
                    ..Column::new(name.clone(), LogicalType::Int { bits: 64 })
                };
                let d = format!("add column {table}.{name} {}", describe_column(&col));
                cand.schema.tables.get_mut(&table).expect("picked").columns.insert(name, col);
                Some(Effect { description: d, ..Default::default() })
            }
            EditKind::AddEnumColumn => {
                let table = self.pick_table(cand)?;
                // A new enum, or now and then one another column already uses.
                let existing: Vec<String> = cand.schema.enums.keys().cloned().collect();
                let name = match self.prng.pick_opt(&existing) {
                    Some(e) if self.prng.chance(ratio(1, 3)) => e.clone(),
                    _ => {
                        let name = self.fresh("e");
                        let values = (0..self.prng.range_inclusive(1, 4)).map(|_| self.fresh("x")).collect();
                        cand.schema.enums.insert(name.clone(), ruin_core::Enum::new(name.clone(), values));
                        name
                    }
                };
                let values = cand.schema.enums[&name].values.clone();
                let mut col = Column::new(self.fresh("c"), LogicalType::Enum { name: name.clone() });
                if self.prng.chance(ratio(1, 2)) {
                    col.default = Some(format!("'{}'", self.prng.pick(&values)));
                    col.nullable = !self.prng.chance(ratio(1, 2));
                }
                let d = format!("add column {table}.{} {}", col.name, describe_column(&col));
                // Existing rows take the default (filled in at the end of the round).
                cand.schema.tables.get_mut(&table).expect("picked").columns.insert(col.name.clone(), col);
                Some(Effect { description: d, ..Default::default() })
            }
            EditKind::AddEnumValue => {
                let names: Vec<String> = cand.schema.enums.keys().cloned().collect();
                let name = self.prng.pick_opt(&names)?.clone();
                let value = self.fresh("x");
                let e = cand.schema.enums.get_mut(&name).expect("picked");
                let at = self.prng.index(e.values.len() + 1);
                e.values.insert(at, value.clone());
                Some(Effect {
                    description: format!("enum {name} add value {value} at {at}"),
                    ..Default::default()
                })
            }
            EditKind::RemoveEnumValue => {
                // Not a column's default (the schema would be invalid), nor a value a rename this
                // round moves rows to, and never the last value.
                let mut options = Vec::new();
                for e in cand.schema.enums.values().filter(|e| e.values.len() > 1) {
                    let columns = cand.enum_columns(&e.name);
                    for v in &e.values {
                        let lit = format!("'{v}'");
                        let default = columns.iter().any(|(t, c)| {
                            cand.schema.tables[t].columns[c].default.as_deref() == Some(lit.as_str())
                        });
                        let target = e.renamed_values.iter().any(|r| r.to == *v);
                        if !default && !target {
                            options.push((e.name.clone(), v.clone()));
                        }
                    }
                }
                let (name, value) = self.prng.pick_opt(&options)?.clone();
                // Rows still holding it: the pre-checks must name a column holding it. Such an
                // edit is the round's last, so the column keeps its name.
                let holding = cand.enum_columns(&name).into_iter().find(|(t, c)| {
                    cand.rows
                        .get(t)
                        .is_some_and(|rows| rows.values().any(|r| r.get(c) == Some(&Some(value.clone()))))
                });
                cand.schema.enums.get_mut(&name).expect("picked").values.retain(|v| *v != value);
                Some(Effect {
                    description: format!("enum {name} remove value {value}"),
                    violates_column: holding,
                    ..Default::default()
                })
            }
            EditKind::RenameEnumValue => {
                // A one-shot `renamed_values` of a value the database has, once per enum a round.
                let mut options = Vec::new();
                for e in cand.schema.enums.values().filter(|e| e.renamed_values.is_empty()) {
                    let Some(live) = self.model.schema.enums.get(&e.name) else { continue };
                    for v in e.values.iter().filter(|v| live.values.contains(v)) {
                        options.push((e.name.clone(), v.clone()));
                    }
                }
                let (name, from) = self.prng.pick_opt(&options)?.clone();
                let to = self.fresh("x");
                let e = cand.schema.enums.get_mut(&name).expect("picked");
                for v in &mut e.values {
                    if *v == from {
                        *v = to.clone();
                    }
                }
                e.renamed_values.push(ruin_core::ValueRename {
                    from: from.clone(),
                    to: to.clone(),
                    feature: None,
                    batch_size: None,
                });
                // Rows holding it come to hold the new name, and so do defaults.
                let (old_lit, new_lit) = (format!("'{from}'"), format!("'{to}'"));
                for (t, c) in cand.enum_columns(&name) {
                    let col =
                        cand.schema.tables.get_mut(&t).expect("listed").columns.get_mut(&c).expect("listed");
                    if col.default.as_deref() == Some(old_lit.as_str()) {
                        col.default = Some(new_lit.clone());
                    }
                    for row in cand.rows.get_mut(&t).into_iter().flat_map(|r| r.values_mut()) {
                        if row.get(&c) == Some(&Some(from.clone())) {
                            row.insert(c.clone(), Some(to.clone()));
                        }
                    }
                }
                Some(Effect {
                    description: format!("enum {name} rename value {from} -> {to}"),
                    ..Default::default()
                })
            }
            EditKind::DropForeignKey => {
                let table = self.pick_table_where(cand, |t| !t.foreign_keys.is_empty())?;
                let t = cand.schema.tables.get_mut(&table).expect("picked");
                let i = self.prng.index(t.foreign_keys.len());
                let fk = t.foreign_keys.remove(i);
                Some(Effect {
                    description: format!("drop foreign key {table}.{}", fk.name.unwrap_or_default()),
                    ..Default::default()
                })
            }
        }
    }

    fn add_index(&mut self, cand: &mut Model) -> Option<Effect> {
        let table = self.pick_table_where(cand, |t| t.columns.len() > 1)?;
        let t = &cand.schema.tables[&table];
        let cols: Vec<&Column> = t.columns.values().filter(|c| c.name != "id").collect();
        let texts: Vec<&Column> = cols.iter().copied().filter(|c| is_text(&c.ty)).collect();
        let name = self.fresh("i");
        let s = self.support;
        // Unique indexes only on text columns, whose values the workload keeps distinct.
        let live = self.live_columns();
        let distinct: Vec<&Column> = texts
            .iter()
            .copied()
            .filter(|c| distinct_text(&c.ty) && live.contains(&(table.clone(), c.name.clone())))
            .collect();
        let unique = !distinct.is_empty() && self.prng.chance(ratio(1, 3));
        let mut index = if unique {
            let c = self.prng.pick(&distinct).name.clone();
            Index::on_columns(name.clone(), vec![c], true)
        } else {
            let n = self.prng.range_inclusive(1, cols.len().min(2) as u64) as usize;
            let mut picked: Vec<String> = cols.iter().map(|c| c.name.clone()).collect();
            self.prng.shuffle(&mut picked);
            picked.truncate(n);
            Index::on_columns(name.clone(), picked, false)
        };
        // Rich forms, where the engine has them.
        // Where the engine needs a prefix to index TEXT (MySQL), an expression over TEXT can't be
        // indexed at all: expressions go on varchar columns only.
        let long = |c: &str| matches!(t.columns[c].ty, LogicalType::Varchar { len: Some(n) } if n > 300);
        let expr_ok =
            |c: &str| !s.prefix || (matches!(t.columns[c].ty, LogicalType::Varchar { .. }) && !long(c));
        if s.expressions && self.prng.chance(ratio(1, 3)) {
            let target = if unique {
                index.keys[0].column().map(str::to_string)
            } else {
                texts.iter().map(|c| c.name.clone()).find(|c| expr_ok(c))
            }
            .filter(|c| expr_ok(c));
            if let Some(c) = target {
                index.keys[0] = IndexKey::on_expr(format!("lower({c})"));
            }
        }
        if s.desc && self.prng.chance(ratio(1, 4)) {
            let i = self.prng.index(index.keys.len());
            index.keys[i].desc = true;
        }
        if s.predicate && self.prng.chance(ratio(1, 4)) {
            let c = index.referenced_columns()[0].clone();
            index.predicate = Some(format!("{c} IS NOT NULL"));
        }
        if s.prefix {
            for k in &mut index.keys {
                if k.column().is_some_and(|c| t.columns[c].ty == LogicalType::Text || long(c)) {
                    // Longer than any value the simulator writes, so uniqueness is unchanged.
                    k.prefix = Some(32);
                }
            }
        }
        let violated = unique && has_duplicates(&cand.rows[&table], &index);
        let d = format!(
            "add {}index {table}.{name} ({}){}",
            if unique { "unique " } else { "" },
            index.key_text(),
            index.options_text()
        );
        cand.schema.tables.get_mut(&table).expect("picked").indexes.insert(name.clone(), index);
        Some(Effect { description: d, violates: violated.then_some(name), ..Default::default() })
    }

    /// A view over `source`: some of its columns, sometimes only rows where one is set.
    fn gen_view(&mut self, cand: &Model, source: String) -> ViewSpec {
        let mut available = cand.relation_columns(&source).unwrap_or_default();
        self.prng.shuffle(&mut available);
        let filter = (!available.is_empty() && self.prng.chance(ratio(1, 3)))
            .then(|| self.prng.pick(&available).clone());
        let n = self.prng.int_inclusive(available.len().min(3) as u64) as usize;
        available.truncate(n);
        ViewSpec { source, columns: available, read: BTreeMap::new(), filter, moved: BTreeMap::new() }
    }

    /// A user column (never `id`). With `for_existing`, a `NOT NULL` column always has a default,
    /// since existing rows need a value.
    fn gen_column(&mut self, for_existing: bool) -> Column {
        let name = self.fresh("c");
        let ty = match self.prng.index(4) {
            0 => LogicalType::Int { bits: 32 },
            1 => LogicalType::Int { bits: 64 },
            2 => LogicalType::Varchar { len: Some(self.prng.range_inclusive(16, 64) as u32) },
            _ => LogicalType::Text,
        };
        let mut col = Column::new(name, ty);
        let not_null = self.prng.chance(ratio(1, 3));
        if not_null || self.prng.chance(ratio(1, 4)) {
            col.default = Some(default_for(&col.ty, self.prng.int_inclusive(9)));
        }
        if not_null && (col.default.is_some() || !for_existing) {
            col.nullable = false;
            if col.default.is_none() {
                col.default = Some(default_for(&col.ty, 0));
            }
        }
        col
    }

    /// Columns in the database under the same names (not added or renamed this round): their
    /// rows hold what the model says, so constraints on them can be predicted now, before the
    /// round's new columns are filled.
    fn live_columns(&self) -> BTreeSet<(String, String)> {
        self.model
            .schema
            .tables
            .values()
            .flat_map(|t| t.columns.keys().map(|c| (t.name.clone(), c.clone())))
            .collect()
    }

    /// An `ON DELETE` action for a new or changed foreign key.
    fn pick_action(&mut self) -> ReferentialAction {
        match self.prng.index(8) {
            0..=3 => ReferentialAction::SetNull,
            4 | 5 => ReferentialAction::Cascade,
            6 => ReferentialAction::Restrict,
            _ => ReferentialAction::NoAction,
        }
    }

    fn pick_table(&mut self, cand: &Model) -> Option<String> {
        self.pick_table_where(cand, |_| true)
    }

    fn pick_table_where(&mut self, cand: &Model, keep: impl Fn(&Table) -> bool) -> Option<String> {
        let names: Vec<String> =
            cand.schema.tables.values().filter(|t| keep(t)).map(|t| t.name.clone()).collect();
        (!names.is_empty()).then(|| self.prng.pick(&names).clone())
    }

    /// A user column (not `id`) satisfying `keep`, as (table, column). Not a generated column,
    /// nor one a generated column reads: only [`Sim::pick_column_with`] edits those.
    fn pick_column(
        &mut self,
        cand: &Model,
        keep: impl Fn(&Table, &Column) -> bool,
    ) -> Option<(String, String)> {
        self.pick_column_with(cand, false, false, keep)
    }

    /// [`Sim::pick_column`], with generated columns and the columns they read where asked.
    fn pick_column_with(
        &mut self,
        cand: &Model,
        generated: bool,
        sources: bool,
        keep: impl Fn(&Table, &Column) -> bool,
    ) -> Option<(String, String)> {
        let all: Vec<(String, String)> = cand
            .schema
            .tables
            .values()
            .flat_map(|t| {
                t.columns
                    .values()
                    .filter(|c| c.name != "id" && keep(t, c))
                    .filter(|c| generated || !c.is_generated())
                    .filter(|c| sources || generated_reading(t, &c.name).is_empty())
                    .map(|c| (t.name.clone(), c.name.clone()))
            })
            .collect();
        (!all.is_empty()).then(|| self.prng.pick(&all).clone())
    }

    // -----------------------------------------------------------------------------------------
    // Workload rounds: what the application writes between schema changes

    fn workload_round(&mut self) {
        let tables: Vec<String> = self.model.schema.tables.keys().cloned().collect();
        if tables.is_empty() {
            return;
        }
        let mut sql = String::new();
        let mut writes = 0;
        for table in &tables {
            if self.written_apart(table) {
                continue;
            }
            let held = self.model.rows.get(table).map_or(0, |r| r.len());
            let drawn = self.prng.int_inclusive(self.swarm.rows_per_table_max);
            let inserts = drawn.min(ROWS_PER_TABLE_MAX.saturating_sub(held) as u64);
            // A table keyed by its parent's id (a split's child) takes parents' ids.
            let id_parent = self.model.schema.tables[table]
                .foreign_keys
                .iter()
                .find(|fk| fk.columns == ["id"])
                .map(|fk| fk.ref_table.clone());
            for _ in 0..inserts {
                let id = match &id_parent {
                    Some(p) => {
                        let free: Vec<i64> = self
                            .model
                            .rows
                            .get(p)
                            .map(|r| {
                                r.keys()
                                    .copied()
                                    .filter(|i| self.model.rows.get(table).is_none_or(|t| !t.contains_key(i)))
                                    .collect()
                            })
                            .unwrap_or_default();
                        let Some(&id) = self.prng.pick_opt(&free) else { break };
                        id
                    }
                    None => {
                        self.next_id += 1;
                        self.next_id - 1
                    }
                };
                let row = match self.writer_for(table) {
                    Some((_, t, enums)) => self.gen_row_in(&t, &enums, id),
                    None => self.gen_row(table, id),
                };
                let cols: Vec<&String> = row.keys().collect();
                let vals: Vec<String> = row.iter().map(|(c, v)| self.sql_value(table, c, v)).collect();
                let name = self.write_name(table);
                let _ = writeln!(
                    sql,
                    "INSERT INTO {name} ({}) VALUES ({});",
                    cols.iter().map(|c| c.to_string()).collect::<Vec<_>>().join(", "),
                    vals.join(", ")
                );
                let row = self.stored(table, id, row, true);
                self.model.rows.entry(table.clone()).or_default().insert(id, row);
                writes += 1;
            }
            // Updates and deletes of existing rows.
            let ids: Vec<i64> =
                self.model.rows.get(table).map(|r| r.keys().copied().collect()).unwrap_or_default();
            if ids.is_empty() {
                continue;
            }
            for _ in 0..self.prng.int_inclusive(drawn.min(4)) {
                let id = *self.prng.pick(&ids);
                if !self.model.rows[table].contains_key(&id) {
                    continue;
                }
                let fresh = match self.writer_for(table) {
                    Some((_, t, enums)) => self.gen_row_in(&t, &enums, id),
                    None => self.gen_row(table, id),
                };
                let cols: Vec<String> = fresh.keys().filter(|c| *c != "id").cloned().collect();
                if cols.is_empty() {
                    continue;
                }
                let col = self.prng.pick(&cols).clone();
                let v = fresh[&col].clone();
                let name = self.write_name(table);
                let _ = writeln!(
                    sql,
                    "UPDATE {name} SET {col} = {} WHERE id = {id};",
                    self.sql_value(table, &col, &v)
                );
                let mut row = self.model.rows[table][&id].clone();
                let mut written = Row::new();
                written.insert(col.clone(), v.clone());
                row.insert(col, v);
                // Triggers act on what the statement wrote.
                for (c, v) in self.stored(table, id, written, false) {
                    row.insert(c, v);
                }
                self.model.rows.get_mut(table).expect("has rows").insert(id, row);
                writes += 1;
            }
            if self.prng.chance(ratio(1, 3)) {
                let id = *self.prng.pick(&ids);
                if self.model.rows[table].contains_key(&id)
                    && !self.delete_blocked(table, id, &mut BTreeSet::new())
                {
                    let name = self.write_name(table);
                    let _ = writeln!(sql, "DELETE FROM {name} WHERE id = {id};");
                    self.delete_row(table, id);
                    writes += 1;
                }
            }
        }
        writes += self.split_writes(&mut sql);
        if sql.is_empty() {
            return;
        }
        self.db
            .execute_script(&sql)
            .unwrap_or_else(|e| fail(self.round, "application writes", format!("{e}\n{sql}")));
        self.summary.rows_written += writes;
        self.check_rows("after application writes");
        self.log(format!("r{:<5} workload {writes} writes", self.round));
    }

    /// A row valid for the model's constraints: distinct text values, integers within every
    /// check, foreign keys pointing at existing parents or NULL.
    fn gen_row(&mut self, table: &str, id: i64) -> Row {
        let t = self.model.schema.tables[table].clone();
        let enums = self.model.schema.enums.clone();
        self.gen_row_in(&t, &enums, id)
    }

    /// [`Sim::gen_row`] for a table as an application version knows it.
    fn gen_row_in(&mut self, t: &Table, enums: &BTreeMap<String, ruin_core::Enum>, id: i64) -> Row {
        let table = t.name.as_str();
        let mut row = Row::new();
        row.insert("id".into(), Some(id.to_string()));
        // Generated columns are computed (see `fill_generated`), never written.
        for c in t.columns.values().filter(|c| c.name != "id" && !c.is_generated()) {
            let fk = t.foreign_keys.iter().find(|fk| fk.columns.contains(&c.name));
            let bound = t.checks.values().filter_map(|ck| upper_bound(&ck.expr, &c.name)).min();
            let v = if let Some(fk) = fk {
                let parents: Vec<i64> = self
                    .model
                    .rows
                    .get(&fk.ref_table)
                    .map(|r| r.keys().copied().filter(|id| bound.is_none_or(|k| *id < k)).collect())
                    .unwrap_or_default();
                let own = fk.ref_table == table;
                if parents.is_empty() || (own && self.prng.boolean()) || self.prng.chance(ratio(1, 4)) {
                    None
                } else {
                    Some(self.prng.pick(&parents).to_string())
                }
            } else if c.nullable && !pk_columns(t).contains(&c.name) && self.prng.chance(ratio(1, 5)) {
                None
            } else if let LogicalType::Enum { name } = &c.ty {
                Some(self.prng.pick(&enums[name].values).clone())
            } else if matches!(c.ty, LogicalType::Int { .. }) {
                // Now and then a bigint value an int can't hold.
                if c.ty == (LogicalType::Int { bits: 64 })
                    && bound.is_none()
                    && self.prng.chance(ratio(1, 10))
                {
                    Some((3_000_000_000 + self.prng.int_inclusive(1000)).to_string())
                } else {
                    let max = bound.unwrap_or(1000);
                    Some(self.prng.int_inclusive((max - 1) as u64).to_string())
                }
            } else {
                self.counter += 1;
                Some(text_value(&c.ty, self.counter))
            };
            // A NOT NULL foreign key column can't be NULL; the generator never makes one.
            row.insert(c.name.clone(), v);
        }
        row
    }

    fn sql_value(&self, table: &str, col: &str, v: &Option<String>) -> String {
        match v {
            None => "NULL".into(),
            Some(s) => {
                let ty = &self.model.schema.tables[table].columns[col].ty;
                if matches!(ty, LogicalType::Int { .. }) {
                    s.clone()
                } else {
                    format!("'{}'", s.replace('\'', "''"))
                }
            }
        }
    }

    /// Rows referencing (table, id) through each foreign key: (child table, its column, action,
    /// child ids).
    fn referencing(&self, table: &str, id: i64) -> Vec<(String, String, ReferentialAction, Vec<i64>)> {
        let idv = Some(id.to_string());
        let mut out = Vec::new();
        for t in self.model.schema.tables.values() {
            for fk in t.foreign_keys.iter().filter(|fk| fk.ref_table == table) {
                let col = &fk.columns[0];
                let ids: Vec<i64> = self
                    .model
                    .rows
                    .get(&t.name)
                    .map(|rows| {
                        rows.iter().filter(|(_, r)| r.get(col) == Some(&idv)).map(|(i, _)| *i).collect()
                    })
                    .unwrap_or_default();
                if !ids.is_empty() {
                    out.push((t.name.clone(), col.clone(), fk.on_delete, ids));
                }
            }
        }
        out
    }

    /// Whether deleting the row may fail: a `RESTRICT`/`NO ACTION` key references it, or a row
    /// its cascades would delete.
    fn delete_blocked(&self, table: &str, id: i64, seen: &mut BTreeSet<(String, i64)>) -> bool {
        if !seen.insert((table.to_string(), id)) {
            return false;
        }
        self.referencing(table, id).into_iter().any(|(child, _, action, ids)| match action {
            ReferentialAction::Cascade => ids.iter().any(|i| self.delete_blocked(&child, *i, seen)),
            ReferentialAction::SetNull => false,
            // Even a row the same delete removes may block it (RESTRICT checks at once): such
            // deletes are left out rather than modelled.
            _ => true,
        })
    }

    /// Deletes a row and applies each referencing key's `ON DELETE` action.
    fn delete_row(&mut self, table: &str, id: i64) {
        if self.model.rows.get_mut(table).and_then(|r| r.remove(&id)).is_none() {
            return;
        }
        for (child, col, action, ids) in self.referencing(table, id) {
            for i in ids {
                match action {
                    ReferentialAction::Cascade => self.delete_row(&child, i),
                    _ => {
                        if let Some(row) = self.model.rows.get_mut(&child).and_then(|r| r.get_mut(&i)) {
                            row.insert(col.clone(), None);
                        }
                    }
                }
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Saved plans

    /// A saved plan is refused once the database changes under it, and accepted when it hasn't.
    fn stale_plan_round(&mut self) {
        let current =
            current_state(self.db).unwrap_or_else(|e| fail(self.round, "introspect", e.to_string()));
        let p = plan(&current, &self.model.schema, self.db.dialect(), &PlanOptions::default())
            .unwrap_or_else(|e| fail(self.round, "plan", e.to_string()));
        if let Err(e) = p.verify_against(&current_state(self.db).unwrap()) {
            fail(self.round, "an unchanged database accepts its saved plan", e.to_string());
        }
        let drift = self.fresh("drift");
        self.db.execute_script(&format!("CREATE TABLE {drift} (x INTEGER)")).unwrap();
        match p.verify_against(&current_state(self.db).unwrap()) {
            Err(e) if e.to_string().contains("stale") => {}
            other => fail(self.round, "a changed database refuses a saved plan", format!("{other:?}")),
        }
        self.db.execute_script(&format!("DROP TABLE {drift}")).unwrap();
        self.log(format!("r{:<5} saved plan refused after drift ({drift})", self.round));
    }

    // -----------------------------------------------------------------------------------------
    // Checks

    fn check_hcl_round_trip(&mut self, schema: &Schema) {
        let hcl = ruin_hcl::to_hcl(schema);
        let parsed = ruin_hcl::parse_str(&hcl)
            .unwrap_or_else(|e| fail(self.round, "HCL round trip", format!("{e}\n{hcl}")));
        // As the database would hold it: engines without enum types keep a generated check.
        let mut held = schema.clone();
        let dialect = self.db.dialect();
        if !dialect.capabilities().native_enums {
            for t in held.tables.values_mut() {
                let enums: Vec<(String, Vec<String>)> = t
                    .columns
                    .values()
                    .filter_map(|c| match &c.ty {
                        LogicalType::Enum { name } => {
                            Some((c.name.clone(), schema.enums[name].values.clone()))
                        }
                        _ => None,
                    })
                    .collect();
                for (col, values) in enums {
                    let name = ruin_core::planner::enum_check_name(&t.name, &col);
                    let expr = ruin_core::planner::enum_check_expr(dialect, &col, &values);
                    t.checks.insert(name.clone(), Check { name, expr });
                }
            }
        }
        let p = plan(&held, &parsed, self.db.dialect(), &PlanOptions::default())
            .unwrap_or_else(|e| fail(self.round, "HCL round trip", format!("{e}\n{hcl}")));
        if !p.is_empty() {
            fail(self.round, "HCL round trip", format!("{hcl}\n{}", p.logical.explain()));
        }
    }

    fn check_converged(&mut self, description: &str) {
        let current =
            current_state(self.db).unwrap_or_else(|e| fail(self.round, "introspect", e.to_string()));
        let p = plan(&current, &self.model.schema, self.db.dialect(), &PlanOptions::default())
            .unwrap_or_else(|e| fail(self.round, "converges", e.to_string()));
        if !p.is_empty() {
            fail(
                self.round,
                "re-planning after apply shows no changes",
                format!("{description}\n{}\n{}", p.logical.explain(), ruin_hcl::to_hcl(&self.model.schema)),
            );
        }
        // A dump can't express a feature in progress: its sync triggers have no HCL of their own.
        if !self.migrating() {
            self.check_adoption(&current, description);
        }
    }

    /// The live database adopts cleanly, as `ruin init --from-db` and `ruin dump` read it: every
    /// object is one ruin models (nothing ignored), and the dumped HCL parses and plans no changes
    /// against the database it came from.
    fn check_adoption(&mut self, current: &Schema, description: &str) {
        let check = "the live database dumps to HCL that plans no changes";
        let dumped = ruin_core::state::dump_state(self.db)
            .unwrap_or_else(|e| fail(self.round, check, format!("{description}\ndump: {e}")));
        if !dumped.ignore.is_empty() || !dumped.unmanaged.is_empty() {
            fail(
                self.round,
                check,
                format!("{description}\nthe dump ignores objects ruin made: {:?}", dumped.unmanaged),
            );
        }
        let hcl = ruin_hcl::to_hcl(&dumped);
        let parsed = ruin_hcl::parse_str(&hcl)
            .unwrap_or_else(|e| fail(self.round, check, format!("{description}\nparse: {e}\n{hcl}")));
        if let Err(e) = parsed.validate() {
            fail(self.round, check, format!("{description}\nvalidate: {e}\n{hcl}"));
        }
        let p = plan(current, &parsed, self.db.dialect(), &PlanOptions::default())
            .unwrap_or_else(|e| fail(self.round, check, format!("{description}\nplan: {e}\n{hcl}")));
        if !p.is_empty() {
            fail(self.round, check, format!("{description}\n{}\n{hcl}", p.logical.explain()));
        }
    }

    /// Every table's rows equal the model's, value for value.
    fn check_rows(&mut self, after: &str) {
        let tables: Vec<Table> = self.model.schema.tables.values().cloned().collect();
        for t in &tables {
            let table = &t.name;
            let cols: Vec<&String> = t.columns.keys().collect();
            let name = self.write_name(table);
            let sql = format!(
                "SELECT {} FROM {name} ORDER BY id",
                cols.iter().map(|c| c.to_string()).collect::<Vec<_>>().join(", ")
            );
            let got = self.db_rows(&sql);
            let empty = BTreeMap::new();
            let rows = self.model.rows.get(table).unwrap_or(&empty);
            let generated = t.columns.values().any(|c| c.is_generated());
            // Compared in place: this runs after every round, over every row, so it builds
            // nothing unless a row differs.
            let same_row = |r: &Row, g: &Vec<Option<String>>| -> bool {
                let filled;
                let r = if generated {
                    filled = fill_generated(t, r);
                    &filled
                } else {
                    r
                };
                cols.iter().zip(g).all(|(c, v)| r.get(*c).and_then(|x| x.as_ref()) == v.as_ref())
            };
            let equal = got.len() == rows.len()
                && rows.values().zip(&got).all(|(r, g)| g.len() == cols.len() && same_row(r, g));
            if !equal {
                let want: Vec<Vec<Option<String>>> = rows
                    .values()
                    .map(|r| {
                        let r = fill_generated(t, r);
                        cols.iter().map(|c| r.get(*c).cloned().flatten()).collect()
                    })
                    .collect();
                let diff = first_difference(&cols, &want, &got);
                fail(self.round, "rows match the model", format!("{after}: table {table}: {diff}"));
            }
        }
        let views: Vec<String> = self.model.views.keys().cloned().collect();
        for name in &views {
            let v = &self.model.views[name];
            let mut cols = vec!["id".to_string()];
            cols.extend(v.columns.iter().cloned());
            let sql = format!("SELECT {} FROM {name} ORDER BY id", cols.join(", "));
            let want: Vec<Vec<Option<String>>> = self
                .model
                .view_rows(name)
                .values()
                .map(|r| cols.iter().map(|c| r.get(c).cloned().flatten()).collect())
                .collect();
            let got = self.db_rows(&sql);
            if got != want {
                let refs: Vec<&String> = cols.iter().collect();
                let diff = first_difference(&refs, &want, &got);
                fail(
                    self.round,
                    "views show the model's rows",
                    format!("{after}: view {name} ({}): {diff}", self.model.views[name].sql()),
                );
            }
        }
    }

    fn db_rows(&mut self, sql: &str) -> Vec<Vec<Option<String>>> {
        let round = self.round;
        self.db.query_rows(sql).unwrap_or_else(|e| fail(round, "read rows", format!("{sql}: {e}")))
    }
}

/// The generated columns of `t` whose expression reads `column`.
fn generated_reading(t: &Table, column: &str) -> Vec<String> {
    t.columns
        .values()
        .filter(|c| {
            c.generated
                .as_ref()
                .is_some_and(|g| ruin_core::views::referenced_columns(&g.expr).iter().any(|r| r == column))
        })
        .map(|c| c.name.clone())
        .collect()
}

/// `row` with each generated column of `t` computed, as the database computes it. The simulator
/// only makes `<column> + <n>` (see `EditKind::AddGeneratedColumn`); a rename rewrites the
/// expression in the same shape.
fn fill_generated(t: &Table, row: &Row) -> Row {
    let mut out = row.clone();
    for c in t.columns.values() {
        let Some(g) = &c.generated else { continue };
        let (source, n) =
            g.expr.split_once(" + ").expect("the simulator's generated columns are `<column> + <n>`");
        let n: i128 = n.trim().parse().expect("a number");
        let value = row
            .get(source.trim().trim_matches('"'))
            .cloned()
            .flatten()
            .map(|v| (v.parse::<i128>().expect("an integer source") + n).to_string());
        out.insert(c.name.clone(), value);
    }
    out
}

/// Columns new to a table that already exists: existing rows hold the column's final default
/// (or NULL), as the engine fills them, whatever edits in the round came before.
fn fill_new_columns(old: &Schema, cand: &mut Model) {
    for t in cand.schema.tables.values() {
        let Some(o) = old.tables.values().find(|o| o.name == t.name || t.renamed_from.contains(&o.name))
        else {
            continue;
        };
        for c in t.columns.values() {
            let existed = o.columns.values().any(|oc| oc.name == c.name || c.renamed_from.contains(&oc.name));
            if existed || c.is_generated() {
                continue;
            }
            let value = c.default.as_deref().map(literal_value);
            for row in cand.rows.get_mut(&t.name).into_iter().flat_map(|r| r.values_mut()) {
                row.insert(c.name.clone(), value.clone());
            }
        }
    }
}

/// The column of `live` that `c` (of `t`, in a candidate schema) is, following renames.
fn live_column<'s>(live: &'s Schema, t: &Table, c: &Column) -> Option<&'s Column> {
    let lt = live.tables.values().find(|o| o.name == t.name || t.renamed_from.contains(&o.name))?;
    lt.columns.values().find(|o| o.name == c.name || c.renamed_from.contains(&o.name))
}

/// Tables and columns of `old` that `new` no longer has (following renames), as names.
/// Narrowing a column to a shorter varchar is data loss too on Postgres (values are truncated);
/// MySQL refuses longer values instead (a pre-check), and SQLite doesn't enforce lengths.
fn loses_data(old: &Schema, new: &Schema, dialect: &str) -> Vec<String> {
    let mut lost = Vec::new();
    for t in old.tables.values() {
        let renamed = new.tables.values().find(|n| n.name == t.name || n.renamed_from.contains(&t.name));
        let Some(n) = renamed else {
            lost.push(format!("table {}", t.name));
            continue;
        };
        // A generated column's values are computed: dropping it loses nothing.
        for c in t.columns.values().filter(|c| !c.is_generated()) {
            let Some(nc) =
                n.columns.values().find(|nc| nc.name == c.name || nc.renamed_from.contains(&c.name))
            else {
                lost.push(format!("column {}.{}", t.name, c.name));
                continue;
            };
            let shorter = match (&c.ty, &nc.ty) {
                (LogicalType::Text, LogicalType::Varchar { len: Some(_) }) => true,
                (LogicalType::Varchar { len: Some(a) }, LogicalType::Varchar { len: Some(b) }) => b < a,
                // The longest integer's text: `-9223372036854775808`, `-2147483648`.
                (LogicalType::Int { bits }, LogicalType::Varchar { len: Some(b) }) => {
                    *b < if *bits == 64 { 20 } else { 11 }
                }
                _ => false,
            };
            if shorter && dialect == "postgres" {
                lost.push(format!("column {}.{} narrowed", t.name, c.name));
            }
        }
    }
    lost
}

/// Whether two rows share the index's key, among rows its predicate keeps (NULLs distinct).
fn has_duplicates(rows: &BTreeMap<i64, Row>, index: &Index) -> bool {
    let mut seen = BTreeSet::new();
    for row in rows.values() {
        if let Some(p) = &index.predicate {
            let col = p.trim_end_matches(" IS NOT NULL");
            if row.get(col).is_none_or(Option::is_none) {
                continue;
            }
        }
        let mut key = Vec::new();
        for k in &index.keys {
            let (col, lower) = match (k.column(), k.expr()) {
                (Some(c), _) => (c.to_string(), false),
                (None, Some(e)) => (e.trim_start_matches("lower(").trim_end_matches(')').to_string(), true),
                _ => unreachable!(),
            };
            match row.get(&col).cloned().flatten() {
                None => {
                    key.clear();
                    break;
                }
                Some(v) => key.push(if lower { v.to_lowercase() } else { v }),
            }
        }
        if !key.is_empty() && !seen.insert(key) {
            return true;
        }
    }
    false
}

/// `'f' || id` in SQL: `CONCAT` on MySQL, where `||` is OR. The simulator's names are plain
/// lowercase identifiers, so its SQL needs no quoting on any engine.
fn concat_id(dialect: &str) -> String {
    if dialect == "mysql" { "CONCAT('f', id)".into() } else { "'f' || id".into() }
}

/// A text value the workload writes: `v<n>`, distinct, unless the column is too short for it
/// (narrowed), when it is the last digits of `n` (and may repeat: such columns are never unique).
fn text_value(ty: &LogicalType, n: u64) -> String {
    let v = format!("v{n}");
    match ty {
        LogicalType::Varchar { len: Some(m) } if v.len() > *m as usize => {
            let d = n.to_string();
            d[d.len().saturating_sub(*m as usize)..].to_string()
        }
        _ => v,
    }
}

/// A text type whose values the workload keeps distinct.
fn distinct_text(ty: &LogicalType) -> bool {
    match ty {
        LogicalType::Text | LogicalType::Varchar { len: None } => true,
        LogicalType::Varchar { len: Some(m) } => *m >= 12,
        _ => false,
    }
}

/// A column a unique constraint can cover: distinct text, and on engines that need a prefix to
/// index TEXT (a constraint has none), short enough to index whole.
fn unique_ok(ty: &LogicalType, prefix: bool) -> bool {
    distinct_text(ty) && (!prefix || matches!(ty, LogicalType::Varchar { len: Some(m) } if *m <= 300))
}

fn pk_columns(t: &Table) -> Vec<String> {
    t.primary_key.as_ref().map(|pk| pk.columns.clone()).unwrap_or_default()
}

/// A second primary key column: NOT NULL, an integer or a varchar short enough to index whole.
fn pk_ok(t: &Table, c: &Column, prefix: bool) -> bool {
    c.name != "id"
        && !c.is_generated()
        && !c.nullable
        && !t.foreign_keys.iter().any(|fk| fk.columns.contains(&c.name))
        && match c.ty {
            LogicalType::Int { .. } => true,
            LogicalType::Varchar { len: Some(m) } => !prefix || m <= 300,
            _ => false,
        }
}

/// Columns used by a constraint other than a plain index or the primary key.
fn constrained(t: &Table, c: &str) -> bool {
    t.foreign_keys.iter().any(|fk| fk.columns.iter().any(|x| x == c))
        || t.uniques.values().any(|u| u.columns.iter().any(|x| x == c))
        || t.checks.values().any(|ck| ruin_core::views::referenced_columns(&ck.expr).iter().any(|x| x == c))
}

/// A bigint (to int) or a text column (to a short varchar) to narrow: not in a foreign key or a
/// unique constraint or index (truncating could make duplicates), nor an index key with a
/// prefix or an expression.
fn narrow_ok(t: &Table, c: &Column, _prefix: bool) -> bool {
    let ty_ok =
        matches!(c.ty, LogicalType::Int { bits: 64 } | LogicalType::Text | LogicalType::Varchar { .. });
    let keyed = t.indexes.values().any(|i| {
        i.referenced_columns().contains(&c.name)
            && (i.unique || i.keys.iter().any(|k| k.prefix.is_some() || k.column().is_none()))
    });
    ty_ok
        && !keyed
        && !t.foreign_keys.iter().any(|fk| fk.columns.contains(&c.name))
        && !t.uniques.values().any(|u| u.columns.contains(&c.name))
        && !(matches!(c.ty, LogicalType::Varchar { len: Some(m) } if m <= 8))
}

/// A column to convert between integer and text: used by no index, key or constraint.
fn convert_ok(t: &Table, c: &Column) -> bool {
    matches!(c.ty, LogicalType::Int { .. } | LogicalType::Text | LogicalType::Varchar { .. })
        && !constrained(t, &c.name)
        && !pk_columns(t).contains(&c.name)
        && !t.indexes.values().any(|i| i.referenced_columns().contains(&c.name))
}

/// Whether `text` names `name` as a whole word (`c1` is not in `c12`).
fn mentions(text: &str, name: &str) -> bool {
    text.split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_')).any(|w| w == name)
}

/// `k` for a check `col < k`.
fn upper_bound(expr: &str, col: &str) -> Option<i64> {
    expr.strip_prefix(&format!("{col} < ")).and_then(|k| k.parse().ok())
}

fn is_text(ty: &LogicalType) -> bool {
    matches!(ty, LogicalType::Varchar { .. } | LogicalType::Text)
}

fn default_for(ty: &LogicalType, n: u64) -> String {
    if matches!(ty, LogicalType::Int { .. }) { n.to_string() } else { format!("'d{n}'") }
}

/// What a default literal reads back as: `'d3'` -> `d3`, `7` -> `7`.
fn literal_value(default: &str) -> String {
    default.trim_matches('\'').to_string()
}

fn describe_column(c: &Column) -> String {
    let mut s = c.ty.to_string();
    if !c.nullable {
        s.push_str(" not null");
    }
    if let Some(d) = &c.default {
        s.push_str(&format!(" default {d}"));
    }
    if let Some(g) = &c.generated {
        s.push_str(&format!(" {}", g.describe()));
    }
    s
}

fn first_difference(cols: &[&String], want: &[Vec<Option<String>>], got: &[Vec<Option<String>>]) -> String {
    if want.len() != got.len() {
        return format!(
            "model has {} rows, database {} (columns {cols:?})\nmodel {want:?}\ndatabase {got:?}",
            want.len(),
            got.len()
        );
    }
    for (w, g) in want.iter().zip(got) {
        if w != g {
            return format!("columns {cols:?}\nmodel    {w:?}\ndatabase {g:?}");
        }
    }
    "no difference".into()
}
