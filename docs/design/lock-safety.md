# Lock safety: lock_timeout with retry, scan-free NOT NULL and unique, and an apply lock

Issue #31, from the design review of 2026-12-01. ruin's pitch is zero-downtime changes, and
plans already said what each statement locks ([plan-explanations.md](plan-explanations.md)),
but four things still let one apply stall a table or race another:

1. A Postgres statement that waits for `ACCESS EXCLUSIVE` behind a long transaction queues
   every later query on the table behind it, for as long as that transaction lasts. Plans said
   so in a note; apply did nothing about it.
2. Every `tighten` and `replaces` contract made a column NOT NULL with a plain `SET NOT NULL`:
   a scan under `ACCESS EXCLUSIVE`.
3. Unique constraints and primary keys added to existing tables built their index under
   `ACCESS EXCLUSIVE`.
4. Nothing kept two applies apart: two CI jobs could interleave their statements. Saved-plan
   fingerprints catch a database that changed before an apply starts, not during it, and a
   `--walk` (one plan per stage, each made after the last is applied) has no saved plan at all.

## 1. `lock_timeout` with retry (Postgres)

Every transaction of a plan runs under `lock_timeout`. Just before its first statement that
holds others up (`LockTimeout::holds_up`: a rewrite, scan or index build under a lock that
blocks reads or writes) it takes, in one statement, the table locks of that statement and of
every one after it (`LOCK TABLE t IN <mode> MODE` for each table that exists then: a renamed
table under its old name; views too, see below). A wait longer than the timeout fails with `55P03 lock_not_available`; the driver
rolls back, which lets the queued queries through, pauses (1s, 2s, 4s, ... at most 30s), and
runs the transaction again, up to the retry count. Giving up fails the apply with the server's
message plus how many attempts were made and what to do (find the long transaction in
`pg_stat_activity`, or raise the limits).

Two reviews shaped this. Bounding every statement as it came rewrote a table once per attempt
when a later statement timed out (`ACCESS EXCLUSIVE` held through each rewrite). Taking every
lock before the first statement instead held a `tighten` contract's `ACCESS EXCLUSIVE` through
its NOT NULL verification scan, which lets writes through. Taking them just before the first
statement that holds others up does neither: a scan that lets writes through still runs before
the locks of what follows it, and a timeout can only strike before a long statement under a
blocking lock. One after it means a lock no statement declares: rare, and still bounded.

