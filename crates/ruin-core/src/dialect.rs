use crate::error::Result;
use crate::locks::Lock;
use crate::logical::{Hazard, LogicalOp, LogicalPlan};
use crate::physical::{ExecReport, PhysicalPlan, Statement, Step};
use crate::schema::Schema;
use crate::sql::{SqlWriter, lower_standard};
use crate::steps::StepUnit;
use crate::types::LogicalType;
pub use crate::validate::Rules;
use crate::version::Version;

/// Coarse feature flags, derived from the dialect and its version.
#[derive(Debug, Clone, Copy)]
pub struct Capabilities {
    /// DDL can run inside a transaction and roll back (SQLite, Postgres: yes; MySQL: no).
    pub transactional_ddl: bool,
    /// Index builds can avoid blocking writes (`CREATE INDEX CONCURRENTLY`).
    pub concurrent_index: bool,
    /// Named enum types (`CREATE TYPE ... AS ENUM`). Without them, enum columns are stored as text
    /// and no enum operations are planned.
    pub native_enums: bool,
    /// `RENAME COLUMN` rewrites check constraints and index expressions that mention the column.
    /// Where it doesn't (MySQL refuses the rename), such checks and indexes are dropped before and
    /// recreated after.
    pub rename_rewrites_checks: bool,
    /// `ALTER TABLE ... RENAME CONSTRAINT` renames a foreign key in place. Without it a renamed
    /// foreign key is dropped and added again.
    pub rename_constraint: bool,
    /// Check and foreign key constraints can be added without checking existing rows and
    /// validated afterwards without blocking writes (Postgres `NOT VALID` + `VALIDATE`).
    pub validate_constraints_separately: bool,
    /// Apply takes each transaction's table locks before its first statement (Postgres, to bound
    /// the waits with `lock_timeout` before anything is done): a later statement's lock is held
    /// through earlier ones too.
    pub locks_up_front: bool,
    /// Roles and table privileges (`role` and `grant` blocks). Without them (SQLite) those blocks
    /// are left out of plans, with a note.
    pub roles: bool,
    /// Privileges belong to the object, not its name: they follow a renamed table and go with a
    /// dropped one (Postgres). Where they belong to the name (MySQL), a rename leaves them on the
    /// old name and a drop leaves them behind for a table created under that name later.
    pub grants_follow_objects: bool,
}

/// Pure translation layer for one SQL engine *at one version*. No I/O happens here, so
/// everything a dialect does can be tested without a database.
///
/// Statement syntax comes from the [`SqlWriter`] supertrait (standard SQL unless overridden).
pub trait Dialect: SqlWriter {
    fn name(&self) -> &'static str;

    /// The server version this dialect instance targets.
    fn version(&self) -> Version;

    fn capabilities(&self) -> Capabilities;

    /// Maps a native type spelling to the neutral type space via the dialect's alias table.
    fn parse_native_type(&self, native: &str) -> LogicalType;

    /// Whether two types are the same *on this engine*. SQLite, for example, stores `int` and
    /// `bigint` identically, so changing one into the other must not produce a diff.
    fn types_equivalent(&self, a: &LogicalType, b: &LogicalType) -> bool {
        a == b
    }

    /// Whether a generated column turning plain keeps its values in place (Postgres 13+
    /// `DROP EXPRESSION` and MySQL `MODIFY`, for stored columns; a SQLite rebuild copying them).
    /// Otherwise it is dropped and added again, empty: DATA LOSS. See
    /// docs/design/generated-columns.md.
    fn keeps_values_turning_plain(&self, _column: &crate::schema::Column) -> bool {
        false
    }

    /// Canonical form of a default expression, so `(0)` and `0` compare equal.
    fn normalize_default(&self, expr: &str) -> String {
        expr.trim().to_string()
    }

    /// Canonical form of a check expression, so `((x > 0))` and `x>0` compare equal.
    fn normalize_check(&self, expr: &str) -> String {
        let stripped = crate::sql::strip_wrapping_parens(expr.trim());
        crate::views::canonical_expr(stripped).unwrap_or_else(|| stripped.to_string())
    }

