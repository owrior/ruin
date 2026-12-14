# Table rebuild: copying a table with both app versions live

Issue #28, second part. Reviewed design; built in #69 (`ruin_core::table_copy`), last in the
[build order](table-replaces.md#build-order), after rename mode: see [Implementation
notes](#implementation-notes) for where the build settles or differs in detail. The owner's
decisions are recorded under [Decisions](#decisions). This was split out of `table-replaces.md` after review. It
covers what a shadow-table copy needs that a rename doesn't: resumable batches, constraints on
live writes, sequences, and a swap that carries everything the old table had. The SQL was
checked on Postgres 17 and MySQL 8.4 (see [Verification](#verification)).

## What it is for

A *shadow table* in the new storage shape is filled by a batched copy and kept in step by
triggers, then swapped in under the table's name at contract. This is the approach of gh-ost,
pg-osc and pt-online-schema-change. It covers:

- **Primary key changes** (columns, order), with unique constraints and indexes changing too.
- **Widening column types** (`integer` -> `bigint`, `varchar(50)` -> `varchar(100)`), as
  classified by `casts.rs`. Narrowing or converting is a column-level `replaces` with `using`.
- **Partitioning**, later, once partitions are modelled. Postgres allows foreign keys
  referencing a partitioned table from 12. MySQL partitioned tables cannot have foreign keys at
  all, so there it is refused while any foreign key involves the table.

A rebuild changes storage, not what the app sees: column names stay the same, and types may only
widen. The name stays too: rename in its own feature.

## Syntax

A separate block, `rebuild`, not a mode of `replaces` (decided by the owner). The table keeps its
name, and the risk differs from a rename's, so the two read differently in the files and in
review:

```hcl
table "users" {
  rebuild {
    feature    = widen_user_id
    batch_size = 5000             # default 1000, as for backfills
    before {
      column "id" { type = integer }
    }
  }
  column "id"    { type = bigint }
  column "email" { type = text }
  primary_key { columns = [column.id] }
}
```

`before` holds the earlier stages' version of whatever differs, as full re-declarations:
`column` blocks (same names, a type the new one widens), `primary_key`, `unique`, `index` and,
later, partitioning. A copy with no `before`, or one whose `before` changes nothing, is refused.
The word follows #36/#39 (`before` on views): "this element as it was until the feature's
contract".

## Refused up front

Each refusal comes with its reason:

- **The old table has no primary key.** Batches and trigger matching need one.
- **Another lifecycle feature is in flight on the table** (a column `replaces`, `tighten`, a split
  or merge, a rename). The shadow would have to follow their stages. For the rebuild, "in
  flight" lasts until `feature finish`, since its reverse triggers run until then; order the
  features with `requires` (#43).
- **Postgres: objects the swap would not carry and ruin doesn't model:** RLS policies, triggers
  ruin doesn't manage, publication membership. They are listed in the refusal.
- **The new key is not unique on existing data.** The plan checks with `SELECT <new key> FROM t
  GROUP BY <new key> HAVING count(*) > 1 LIMIT 1` *before* installing anything. The same check
  runs for every unique constraint new to the shape. A data step with `before` naming such a
  constraint (#42) runs ahead of the check and of the shadow's creation, so it can clear the
  duplicates in the same apply.

## Stages

| stage | `users` | shadow `_ruin_copy_users` | triggers | rows |
|---|---|---|---|---|
| off | as `before` | absent | | |
| expand | as `before` | created in the new shape | forward triggers on `users` | copied in batches |
| migrate | as expand | as expand | in place | verified (`VerifyCopied`) |
| contract | swapped: the shadow becomes `users`; the old one is kept as `_ruin_old_users` | | forward triggers dropped; reverse triggers `users -> _ruin_old_users` | |
| after `feature finish` | as contract | | dropped, with `_ruin_old_users` (gated) | |

- **The app sees the new shape only from contract,** and only as widened types. Deploy the app
  version that handles them (64-bit ids) before contract.
- **Rolling back expand -> off** drops the triggers and the shadow. The shadow is derived, so
  nothing is lost and it is not gated as destructive.
- **Contract swaps but keeps the old table** as `_ruin_old_users` until `feature finish`. It is
  the rollback path (see [After the swap](#after-the-swap-the-rollback-path)). Contract itself drops
  nothing, so it is not gated as destructive, except on MySQL when child tables are rewritten
  (below). `--apply-non-destructive` defers the whole swap only in that case.
- **The plan shows the table's size** (`pg_total_relation_size`, `data_length + index_length`).
  The copy needs that much disk again, plus WAL or binlog for every row.

### MySQL: widening a key that foreign keys reference

MySQL refuses an `INT` column referencing a `BIGINT` key (`ERROR 3780`), even with
`foreign_key_checks = 0` (verified). Postgres accepts it (verified), so this applies to MySQL
only. A rebuild that widens a key while other tables reference it at the old type is **not
refused** (decided by the owner). Instead, the plan widens the referencing columns too:

- It **warns** and requires `--allow-destructive=<feature>`, since it rewrites tables the
  feature doesn't declare. `--apply-non-destructive` defers the whole swap.
- At contract, before the swap, for each referencing table, with `foreign_key_checks = 0`, it
  1. drops the foreign key,
  2. widens the column (`ALTER TABLE orders MODIFY user_id BIGINT`), which MySQL can only do by
     **copying the child table** (`ALGORITHM=COPY`, blocking writes to that child while it
     runs), and
  3. adds the foreign key back, against the shadow, as in the re-pointing step below.
- The plan lists each child rewrite with the table's size, so its write-blocking time is visible
  before approval.
- Each child is unchecked from step 1 to step 3, for the length of its copy. That is longer than
  the moment in the ordinary re-pointing step below, and the warning says so.
- Nothing beyond this: no coordinated multi-table shadow copy. A child whose rewrite is too
  slow to block writes for should get its own `rebuild` first.
- The child column's declared type in the files must say `bigint` too, so the final shape is
  consistent. If it doesn't, the plan stops and names the column.

### The new shape's constraints apply to live writes from expand

The triggers write every change to `users` into the shadow, in the writer's transaction. A write
that the shadow rejects therefore aborts **the app's write to the real table**:

- a collision on the new primary key or a new unique constraint;
- a row failing the shadow's foreign keys or checks;
- a value the widened type would not take (impossible with widening only, but checked anyway).

This is the same rule column-level `replaces` follows: the new shape is enforced from expand.
The pre-check above makes sure existing data passes. From expand on, writes that would break
the new key fail, by design. `ON CONFLICT (<old key>)` only resolves conflicts on the old key
(below). Any other conflict is an error on purpose, not something to swallow. The plan states
this in its summary for the feature.

## The shadow

It is created with the new shape, with these differences:

- **Temporary names for anything named per schema.** On Postgres, index names and
  index-backed constraints (`_ruin_copy_users_pkey`). On MySQL, foreign key names. They are
  renamed at the swap.
- **No foreign keys that reference the table itself.** A self-reference would reject a
  trigger's write that names a row the copy has not reached yet. It is added at the swap (`NOT
  VALID` on Postgres, then validated).
- **Foreign keys to other tables, as declared.** On MySQL, cascaded actions do not fire triggers,
  so the shadow needs its own `ON DELETE CASCADE` to follow a parent's delete.
- **A unique index on the old key** when the key changes, unless the new shape has one. The
  triggers find rows by the old key. It is dropped after the swap unless declared.

## Triggers

One forward trigger per event, `old -> shadow`, named `_ruin_copy_<table>_<hash>`. Nothing but
ruin writes the shadow, so there is no reverse direction.

- **Postgres:** `AFTER INSERT OR UPDATE OR DELETE`, running a plpgsql function:
  - **delete:** delete by the old key;
  - **update that changes the old key:** delete the old key's row first;
  - **then:** `INSERT ... ON CONFLICT (<old key>) DO UPDATE SET <every column> = EXCLUDED.<column>`,
    new-key columns included, so an update that changes them moves the shadow row too.
- **MySQL:** `AFTER INSERT` / `AFTER UPDATE` / `AFTER DELETE`, with the same three steps:
  - an update compares `OLD.<old key>` with `NEW.<old key>` and deletes the old row when they
    differ;
  - then `INSERT ... ON DUPLICATE KEY UPDATE <every column> = VALUES(<column>)`.

  Not `REPLACE`: that is a delete and an insert, and once foreign keys point at the shadow (see
  the swap), its delete would cascade to the children. Error 1442 does not apply, since the
  trigger writes another table.

## Batched copy

Batches walk the old key in order, with main's keyset batching (#45): composite keys compare as
row values on Postgres (spelled out as `a > x OR (a = x AND b > y)` on MySQL), and keys are read
back and written into the next batch as for backfills. Each locks the rows it reads in share
mode. Without that, a batch that read a row before a concurrent delete committed would insert it
into the shadow after the delete's trigger had removed it:

```sql
-- Postgres
WITH src AS (SELECT id, email FROM users WHERE id > $1 ORDER BY id LIMIT 1000 FOR SHARE)
INSERT INTO _ruin_copy_users (id, email) SELECT id, email FROM src ON CONFLICT DO NOTHING;
-- MySQL
INSERT INTO _ruin_copy_users (id, email)
SELECT id, email FROM users WHERE id > ? ORDER BY id LIMIT 1000 FOR SHARE
ON DUPLICATE KEY UPDATE id = _ruin_copy_users.id;
```

- On both engines, a batch blocked behind an uncommitted delete and then skipped the row once
  the delete committed (verified).
- `DO NOTHING` and the no-op update keep what a trigger already wrote, which is newer.
- MySQL's `INSERT IGNORE` (pt-osc's choice) is avoided: it also turns conversion errors into
  warnings.
- Each batch commits on its own.

**Resuming.** Unlike a backfill, whose walk starts again from the beginning, the copy keeps its
cursor, as batched data steps do. The cursor (the last old key copied) is stored in
`_ruin_meta`, under the feature, **in the same transaction as the batch** on Postgres, and right
after it on MySQL. On MySQL, after a crash the stored cursor can lag by one batch, which is
harmless, since the copy is idempotent. Resuming from the shadow's highest key would lose rows:
from expand on, the triggers insert new high keys into the shadow, so after a crash its maximum
is far ahead of the copy. As a second line, `VerifyCopied` below finds any key range the copy
skipped. Migrate then re-copies it with an anti-join (`... WHERE NOT EXISTS (SELECT 1 FROM
shadow WHERE <old key>)`), batched the same way.

**`VerifyCopied`** runs in migrate, and again at the start of contract outside the lock. It
compares the two tables in key ranges of `batch_size`, both ways: `NOT EXISTS` on the key, and
`IS DISTINCT FROM` on each column. It must find nothing. The triggers write both tables in the
writer's transaction, so one statement's snapshot sees them consistent.

## The swap and its lock

### Postgres

One transaction (verified: held for 11 ms on a 5,000-row table, with four writers running),
under the plan's `lock_timeout` (#44):

```sql
LOCK TABLE users, _ruin_copy_users, orders IN ACCESS EXCLUSIVE MODE;     -- and each referencing table
DROP TRIGGER _ruin_copy_users_... ON users;
ALTER TABLE users RENAME TO _ruin_old_users;
ALTER INDEX users_pkey RENAME TO _ruin_old_users_pkey;                    -- frees the names
ALTER TABLE _ruin_copy_users RENAME TO users;
ALTER INDEX _ruin_copy_users_pkey RENAME TO users_pkey;
SELECT setval(pg_get_serial_sequence('users', 'id'),
              greatest((SELECT max(id) FROM users),
                       (SELECT last_value FROM <old table's sequence>)));
ALTER TABLE orders DROP CONSTRAINT orders_user_id_fkey;                  -- per referencing key
ALTER TABLE orders ADD CONSTRAINT orders_user_id_fkey FOREIGN KEY (user_id)
  REFERENCES users (id) ON DELETE CASCADE NOT VALID;
-- dependent views, transitively (below), with their grants
-- everything else the old table carried (below)
-- reverse triggers on the new users -> _ruin_old_users (see After the swap)
-- after commit:
ALTER TABLE orders VALIDATE CONSTRAINT orders_user_id_fkey;               -- SHARE UPDATE EXCLUSIVE
```

- **Sequences.** `setval` uses `greatest(max(id), the old sequence's last_value)`. Ids handed
  out and then deleted (or rolled back) leave the sequence ahead of `max(id)`: after deleting the
  top five of ten rows, `max(id)` was 5 and `last_value` 10 (verified). Restarting at 6 would
  reuse ids that logs, caches, other systems or soft references may still hold. The same applies
  to identity columns (`pg_get_serial_sequence` covers both). If the old column had no sequence,
  `max(id)` alone is used.
- **Locks.** `AccessExclusiveLock` on `users`, the shadow, each referencing table (for `DROP
  CONSTRAINT`) and each dependent view, observed in `pg_locks`. They are held only for catalog
  changes: `max(id)` uses the index, and the foreign keys are `NOT VALID`. The swap takes its
  tables' locks itself, in one `LOCK TABLE` before its first statement. That goes beyond #44's
  rule, which locks up front only before a statement that holds others up (none here does): it
  keeps writers from slipping in between the renames, and makes a timeout strike before
  anything is done. Views go in it too, each on its own (since #55: `LOCK TABLE` on a view would
  lock what it reads, so `ACCESS EXCLUSIVE` on a view is taken by a no-op `ALTER VIEW ... OWNER
  TO`; see [lock-safety.md](lock-safety.md)). On `lock_timeout` the transaction rolls back and is retried after a pause, as #44 does
  for every transaction (`--lock-timeout`, 2s by default; `--lock-retries`, 5 by default), then
  the apply fails. The triggers are still running, so the next apply tries again. The plan
  declares these locks, checked by `declared_locks_match_pg_locks`.
- **Kept whole.** The swap drops and recreates views and foreign keys, so under #44's
  `keeps_transactions_whole` all of it is one transaction. Only `VALIDATE CONSTRAINT` runs after
  the commit, and it takes nothing away: every row of the new `users` was a row of the old one,
  which the old key already held. Should it fail anyway, the swap keeps the `NOT VALID` key
  (still enforced on writes) and fails the apply naming it, rather than dropping it as main's
  validation of a new constraint does.
- **Dependent views, transitively.** Views bind to the old table's OID, so each must be
  recreated, and dropping a view requires dropping the views built on it. ruin takes the
  closure of views depending on the table (through `pg_depend`/`pg_rewrite`, which
  `views::resolve_dependencies` mirrors from the files). It drops them from the outermost in, then
  creates them from the innermost out, restoring each one's privileges, column privileges
  included. `CREATE OR REPLACE` is used where the `ReplaceView` rule shared with
  [#39](view-switching.md#create-or-replace-view) allows it (existing columns unchanged in name,
  type, collation and order; columns may be appended). A widened column changes the type, so a
  view exposing it fails that rule ("cannot change data type of view column", verified) and is
  dropped and created.
- **Everything else the old table carried**, copied in the transaction:
  - **privileges:** table-level ACL (`pg_class.relacl`) and column-level ACL
    (`pg_attribute.attacl`; `GRANT SELECT (email)` lives only there, verified), unmanaged grantees
    included;
  - **owner**, when it is not ruin's user;
  - **comments** on the table and its columns;
  - **storage options** (`reloptions`: fillfactor, autovacuum settings);
  - **replica identity**;
  - **per-column statistics targets** (`attstattarget`).

  Anything in the refusal list above has already stopped the plan.
- **Prepared statements.** A server-side prepared statement whose result includes a column whose
  type changed fails once per connection after the swap: `cached plan must not change result
  type`. Every writer running `INSERT ... RETURNING id` through the int -> bigint swap saw it. The
  plan warns when the swap changes a column type.
- `ANALYZE _ruin_copy_users` runs before the swap.

### MySQL

Verified:

```sql
SET SESSION lock_wait_timeout = 2;
SET SESSION foreign_key_checks = 0;
-- re-point each referencing key at the shadow first: metadata only with checks off
ALTER TABLE orders DROP FOREIGN KEY orders_user_fk, ALGORITHM = INPLACE, LOCK = NONE;
ALTER TABLE orders ADD CONSTRAINT orders_user_fk FOREIGN KEY (user_id)
  REFERENCES _ruin_copy_users (id) ON DELETE CASCADE, ALGORITHM = INPLACE, LOCK = NONE;
SET SESSION foreign_key_checks = 1;
RENAME TABLE users TO _ruin_old_users, _ruin_copy_users TO users;           -- atomic
DROP TRIGGER _ruin_copy_users_ins; ...
-- create the reverse triggers on users -> _ruin_old_users (see After the swap)
-- then rename the shadow's own foreign keys to their declared names (drop + add, checks off)
```

- **Foreign keys are re-pointed first.** On MySQL 8 they follow a renamed table, whatever
  `foreign_key_checks` says (verified: after the swap they referenced `_ruin_old_users`, and
  inserting an order for a user created after the swap failed with `ERROR 1452`). Pointing them
  at the shadow before the swap is safe: the triggers write the shadow in the same transaction
  as the old table, so it already holds every row a child can name. A delete through the old
  table cascades through the shadow (verified). The `RENAME` then carries the keys to `users`.
- **A drop and add of the same name in one `ALTER` is refused** (`ERROR 1826`), so they are two
  statements, and the child is unchecked for a moment in between. That is a known gap: MySQL
  cannot rename a foreign key.
- **Lock.** `RENAME TABLE` takes exclusive metadata locks on both tables, so `lock_wait_timeout`
  is short and the swap is retried as on Postgres. main's lock safety (#44) is Postgres only, so
  this is new for the swap; it is safe to retry because each step is recognised and resumed
  (below).
- **Views** name tables by name, and **privileges** stay on the name, so neither needs work.
  **`AUTO_INCREMENT`** on the shadow has already moved past every id the triggers inserted
  (verified). It is set to `greatest(current, the old table's AUTO_INCREMENT)` before the
  `RENAME`, for the same reason as `setval` above.

**Crash recovery.** Every step is its own auto-committed statement, so the next plan must
recognise each state in between and carry on from it:

| Interrupted after | What introspection finds | Next plan |
|---|---|---|
| some re-pointed keys | a mix of keys referencing `users` and `_ruin_copy_users` | Treated as expected while the feature is at migrate with contract pending: the shadow is in sync, so either target is correct. It re-points the rest. |
| a key's `DROP`, before its `ADD` | the key missing on `orders` | Adds it (against the shadow). |
| the `RENAME` | `users` is the new shape, `_ruin_old_users` exists with the copy triggers on it | Drops the forward triggers, creates the reverse ones, then renames the shadow's keys. |
| a child's `MODIFY` (widening, above) | the child's foreign key missing, its column already `BIGINT` or still `INT` | Widens it if needed, then adds the key against the shadow. |
| renaming the shadow's own keys | a key under its temporary name | Finishes the renames. |

Recognition keys on names ruin reserves (`_ruin_copy_*`, `_ruin_old_*`) together with the
feature's recorded stage and a `_ruin_meta` record of the swap's progress, written before each
step. A `_ruin_*` table that no feature in flight explains is reported, not touched.

### After the swap: the rollback path

`_ruin_old_users` is kept until `feature finish`, and **reverse triggers** keep it current
(both decided by the owner): the same trigger machinery as the forward copy, with the roles
swapped (`users -> _ruin_old_users`, matching rows by the old key). So, until finish:

- **Rolling back contract -> migrate** (`ruin feature set <feature> migrate --allow-backward`, as
  for any move back from contract, #43) runs the swap in reverse, with the same lock:
  `_ruin_old_users` becomes `users` again, the new table becomes the shadow, and the forward
  triggers come back. No writes are lost.
- **A write that the old shape cannot take** (an id past `integer`'s range, a duplicate of the
  old key) must not fail the app's write to the real table. The reverse trigger skips that row
  and records the old table as *diverged* in `_ruin_meta`: Postgres catches the error in the
  trigger function, MySQL uses a `CONTINUE HANDLER`. From then on, rollback is refused with the
  reason ("_ruin_old_users missed writes since <time>"). Finish still works.
- **On MySQL, after child columns were widened,** rolling back would put `BIGINT` children under
  an `INT` key, which MySQL refuses. The rollback narrows them back the same way (drop the key,
  copy each child, re-add the key) only if every value fits. Otherwise it is refused, naming the
  column.
- **SQLite** keeps `_ruin_old_users` as well, but without triggers: its rebuild runs in one
  transaction and nothing writes the old copy afterwards. Rolling back there restores the old
  table and loses the writes since contract, so the plan says so and gates it with
  `--allow-destructive` as well as `--allow-backward`.
- **`feature finish`** removes the block. The next plan then drops the reverse triggers and
  `_ruin_old_users`, gated as DATA LOSS (`--allow-destructive`), since the old copy goes for good.
- `_ruin_old_users` holds disk until then. The plan at contract shows its size, and `ruin
  features` shows it under "ready to finish".

### SQLite

A copy is the table rebuild ruin already does (create, copy, drop, rename, with `PRAGMA
foreign_keys` off around it), **at contract**, keeping the old table as `_ruin_old_users`
instead of dropping it. Expand and migrate do nothing. SQLite has one
writer and runs each plan in one transaction, so a shadow filled at expand would hold the same
write lock for the same copy, only earlier. Foreign keys name tables by text, so nothing needs
re-pointing.

## `feature finish`

Deletes the `rebuild` block, `before` included, with the feature, as for every feature. The next
plan then drops `_ruin_old_users` and its reverse triggers (DATA LOSS, gated). As for every
feature, finish refuses unless every environment is at contract.

## Plan output

```
+ shadow table _ruin_copy_users (id bigint, ...)          [widen_user_id]  ~ 2.1 GB to copy
  ! from now on, writes to users must also satisfy the new key and constraints
+ copy triggers on users -> _ruin_copy_users              [widen_user_id]
~ copy users -> _ruin_copy_users (batches of 5000)        [widen_user_id]
```

```
~ swap _ruin_copy_users in as users                       [widen_user_id]  lock: users, orders, user_emails (ACCESS EXCLUSIVE, catalog only, lock_timeout 2s)
  ! users.id changes type: server-side prepared statements returning it fail once per connection
+ reverse triggers users -> _ruin_old_users (kept until feature finish, ~ 2.1 GB)  [widen_user_id]
```

On MySQL, with children referencing the key at the old type:

```
! widen orders.user_id int -> bigint: copies orders (~ 800 MB), writes to orders blocked meanwhile; foreign key unchecked until re-added  [widen_user_id]  (needs --allow-destructive=widen_user_id)
```

After `feature finish`:

```
- drop table _ruin_old_users                              DATA LOSS (gated)
```

## Verification

| Check | Postgres 17 | MySQL 8.4 |
|---|---|---|
| Batched copy with `FOR SHARE` against an uncommitted delete | Blocks, then skips the row | Blocks, then skips the row |
| Foreign keys after `RENAME TABLE a TO old, b TO a` | (by OID: stay on the old table) | Follow the old table, with checks on or off; inserts then fail with `ERROR 1452` |
| Re-pointing a key at the shadow before the swap | (n/a) | Works; deletes cascade through the shadow; the swap carries the key |
| Same-named foreign key dropped and added in one `ALTER` | (not needed) | `ERROR 1826` |
| `INT` column referencing a `BIGINT` key | Allowed | `ERROR 3780`, even with checks off |
| Swap transaction | Held 11 ms; writers got `cached plan must not change result type` for `RETURNING` the widened `id` | (n/a) |
| `CREATE OR REPLACE VIEW` after widening a column it exposes | "cannot change data type of view column" | (allowed, per #39) |
| A column-level grant | Stored in `pg_attribute.attacl`; `relacl` stays NULL | (n/a) |
| Sequence vs `max(id)` after deleting the top rows | `last_value` 10, `max(id)` 5 | (n/a) |
| `AUTO_INCREMENT` after the swap | (n/a) | Continues past the copied maximum |

## Implementation notes

Built in #69. Where the build settles details this doc left open, or differs:

- **Derived, like the compatibility view.** The schema files' `rebuild` reaches planning at every
  stage (`Schema::table_rebuilds`; the table itself is `before`'s shape until contract). The
  planner adds the shadow (expand, migrate) or the old table (contract, as introspection reads it)
  and the copy triggers to the desired schema, so normal diffing creates and drops them;
  `_ruin_copy_*` and `_ruin_old_*` tables are read back by introspection (other `_ruin_*` names
  stay hidden). The swap is one operation, `SwapTables`, which `table_copy::resolve` also applies
  to the current schema, so the differ sees the tables as it leaves them.
- **Trigger names.** The copy triggers are named like every sync trigger,
  `_ruin_sync_<table>_copy_<hash>` (and `_back_` for the reverse ones), so introspection reads
  them back and adoption matches them as it does the others. The name doesn't depend on the table
  a trigger is on: MySQL creates a trigger on one table and renames that table into place.
- **No upsert that hides a conflict.** On Postgres the triggers update the row by the old key,
  then insert it where missing (not `ON CONFLICT DO UPDATE` or `ON DUPLICATE KEY UPDATE`, which
  act on *any* unique key and would merge a row colliding on a key new to the shape into another
  row). On MySQL they insert first and, on a duplicate, update by the old key, raising the
  duplicate (SQLSTATE 23000, error 1062, as the app expects) where no row has that old key (a
  collision on another key): an update or `NOT EXISTS`
  probe of a missing row takes a gap lock, and concurrent inserts deadlocked on those (795 of 1200
  in a 4×300 insert load; none now, as on a plain table, covered by a test writing from four
  connections through every stage). The
  copy inserts what the shadow hasn't by the old key: `ON CONFLICT (<old key>) DO NOTHING` on
  Postgres, an anti-join on MySQL (its `ON DUPLICATE KEY UPDATE` no-op has the same problem). Any
  other conflict is an error. In reverse, a row new to the new table is a plain insert: a
  duplicate of the old key fails, so it is skipped and marks the old table diverged, rather than
  overwriting another row.
- **The cursor.** On Postgres each batch's statement upserts its cursor in a CTE (one
  transaction); on MySQL it is written right after. A finished copy records `done`; later plans
  copy only while it isn't (so "No changes" holds at expand and migrate once it is). A shadow
  created again (after a rollback to off) clears an earlier record first. The anti-join pass and
  `VerifyCopied` run as the feature moves into migrate; `VerifyCopied` again as it moves into
  contract, outside the swap's transaction. A contract planned while the copy is unfinished is
  refused (set the feature to migrate, which resumes it).
- **Privileges.** The app's role needs privileges on its own table only. Postgres's copy trigger
  functions are `SECURITY DEFINER`, owned by ruin's role (which owns the shadow, the old table and
  `_ruin_meta`), with `EXECUTE` revoked from `PUBLIC`; MySQL triggers run as their definer
  already. So nothing in them may resolve through a schema the app's role can create in (an
  `=` for `varchar`, which `pg_catalog` has no exact one of, defined in `public` would run with
  ruin's privileges): `search_path` is `pg_catalog, pg_temp` only (functions and operators are
  never looked up in `pg_temp`), every relation is qualified with the schema (substituted when
  the function is created, from `current_schema()`), every comparison is
  `OPERATOR(pg_catalog.=)`, and there are no other function calls or casts but
  `pg_catalog.text`'s. A `json` key is refused when planning; a key (old or new) of a type ruin
  doesn't model is looked up by the gate in the catalog (a domain by its base type, an enum as
  such, any other type by a default btree class of `pg_catalog`'s, its own or one it coerces to
  as it is) and refused where there is none (`ltree`) or where the type has a btree class of its
  own elsewhere that the catalog's comparisons wouldn't use (`citext`), naming the column. Other
  columns of such types are compared as text by the verify. (Domains, and enums the schema files
  don't declare, aren't modelled by ruin anyway.)
- **The tables the triggers write** (the shadow, and after the swap the old table) are left to
  ruin's role: every other role's privileges on them revoked (column ones with them) and ruin's
  role made their owner, when the triggers writing them are created (at expand, at the swap, at a
  swap back). A role that could put a trigger on one (TRIGGER, which `GRANT ALL` includes, or
  ownership) would otherwise have it run as ruin's role on its next write. Where ruin's role
  can't take a table over, the plan fails. Any trigger or rule on such a table refuses it too,
  checked in the swap's own transaction (a trigger the app's role puts on its own table, under
  any name, moves with the table at the rename); the gate refuses triggers on the live table
  other than ruin's own, by exact name, earlier and naming them. A table with triggers of its
  own can't be rebuilt with them: drop them for the rebuild and set them up again after
  `feature finish`. The swap copies the table's privileges and owner onto
  the table moving in, either way, so the live table keeps them. `_ruin_meta`, which the reverse
  trigger writes, must have no triggers, no role but its owner holding TRIGGER, and belong to
  ruin's role (checked by the gate; where the role ruin runs as changed since it made the
  table, `ALTER TABLE _ruin_meta OWNER TO <ruin's role>`). The ownership check on a leftover shadow proves nothing
  where the app's role can `SET ROLE` to ruin's: it has ruin's privileges then anyway. The rebuild's own statements (the copy's key ranges and matches,
  the verify) take `pg_catalog`'s operators too; ruin's other statements, run as a privileged
  role, don't, so a schema an untrusted role can create in (`public` before Postgres 15) exposes
  them however rebuilds are written. Covered by a test planting such an operator as the app's
  role and writing at every stage. The reverse
  trigger's divergence record never fails the app's write (a failure to write it is a warning),
  and a deadlock, serialization failure, lock timeout or cancel is raised rather than taken for a
  divergence (the writer retries, and the reverse write with it). Covered by a test writing as a
  role with privileges on its tables only, at every stage.
- **The shadow's old-key index** (`_ruin_key_<table>`, unique) goes after the swap. Swapping back
  builds it again concurrently after the swap's transaction; meanwhile the forward triggers find
  rows without it (slower, not wrong: they don't rely on it for conflicts).
- **MySQL: no gap at the `RENAME`.** The swap creates the reverse triggers on the shadow *before*
  the `RENAME`, writing the old table's name, which doesn't exist yet; the forward triggers, on
  the old table after it, write the shadow's, which no longer does. Both skip a write to a missing
  table (a `CONTINUE HANDLER FOR 1146`), so writes are synced in both directions across the
  `RENAME` (MySQL prelocks a trigger's tables only as far as they exist; verified on 8.4). The
  forward triggers are dropped right after. The reverse triggers' handler for any other error
  records the divergence (`table_copy_diverged:<table>` in `_ruin_meta`), in the writer's
  transaction.
- **MySQL names.** Foreign key names are database-wide: the shadow's carry `_ruin_copy_<name>`;
  the swap renames the old table's to `_ruin_old_<name>` and then the new table's to theirs (drop
  and add with checks off, and the index MySQL made for each). A table with check constraints is
  refused: their names are database-wide too, can't be renamed, and adding one copies the table.
  Generated enum checks keep the shadow's generated name after the swap (found by shape, as after a
  rename). A self-referencing key is added at the swap with checks off.
- **MySQL crash recovery** keys on the progress record plus which of the three names exist: before
  the `RENAME` the swap is run again from the start (idempotent: triggers dropped if they exist
  and created, each child key re-pointed only where it isn't, a dropped one added back, a widened
  column left as it is); after it, only the trigger drops and renames still to do. A swap
  interrupted after its `RENAME` must finish in its own direction: planning the other stage is
  refused until it has. Before the `RENAME`, moving the other way just clears the record (either
  target of the child keys is right while the shadow is in step). Covered by a test stopping the
  apply after each statement, both ways.
- **Postgres's swap** takes every lock in its first statement (tables with `LOCK TABLE`, views
  with a no-op `ALTER VIEW ... OWNER TO`), drops the forward triggers, renames tables and indexes
  (the primary keys' found by lookup), sets each identity column's sequence to `greatest(max, the
  other sequence's position)`, re-points child keys and adds self-references `NOT VALID`
  (validated in a step after the commit), rebinds views (replaced in place where their output keeps
  its types, else dropped and created innermost first with their privileges, column privileges,
  owners and comments put back), copies privileges (the incoming table's own revoked first),
  owner, comments, storage options, replica identity and statistics targets, and creates the
  reverse triggers. The same statements, roles swapped, swap back. Refused before the rebuild
  starts and again before the swap: row-level security or policies, triggers ruin doesn't manage,
  publication membership, and views in other schemas or materialized views reading the table
  (they bind to it, so would keep reading the old one). Options set on a view by hand (not in
  the schema files, e.g. `security_barrier`) are lost where the swap drops and creates it.
- **SQLite** renames with `legacy_alter_table` on, so foreign keys, views and triggers naming the
  table keep naming it; the old table keeps no indexes (their names go to the new table; swapping
  back builds them again). Triggers ruin doesn't manage are refused, as on MySQL.
- **Dependents ruin doesn't move** are refused, named, before the rebuild starts, before the swap
  and before a swap back: the gate compares the catalog's dependents with the views and child tables the model
  knows (`RebuildCheck::Carried`). On Postgres, views from `pg_depend` (so a view whose SQL ruin
  can't read, `LATERAL ROWS FROM (...)` or `xmlelement(name ...)` say, which it wouldn't rebind)
  and foreign keys, matched by table and name (so an ignored key on a table ruin manages is
  caught); on MySQL, foreign keys (its views name tables by name). Views the same plan drops
  don't count. Before a swap back, the old table is also compared with the new one
  (`VerifyCopied`), a backstop for a missed write whose divergence record failed too.
- **Names ruin reserves.** A `_ruin_old_<table>` that none of the rebuild's triggers or
  `_ruin_meta` records account for is refused, not swapped in. A shadow alone may be one an apply
  stopped right after creating (before its triggers, on any engine): on Postgres it must belong to
  ruin's role (one another role made could carry anything the copy, run as ruin's role, would
  run; MySQL triggers run as their definer, SQLite has no roles). Wherever the plan copies into or
  swaps them, a check refuses triggers (and Postgres rules) on them but the rebuild's own, by
  exact name.
- **Tables referencing each other** can't be rebuilt at once (in one feature or two): each swap
  moves the keys of the tables it knows to the table moving in, not those of the other's shadow.
  Refused at load; rebuild one, finish it, then the other.
- **Names.** Every name a rebuild makes (shadow, old table, temporary index, key and constraint
  names, `_ruin_key_`) fits 63 bytes, Postgres's limit and the tightest; past it the name is cut
  and a hash of the full name appended (the primary key index's too, renamed at the swap).
- **NULLs.** A column joining the primary key must be NOT NULL in the table as it is (declared
  `null = false`, which the table as it is gets in the next plan, whatever the stage, checked against
  its rows): refused at load
  otherwise. A unique index with `nulls_distinct = false` counts rows sharing NULLs as
  duplicates in its pre-check.
- **`before`** gives the earlier shape of what changes. It can't express an index or unique
  constraint the table doesn't have yet (a block in `before` only replaces the declared one of
  that name): add a new index in a change of its own, before or after the rebuild.
- **The stranded-view safety net** (see [table-replaces.md](table-replaces.md#implementation-notes))
  covers the names a rebuild takes away: the shadow at the swap, the old table at a swap back, and
  either when dropped.
- **Sizes.** Plans show the table's size with the copy, the old table's with the swap, and each
  MySQL child's with its rewrite, read when planning (`Schema::table_sizes`, left out of the
  fingerprint). `ruin features` doesn't show the old table's size yet.
- **`--apply-non-destructive`** holds back a MySQL swap that rewrites child tables (the feature
  stays at migrate, the shadow in step); every other swap is not destructive.
- **`feature finish`** drops `_ruin_old_<table>` labelled with the feature (from a
  `table_copy_feature:<table>` record the swap writes, or the copy triggers), so
  `--allow-destructive=<feature>` covers it, for a feature the plan finishes too.
- **MySQL self-references.** A foreign key from the table to its own widened key column must widen
  with it (MySQL refuses a key between differing types): refused when planning, naming the column.
- **Other changes to the table** are refused at load rather than layered on the rebuild: another
  lifecycle feature changing the table (a column, a constraint, a column group from #67, a table
  rename) while both are in flight, a column group in the rebuild's own feature at any stage (the
  swap would have to follow the group's stages), and a table-level `replaces` in the same block
  until its feature is finished. One after the other works: order them with `requires`.
- **Not built:** partitioning (#13).

## Decisions

Decided by the owner in review:

1. **Spelled `rebuild { feature = f, ... }`**, a separate block, not `replaces { mode = "copy" }`:
   the table keeps its name, and the risk differs from a rename.
2. **`_ruin_old_<table>` is kept after the swap until `feature finish`**, as the rollback path.
3. **Reverse sync after the swap is kept.** Reverse triggers keep `_ruin_old_<table>` current
   after contract, so a rollback from contract to migrate swaps back without losing writes. A
   write the old shape can't take is skipped and marks it diverged, after which rollback is
   refused. SQLite keeps no reverse triggers, so a rollback on SQLite loses writes and needs
   `--allow-destructive`. The alternative, a stale copy only, was not chosen.
4. **MySQL foreign keys between differing types:** warn and require `--allow-destructive`. The
   same plan widens the referencing columns by dropping and re-adding the foreign keys and copying
   each child table, and shows those rewrites. No refusal, and no coordinated multi-table copy
   beyond this.
5. **Build order:** last of the six steps in [table-replaces.md](table-replaces.md#build-order):
   #38's resolver, #39 slice 1, #41 rename mode, #38 groups, #39 phase 2, then this.
