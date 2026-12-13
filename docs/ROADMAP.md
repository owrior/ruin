# Roadmap

Status of ruin's milestones. Deferred items are filed under the milestone where they fit, so
they are picked up with related work rather than forgotten.

## Done

- **M0**: workspace, CLI (`plan`, `apply`, `dump`, `validate`, `diff`), config with
  environments.
- **Feature flags**: `feature` blocks and `enabled = ...`. Plain `apply` refuses to delete data;
  `--apply-non-destructive` defers destructive changes, `--allow-destructive` applies everything.
- **Dialect refactor**: version-aware dialects, driver registry behind Cargo features, shared
  `SqlWriter`, a `Dialect::hazards` hook, and the server version recorded in plan files.
- **M1**: SQLite and Postgres introspection, plan/apply, SQLite table rebuilds, and a shared
  fixture test kit run against Postgres 14–18.
- **M2**: hazards, fingerprinted saved plans, drift checks (now `ruin plan --detailed-exitcode`),
  and the `_ruin_meta` record of expressions as written vs. as stored.
- **M3**: renames (`renamed_from`), check constraints, views with dependency-aware recreation,
  enums.

## Done: hardening

- Generated columns were detected and refused with a clear error, instead of being misread
  (Postgres) or silently dropped by a rebuild (SQLite). Now modelled (see "Done: generated
  columns").
- Postgres TLS following libpq's `sslmode` (`disable` through `verify-full`, plus
  `sslrootcert`), via rustls. The live suite runs over TLS.
- Unique constraints, as distinct from unique indexes.
- Drop-and-recreate pairs count as "replace" in plan summaries.
- Validation before planning: literal defaults checked against column types and enum values,
  type parameters, reserved `_ruin_` names, and each engine's naming rules through
  `Dialect::rules()` (index and constraint namespaces, case folding, identifier length).
  `ruin validate` takes the engine from the URL without connecting.
- References accept index syntax (`table["Order Items"].column["ID"]`), which `ruin dump`
  writes for names that are not HCL identifiers.
- Saved plans re-derive hazards and SQL from their operations, so edits to the file are refused.
- Type changes are classified by what they do to existing values (`ruin-core` `casts`):
  widenings carry no hazard, conversions that can only fail are "may fail", and in-place
  truncation or rounding is DATA LOSS (deferred by `--apply-non-destructive`).

## Done: adoption and usability

- `ignore { tables, views, columns, indexes, constraints, triggers }` (names or `*`/`?` globs)
  leaves objects unmanaged. Introspection no longer stops at the first object ruin can't model:
  it records every one with the reason, and planning lists them all with an `ignore` block that
  would cover them. `ruin dump` writes that block, commented. Plans that would drop an ignored
  object as a side effect (its table dropped or rebuilt, a column it uses dropped, what an ignored
  view reads dropped or renamed) are refused.
- `ruin dump --check` plans the dump against its own database (exit 0 clean, 2 with the
  residual plan), the adoption acceptance test; `dump` lists what it left unmanaged on stderr.
- `ruin drift` is replaced by `ruin plan --detailed-exitcode` (Terraform's: 0 no changes, 2
  changes, 1 error). Unlike `drift` it does not tolerate lifecycle stage skips: exit 2 means
  "`apply` would do this", and apply refuses a skip too.
- `plan` and `apply` refuse schema files that describe nothing against a database with managed
  objects, unless `--allow-empty-schema`.
- `ruin plan` on a new SQLite project plans from empty without creating the file; a plan saved
  that way applies and creates it.
- Foreign keys match by name (they used to match by shape only, so a rename planned "No
  changes"). A renamed key is renamed in place on Postgres (`RENAME CONSTRAINT`), dropped and
  re-added on MySQL (a replace), and rebuilt on SQLite. A SQLite key declared without a name
  still matches by shape, whatever the schema calls it. MySQL's implicit index for a key declared
  without a name (named after its first column) is no longer read as a declared index.

## Done: team safety

- **Database identity.** With `project = "..."` in ruin.toml, the first apply claims the
  database (`_ruin_meta` key `identity`: project, the env that claimed it, and who last applied:
  env, `user@host`, ruin.toml path, time). `plan`/`apply` refuse a database claimed by another
  project or environment (`--reclaim` overrides and records the new owner; `--url` without `-e`
  compares the project only), warn before claiming an unclaimed database that already has
  objects, and flag a plan that drops or rebuilds objects in a database last applied by someone
  else or from another checkout (per-engineer databases all share the env name `dev`). Saved
  plans carry the claim and refuse if it changed. `ruin features --live` lists each database's
  claim. Without `project` nothing changes.
- **Stage display.** `ruin features --live` says what a stage gap means (`expand (db at off:
  apply pending)`, `apply rolls back`, `more than one stage behind`), and plans say where the
  target comes from (`ruin.toml says expand; the database recorded off: applying moves it to
  expand`).
- *Possible refinements:* a `ruin status` summary; refusing (rather than flagging) other-checkout
  drops behind a flag.

## Done: reference data

Design: [`design/reference-data.md`](design/reference-data.md).

- `data` blocks declare reference rows with the schema (inline, or `file()` with CSV or JSON),
  owned by key: missing rows inserted, changed columns updated, only the columns a row names
  managed. `prune = true` deletes undeclared rows (DATA LOSS, gated and deferrable like drops).
- Link tables name parents by their data-block key with `ref(table.plans, "pro")`, resolved by
  subquery in the SQL and read back as the parent's key, so surrogate ids may differ per
  environment.
- Rows are read, compared in a canonical form per type (decimals, bools, timestamps in UTC,
  JSON, `char` padding) and planned row by row after the DDL, parents first; deletes children
  first. The rows are part of the saved-plan fingerprint.
- Gated by `enabled`; a data block on a table a lifecycle feature adds or removes follows the
  table (absent with it, written in the plan that creates it); one using a column absent at the
  lifecycle stage is refused. Rows a lifecycle transform reads (a lookup table's) are written
  before the transform's check and backfill, which follow the tables they read.
  `ruin dump --data TABLE` bootstraps a block from existing rows; `ruin diff` treats `FROM`'s
  data as applied.
- *Deferred:* `bytes` columns; `ref()` to tables without a data block, or to the same table;
  data rows that appear at a later stage than their table.

## Done: `ruin init --from-db`

The first item of the api-market backlog: one reviewed step to bring an existing database under
ruin, instead of `dump`, hand-splitting and `dump --check`.

- Reads the database only: nothing written, not claimed (the first apply claims it, as before).
  A database ruin already claimed supplies the project and environment.
- Writes `ruin.toml` (`[env.<name>]`, `-e`, default `dev`) with the URL's password (user info or
  a `password=` parameter) replaced by `${RUIN_<ENV>_DB_PASSWORD}`, and says what to export;
  `project` only from `--project` or an existing claim, otherwise suggested in a comment. SQLite
  paths are rewritten relative to `--dir`.
- Splits the schema: one file per table (foreign keys with their table), `--split prefix`
  (tables sharing a `prefix_`), or `--split none`; enums and views in `enums.hcl`/`views.hcl`.
  File names are sanitised and kept distinct ignoring case.
- `schema/ignore.hcl` with a reason per entry: what ruin can't model, tables left out by
  `--table`/`--exclude` globs ("not adopted yet"), views reading anything not adopted (to a fixed
  point), and other migration tools' bookkeeping tables (Alembic, Flyway, Rails/golang-migrate/
  dbmate, SQLx, Diesel, SeaORM, Knex, Django, Refinery, goose, Liquibase, Prisma, EF), named in
  the output with how to coexist while moving over.