    /// Whether [`Dialect::normalize_check`] keeps string literals as written. Where it doesn't
    /// (MySQL lowercases the whole expression), normalised checks cannot tell `'A'` from `'a'`,
    /// so they are not used to decide a check change is a widening.
    fn check_normalization_preserves_case(&self) -> bool {
        true
    }

    /// Whether every change to a view's query can be made in place (`LogicalOp::ReplaceView`):
    /// MySQL's `CREATE OR REPLACE VIEW` accepts renamed, retyped and reordered columns. Elsewhere
    /// a view is replaced in place only when its existing output columns keep their names, types
    /// and order (`views::keeps_output_columns`), and dropped and created otherwise. See
    /// docs/design/view-switching.md.
    fn replaces_any_view(&self) -> bool {
        false
    }

    /// How a derived view stand-in (a `using` or `reverse` expression, or a cross-table lookup,
    /// read in place of a column a lifecycle stage leaves out) is cast to the declared type `ty`
    /// of the column it stands in for, so readers see the same type and representation before and
    /// after the view switches to the column (see `views::render_casts`). `expr` is the stand-in,
    /// in parentheses; `collation` is the column's (`None`: its type's default). `None` reads the
    /// stand-in bare: where the engine has no cast that keeps every value the column could hold
    /// exactly as the column would store it. See docs/design/view-switching.md.
    fn view_cast(
        &self,
        _expr: &str,
        _ty: &crate::types::LogicalType,
        _collation: Option<&str>,
    ) -> Option<String> {
        None
    }

    /// Whether this engine needs derived stand-ins cast to switch views at all (Postgres: in
    /// place only if every column keeps its type), so they are cast even where a project's
    /// engines differ (`PlanOptions::uncast_derived_views`).
    fn view_cast_required(&self) -> bool {
        false
    }

    /// Canonical form of a view query: whitespace collapsed, trailing `;` removed.
    fn normalize_view(&self, sql: &str) -> String {
        sql.trim().trim_end_matches(';').split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// Rewrites a schema into the one form this engine can represent, applied to both sides of a
    /// diff, so that things the engine cannot tell apart compare equal (e.g. MySQL has no unique
    /// constraint separate from a unique index).
    fn normalize_schema(&self, _schema: &mut Schema) {}

    /// Rejects a desired schema this engine cannot represent, with a clear message, before any
    /// SQL runs (e.g. MySQL cannot index TEXT columns).
    fn validate_schema(&self, _schema: &Schema) -> Result<()> {
        Ok(())
    }

    /// Which index properties the engine can build; checked before [`Dialect::validate_schema`].
    fn index_support(&self) -> crate::indexes::IndexSupport {
        crate::indexes::IndexSupport::PLAIN
    }

    /// The engine's naming and size rules (which names share a namespace, identifier length),
    /// checked against desired schemas by [`crate::validate::rule_problems`].
    fn rules(&self) -> Rules {
        Rules::default()
    }

    /// Whether the engine can perform this operation in place, given the schema it runs against.
    /// Anything unsupported on a table is folded into a full table rebuild by the optimizer.
    fn supports_in_place(&self, op: &LogicalOp, current: &Schema) -> bool;

    /// A foreign key needs an index whose leading columns are its own (MySQL): the engine
    /// refuses to drop the last such index while the key exists, so dropping it recreates the
    /// key around the drop (the engine then makes its own index again).
    fn foreign_keys_need_an_index(&self) -> bool {
        false
    }

    /// Whether the engine has virtual tables (`CREATE VIRTUAL TABLE ... USING module(...)`):
    /// SQLite's FTS5, R-tree and the like.
    fn supports_virtual_tables(&self) -> bool {
        false
    }

    /// Whether a column's type can change while a foreign key uses it (either side). Postgres
    /// re-checks the key itself; MySQL refuses (`ERROR 3780`), so the optimizer drops the
    /// key first and adds it back afterwards.
    fn alter_type_keeps_foreign_keys(&self) -> bool {
        true
    }

    /// What changing a column's type from `from` to `to` does to existing values on this engine
    /// (see [`crate::casts::classify_cast`], which is true of most).
    fn classify_cast(&self, from: &LogicalType, to: &LogicalType) -> crate::casts::CastSafety {
        crate::casts::classify_cast(from, to)
    }

    /// Risks of an operation on this engine and version. The default covers what is true
    /// everywhere (data loss, possible failures); dialects add engine-specific costs such as
    /// table rewrites and long locks.
    fn hazards(&self, op: &LogicalOp) -> Vec<Hazard> {
        op.hazards()
    }

    /// A condition, true for a non-NULL value of `column` (an SQL expression) that changing the
    /// column's type from `from` to `to` would fail on, evaluated without the conversion itself
    /// (which would stop the query at the first such value). Used to count those values before
    /// a type change (see `prechecks`). `None`: no such test on this engine; the change is not
    /// pre-checked.
    fn cast_fails(&self, _column: &str, _from: &LogicalType, _to: &LogicalType) -> Option<String> {
        None
    }

    /// What a type change does with a value that doesn't convert, when [`Dialect::cast_fails`]
    /// can't test for it beforehand.
    fn unconverted_values(&self) -> &'static str {
        "the apply stops at the first value that does not convert"
    }

