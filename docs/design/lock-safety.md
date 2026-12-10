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
  it stay committed, as they would after any failure. Each retry is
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
- MySQL live: `apply_waits_for_the_apply_lock`. SQLite: `tests/apply_lock.rs` (waits for another
  writer, refuses a stale plan, nests, data steps keep foreign keys and their cascades).
- Every engine (testkit): `before_steps_recheck_the_schema` (SQLite refuses the rest of a plan
  when the schema changes while the lock is released around a step ahead of a constraint, naming
  the change, and applies it once planned again; Postgres and MySQL hold the lock throughout).
- `ruin-sim` crash injection on Postgres 17 (`scripts/sim-server.sh postgres 17 -- loop
  --minutes 10`) stops applies between every commit unit of these plans; see
  [`../sim-findings.md`](../sim-findings.md).
