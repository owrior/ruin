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

`ruin apply` runs every statement that takes a lock making reads or writes wait for more than
the rows it changes (`LockTimeout::bounds`: a declared lock that is not `Blocks::Nothing` and not
`Duration::Rows`) under `lock_timeout`: every transaction of the plan (`SET LOCAL`), and a
statement outside one that takes such a lock (`SET`, then `RESET`). A wait longer than that
fails with `55P03 lock_not_available`; the driver rolls the transaction back (or the statement
is simply over), which lets the queued queries through, pauses (1s, 2s, 4s, ... at most 30s),
and runs the same transaction or statement again, up to the retry count. Giving up fails the
apply with the server's message plus how many attempts were made and what to do (find the long
transaction in `pg_stat_activity`, or raise the limits).

- Defaults: `--lock-timeout 2s`, `--lock-retries 5` (`--lock-timeout 0` waits as long as it
  takes, as before). The flags are on `apply` and on the `feature` commands that apply.
- Statements that let reads and writes through wait as long as it takes: `CREATE INDEX
  CONCURRENTLY` and `VALIDATE CONSTRAINT` queue nobody while they wait (their `SHARE UPDATE
  EXCLUSIVE` conflicts only with other schema changes and `VACUUM`), and both can wait a long
  time for old transactions by design. Batched backfills and data steps take row locks only,
  which queue only writers of the same rows. A retry there would also be harder: a timed-out
  concurrent build leaves an INVALID index behind.
- What is retried is a commit unit (a run of transactional statements, or one statement outside
  a transaction): units before it stay committed, as they would after any failure. Each retry is
  printed on stderr as it happens, and counted in `ExecReport::lock_retries` ("Waited longer
  than the lock timeout N time(s)" after the apply).
- Plans show it in the Postgres lock note, under the locks: "ruin apply bounds each such wait
  with lock_timeout (2s, --lock-timeout), then rolls back, lets the queue through and tries
  again after a pause (5 times, --lock-retries)".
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
transaction. Before 12, and when the type changes too, it stays one `SET NOT NULL` (scan) in
the plan's transaction: a type change drops and recreates the views over the column around it,
and splitting the transaction for the validation would leave them missing meanwhile.

- NULLs (pre-checks skipped, or written since): the validation drops the check again and the
  apply fails with "t.c holds NULLs, so it was not made NOT NULL", leaving nothing behind.
- Stopped after the validation (crash, cancel): a validated `t_c__ruin_not_null` shows as a
  check the schema doesn't declare; drops run first in every plan, so the next apply drops it,
  then adds it again. A `NOT VALID` leftover is read as absent and dropped by the `IF EXISTS`.
- *Trade-off*, as for every validated constraint and concurrent index: the plan is no longer
  one transaction. What ran before the validation stays applied if it fails.

## 3. Unique constraints and primary keys from a concurrent index (Postgres)

The `ConcurrentIndexes` optimizer rule now also sets `concurrently` on `AddUnique` and on
`SetPrimaryKey` with a new key, for existing tables not created, rebuilt or dropped in the same
plan (both new fields default to false and are skipped in saved plans, so older plans read as
before). Postgres lowers them to:

```sql
-- unique t_a_key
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

## 4. An apply lock on every engine

`Database::lock_apply` / `unlock_apply` (reentrant: taken twice, released twice; closing the
connection releases it), described by `Dialect::apply_lock` and shown under every plan:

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
  prompt, only while the apply runs: a second apply waits, then is refused as stale and plans
  again. The plan's own transactions (the DDL, each data step unit) become savepoints in the
  lock's transaction, committed together when it is released. Consequences:
  - The whole apply is one write transaction, as the DDL and backfills already were on SQLite;
    data steps no longer let the application's writes in between their units. A crash rolls
    the whole apply back (data step progress included), which leaves the database as before.
  - `PRAGMA foreign_keys` is turned off before the transaction begins, as table rebuilds need
    (it can't change inside one), and restored after. Where it was on, each data step unit
    counts foreign key violations before and after and fails if it added any, as a statement
    breaking a key would have.
  - A failed apply still keeps what it finished (the savepoints released before the failure),
    as before.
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
  (duplicates fail and recover; the key keeps `t_pkey`; leftover indexes are dropped).
- MySQL live: `apply_waits_for_the_apply_lock`. SQLite: `tests/apply_lock.rs` (waits for another
  writer, refuses a stale plan, nests, keeps foreign keys in data steps).
- `ruin-sim` crash injection on Postgres 17 (`scripts/sim-server.sh postgres 17 -- loop
  --minutes 10`) stops applies between every commit unit of these plans; see
  [`../sim-findings.md`](../sim-findings.md).