    /// What the one statement [`lower_standard`] lowers `op` to locks on this engine and version
    /// (see [`crate::locks`]). Operations it lowers to several statements are asked about one
    /// change at a time (an `AlterColumn` changing only the type, say); a dialect's own lowerings
    /// attach their statements' locks themselves.
    fn locks(&self, _op: &LogicalOp) -> Vec<Lock> {
        Vec::new()
    }

    /// Locks `op` takes beyond [`Dialect::locks`] that depend on the schema it runs against
    /// (`current`, with the plan's renames applied): say, another table whose foreign key uses a
    /// column whose type changes. Added to the operation's longest statement by
    /// [`crate::locks::add_schema_locks`].
    fn schema_locks(&self, _op: &LogicalOp, _current: &Schema) -> Vec<Lock> {
        Vec::new()
    }

    /// What applies to every lock a plan on this engine takes (lock queues, metadata locks), shown
    /// once under a plan that takes any.
    fn lock_note(&self) -> Option<&'static str> {
        None
    }

    /// How this engine keeps two applies to one database apart (see [`Database::lock_apply`]),
    /// shown under the plan `ruin apply` runs.
    fn apply_lock(&self) -> Option<ApplyLock> {
        None
    }

    /// Why this engine runs `op` as the statements it does, when they need explaining (a check
    /// added under a temporary name and swapped in, say). Shown with the plan's linked steps.
    fn explain_lowering(&self, _op: &LogicalOp) -> Option<String> {
        None
    }

    /// [`Dialect::explain_lowering`] for `op` as part of `plan`, for dialects whose lowering of
    /// one operation depends on the rest of the plan (see [`Dialect::lower`]).
    fn explain_lowering_in(&self, op: &LogicalOp, _plan: &LogicalPlan) -> Option<String> {
        self.explain_lowering(op)
    }

    /// Statements for one operation. Override to handle dialect-only operations (e.g. table
    /// rebuilds) and delegate the rest to [`lower_standard`].
    fn lower_op(&self, op: &LogicalOp) -> Result<Vec<Statement>> {
        lower_standard(self, op)
    }

    /// Lowers an optimized, ordered logical plan to concrete statements. Locks on tables and
    /// views from the point the plan creates them are dropped: nothing else uses them yet.
    fn lower(&self, plan: &LogicalPlan) -> Result<PhysicalPlan> {
        lower_plan(self, plan)
    }
}

