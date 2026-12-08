# Data steps

Status: **implemented** (`step` blocks: run-once SQL, batched `set` updates, verify-only gates;
attached to the next apply, a lifecycle stage or an on/off feature; recorded per database;
`before = [...]` to run ahead of the constraint a step prepares the data for; on SQLite,
Postgres and MySQL).

## Problem

A team of four ran ruin on a live system. Their one consistent complaint: one-off data changes
(backfill an owner column, normalise emails, retire a catalogue row) had no home. They lived in
an app `seed` command, with no ordering relative to lifecycle stages and no record of having run.
Alembic, sqlx and Flyway users get that from data migrations.

ruin's part is **ordering and verification**: when a change runs relative to the schema and a
lifecycle feature's stages, that it runs once per database, and that the data is in the state
the next stage needs. Business transforms with side effects (events, emails, external calls,
re-keying) stay in the application; ruin can still gate a stage on their result.

## Prior art

- **Alembic / Django data migrations, sqlx, Flyway**: imperative scripts numbered with the
  schema migrations, recorded in a table, run once. ruin has no migration numbers; steps are
  named and ordered by the schema's own lifecycle instead.
- **Rails `after_party`, `data-migrate`**: run-once tasks recorded in a table, decoupled from the
  schema. No verification, no stage gating.
- **pgroll**: no data steps beyond its column backfills.

## Syntax

```hcl
# 1. Run-once SQL: on the next apply.
step "retire_payments_request" {
  description = "Retire payments.request (D-021)"
  sql = <<-SQL
    UPDATE capabilities SET status = 'retired' WHERE slug = 'payments.request'
  SQL
}

# 2. A batched in-place update, when a lifecycle feature enters a stage.
step "backfill_owners" {
  feature    = owner_split.migrate
  table      = table.accounts                 # or "accounts"
  set        = { owner_id = sql("(SELECT id FROM users WHERE users.account_id = accounts.id LIMIT 1)") }
  where      = sql("owner_id IS NULL")        # optional
  batch_size = 500                            # default 1000 (lifecycle::DEFAULT_BATCH_SIZE)
  verify     = sql("SELECT count(*) = 0 FROM accounts WHERE owner_id IS NULL")
}

# 3. Verify only: the application does the transform; ruin won't move on until it holds.
step "receipts_reissued" {
  feature     = receipts_v2.migrate
  verify      = sql("SELECT NOT EXISTS (SELECT 1 FROM receipts WHERE version = 1)")
  description = "Run `tessera-api reissue-receipts` in each env first"
}

# Ordering: after other steps; otherwise by name.
step "notify_owners_table" {
  after = [step.backfill_owners]
  sql   = "UPDATE accounts SET notified = FALSE WHERE notified IS NULL"
}

# 4. Data work before DDL: clear the duplicates, then add the key, in one apply.
step "dedupe_emails" {
  sql = <<-SQL
    UPDATE users SET email = NULL
    WHERE id NOT IN (SELECT keep FROM (SELECT min(id) AS keep FROM users GROUP BY email) k)
  SQL
  before = [unique.users_email_key]
}
```

- Exactly one of `sql` (any SQL, any number of statements), `set` (with `table`; values are
  `sql("...")` or literals), or neither, which makes a verify-only step (then `verify` is
  required). `where` and `batch_size` go with `set`.
- `feature`: `<lifecycle feature>.<expand|migrate|contract>` (the stage is required: it is when
  the step runs), or an on/off feature's name. No `feature`: the next apply.
- `verify`: a query returning one boolean (`sql("...")` or a string). Written for Postgres it
  must be a real boolean (`count(*) = 0`, `NOT EXISTS (...)`); SQLite and MySQL accept 1/0.
- `after = [step.x]`: x runs first. Unknown names and cycles are errors (also in `ruin
  validate`).