Views are found by OID (`to_regclass`, `relkind = 'v'`) and locked on their own. `LOCK TABLE`
on a view locks every relation it reads in the same mode, so `ACCESS EXCLUSIVE` (a `DROP VIEW`)
would stop reads of tables the plan doesn't touch. That mode is taken instead with `ALTER VIEW v
OWNER TO` its current owner: Postgres skips an owner change to the same role, but takes the lock
any `ALTER VIEW` does, on the view alone (checked against `pg_locks` in
`views_are_locked_up_front_without_what_they_read`). Weaker view locks (`ACCESS SHARE`, a
`GRANT` on 18) use `LOCK TABLE`: the same mode on what the view reads makes nothing wait but
`ACCESS EXCLUSIVE`. Before #55 views were left to their statements, so a view statement after a
rewrite in the same transaction could time out and run the rewrite again.

- *Visible as DDL:* the no-op is a DDL command. `ddl_command_start`/`ddl_command_end` event
  triggers fire for it and `pg_event_trigger_ddl_commands()` reports an `ALTER VIEW`, once per
  attempt (retries included): pgaudit, DDL replication and schema-cache reloads (PostgREST) see
  it.
- *Refused:* when the role isn't the view's owner (`insufficient_privilege`) or an event trigger
  raises (`raise_exception`), the statement's subtransaction rolls back and the view is left to
  its own statement, as before #55. A lock timeout is not caught.

A statement outside a transaction runs under the timeout when its lock makes reads or writes
wait for more than the rows it changes (`LockTimeout::bounds`), else with none. The timeout is
always set (to 0 too), so a role's or database's own `lock_timeout` doesn't apply instead.

*Cost:* a later statement's lock is held from the first statement that holds others up. Plans
say so: with `Capabilities::locks_up_front`, "Locks held until their transaction commits" counts
later operations' locks held through long statements from that point.

- Defaults: `--lock-timeout 2s`, `--lock-retries 5` (`--lock-timeout 0` waits as long as it
  takes, as before). The flags are on `apply` and on the `feature` commands that apply.
- Statements that let reads and writes through wait as long as it takes: `CREATE INDEX
  CONCURRENTLY` and `VALIDATE CONSTRAINT` queue nobody while they wait (their `SHARE UPDATE
  EXCLUSIVE` conflicts only with other schema changes and `VACUUM`), and both can wait a long
  time for old transactions by design. Batched backfills and data steps take row locks only,
  which queue only writers of the same rows. A retry there would also be harder: a timed-out
  concurrent build leaves an INVALID index behind.
- What is retried is a commit unit (a transaction, or one statement outside one): units before
  it stay committed, as they would after any failure. Deadlocks are retried the same way (see
  below). Each retry is
  printed on stderr as it happens, and counted in `ExecReport::lock_retries` ("Waited longer
  than the lock timeout N time(s)" after the apply).
- Plans show it in the Postgres lock note, under the locks: "ruin apply takes each transaction's
  locks first, each wait bounded by lock_timeout (--lock-timeout, 2s by default); one that times
  out rolls back before anything is done, lets the queue through and is tried again after a
  pause (--lock-retries, 5 by default)".
- The validation of a `NOT VALID` constraint drops it again under `ACCESS EXCLUSIVE` when rows
  fail; that drop is declared as a note on the validation's lock (it can't be declared as a lock:
  it is not taken when the validation passes) and is not bounded.
- The apply lock (below) is waited for with `lock_timeout = 0`.
- Not for MySQL (yet): `lock_wait_timeout` bounds metadata lock waits the same way, but
  MySQL's DDL commits statement by statement and some statements are not safe to run twice
  after a partial failure; a separate change.

### Deadlocks (issue #87)

A plan's transaction takes its locks one statement at a time, so an application transaction
touching the same tables in another order can deadlock it: the plan renames `p.x` (`ACCESS
EXCLUSIVE` on `p`) and then waits for `q`, which the application has written; the application
then inserts into `c`, whose foreign key check waits for `p`. After `deadlock_timeout` (1s by
default) Postgres rolls one of them back with `40P01 deadlock_detected`. Before #87 an apply
chosen as the victim failed (cleanly, but for good). Now it is handled like a lock timeout:

- *Where it is retried, and from where.* Lock timeouts and deadlocks share the retry budget
  (`--lock-retries`), the backoff and the stderr line ("step #N deadlocked with another
  transaction and was rolled back; trying again in 1s (retry 1 of 5)"); giving up says how many
  attempts were made, that the last deadlocked, and that it rolled back. Counted in
  `ExecReport::deadlock_retries` ("Rolled back as the victim of a deadlock ... N time(s)").
  - A *transaction* (any number of statements, including batched steps inside it and the
    up-front `LOCK TABLE`s) rolls back whole, at any statement or at `COMMIT` (deferred
    constraint checks), so it runs again from its start. Units before it stay committed and are
    not run again.
  - A *statement outside a transaction* is rolled back whole (several in one simple query run
    as one implicit transaction), so it runs again on its own. `DROP INDEX CONCURRENTLY`
    stopped part-way leaves the index behind INVALID, which running it again drops.
  - `CREATE [UNIQUE] INDEX CONCURRENTLY` is the exception: stopped, it leaves an INVALID index
    of its name, so running it alone again would fail on the name. Its retry starts at the
    `DROP INDEX CONCURRENTLY IF EXISTS` of that name the dialect always puts right before it
    (same operation); a build without one is not retried (`retry_from`).
  - A *batched step outside a transaction* (a backfill, a copy) commits each batch on its own:
    the batch statement that deadlocked is rolled back alone and runs again in place. Running
    the whole step again would also be correct (batches skip rows already done) but would walk
    the table again; in place, nothing before it runs twice, and where a batch records its
    position in the same statement (copy cursors), the record rolls back with it. The budget is
    per statement: each one that succeeds resets it, and the backoff with it
    (`Retries::statement`), so an hours-long backfill that deadlocks now and then, far apart,
    retries each time rather than failing at the sixth.
  - A *data step's unit* (its SQL, its verify and its `_ruin_meta` record, one transaction; a
    batch of a batched data step is one unit) rolls back whole, record included, and runs again:
    the rows change once and the progress record is written once. Its retries reach the report
    through `StepUnit::retried` and `StepOutcome::retried`. Ruin sets no `lock_timeout` for data
    steps (their row locks queue only writers of the same rows), so a `55P03` there is the
    role's or database's own, and the messages say so rather than quoting `--lock-timeout`.
- *Lock timeouts and deadlocks together.* With the defaults (`deadlock_timeout` 1s,
  `lock_timeout` 2s) a deadlock is detected before the timeout would strike. With the locks of
  a long statement taken up front (above), a deadlock, like a timeout, can only strike before
  the long statement, unless a lock no statement declares (or a row lock of a batched step in
  the same transaction) is in the cycle: then the long statement runs again, as for a timeout.
- *The application's side.* Postgres rolls back the transaction whose wait passed
  `deadlock_timeout` first, which is usually ruin (it waits while the application is still
  working). When the application is chosen instead, ruin's statement goes on; the application
  sees `40P01` as it would from any other transaction.

**Taking the plan's locks up front, in a consistent order: not done.** Considered for #87, and
left out, because it would not remove these deadlocks and would hold locks longer:

1. A consistent order prevents deadlocks only between transactions that all follow it. Two
   applies never run at once (the apply lock), and applications take locks in whatever order
   their queries touch tables (foreign key checks lock the referenced table *after* the
   referencing one). In the repro, `LOCK TABLE p, q` at the start (in any order) still holds
   `p` while waiting for `q`, which the application holds while it waits for `p`: the same
   cycle. Sorting by name, or parents before children, only changes which application
   transactions it deadlocks with.
2. Taking every lock at the start of the transaction, instead of just before its first
   statement that holds others up, holds the later statements' blocking locks through the
   earlier ones. That is what #31's second review rejected: a `tighten` contract's `ACCESS
   EXCLUSIVE` held through its NOT NULL verification scan, which lets writes through. For a
   transaction of brief statements only it would change little either way: the time between
   its first lock and its last request is already a few milliseconds of catalog changes, and
   the window that matters is the application's (how long it holds `q` before touching `p`).
3. What would avoid the deadlock is never waiting while holding: take each lock with `NOWAIT`
   (or a very short timeout) and roll back on any refusal. That trades each deadlock for a
   retry on any contention at all, which `lock_timeout` with retry already does, more
   gently.

So the fix is the retry. The existing up-front locks (just before the first statement that
holds others up, in plan order) stay as they are: they exist so that a timeout or deadlock
can't repeat a rewrite.

**MySQL** (`1213 ER_LOCK_DEADLOCK`, from InnoDB row locks or the metadata lock manager): before
#87 nothing was retried. DDL commits statement by statement, so the rule is narrower: run
again only what could not have committed anything.

- A step's statement that deadlocks is rolled back (DDL is atomic from 8.0, which is ruin's
  minimum, and DML in autocommit is one statement). It runs again when it is the step's first
  statement; a step of several statements that deadlocks in a later one fails as before (the
  earlier ones committed, and running them again could repeat them); the next plan starts from
  what committed.
- A batched step's statements run in autocommit and are retried in place, one at a time (the
  copy cursor record, a separate statement on MySQL, too).
- Checks only read, and are retried.
- A data step's unit runs again when the deadlock struck its SQL's first statement (InnoDB
  rolled the transaction back, and nothing in it had committed); later, DDL in the SQL may have
  committed part of it, so it fails as before.
- Not when that first statement is a procedure call (`CALL`, or `EXECUTE` of a prepared
  statement, which may be one), in a data step or a plan's step: a procedure can `COMMIT` or
  run DDL inside before the statement that deadlocks, and running it again would repeat what
  it committed (`may_commit_inside`). No other single statement can commit part of itself:
  DDL is atomic, and DML, triggers and stored functions can't commit.
- The budget and backoff are `--lock-retries`'; `--lock-timeout` is still Postgres only.

## 2. NOT NULL without a scan under `ACCESS EXCLUSIVE` (Postgres 12+)

From 12, `SET NOT NULL` skips its scan when a validated `CHECK (c IS NOT NULL)` proves it.
`AlterColumn` making a column NOT NULL, when nothing else about the column changes but its
default (which is what `tighten` and a `replaces` contract do), lowers to:

```sql
ALTER TABLE t DROP CONSTRAINT IF EXISTS t_c__ruin_not_null;                  -- leftover, see below
ALTER TABLE t ADD CONSTRAINT t_c__ruin_not_null CHECK (c IS NOT NULL) NOT VALID;  -- brief
DO $ruin$ BEGIN ALTER TABLE t VALIDATE CONSTRAINT t_c__ruin_not_null;         -- outside the transaction:
  EXCEPTION WHEN check_violation ... THEN ALTER TABLE t DROP CONSTRAINT ...; END $ruin$;  -- SHARE UPDATE EXCLUSIVE scan