/// [`Dialect::lower`]'s default, for dialects that override it to look at the whole plan first.
pub fn lower_plan<D: Dialect + ?Sized>(d: &D, plan: &LogicalPlan) -> Result<PhysicalPlan> {
    let mut created: Vec<&str> = Vec::new();
    let mut steps = Vec::new();
    for (id, node) in plan.nodes.iter().enumerate() {
        match &node.op {
            LogicalOp::CreateTable { table } => created.push(&table.name),
            LogicalOp::CreateView { view } => created.push(&view.name),
            _ => {}
        }
        let writes = node.op.writes();
        for mut stmt in d.lower_op(&node.op)? {
            stmt.locks.retain(|l| !created.contains(&l.table.as_str()));
            let batched =
                matches!(stmt.kind, crate::StepKind::Batched { .. } | crate::StepKind::Keyset { .. });
            steps.push(Step {
                node: id,
                sql: stmt.sql,
                transactional: stmt.transactional,
                kind: stmt.kind,
                locks: stmt.locks,
                writes: if batched { writes.clone() } else { Vec::new() },
            });
        }
    }
    Ok(PhysicalPlan { dialect: d.name().into(), steps })
}

/// The lock that keeps two applies to one database apart (see `docs/design/lock-safety.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApplyLock {
    /// The engine's name for it: `pg_advisory_lock`, `GET_LOCK`, `write lock`.
    pub mode: &'static str,
    /// What it covers: `this schema`, `this database`.
    pub on: &'static str,
    /// Held from before the plan is made until the apply ends, so a second apply plans against
    /// what the first left. Otherwise (SQLite, whose lock holds the application's writes too) it
    /// is held only while the apply changes the schema (after checking the database is still as
    /// planned); data steps run after it is released.
    pub whole_apply: bool,
    /// What the application's statements wait for while it is held (another apply always waits).
    pub blocks: crate::locks::Blocks,
}

impl std::fmt::Display for ApplyLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let when = if self.whole_apply {
            "from before the plan is made until the apply ends"
        } else {
            "while the apply changes the schema (data steps run after), once it has checked the database is still as planned"
        };
        let app = match self.blocks {
            crate::locks::Blocks::Nothing => "the application's reads and writes continue",
            crate::locks::Blocks::Writes => "the application's writes wait, reads continue",
            crate::locks::Blocks::ReadsAndWrites => "the application's reads and writes wait",
        };
        write!(f, "{} on {}, {when}: another ruin apply waits; {app}", self.mode, self.on)
    }
}

/// A live connection: the I/O half of a dialect. Its dialect is built for the connected
/// server's version.
pub trait Database {
    fn dialect(&self) -> &dyn Dialect;

    fn introspect(&mut self) -> Result<Schema>;

    /// Brings a view query recorded in `_ruin_meta` by an older version of ruin into the form
    /// `introspect` reports now, so a changed reading does not count as a changed view.
    fn normalize_recorded_view(&mut self, sql: &str) -> Result<String> {
        Ok(sql.to_string())
    }

    /// Runs a plan's steps in order, honouring each step's kind (batched steps repeat until they
    /// change no rows; checks abort if their query returns something unexpected).
    fn execute(&mut self, plan: &PhysicalPlan) -> Result<ExecReport>;

    /// The lock policy for [`Database::execute`] and [`Database::run_step_unit`] from now on: how
    /// long a lock wait may last, where the engine queues other sessions behind a waiting lock
    /// request (Postgres), and how often a unit rolled back by a lock timeout or a deadlock runs
    /// again (Postgres, MySQL; see `locks::Retries`). Drivers that do neither (SQLite) ignore it.
    fn set_lock_timeout(&mut self, _policy: crate::locks::LockTimeout) {}

    /// Takes the apply lock (see [`Dialect::apply_lock`]), waiting while another apply holds it
    /// (saying so on stderr). Taken again by the same connection, it is held until released as
    /// many times; closing the connection releases it.
    fn lock_apply(&mut self) -> Result<()> {
        Ok(())
    }

    /// Releases the apply lock once (see [`Database::lock_apply`]).
    fn unlock_apply(&mut self) -> Result<()> {
        Ok(())
    }

    /// Runs raw SQL outside any plan (data fixes, test seeding).
    fn execute_script(&mut self, sql: &str) -> Result<()>;

    /// First column of the first row as text, or `None` for NULL / no rows. Used for checks
    /// such as backfill verification.
    fn query_scalar(&mut self, sql: &str) -> Result<Option<String>>;