- `before = [unique.x, index.y, check.z, foreign_key.w]`: the constraints and indexes the step
  prepares the data for (see [Before the schema changes](#before-the-schema-changes)). Each must
  be declared on some table (at any stage); a verify-only step cannot have `before`.
- A `set` step due at the environment's stage is checked against the schema there: its table
  and columns must exist. Its SQL is not parsed.

## Semantics

### Identity and records

Each step that runs is recorded per database in `_ruin_meta` under `step:<name>`: a fingerprint
of its definition, when it started and finished, rows changed, batches, and (while a batched
step is in progress) the key of the last committed batch. **A recorded step never runs again**,
with one exception: a step ahead of a constraint that then failed to go in is reopened and runs
again (see [Before the schema changes](#before-the-schema-changes)).

The fingerprint covers what the step does: its SQL, or its table, assignments and `where`. Not
its description, `after`, `feature`, `batch_size` or `verify`, which can change after it ran
without making it another step. If the definition changed after the step ran, plans print

```
Warning: step retire changed after it ran on this database (2026-11-02 10:00 UTC); it will not
run again. Give it a new name to run the new SQL.
```

and never rerun it. Records are part of the planned state's fingerprint, so a saved plan goes
stale if a step runs in between.

### When a step runs

Status per database, from the step's trigger, the target stage (`ruin.toml`, `-F`), the stage
the database recorded, and the step's record (`ruin_core::steps::status`):

| Trigger | Runs | Before that |
|---|---|---|
| none | on the next apply | |
| `feature = flag` | once the flag is on | waiting |
| `feature = f.S` | when the apply targets S: entering S, or while at S (a step added later) | waiting |

- **After everything else.** Steps run after the plan's DDL, backfills and reference rows have
  committed, so columns added at expand exist and are backfilled when a step at expand runs.
  Steps run in `after` order, then by name; a step whose `after` step has not run (and does not
  run in this plan) waits.
- **Before the schema changes.** A step whose `before` names a constraint or index that the
  plan adds to a table that already exists runs ahead of it: just before the operation that
  adds it, with the plan's statements split there. Only what that operation needs (the
  columns of the constraint, say), the checks guarding the plan and the steps it runs after
  stay ahead of the step; everything else in the plan moves after the operation, into one
  transaction with it where DDL is transactional (SQLite, Postgres), so a failing constraint
  rolls the rest back too (on Postgres the constraint is then added in the transaction too,
  not built concurrently, see [lock-safety.md](lock-safety.md)). On SQLite the apply's write
  lock is released around the step, so it runs as any data step does, with foreign keys
  enforced and their `ON DELETE` actions firing; once the lock is retaken the schema is checked
  again, and a change made meanwhile (another apply, or DDL the step itself leaves behind, such as
  a helper table) refuses the rest of the plan and reopens the step (see
  [lock-safety.md](lock-safety.md)). What stays ahead commits first: the plan notes that it commits in
  parts there, and the step's line says so. Its SQL sees the tables as the plan has left them
  up to that point (a `sql` step mentioning a column the plan adds only later gets a note). This is the dedupe-then-unique case:
  one apply. The step commits on its own (a batched `set` batch by batch), so there is a short
  window between the clean-up and the key in which a duplicate can still arrive; the key then
  fails and the apply stops. The constraint pre-check (`ruin plan`'s "Constraint pre-checks")
  reports such a constraint as checked when applied, since the step changes the rows first.
  - Where the plan does not add the constraint to an existing table (a new table, or the
    constraint is already there), the step runs after the schema changes as usual.
  - **It waits for its constraint.** While the database has none of the constraints the step
    names and the plan adds none of them (a key gated off by `enabled`, or by a later lifecycle
    stage), the step waits rather than running and being recorded: a clean-up run long before
    its key would let duplicates back in.
  - **Reopened when its constraint fails.** If the changes after it fail on a constraint the
    step prepares, the step's record becomes `reopened`. Which failures count: with a `verify`,
    the step decides (checked right after the failure: reopened when it no longer holds, done
    when it does); without one, the engine's error must name the constraint as a whole word,
    or list exactly the columns of a unique key (SQLite, also under a rebuild's temporary
    table), or name the foreign key as `table(columns) -> parent` (SQLite's commit check). Without
    a verify, a constraint failing for other reasons (a lock timeout, a deadlock, a lost connection) leaves
    the step done. The next apply runs it again before the constraint,
    over the rows its first run changed: plans show `! runs again: ...`, and `ruin features
    --live` says `pending (runs again)`. A failure anywhere else leaves it done. So **write
    before-steps to be safe to run twice** (a clean-up that finds nothing the second time, not
    `cents = cents * 100`).
  - A `set` step must update columns that exist at that point: on SQLite, a table rebuild that
    adds the column and the constraint in one go is refused (apply the column first).
  - It cannot be `after` a step that runs later in the same plan (an error naming both).
- **Leaving a stage.** A move out of S (forward) requires every step attached to S to be done:
  a `sql`/`set` step that has not run (say, added after the database reached S) refuses the
  move at plan time, naming the step and saying to apply at S first.
- **Skipping a stage** (`--allow-skip`, or an empty database, where skips are allowed) skips
  its steps: they are shown as skipped, never run, and not recorded. A database created at
  contract has nothing to migrate.
- Waiting, done and skipped steps are not changes; pending steps are (`plan --detailed-exitcode`
  exits 2).

### verify

- A `sql` step runs its SQL, then `verify`, then writes its record, in one transaction: a false
  verify rolls the step back, and the apply fails without recording it.
- A `set` step runs `verify` after its last batch, in a transaction with the final record. A
  false verify fails the apply and leaves the step in progress (its batches stay committed);
  the next apply resumes after the last batch (normally finding no rows) and checks again.
- **Gate.** For a step attached to a lifecycle stage, `verify` is also checked when the feature
  leaves that stage (forward): the plan's first operation is `? verify step <name>`, run against
  the database at plan time (listed under "checks fail" with the step's description) and again
  at apply, before anything changes. `feature advance --plan-only` shows the gate and that it
  fails ("To apply: these checks must pass first").
- **Verify-only steps** are done when their verify first holds at such a check, and recorded
  then. Without a lifecycle stage (no `feature`, or an on/off one) a verify-only step is checked
  on the next apply, which is refused until it holds.

All verifies are wrapped as `SELECT CASE WHEN (<verify>) THEN 1 ELSE 0 END`, so a NULL result
counts as false and each engine's boolean spelling doesn't matter.

### Batching and resuming (`set`)

```sql
SELECT "id" FROM "accounts" WHERE "id" > :after AND (owner_id IS NULL) ORDER BY "id" LIMIT 500;
UPDATE "accounts" SET "owner_id" = (...) WHERE "id" > :after AND "id" <= :last AND (owner_id IS NULL);
```

- Keyset batching by primary key (row values for composite keys): read the next batch's keys,
  update the rows up to the last of them. Each batch is its own transaction together with its
  progress record (last key, rows, batches), on every engine, so an interrupted apply resumes
  after the last committed batch rather than starting over. A step that ran to the end is done.
- Without a primary key: SQLite walks `rowid`, which updates keep. Postgres' `ctid` changes on
  update and MySQL has no row id, so there a step without `batch_size` runs as one `UPDATE` (one
  transaction with its record), and one with `batch_size` is refused at plan time.
- An interrupted step whose definition changed since starts over (with a warning).
- Key values are carried as text and written back as literals (bare for integer keys).

### Transactions

| | SQLite | Postgres | MySQL |
|---|---|---|---|
| `sql` step + verify + record | one transaction | one transaction | one transaction for DML; DDL inside the SQL commits on its own (plans note it) |
| each `set` batch + progress | own transaction | own transaction | own transaction |

Steps run after the plan's own transaction(s) commit. A step ahead of the schema changes splits
the plan: the statements before it (what its constraint needs) commit, the step runs in its own
transaction(s), then the rest. If the rest fails on the step's constraint, the step is reopened
(its data changes stay) and the next apply runs it again before retrying the changes. A failing step fails the apply and leaves
the lifecycle stages unrecorded, so the next apply makes the same move again: schema changes are
already done, backfills only fill what is missing, finished steps are skipped, and the failed
one runs (or resumes).

### Safety

- Plans show steps as `> run step <name>` with a `! writes data: ...` line. Steps are not
  destructive: plain `apply` and `--apply-non-destructive` run them.
- **Exception:** a `sql` step whose SQL uses `DELETE`, `TRUNCATE` or `DROP` as a keyword (found
  by tokenizing, so strings and comments don't count; no SQL parsing) is a `DATA LOSS` change:
  plain `apply` refuses it, `--apply-non-destructive` defers it (and steps after it), and
  `--allow-destructive=<feature>` approves it when it is attached to that lifecycle feature.
- When `--apply-non-destructive` holds a feature back at migrate (its contract drops deferred,
  so contract is not recorded), the steps attached to its contract stage, and steps `after`
  them, are deferred too, listed with the reason. The apply that completes the move runs them.
- Plans list the steps they do not run and why (waiting, skipped, a gate pending).

## Lifecycle integration

- `ruin features` lists the steps per environment: `due`, `waiting`, `gate`; with `--live`,
  from each database's records: `pending`, `interrupted after batch N`, `done <time>` (`(changed
  since)`), `skipped`, and for gates whether the verify holds now (`verify holds` / `blocked by
  verify`).
- `ruin feature set/advance --plan-only` shows the steps the move would run and its gates.
- `ruin feature finish f` deletes the `step` blocks attached to f (they have run everywhere by
  then; their records stay in the databases) and drops them from other steps' `after`.
- `ruin diff FROM TO` counts FROM's steps as run.
- `ruin dump` and `init --from-db` never write steps.

## Implementation

- `ruin_core::steps`: the model (`DataStep`, `Trigger`, `Action`, `StepRecord`), ordering,
  fingerprints, status, planning (`steps::plan`, called by the planner after the row operations)
  and running (`steps::run`).
- Logical operations `RunStep` (appended last, or with `before_ddl` placed just before the
  operation adding its constraint) and `VerifyStep` (prepended; lowered to a `Check` step). `state::apply` runs
  the plan's statements in parts, cut at each `before_ddl` step. `RunStep` lowers to `StepKind::Data` statements, shown in the plan's SQL and
  checked by saved-plan re-derivation, but executed by `state::apply` after `Database::execute`,
  through two driver methods: `run_step_unit` (SQL, check and record in one transaction) and
  `read_meta_prefix`.
- `Schema::steps` (desired) and `Schema::step_records` (current, read by `state::current_state`).
- `ruin_hcl::steps` parses and checks the blocks; `edit::finish_feature` removes them.

## Non-goals

No down or rollback steps (write a new step), no side effects, no application-language hooks,
no SQL parsing beyond spotting deletes.

## Possible refinements

- A `--rerun=<step>` escape hatch (today: rename the step).
- Batching tables without a primary key on Postgres and MySQL by a unique not-null column.
- Running a step at a stage after it was skipped (today: a new step at a later stage).
