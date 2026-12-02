# Table copy: rebuilding a table with both app versions live

Issue #28, second part. A proposal for review, **not for the first slice**: build [rename
mode](table-replaces.md) first. This was split out of `table-replaces.md` after review. It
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

Copy mode changes storage, not what the app sees: column names stay the same, and types may only
widen. The name stays too: rename in its own feature.

## Syntax

The spelling is an open question for the owner (see [Open questions](#open-questions)). Either:

```hcl
table "users" {
  replaces {                      # (a) the issue's spelling
    table   = table.users         # must be the table itself
    feature = widen_user_id
    mode    = "copy"
    before { column "id" { type = integer } }
  }
  ...
}
```

or:

```hcl
table "users" {
  rebuild {                       # (b) the review's preference
    feature    = widen_user_id
    batch_size = 5000             # default 1000, as for backfills
    before { column "id" { type = integer } }
  }
  ...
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
  or merge, a rename). The shadow would have to follow their stages.
- **MySQL: a type change on a column that foreign keys reference, or that is a foreign key.**
  MySQL refuses `INT` referencing `BIGINT` (`ERROR 3780`), even with `foreign_key_checks = 0`
  (verified), so a parent and its children cannot be widened one at a time with the key in place.
  Postgres accepts `integer` referencing `bigint` (verified).
- **Postgres: objects the swap would not carry and ruin doesn't model:** RLS policies, triggers
  ruin doesn't manage, publication membership. They are listed in the refusal.
- **The new key is not unique on existing data.** The plan checks with `SELECT <new key> FROM t
  GROUP BY <new key> HAVING count(*) > 1 LIMIT 1` *before* installing anything. The same check
  runs for every unique constraint new to the shape.

## Stages

| stage | `users` | shadow `_ruin_copy_users` | triggers | rows |
|---|---|---|---|---|
| off | as `before` | absent | | |
| expand | as `before` | created in the new shape | forward triggers on `users` | copied in batches |
| migrate | as expand | as expand | in place | verified (`VerifyCopied`) |
| contract | swapped: the shadow becomes `users`, the old one is dropped | | dropped | |

- **The app sees the new shape only from contract,** and only as widened types. Deploy the app
  version that handles them (64-bit ids) before contract.
- **Rolling back expand -> off** drops the triggers and the shadow. The shadow is derived, so
  nothing is lost and it is not gated as destructive.
- **Contract drops the old table,** gated like any drop (`--allow-destructive=<feature>`).
  `--apply-non-destructive` defers the whole swap, so the feature stays at migrate with the
  triggers running.
- **The plan shows the table's size** (`pg_total_relation_size`, `data_length + index_length`).
  The copy needs that much disk again, plus WAL or binlog for every row.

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

Batches walk the old key in order. Each locks the rows it reads in share mode. Without that, a
batch that read a row before a concurrent delete committed would insert it into the shadow
after the delete's trigger had removed it:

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

**Resuming.** The cursor (the last old key copied) is stored in `_ruin_meta`, under the feature,
**in the same transaction as the batch** on Postgres, and right after it on MySQL. On MySQL,
after a crash the stored cursor can lag by one batch, which is harmless, since the copy is
idempotent. Resuming from the shadow's highest key would lose rows: from expand on, the
triggers insert new high keys into the shadow, so after a crash its maximum is far ahead of
the copy. As a second line, `VerifyCopied` below finds any key range the copy skipped. Migrate
then re-copies it with an anti-join (`... WHERE NOT EXISTS (SELECT 1 FROM shadow WHERE <old
key>)`), batched the same way.

**`VerifyCopied`** runs in migrate, and again at the start of contract outside the lock. It
compares the two tables in key ranges of `batch_size`, both ways: `NOT EXISTS` on the key, and
`IS DISTINCT FROM` on each column. It must find nothing. The triggers write both tables in the
writer's transaction, so one statement's snapshot sees them consistent.

## The swap and its lock

### Postgres

One transaction (verified: held for 11 ms on a 5,000-row table, with four writers running):

```sql
SET LOCAL lock_timeout = '2s';
LOCK TABLE users, _ruin_copy_users IN ACCESS EXCLUSIVE MODE;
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
-- after commit:
ALTER TABLE orders VALIDATE CONSTRAINT orders_user_id_fkey;               -- SHARE UPDATE EXCLUSIVE
DROP TABLE _ruin_old_users;                                                -- destructive, gated
```

- **Sequences.** `setval` uses `greatest(max(id), the old sequence's last_value)`. Ids handed
  out and then deleted (or rolled back) leave the sequence ahead of `max(id)`: after deleting the
  top five of ten rows, `max(id)` was 5 and `last_value` 10 (verified). Restarting at 6 would
  reuse ids that logs, caches, other systems or soft references may still hold. The same applies
  to identity columns (`pg_get_serial_sequence` covers both). If the old column had no sequence,
  `max(id)` alone is used.
- **Locks.** `AccessExclusiveLock` on `users`, the shadow, each referencing table (for `DROP
  CONSTRAINT`) and each dependent view, observed in `pg_locks`. They are held only for catalog
  changes: `max(id)` uses the index, and the foreign keys are `NOT VALID`. On `lock_timeout` the
  transaction rolls back and is retried with backoff (default 5 tries), then the apply fails.
  The triggers are still running, so the next apply tries again. The plan declares these locks,
  checked by `declared_locks_match_pg_locks`.
- **Dependent views, transitively.** Views bind to the old table's OID, so each must be
  recreated, and dropping a view requires dropping the views built on it. ruin takes the
  closure of views depending on the table (through `pg_depend`/`pg_rewrite`, which
  `views::resolve_dependencies` mirrors from the files). It drops them from the outermost in, then
  creates them from the innermost out, restoring each one's privileges, column privileges
  included. `CREATE OR REPLACE` is used where #39's rule allows it (existing columns unchanged
  in name, type and collation; columns may be appended). A widened column changes the type, so a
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
DROP TABLE _ruin_old_users;                                                -- destructive, gated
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
  is short and the swap is retried as on Postgres.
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
| the `RENAME` | `users` is the new shape, `_ruin_old_users` exists with the copy triggers on it | Drops the triggers, then the old table (still gated), then renames the shadow's keys. |
| renaming the shadow's own keys | a key under its temporary name | Finishes the renames. |

Recognition keys on names ruin reserves (`_ruin_copy_*`, `_ruin_old_*`) together with the
feature's recorded stage and a `_ruin_meta` record of the swap's progress, written before each
step. A `_ruin_*` table that no feature in flight explains is reported, not touched.

### SQLite

A copy is the table rebuild ruin already does (create, copy, drop, rename, with `PRAGMA
foreign_keys` off around it), **at contract**, and expand and migrate do nothing. SQLite has one
writer and runs each plan in one transaction, so a shadow filled at expand would hold the same
write lock for the same copy, only earlier. Foreign keys name tables by text, so nothing needs
re-pointing.

## `feature finish`

Deletes the block (`replaces` or `rebuild`), `before` included, with the feature, as for every
feature.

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
- drop table _ruin_old_users                              [widen_user_id]  DATA LOSS (gated)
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

## Open questions

- **Spelling.** `replaces { mode = "copy" }` names the table twice; `rebuild { feature, before }`
  doesn't. The review leans towards `rebuild`.
- **Keep `_ruin_old_users`** for a while after the swap, as a manual escape hatch? It would be
  stale (there is no reverse sync), so it is only useful for forensics.
- **MySQL foreign keys between differing types.** Refuse, as above, or a coordinated multi-table
  copy, with the children's columns and the parent's key swapped in one `RENAME TABLE`?