    /// Every row of a query, each value as text (`None` for NULL). Used to read reference data.
    fn query_rows(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>>;

    /// Whether a table of this name exists (in the current schema or database). Used for ruin's
    /// own tables, which introspection leaves out.
    fn has_table(&mut self, name: &str) -> Result<bool>;

    /// Reads a value from ruin's `_ruin_meta` table; `None` if the key or table is absent.
    fn read_meta(&mut self, key: &str) -> Result<Option<String>>;

    /// Writes a value to `_ruin_meta`, creating the table on first use (see `state::META_DDL`).
    fn write_meta(&mut self, key: &str, value: &str) -> Result<()>;

    /// Every `_ruin_meta` entry whose key starts with `prefix`, by key; empty if the table is
    /// absent.
    fn read_meta_prefix(&mut self, prefix: &str) -> Result<Vec<(String, String)>>;

    /// Runs one unit of a data step in one transaction (see [`StepUnit`]), returning the rows
    /// its SQL changed. A failing check, or any error, rolls the unit back.
    fn run_step_unit(&mut self, unit: &StepUnit<'_>) -> Result<u64>;

    /// The size on disk of each of `tables` that exists (data and indexes), in bytes, where the
    /// engine reports it: what a table rebuild copies (see `table_copy`).
    fn table_sizes(&mut self, _tables: &[String]) -> Result<std::collections::BTreeMap<String, u64>> {
        Ok(std::collections::BTreeMap::new())
    }

    /// The server's roles and the privileges on this database's tables and views (see
    /// [`crate::roles`]), with what depends on each role in `managed` outside them. Engines
    /// without roles have none.
    fn read_roles(&mut self, _managed: &[String]) -> Result<crate::roles::RoleState> {
        Ok(crate::roles::RoleState::default())
    }

    /// What would let a role that can't already act as ruin's role run code as ruin's role (see
    /// `docs/design/security.md`), each with its fix; `relations` are the tables and views ruin
    /// works with (the schema files' and their former names; `None`: every one in the schema).
    /// On Postgres: a schema on the search path such a role owns or can create in, one of those
    /// relations it owns or holds `TRIGGER` on, a trigger on them ruin didn't make, code it owns
    /// that they run (a trigger, a check, an index, a default, a policy, a view, a column's
    /// type), or a grant to execute ruin's trigger functions. Engines whose own statements and
    /// triggers can't be made to run another role's code have none.
    fn untrusted_roles(&mut self, _relations: Option<&[String]>) -> Result<Vec<Untrusted>> {
        Ok(Vec::new())
    }

    /// How [`Self::untrusted_roles`] judges roles (its `roles`), and what the plan's statements
    /// check again inside each of their transactions, once they hold locks that keep new triggers
    /// off their tables (see [`Trust`]); none by default. Set before asking.
    fn set_trust(&mut self, _trust: Trust) {}
}

/// One finding of [`Database::untrusted_roles`]: what it is and how to fix it, and for a
/// trigger ruin didn't make, the table and trigger (which an `ignore` rule may allow).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Untrusted {
    pub message: String,
    pub trigger: Option<(String, String)>,
}

/// How findings of [`Database::untrusted_roles`] are treated.
#[derive(Debug, Clone, Default)]
pub struct Trust {
    /// `--allow-untrusted-roles`: warn instead of refusing.
    pub allowed: bool,
    /// Roles trusted by name (`trusted_roles` in ruin.toml, `--trust-role`): what they own, hold
    /// or can create is no finding.
    pub roles: Vec<String>,
    /// The schema files' `ignore` rules: a trigger ruin didn't make that one covers (`table.name`)
    /// is the user's, and allowed.
    pub ignore: crate::ignore::Ignore,
}

impl Trust {
    /// The findings this policy doesn't let through (warned about instead when `allowed`).
    pub fn unresolved<'a>(&self, findings: &'a [Untrusted]) -> Vec<&'a Untrusted> {
        findings
            .iter()
            .filter(|f| {
                !f.trigger.as_ref().is_some_and(|(table, name)| {
                    self.ignore.matches(crate::ignore::ObjectKind::Trigger, &format!("{table}.{name}"))
                })
            })
            .collect()
    }
}