SELECT count(*) FROM pg_constraint WHERE ... = 1                              -- else fail: "t.c holds NULLs"
ALTER TABLE t ALTER COLUMN c SET NOT NULL;                                    -- brief: no scan
ALTER TABLE t DROP CONSTRAINT t_c__ruin_not_null;                             -- brief
```

This is the existing `add_validated_separately` (checks and foreign keys on existing tables,
see the enum value renames section of the roadmap) plus the last two statements, which share a
transaction. It stays one `SET NOT NULL` (scan) in the plan's transaction before 12, when the
type changes too, and when the plan keeps its transactions whole
(`LogicalPlan::keeps_transactions_whole`): it takes something away only for a while (a view
dropped and recreated, a foreign key dropped and re-added around a key change, a replaced check,
unique constraint, index or sync trigger), rebuilds a table, recreates an enum, or runs a data
step ahead of a constraint. The validation runs outside the transaction, so it would commit the
removal first, and a failed validation would leave the view or key gone; what follows a data
step ahead of a constraint must roll back with the constraint. A plain drop (the old column at a
`replaces` contract) is the end state: committing it early loses nothing, so it doesn't count.
Neither does a view replaced in place (`ReplaceView`, `CREATE OR REPLACE VIEW`, #63): it is never
missing. The
Postgres dialect lowers a plan knowing this (`Dialect::lower` overridden,
`explain_lowering_in`); the planner applies the rule again once data steps that run ahead of a
constraint are placed, since the optimizer runs before.

- NULLs (pre-checks skipped, or written since): the validation drops the check again and the
  apply fails with "t.c holds NULLs, so it was not made NOT NULL". The check is gone; what ran
  before the validation in the plan (nothing it removed, see above) stays applied.
- Stopped after the validation (crash, cancel): a validated `t_c__ruin_not_null` shows as a
  check the schema doesn't declare; drops run first in every plan, so the next apply drops it,
  then adds it again. A `NOT VALID` leftover is read as absent and dropped by the `IF EXISTS`.
- *Trade-off*, as for every validated constraint and concurrent index: the plan is no longer
  one transaction. What ran before the validation stays applied if it fails.

## 3. Unique constraints and primary keys from a concurrent index (Postgres)

The `ConcurrentIndexes` optimizer rule now also sets `concurrently` on `AddUnique` and on
`SetPrimaryKey` with a new key, for existing tables not created, rebuilt or dropped in the same
plan (both new fields default to false and are skipped in saved plans, so older plans read as
before). `KeepTransactionsWhole`, after the rules that add foreign keys dropped around key
changes, clears it again when the plan removes anything, for the reason above: a review found a
key change committing `DROP CONSTRAINT r_t_fk` alone before the builds, letting orphans in, and
the key gone for good when the apply then failed. Postgres lowers them to:

```sql
-- unique t_a_key
SELECT count(*) FROM pg_index ... -- must be 0: no index of that name on another table
DROP INDEX CONCURRENTLY IF EXISTS t_a_key;              -- an INVALID leftover of a failed build
CREATE UNIQUE INDEX CONCURRENTLY t_a_key ON t (a);       -- SHARE UPDATE EXCLUSIVE build
ALTER TABLE t ADD CONSTRAINT t_a_key UNIQUE USING INDEX t_a_key;   -- ACCESS EXCLUSIVE, brief