- Finishes by planning the written files against the database: exit 0 on "No changes", 2 with
  the residual plan. Refuses to overwrite `ruin.toml`/`schema/` without `--force`, which writes
  only init's own files (an existing ruin.toml keeps its other settings).
- Tested on SQLite (CLI) and end to end through the binary against live Postgres and MySQL servers (the live suites now build `ruin` first).
- *Possible refinements:* `--split` rules from a file (globs to file names); adopting more tables
  later by moving them out of the ignore block automatically (`ruin init --add 'billing_*'`).

## Done: data steps

Design: [`design/data-steps.md`](design/data-steps.md). The top remaining item of the api-market
backlog after `init --from-db` (asked for independently by three engineers): a home for one-off
data changes that lived in an app `seed` command.

- `step "<name>"` blocks: run-once `sql`, a batched in-place `set` (with `table`, `where`,
  `batch_size`), or `verify` alone (the app does the transform). `feature = f.<stage>` runs it when
  lifecycle feature f reaches that stage (after that apply's DDL, backfills and reference rows),
  `feature = flag` once the flag is on, none on the next apply. `after = [step.x]` orders them
  (else by name); unknown names and cycles are errors. `before = [unique.x]` (or `index.`,
  `check.`, `foreign_key.`) runs a step ahead of the schema changes of a plan that adds that
  constraint to an existing table: a dedupe and its unique key in one apply.
- Recorded per database in `_ruin_meta` (`step:<name>`: definition fingerprint, times, rows,
  batches, progress); a recorded step never runs again, and plans warn when one changed after it
  ran. Records are part of the plan fingerprint (saved plans go stale).
- `verify` runs after the step (false: not recorded; a `sql` step rolls back), and is a gate:
  the feature cannot leave the step's stage until it holds (checked at plan time and first thing
  at apply, with the step's description). Leaving a stage whose `sql`/`set` step hasn't run is
  refused; skipping a stage skips its steps.
- `set` batches by primary key (SQLite rowid otherwise), each batch committed with its progress,
  so an interrupted apply resumes after the last batch; `sql` steps run in one transaction with
  their record (MySQL: DDL inside commits on its own).
- Plans: `> run step` with a `writes data` hazard (not destructive), steps not run listed with
  why, pending steps count as changes (`--detailed-exitcode` 2). SQL with `DELETE`/`TRUNCATE`/
  `DROP` (tokenized, not parsed) is DATA LOSS, gated and deferrable like drops. Steps
  attached to a contract held back by `--apply-non-destructive` (and steps after them) are
  deferred with it.
- `ruin features [--live]` lists steps per environment (pending, interrupted after batch N, done,
  skipped, blocked by verify); `feature set/advance --plan-only` shows them and failing gates;
  `feature finish` deletes the feature's steps; `ruin diff` treats FROM's steps as run; `dump`
  and `init` never write steps.
- Tested on SQLite, Postgres 14–18 and MySQL 8.0/8.4 (run-once, changed-definition warning,
  stage timing, verify gates, resuming an interrupted batched step) and through the CLI.
- *Possible refinements:* a `--rerun=<step>` escape hatch; batching keyless tables on
  Postgres/MySQL by a unique column; running a skipped stage's step later.

## Done: constraint pre-checks

Design: [`design/constraint-prechecks.md`](design/constraint-prechecks.md). Item 3 of the
api-market backlog: a plan adding a constraint on a table with rows used to learn at apply time
whether the rows satisfied it, failing midway (MySQL, Postgres `VALIDATE`) or after a SQLite
rebuild had copied the table; the plan only said "may fail".

- `plan` counts the existing rows each new or tightened constraint would reject and refuses the
  plan with a report (exit 1, also with `--detailed-exitcode`; `--out` not written): the
  constraint, the count and up to 5 rows by primary key with the offending values, plus a hint.
  `apply` runs them again before changing anything (saved plans too; rows may have changed).
- Covered: unique constraints, unique indexes and primary keys (duplicate groups, NULLs
  distinct), foreign keys (orphans; NULL keys pass; a parent the plan creates is empty), new and
  narrowed checks (`NOT (expr)`, NULL passes; widenings skipped), NOT NULL tightened (including
  lifecycle contract verifications, reported once with the rows), new NOT NULL columns without a
  default (not MySQL, which fills them), removed Postgres enum values, and type changes where a
  safe test exists (Postgres 16+ `pg_input_is_valid`, for string and numeric sources).
- One derived mechanism: computed from the plan's operations and the current schema each time,
  renames mapped back to today's names; nothing new in the plan file. Constraints on rows the
  plan changes first (columns it adds, backfills or converts) are listed as checked at apply;
  type changes with no safe test as not pre-checked.
- `--skip-prechecks` (`plan`, `apply`, `feature set/advance`) for tables too large to scan twice.
- Tested on SQLite, Postgres 14–18 and MySQL 8.0/8.4 (a shared fixture whose report must match on
  every engine and whose apply the engine must refuse; every fixture's plan must pass its
  pre-checks) and through the CLI.
- *Possible refinements:* a per-environment opt-out; reports with rows for constraints checked
  at apply; type-change tests on MySQL and older Postgres; a `may fail` hazard on new foreign
  keys (they carry none today).

## Done: personal databases

Design: [`design/personal-databases.md`](design/personal-databases.md). Items 1 and 2 of the
api-market backlog: every engineer's personal database is env `dev`, so a committed stage moved
them all, a database two moves behind was refused, and "behind main" cost the most time.

- **Per-checkout targets:** `ruin.local.toml` (next to ruin.toml, kept out of version control)
  sets `[env.X.features]` and `disposable` for this checkout. Precedence: `-F` > ruin.local.toml
  > ruin.toml > the schema's default; plans name the source, `ruin features` marks `(local)`, and
  plan/apply print the local overrides in effect. Only environments ruin.toml defines; no URLs,
  schemas or project; no environment variables (invisible, and they follow you to `-e prod`).
  `ruin feature set/advance --local` writes there; writing ruin.toml while the local file
  overrides the feature is refused; `feature finish` cleans both.
- **Walking stages:** `--walk` (plan and apply) moves a feature more than one stage behind
  through each stage in turn, one plan per stage, each run like its own apply (backfills, data
  steps, gates, checks); a failing gate stops at a stage the database can stay at. Not the
  default on shared environments, where the time between stages is when app versions roll
  (the error suggests it); default for disposable ones. `plan --walk` shows the first step and
  lists the rest; such a plan can't be saved.
- **`disposable = true`** per environment: implies `--allow-destructive` (with a note; hazards
  still shown) and `--walk`, not `--auto-approve`. Not when the plan carries the other-checkout
  hazard. ruin.local.toml can set it only where ruin.toml says `allow_local_disposable = true`
  (or `disposable = true`), so a local file can't make a shared database disposable.
- **Behind or ahead:** `ruin plan` ends with one line: `Your database is behind the schema
  files: 1 table, 2 columns to add; lifecycle f off -> expand. Run: ruin apply -e dev` (with the
  flags it needs), or names the objects only in the database (`table experiments, column
  t.scratch`: another branch, or made by hand) that applying drops, pointing at finished features
  the database still records. From the plan's operations (`ruin_core::divergence`), SQLite
  rebuilds read element by element; tested on SQLite, Postgres 14–18 and MySQL 8.0/8.4.
- *Possible refinements:* `ruin init` writing `ruin.local.toml` into `.gitignore`; the summary
  under `apply` too; saving a walk as a series of plan files.

## Done: one flag story

Design: [`design/feature-flags.md`](design/feature-flags.md). Item 6 of the api-market backlog:
app behaviour flags (`TESSERA_CONTINUITY`, ...) were env vars set per service next to ruin's
features, so a flag and its schema drifted (one was missed on the web service).

- **`_ruin_features(name, kind, value, updated_at)`**, a documented table every apply writes: one
  row per declared feature (flags `on`/`off`, lifecycle features their stage), in one
  transaction with ruin's stage record, after the schema changes and data steps; flags turning
  off and lifecycle features moving back are written first, before the DDL. Text columns on every engine; columns only ever added.
  Rows changed by hand show in the next plan and are put back (saved plans go stale); rows of
  features no longer declared stay, so running apps don't flip.
- **App-only flags**: a `feature` nothing references is a flag only applications read. Flipping
  it is a ruin.toml change and an apply (or `ruin feature set`): no DDL, shown in the plan
  ("Feature values for applications"), exit 2 under `--detailed-exitcode`, confirmed. No
  targeting or percentages. `ruin.local.toml` and `-F` change that database's rows only.
- **`ruin features --json`** (format 1, `-e` for one environment, `--live` adds each database's
  rows) and **`--env-exports [--prefix P]`** (`export P_NAME=true|false|<stage>`, `-e` required)
  for deploy scripts and services without a connection; `ruin features --live` compares flags
  with the rows too, and `ruin features -e ENV` shows one environment.
- Tested on SQLite, Postgres 14–18 and MySQL 8.0/8.4 (the documented query, app-only flips with
  no DDL, hand edits, stage rows, the early write of a flag turning off and of a rollback, undeclared rows) and
  through the CLI.
- *Possible refinements:* `LISTEN/NOTIFY` on Postgres; listing and cleaning rows of removed
  features.

## Done: plans that explain linked steps and locks

Design: [`design/plan-explanations.md`](design/plan-explanations.md). Item 4 of the api-market
backlog: reviewers had to infer which statements belonged together and what they locked.

- Every operation shows a `lock:` line per lock its statements take on objects that exist
  before the plan: the engine's mode (`ACCESS EXCLUSIVE`, `ALGORITHM=INPLACE, LOCK=NONE`,
  SQLite's database write lock), what waits, and whether it is brief or grows with the table
  (scan, index build, rewrite, rows), with a "may" clause where it depends on version or table
  history. Modelled as `locks::Lock` on physical steps, filled in by each dialect's lowering
  (`Dialect::locks`, `Dialect::schema_locks`), not from the SQL text.
- **Linked steps**: named groups with a one-line reason (`linked::Group` on the logical plan):
  rebuilds with the views and sync triggers around them, drops and re-adds around renames and
  key or type changes, replaced indexes/views/checks, lifecycle stage moves, and operations a
  dialect runs as several statements (`Dialect::explain_lowering`).
- "Locks held until their transaction commits" names brief locks a transaction holds through a
  later long statement; one note per engine (Postgres lock queues, MySQL metadata locks, SQLite's
  single write lock). `-v`/`--verbose` adds every statement's locks to the SQL.
- Saved plans carry locks and groups as derived data: `apply` works them out again and accepts
  plan files from before (statements compared without locks).
- Corrections found on the way: a MySQL primary key change is one `DROP PRIMARY KEY, ADD PRIMARY
  KEY` statement (rebuilt in place, writes continue; the drop alone copied the table); MySQL
  `ADD COLUMN` with an expression default is a `table rewrite` hazard (it copies the table), a
  longer `VARCHAR` within the same length prefix no longer is.
- Tested on Postgres 14–18 (every fixture statement's declared locks against `pg_locks`, both
  ways) and MySQL 8.0/8.4 (every fixture statement run with its declared `ALGORITHM`/`LOCK`),
  plus snapshots of every fixture on every engine and a CLI test.
- *Possible refinements:* a MySQL `lock_wait_timeout` setting for apply (Postgres got
  `lock_timeout`, see "Done: lock safety"); an option to require MySQL's online algorithms
  (`LOCK=NONE`) so a copy fails instead of blocking writes; schema-dependent locks for saved
  plans that rename and retype the same column.

## Done: lock safety

Design: [`design/lock-safety.md`](design/lock-safety.md). Issue #31, from the design review of
2026-12-01, which put these ahead of new engines: they were the "possible refinements" above.
- **`lock_timeout` with retry** (Postgres): every transaction of a plan runs under
  `lock_timeout` (`--lock-timeout`, 2s), taking the locks of its statements from the first long
  one under a blocking lock (a rewrite, a scan under `ACCESS EXCLUSIVE`) just before it, so a
  retry never repeats it; a statement outside a transaction whose lock makes reads or writes
  wait runs under it too. A wait longer than that rolls back, lets the queued queries through,
  and runs again after 1s, 2s, 4s... (`--lock-retries`, 5), then fails saying why. Concurrent
  builds, validations and row batches wait as long as it takes: they queue nobody. The plan's
  lock note says so.
- **Deadlocks retried** (#87): a transaction rolled back as a deadlock's victim (Postgres
  `40P01`, MySQL `1213`) runs again within the same budget and backoff, where that is safe: a
  whole transaction, a lone statement, a concurrent index build from the drop of its leftover,
  a batch of a batched step in place, a data step's unit with its record (MySQL: only what
  can't have committed anything). Taking the plan's locks up front in a consistent order was
  considered and left out: it doesn't stop deadlocks with applications, which lock in their own
  order (see the design).
- **NOT NULL without a scan under `ACCESS EXCLUSIVE`** (Postgres 12+): `tighten`, `replaces`
  contracts and any column made NOT NULL on its own add `CHECK (c IS NOT NULL) NOT VALID`
  (`<table>_<column>__ruin_not_null`), validate it outside the transaction, then `SET NOT NULL`
  (no scan) and drop the check. NULLs fail the apply and drop the check. A plan that takes
  something away only for a while (a view recreated, a key re-added around a key change, a
  replaced check or index, a rebuild) or runs a data step ahead of a constraint keeps the plain
  `SET NOT NULL` in its transaction instead, as it keeps unique constraints and keys below; a
  plain drop (a `replaces` contract's old column) doesn't count.
- **Unique constraints and primary keys from `CREATE UNIQUE INDEX CONCURRENTLY`** + `ADD
  CONSTRAINT ... USING INDEX` on existing tables (the `concurrently` flag on `AddUnique` and
  `SetPrimaryKey`); a new key's index is built beside the old key and swapped in one transaction.
- **An apply lock on every engine**: `pg_advisory_lock` on the schema and MySQL `GET_LOCK` on
  the database, from before planning to the end of the apply (a second apply waits, then plans
  against what the first left); SQLite's write lock while the apply changes the schema (data
  steps run after it, with foreign keys enforced). Under it,
  `state::apply` checks the database is still as planned, so a walk, a saved plan or a plan made
  elsewhere is refused as stale rather than interleaved. `ruin apply` shows the lock.
- Tested on the live suites (lock timeouts with a long reader, the apply lock with a second
  session, NULLs and duplicates, leftovers of stopped applies), `declared_locks_match_pg_locks`,
  and `ruin-sim` crash injection on Postgres 17.
- *Possible refinements:* the same `lock_wait_timeout` retry for MySQL; a `--lock-wait` limit on
  waiting for another apply; bounding the drop after a failed validation; keeping existing
  concurrent index builds and validations in the transaction when the plan removes something,
  as the new paths do; filtering ruin's `__ruin_not_null`/`__ruin_pkey` leftovers out of `dump`;
  SQLite data steps under the apply lock without holding the application's writes.

## Done: enum value renames

Design: [`design/enum-value-renames.md`](design/enum-value-renames.md). Item 7 of the api-market
backlog: renaming a value was a removal plus an addition, failing on the rows still holding it.

- `renamed_values = { active = "enabled" }` on an `enum` (one-shot, a planning hint like
  `renamed_from`; `values` lists the new name where the old one was). Postgres renames in place
  (`ALTER TYPE ... RENAME VALUE`: instant, defaults follow); MySQL widens the generated check,
  rewrites the rows in batches and narrows it; SQLite rewrites the rows (check suspended inside the
  plan's transaction) and rebuilds with the new check. A `may fail` hazard says old app versions
  writing the old value fail afterwards.
- `rename_values { feature = f, values = { ... }, batch_size = n }` as a lifecycle change on every
  engine: expand admits both values (no row changes); migrate adds a trigger translating writes
  of the old value and rewrites the rows in batches; contract rewrites stragglers and removes the
  old value (on Postgres a type recreation, as for any removed value); expand -> off moves rows
  back. Defaults keep the old value until contract. `feature finish` removes the block.
- Read off the database each time: a rename that ran plans "No changes", and `plan` notes a
  one-shot hint that has run so it can be deleted. Refused: new names not listed, old names still
  listed, chains and swaps, merges (two values to one, or a database with both).
- Constraint pre-checks treat rows the plan rewrites as passing. Tested on SQLite, Postgres 14–18
  and MySQL 8.0/8.4 (a shared fixture, a lifecycle walk with old and new writers, a rollback)
  and through the CLI.
- *Possible refinements:* translating `data` block values per stage; rewriting hand-written
  checks that name the old value.

## Done: roles and grants

Design: [`design/roles-and-grants.md`](design/roles-and-grants.md). Item 5 of the api-market
backlog: the status page's read-only role was a `psql` heredoc in `deploy.sh`, invisible to
`ruin plan` and kept in step by re-running it after every schema step.

- `role "name" { login = true }` and `grant { role = role.x, privileges = ["select"], on =
  [table.a, view.b] }` (table-level `select`/`insert`/`update`/`delete`/`truncate`/`references`/
  `trigger`). Objects switched off by a flag or absent at a stage take their privileges with them.
- Passwords are out of scope: login roles are created without a usable one (MySQL: a discarded
  random password), to be set outside ruin; nothing secret is in files, plans or SQL.
- Roles are the server's, so each database records the roles it manages (`_ruin_meta` key
  `roles`); every other role is left alone. A declared role made by hand is adopted; a managed
  role no longer declared is dropped (DATA LOSS, gated and deferrable) after its privileges here
  are revoked, or released (privileges revoked, kept, not managed) when something outside the
  plan depends on it (`pg_shdepend`; MySQL database/column/routine/global privileges, role
  grants, definers). Superusers, system accounts and ruin's own user are never adopted.
- Privileges compared for managed and declared roles on managed objects; revokes carry a
  `revokes access` hazard. Postgres privileges follow renames and go with dropped views (granted
  again after a recreated view); MySQL's stay on the name (moved on rename, leftovers revoked).
  Postgres 18 `GRANT`/`REVOKE` declare `ACCESS SHARE` (14–17 take no relation lock).
- SQLite leaves the blocks out with a note. `dump`/`init --from-db` write managed roles
  (`schema/roles.hcl`); init lists hand-made roles holding privileges on adopted tables.
- Tested on SQLite, Postgres 14–18 and MySQL 8.0/8.4 (create, grant, revoke, recreated view,
  rename, adopt, release, protected roles, deferred and full drop, locks against `pg_locks`),
  lowering snapshots for both engines, and through the CLI.
- *Possible refinements:* MySQL hosts other than `%`; role attributes and settings; default
  privileges, schema `USAGE`, database `CONNECT`; column privileges.

## Done: table split and merge

Design: [`design/table-split-merge.md`](design/table-split-merge.md). Item 8 of the api-market
backlog: moving columns to another table meant a hand-written `INSERT ... SELECT`, cross-table
triggers and a careful drop.

- `replaces { column = table.users.column.bio, feature = f }` on a column of another table: the
  column moves between two tables keyed one to one (one's primary key a foreign key to the
  other's, `on_delete = cascade`, both required and checked). A split moves parent columns into
  a child table (new, with a table-level `from`, or existing); a merge moves child columns into
  the parent (the child usually `until = f`). The old column is derived when not declared, and
  goes at contract.
- expand copies rows across by key in batches (`CopyAcross`, resumable), and triggers keep both
  copies in step (`sync = "bidirectional"` by default, `"forward"`, `"none"`); without sync,
  migrate copies again; contract drops the triggers and the old columns or table (destructive, per feature);
  expand -> off drops the new structures. A missing child row reads as NULL: child rows are
  created only where there is a value, so the new app version can insert its own.
- Postgres: `AFTER` plpgsql triggers with `ON CONFLICT DO NOTHING`; SQLite: `AFTER` triggers per
  event, re-created around rebuilds of the other table; MySQL: `AFTER` triggers, one way only
  (two-way sync is refused with a message: MySQL forbids a trigger writing the table whose
  statement fired it).
- Refused: transforms across tables, moving key columns, both directions at once, a pair under
  two features. Views reading a moved column read the other table's copy by a correlated
  subquery on the key where theirs is absent, or take a `before` block (#68); constraints don't
  follow (plans warn). `feature finish`
  removes the blocks, the old columns and the `until` table. Out of scope: merging same-shaped
  tables, horizontal splits (archival).
- Tested on SQLite, Postgres 14–18 and MySQL 8.0/8.4 (two fixtures at expand, split and merge
  lifecycle walks with old and new writers and a mid-migration rebuild, a rollback) and through
  the CLI (`--walk` and `feature finish`).
- *Possible refinements:* syncing child key changes; a declared "every parent has a child row"
  mode; rewriting simple views into joins.

## Done: foreign-key cycles between new tables

Design: [`design/foreign-key-cycles.md`](design/foreign-key-cycles.md). Reported by api-market
platform (platform-001): `accounts.owner_user_id -> users` and `users.account_id -> accounts`
applied to existing databases but not from nothing (`dependency cycle in plan`), which blocked
test templates, dev resets and restore tests.

- Tables created in one plan whose keys form a cycle (two tables, three, any ring): Postgres and
  MySQL create them without the fewest keys that close each cycle and add those keys after all
  the tables exist (plain `ADD CONSTRAINT`: new tables need no `NOT VALID`). Other keys stay
  inline. Dropping such tables drops the closing keys first. SQLite keeps the keys inline (it
  checks them as rows change) and orders the tables ignoring them.
- Plans list a `foreign key cycle` linked step per cycle. Existing databases plan as before.
- Tested on SQLite, Postgres 14–18 and MySQL 8.0/8.4 (create and drop fixtures with a pair, a
  ring of three and a self-reference; a lifecycle walk where the closing key is retired), lowering
  snapshots for both engines, and through the CLI (apply from empty, dump round trip).

## Done: rich indexes

Design: [`design/rich-indexes.md`](design/rich-indexes.md). Step 1 of the coverage plan (see
"Next"): the indexes real schemas use after plain ones, which Postgres and MySQL used to refuse.

- `index` blocks take `key` blocks (a `column` or an `expr`, with `desc`, `nulls`, `opclass`,
  `collation`, `prefix`), `using` (btree, hash, gin, gist, brin, spgist, fulltext, spatial),
  `include`, `where` and `nulls_distinct`. `columns = [...]` stays for plain keys; `dump` writes
  whichever form fits.
- Each dialect declares what it can build (`Dialect::index_support`), checked before planning
  with an error naming the index and the property: Postgres everything but prefixes (`INCLUDE`
  from 11, `NULLS NOT DISTINCT` from 15); MySQL expression, descending and prefix keys, fulltext
  and spatial (not `hash`, which InnoDB silently builds as a b-tree); SQLite expression keys,
  partial indexes, descending keys and collations.
- Introspection reads all of it on every engine (Postgres catalogs, MySQL `STATISTICS`, SQLite
  `index_xinfo` plus the stored `CREATE INDEX` for expressions and `WHERE`). Still refused:
  Postgres access methods from extensions (`bloom`, `rum`), MySQL invisible indexes.
- Expressions and predicates are recorded in `_ruin_meta` as written and as rendered (like
  defaults and checks), so engine rewrites don't churn; renames rewrite them.
- Unique index pre-checks count duplicates over expressions, within the predicate, and with NULLs
  equal for `NULLS NOT DISTINCT`. Unique indexes with expressions or a predicate are not keys a
  foreign key can use.
- MySQL: lock claims checked by forcing each algorithm on 8.0 and 8.4 (unique functional indexes
  copy the table; other functional, fulltext and spatial indexes block writes; a spatial index
  makes every change on its table block writes). Functional indexes are dropped and recreated
  around renames of the columns they read, which MySQL otherwise refuses.
- Tested by the `rich_indexes` (shared keys plus per-engine `to.<dialect>.hcl`) and
  `index_expression_rename` fixtures on SQLite, Postgres 14–18 and MySQL 8.0/8.4, SQLite rebuild
  and pre-check tests, a Postgres `NULLS NOT DISTINCT`/partial pre-check test, and HCL tests.

## E1–E5, expand/migrate/contract

Design: [`design/expand-migrate-contract.md`](design/expand-migrate-contract.md).

- **E1** (done): lifecycle features with `from`/`until`, a stage per environment recorded in
  each database, the one-step rule, `NOT NULL` relaxed until contract with other constraints
  following their columns, `backfill` at expand and migrate, labelled plans, `ruin features`,
  and `ruin feature finish`. Example: `examples/rename-column`.
- **E2** (done): batched, resumable backfill (primary key or row id, skipping NULL sources,
  per-batch commits on Postgres), checks before contract tightens columns, and apply reporting
  rows backfilled. Since #32, backfills, table-move copies and enum value rewrites walk the
  table by key (keyset batches, linear in the table's size; the repeated `LIMIT` statement only
  for keyless tables on Postgres/MySQL), with `--batch-pause` / `batch_pause` between batches and
  progress on stderr.
- **E3** (done): dual-write sync triggers (`from { sync = "bidirectional" | "forward" }`) for
  Postgres and SQLite, plus views switched automatically between old and new columns (output
  names kept, written into the files by `feature finish`),
  closing E1's stale-copy gap; restored after SQLite rebuilds. `NOT NULL` stays relaxed, since
  SQLite triggers can't fill a row before the check. Early `NOT NULL` on Postgres is a possible
  refinement.
- **E4** (done): shorthands `replaces` (rename, or replace with a transform via `using`) and
  `tighten` (add `NOT NULL`), both handled by `feature finish`. Instant renames now rewrite check
  expressions, so checks no longer churn. Views are recreated only when a column's type changes,
  not its nullability. Example: `examples/shorthands`.
  - Splitting a table: done later, see "Done: table split and merge".
- **Usability** (done): one keyword names the feature everywhere (`from { feature = ... }`,
  `replaces`/`tighten { feature = ... }`, `until = ...`), each with a single form;
  `ruin feature set` / `ruin feature advance` write the stage into ruin.toml and apply it
  (restoring the file if the apply fails or is declined); `--allow-destructive=<feature>`
  approves only that feature's data loss; `replaces` carries the old column's unique
  constraints, indexes, checks and foreign keys over to the new column (`carry_constraints =
  false` opts out), and `feature finish` writes them out.
- **E5** (optional, Postgres only): versioned view schemas.

## Done: check changes on live tables

From a team on a live system: a widened `IN` list was planned as a drop and an add far apart,
both "may fail"; on Postgres the add scanned the table under `ACCESS EXCLUSIVE`, and on MySQL
the table ran without the check between the two statements.

- A check whose expression changes under the same name is one `ReplaceCheck`, run with the
  other additions (after column changes on its table). It falls back to drop + add when the old
  expression reads a column being dropped or retyped, or either expression doesn't parse.
- **Widening** (`checks::widens`): one plain column against string or number literals (`IN`,
  `OR` chains of `=`, Postgres' stored `= ANY (ARRAY[...])` through casts to unbounded
  text/varchar, MySQL `_utf8mb4` introducers), where the new list contains the old one. Plans
  say `~ widen check` with no hazard (counted under "to change"); anything else is
  `± replace check` with "may fail" ("to replace"). NULL in a list, `NOT IN`, qualified
  columns, functions, other casts, escapes or trailing tokens are not recognised; quoted and
  bare names match only when certainly the same column on every engine. Compared as written,
  then in the dialect's normalised form if that keeps literals' case (MySQL's doesn't). Saved
  plans recompute the flag, so editing the file can't hide the hazard. Also used by the SQLite
  rebuild hazard (replacing `views::in_list_widens`, which missed `OR` chains).
- **Postgres** (10+): checks added to, or replaced on, existing tables, and new foreign keys on
  existing tables, are added `NOT VALID` (a brief lock) and validated outside the plan's
  transaction (`VALIDATE CONSTRAINT` doesn't block writes; inside the transaction the `ADD`'s
  `ACCESS EXCLUSIVE` lock would be held through the scan). A replacement adds the new
  expression under `<name>__ruin_new`, validates it, then drops the old one and renames the
  new one in one transaction: the table is always covered by a validated check. Rows that fail
  validation make it drop the new constraint again (a `NOT VALID` constraint still checks new
  writes) and the apply fail with a message, leaving the old check. A leftover `NOT VALID`
  check or key (validation cancelled or timed out) is read as absent, like an INVALID index,
  and the next plan drops it first. *Trade-off:* like concurrent index builds, such a plan is
  not one transaction: what ran before the validation stays applied if it fails.
- **MySQL**: one `ALTER TABLE ... DROP CHECK c, ADD CONSTRAINT c CHECK (...)` (8.0 and 8.4),
  so the table never runs without the check. Around a column rename MySQL refuses while the
  check exists, the replacement is split back into drop before and add after.
- **SQLite**: still a table rebuild.
- *Possible refinements:* other widenings (a looser bound, `x > 0` to `x >= 0`); a leftover
  `NOT VALID` constraint that the schema no longer declares is not dropped (it is invisible to
  ruin, like an INVALID index).

## M4: MySQL and Postgres extras

Done:

- **MySQL 8.0.19+ dialect and driver** (`ruin-mysql`, the `mysql` Cargo feature):
  - Covers introspection, `MODIFY COLUMN` alters, batched backfills via `UPDATE ... LIMIT`,
    sync triggers (`BEFORE` triggers with `<=>`), and the `_ruin_meta` table.
  - Engine differences handled: unique constraints are the same object as unique indexes, the
    indexes MySQL creates for foreign keys are skipped, and expressions MySQL decorates
    (charset prefixes, backticks) are normalized.
  - MySQL refuses to rename a column a check uses, so ruin drops and recreates the check around
    the rename.
  - Indexing `TEXT`/`BLOB`/`JSON` is rejected with a clear message.
  - Plans warn that MySQL DDL isn't transactional.
  - The shared suite runs on MySQL 8.0 and 8.4 (`scripts/test-mysql.sh`, CI).
- **Enums enforced without native enum types:** SQLite and MySQL get a generated
  `CHECK (col IN (...))` per enum column.
- **Postgres `CREATE INDEX CONCURRENTLY`** (and `DROP INDEX CONCURRENTLY`) for indexes on
  existing tables, clearing any INVALID leftover from a failed build.

Deferred:

- Postgres functions, triggers (other than ruin's own) and row-level security.
- Standalone sequences.
- Schemas other than `current_schema()` (Postgres), and databases (MySQL).
- Per-dialect options and the `dialect "postgres" {}` HCL block.
- MariaDB, which is refused rather than half-supported (planned as its own dialect, "Next" 7).
- MySQL column comments, per-column collations, invisible columns and invisible indexes:
  refused unless ignored, for now (fulltext, spatial, prefix and descending indexes are
  supported, see "Done: rich indexes"). Table options
  (engine, default collation) and user triggers are not read at all.
- MySQL `AUTO_INCREMENT` on a column that only a secondary index keys: `CREATE TABLE` fails,
  because indexes are created after the table.

## Done: generated columns

Design: [`design/generated-columns.md`](design/generated-columns.md). Issue #35, from the design
review of 2026-12-01: generated columns used to be refused (hardening, above).

- `column` blocks take `generated = sql("...")` and `virtual = true` (stored by default, the kind
  every engine has). Postgres `GENERATED ALWAYS AS (...) STORED` from 12 and `VIRTUAL` from 18
  (refused before, naming the version); MySQL and SQLite `VIRTUAL` and `STORED` (SQLite 3.31+).
  ruin always writes the kind. `validate` refuses a default, `identity`, primary key membership,
  an expression reading an unknown column, `data` rows giving one, and a sync trigger reading
  or writing one (`replaces` into or out of one; a `backfill` without `sync` may read one);
  on MySQL, the foreign keys it refuses around generated columns (referential actions on a
  stored generated column's base columns, keys on virtual columns; found by `ruin-sim`).
- Introspection reads them on every engine (Postgres `attgenerated` and `pg_attrdef`, MySQL
  `GENERATION_EXPRESSION`, SQLite `table_xinfo` plus the stored `CREATE TABLE`, including the
  short `AS (...)` form). The `_ruin_meta` expressions record gains `generated` (as written vs.
  as stored), and both sides compare through the check normalization.
- A stored column turning plain keeps its values (Postgres 13+ `DROP EXPRESSION`, MySQL
  `MODIFY`, SQLite rebuild); a virtual one on Postgres 18/MySQL is dropped and re-added empty
  (DATA LOSS, deferrable). Any other change to a generated column (expression, stored/virtual,
  type, nullability), and a column turning generated, is a drop and re-add (`± replace`),
  generated columns reading it included; indexes, unique constraints, checks and foreign keys on
  it are carried across (uniques and NOT NULL pre-checked by computing the new expression), and
  views reading it recreated. Dropping one
  is not DATA LOSS (and isn't deferred by `--apply-non-destructive`); a plain column turning
  generated is. A stored column added to a table carries a `table rewrite` hazard (Postgres
  rewrites, MySQL copies, SQLite rebuilds); a virtual one is metadata only.
- Ordering: added after (dropped before) the columns its expression reads change; a type change of
  a column it reads replaces it around the change (Postgres refuses otherwise); MySQL, which
  refuses to rename a column a generated column reads, gets it dropped before the rename and
  added back after. SQLite rebuilds copy only plain columns. A sync trigger into or out of a
  generated column is refused; Postgres refuses generated columns reading one another and keys
  or indexes on virtual columns.
- `ruin dump` / `init --from-db` write them and plan clean (`ignore` entries for them are gone).
- Tested on SQLite, Postgres 17/18 and MySQL 8.4 (a fixture on every engine, with virtual
  columns on SQLite and MySQL; a hand-made database adopted and re-applied, virtual on
  Postgres 18), through the CLI (`init --from-db`, apply), and by `ruin-sim`'s
  `AddGeneratedColumn` edit.
- *Possible refinements:* in-place expression changes (Postgres 17 `SET EXPRESSION`, MySQL
  `MODIFY` on virtual columns); turning a column generated without losing its values.

## Next (backlog, in order)

Coverage: what ruin refuses or defers today, plus two more engines (decided 2026-11-08).

1. ~~Rich indexes~~ (done, above).
2. Constraint and column gaps: deferrable foreign keys and unique constraints, `MATCH FULL`,
   exclusion constraints, domains, precise types (`timestamp(p)`, arrays, `timetz`) instead of
   `native(...)`, column and table comments on every engine, MySQL collations and invisible
   columns, and the MySQL `AUTO_INCREMENT`-on-a-secondary-index ordering bug.
3. SQL Server (`ruin-mssql`, via `tiberius`): 2019, 2022 and 2025, tested in Docker in CI.
4. Schemas other than the default (Postgres schemas, MySQL databases, SQL Server schemas).
5. Postgres functions, triggers, row-level security policies and standalone sequences.
6. Partitioned, unlogged and inherited tables.
7. Per-dialect options and the `dialect {}` block, MySQL table options, and MariaDB as its own
   dialect.

From real use (nible: a small SQLite database built by scripts and shipped inside an app,
migrated v1 -> v2 with `ruin apply`; feedback 2026-11-09). Ahead of step 2, in this order:

1. ~~**SQLite rebuilds keep rowids.**~~ Done: a rebuild copies `rowid` too, unless the new
   table's key is the rowid. Before, a rowid table without an `INTEGER PRIMARY KEY` got new
   rowids, and anything holding them (an FTS5 external-content index, the application) silently
   pointed at the wrong rows.
2. ~~**`validate` without a resolvable URL**~~ Done: `validate --dialect`, or `dialect = "..."` on
   the environment in `ruin.toml` (it must agree with the URL when the URL says).
3. ~~**FTS5 and R-tree tables.**~~ Done ([`design/virtual-tables.md`](design/virtual-tables.md)):
   `virtual_table` blocks pass the module and arguments through, shadow tables are hidden, an
   external-content index is created after its table and filled, and `validate` checks the
   content table and its columns. A rebuild of the content table keeps rowids (item 1), so the
   index stays valid.
4. ~~**`apply --no-state`**~~ Done: removes `_ruin_meta` and `_ruin_features` after the
   apply, for databases built from scratch and shipped; refused with lifecycle features or data
   steps, which need them.
5. **Data tools** ([`design/data-tools.md`](design/data-tools.md)): `ruin data diff A B` (rows
   matched by key, or as a multiset with surrogate ids ignored; counts per table and column with
   examples; JSON; exit 1 on differences), then `assert` blocks with `ruin check` (queries that
   must return no rows, or a pinned `expect = N`; `--list --json` so other test suites share
   the rules), then `ruin fingerprint` (order-independent data and schema hashes per table).
6. **`COLLATE` on columns** (`COLLATE NOCASE` on SQLite, collations elsewhere): folded into
   coverage step 2.

In parallel: simulation testing (`ruin-sim`, design in
[`design/simulation.md`](design/simulation.md)), seeded randomized runs asserting ruin's
invariants on SQLite, Postgres and MySQL. Done: application writes during apply (at commit
points, and truly concurrent with `--threads`), crash injection, dump round trips, views and
enums (value adds, removals and one-shot renames), lifecycle stages (`replaces`, table
splits, `tighten`, `rename_values` through advance, rollback, walk and finish, with old- and
new-version writers between stages). Next: table merges, more edit kinds,
writes between backfill batches, shrinking and coverage marks. A workflow runs it on all
three engines and files an issue for each distinct failure (by hand while the repository is
private, to save Actions minutes; daily once it is public).

The api-market retrospective's backlog (from a multi-engineer team using ruin on a simulated
live system) is done; see the "Done" sections above.

Out of scope by design: data changes with side effects (events, emails, external calls),
cryptographic re-keying, business-rule migrations and archival jobs belong in the application;
ruin's part is ordering and verification (data steps, above).

## Known limitations

- Constraint pre-checks skip constraints on columns the plan adds ("checked when applied"),
  though a new column's values are known (its default): a unique index over it, or a foreign key
  from it, fails at apply (rolled back) instead of before. Found by `ruin-sim`.

- Postgres planning refuses what ruin does not model yet, unless an `ignore` rule covers it,
  naming the object and property:
  partitioned, inherited and unlogged tables; domain-typed columns; indexes using an access
  method from an extension (`bloom`, `rum`); deferrable, `MATCH FULL` and cross-schema foreign
  keys; deferrable, `INCLUDE` or `NULLS NOT DISTINCT` unique constraints and primary keys (unique
  indexes support both); and exclusion constraints. Column types the neutral set can't hold exactly
  (arrays, `timestamp(3)`, `time with time zone`) are kept as `native(...)`.
- Postgres `serial` columns are read as `identity = true`; `GENERATED ALWAYS AS IDENTITY` is
  read as `identity = true` too, and ruin creates identity columns `BY DEFAULT`.
- The cast classification is dialect-neutral and cautious: MySQL in strict mode refuses some
  conversions it lists as lossy (string truncation), and `bool -> int` is "may fail" although
  it never fails. A per-dialect refinement can go behind a `Dialect` hook.