-- primary key (a) -> (a, b)
DROP INDEX CONCURRENTLY IF EXISTS t__ruin_pkey;
CREATE UNIQUE INDEX CONCURRENTLY t__ruin_pkey ON t (a, b);
DO $ruin$ ... DROP CONSTRAINT <the old key's name> ... $ruin$;            -- one transaction:
ALTER TABLE t ADD CONSTRAINT t_pkey PRIMARY KEY USING INDEX t__ruin_pkey;  -- renames the index
```

- The new key's index is built beside the old key under ruin's own name, so the table has a key
  until the transaction that swaps them. The key gets Postgres' default name (`<table>_pkey`,
  hashed like ruin's other generated names when too long); ruin looks the name up rather than
  assume it, as before.
- `USING INDEX` with a primary key sets NOT NULL on its columns (a scan) if they aren't already;
  key columns are NOT NULL in ruin's schema, and the optimizer puts column changes before key
  changes, so they are by then.
- Duplicates (pre-checks skipped): the build fails and leaves an INVALID index, which
  introspection ignores and the next apply drops first. Stopped after a build: a valid leftover
  shows as a unique index the schema doesn't declare and is dropped first (drops lead every
  plan), then built again.
- Linked steps explain it ("its unique index is built CONCURRENTLY ..."), and the operation's
  detail line says "its index built concurrently first, without blocking writes".

### Plain indexes around something put back (#55)

`CREATE INDEX CONCURRENTLY` and `DROP INDEX CONCURRENTLY` run outside the transaction too, so
each commits what ran before it. A generated column whose expression changes is dropped and
added again, with its index and any view on it: the `DROP VIEW` and the index drop committed
before the column swap, and stayed gone if the swap failed. The same held for a foreign key
dropped around a `replaces` contract's `SET NOT NULL`, committed gone by a concurrent drop of the
old column's index.

`KeepTransactionsWhole` now runs on the ordered plan (after `DependencyOrder`) and clears
`concurrently` on `CreateIndex` and `DropIndex` in a window, each end included:

- from the drop of something put back under the same name (a view, foreign key, check, unique
  constraint or sync trigger) to its return;
- from a column's drop to its return under the same name (a replace);
- from a data step run ahead of a constraint to that constraint.

Both halves of an index dropped and put back also stay in the transaction when it reads a
column the plan replaces on its table (`LogicalPlan::tied_indexes`: #55's index on the generated
column). Tying it by position instead (its span overlapping any window) caught indexes
redefined beside unrelated windows, since a drop sorts early and a build late. Any other index
dropped and built again opens no window, and `DependencyOrder` orders its drop and build like
an index not put back (below), so it is never positioned inside another window: a plain `DROP INDEX` takes `ACCESS EXCLUSIVE`, held through the build until
commit, which is worse than an index missing until the next apply if its build fails. A table
rebuilt or an enum recreated is one operation that nothing runs in the middle of, so it opens
none either. (Build-and-swap for a redefined index, building under a temporary name and
renaming, would close that gap; not done here.)

Elsewhere index operations stay concurrent. To keep them out of the windows, `DependencyOrder`
puts a concurrent drop of an index not put back before the other changes, and a concurrent
build of a new index after the views come back and before the backfills, where nothing forces
otherwise. Indexes are also out of the ordering edges that would pull them into a window: a view
is dropped before and created after changes to its table, but not around its table's indexes
(an index never changes what a view reads); a foreign key is added after an index its
referenced columns need (leading keys equal to them), not after every index on that table; and a
dropped foreign key goes before the index it relies on, not every index on its table.

- *Cost:* an index in a window is built under `SHARE` (writes wait while it builds) and dropped
  under `ACCESS EXCLUSIVE`; in a transaction those locks are held until it commits. In practice
  that table is already locked `ACCESS EXCLUSIVE` by the column replace or the change that opened
  the window.
- Tests (lowering): `indexes_stay_in_the_transaction_while_something_is_away`, and indexes that
  stay concurrent beside a foreign key change, a view change, an enum recreated, on their own
  when redefined, and when redefined beside another window (a view, a column replace or a foreign
  key elsewhere). Live: `failed_column_replace_keeps_its_index_and_view` (the new
  expression fails for a row; the index and the view are still there).

## 4. An apply lock on every engine

`Database::lock_apply` / `unlock_apply` (reentrant: taken twice, released twice; closing the
connection releases it), described by `Dialect::apply_lock` and shown under the plan `ruin apply` runs:

| Engine | Lock | Held | Application |
|---|---|---|---|
| Postgres | `pg_advisory_lock(1920298350, hashtext(current_schema()))` (session level; advisory locks are per database already) | from before planning to the end of the apply | reads and writes continue |
| MySQL | `GET_LOCK(CONCAT('ruin_apply:', MD5(DATABASE())), -1)` | from before planning to the end of the apply | reads and writes continue |
| SQLite | the write lock (`BEGIN IMMEDIATE`) | while `state::apply` runs | writes wait, reads continue |

- `state::apply` takes the lock and, under it, checks the database is still the one the plan was
  made from (the saved-plan fingerprint check, `Error::StalePlan`) before running anything.
  That covers every caller: `ruin apply`, `feature set/advance`, each step of a walk, saved
  plans, the simulator and tests.
- `ruin apply` takes the lock as soon as it connects where holding it costs the application
  nothing (Postgres, MySQL): the second of two concurrent applies waits (saying so on stderr),
  then plans against what the first left, instead of failing as stale. That includes the
  confirmation prompt: another apply waits for a person, which is the point. `--plan-only` and
  `ruin plan` take no lock.
- SQLite's lock holds the application's writes too, so it is not held across planning or a
  prompt, only while the apply changes the schema: a second apply waits, then is refused as
  stale and plans again. The plan's transaction becomes a savepoint in the lock's, and
  `PRAGMA foreign_keys` is turned off before it begins (table rebuilds need it off, and it
  can't change inside a transaction), then restored. Data steps and the final records run after
  the lock is released, unit by unit as before: with foreign keys enforced and their actions
  (`ON DELETE CASCADE`) firing, application writes let in between, and progress kept through a
  crash. A first version held the lock through them; a review found cascades no longer fired.
  Data steps that run ahead of a constraint (`before`, see [data-steps.md](data-steps.md)) run
  between parts of the schema change: the lock is released around each (each part before it
  has committed, checked for foreign key violations), so it too runs with foreign keys enforced
  and their `ON DELETE` actions firing, and is taken again after it.
  Before releasing the lock around such a step, the apply reads the schema (what planning reads,
  less step records and data block rows, which the step itself changes); once it has the lock
  again it reads it once more, and refuses the rest of the plan if anything differs, naming what
  (`tables.intruder added`, `tables.users.indexes.users_email_idx removed`): the rest was planned
  for the schema as it was, and run against another apply's changes it would fail part-way (an
  index that already exists) or leave a schema mixing both plans (#49). The parts before the step
  stay applied; the step is reopened, since the constraint it prepares did not go in, so the next
  plan runs it again before it. A step that itself leaves DDL behind on SQLite (a helper table, an
  index) is refused the same way, as "another apply?": steps are for data. Not covered: the rows
  of tables with data blocks (which a saved plan's fingerprint includes) are not compared, so a
  data block change applied meanwhile by another apply goes unnoticed until the next plan.
  *Gap:* a second apply planned after the first's schema change commits (or while a step ahead of
  a constraint runs) can take the lock while
  the first's data steps run; it is checked against the database as it then is (data step
  records included) like any other, and the first, if still in its schema change, refuses to go on
  as above.
- Waiting: Postgres and MySQL first try without waiting (`pg_try_advisory_lock`, `GET_LOCK(...,
  0)`) and print "another ruin apply is running ...; waiting" before waiting indefinitely;
  SQLite retries `BEGIN IMMEDIATE` past its busy timeout, printing once.
- Connection poolers in transaction mode (PgBouncer) don't keep session-level advisory locks;
  ruin should connect directly, as it already must for `CREATE INDEX CONCURRENTLY`.

## Testing

- Lowering snapshots for every fixture on Postgres (`tests/lowering.rs`, live snapshots),
  `declared_locks_match_pg_locks` (every new statement's declared locks against `pg_locks`).
- Postgres live: `lock_timeout_retries_then_succeeds` (a reader holds the table; with no retries
  the apply fails saying why; with retries it succeeds once the reader commits, and a query
  issued meanwhile is not stuck behind ruin's request), `apply_waits_for_the_apply_lock`
  (waits, nests, refuses a stale plan), `not_null_through_a_validated_check` (NULLs fail and
  leave nothing; a validated leftover is dropped), `unique_and_primary_key_from_concurrent_indexes`
  (duplicates fail and recover; the key keeps `t_pkey`; leftover indexes are dropped),
  `failed_column_replace_keeps_its_index_and_view`, `views_are_locked_up_front_without_what_they_read`
  (a `DROP VIEW` after a rewrite times out before it; the view's table isn't locked; an event
  trigger refusing `ALTER VIEW` leaves the view to its own statement).
- Postgres live, after review: `not_null_stays_in_a_plan_that_drops_a_view` (NULLs fail the
  apply, the view stays), `a_transaction_times_out_before_it_rewrites` (the timeout strikes on the
  up-front `LOCK TABLE`); the `key_change_with_foreign_keys` snapshot is one transaction again.
- Deadlocks (#87), Postgres live: `deadlock_with_an_app_transaction_is_retried` (the issue's
  repro: with no retries the apply fails saying it deadlocked and leaves `p.x`; with retries it
  succeeds and the application's transaction commits), `batched_step_deadlock_is_retried_in_place`,
  `data_step_unit_deadlock_is_retried` (the rows change once, the record is written once, the
  retry is counted), `concurrent_index_build_deadlock_is_retried_from_its_leftover_drop`; unit
  tests `concurrent_builds_retry_from_the_leftover_drop`, `statement_retries_reset_after_each_success`.
  MySQL live: the batched and data step tests, `deadlock_in_a_later_statement_is_not_retried`,
  `data_step_procedure_call_deadlock_is_not_retried`; unit test `procedure_calls_may_commit_inside`.
  The application takes its second lock only once ruin's statement is seen waiting
  (`pg_stat_activity`, `innodb_trx`), so each deadlock happens, with ruin as its victim.
  `ruin-sim` PG seeds 9578280645231412428, 18323575920300925536, 6261807766130046705,
  1745670052743551079, 14197613785901964495 and 11139467032819365671 with `--threads 2`.
- MySQL live: `apply_waits_for_the_apply_lock`. SQLite: `tests/apply_lock.rs` (waits for another
  writer, refuses a stale plan, nests, data steps keep foreign keys and their cascades).
- Every engine (testkit): `before_steps_recheck_the_schema` (SQLite refuses the rest of a plan
  when the schema changes while the lock is released around a step ahead of a constraint, naming
  the change, and applies it once planned again; Postgres and MySQL hold the lock throughout).
- `ruin-sim` crash injection on Postgres 17 (`scripts/sim-server.sh postgres 17 -- loop
  --minutes 10`) stops applies between every commit unit of these plans; see
  [`../sim-findings.md`](../sim-findings.md).
