# Table split and merge

Item 8 of the api-market backlog: moving columns from one table to another (`users` ->
`users` + `user_profiles`) while old and new app versions run side by side. Before this, ruin
could only rename or replace a column within its table; a split meant a hand-written
`INSERT ... SELECT`, cross-table triggers and a careful drop.

## Scope

In scope: columns moving between two tables **keyed one to one**, in either direction. A
*split* moves columns from the parent to a child table (new or existing); a *merge* moves them
from the child back into the parent, usually dropping the child at contract. Both are the same
mechanism with the roles swapped.

Out of scope, by decision:

- **Merging two same-shaped tables into one** (rows of `a` and `b` into `ab`): rows, not
  columns, move; keys may collide; and the old app versions' writes to either table would have to
  be routed by a rule. That is a data migration with application semantics: do it with data
  steps, or in the application.
- **Horizontal splits** (rows by a predicate into an archive table): an archival job, which the
  roadmap leaves to the application.
- **Transforms while moving** (`using`/`reverse` across tables): move the column first, then
  change it with a same-table `replaces`.

## Syntax

One mental model: `replaces` already says "this column takes over from that one; it is
backfilled, synced, and the old one goes at contract". A split or merge is `replaces` naming a
column of another table:

```hcl
feature "profile_split" { lifecycle = true }

table "users" {
  column "id" { type = bigint }
  column "email" { type = text }
  primary_key { columns = [column.id] }
}

table "user_profiles" {
  from { feature = profile_split }       # optional: the table appears at expand
  column "user_id" { type = bigint }
  column "bio" {
    type = text
    replaces {
      column     = table.users.column.bio
      feature    = profile_split
      sync       = "bidirectional"       # default; or "forward" or "none"
      batch_size = 1000
    }
  }
  primary_key { columns = [column.user_id] }
  foreign_key "user_profiles_user_id_fkey" {
    columns    = [column.user_id]
    references = [table.users.column.id]
    on_delete  = cascade
  }
}
```

A merge is the inverse: `users.bio` has `replaces { column = table.user_profiles.column.bio }`
and `user_profiles` has `until = profile_merge` if it goes.

As with a same-table `replaces`, the files show the final shape: the old column is derived
from the new one when it is not declared (and must then exist in the database, or the plan stops:
it is almost certainly a typo), and a declared old column goes at contract without needing
`until`. Every column moving between the same two tables must use the same feature, `sync` and
`batch_size` (the rows move together); moving columns both ways between a pair at once, moving a
column twice, moving a primary key column and `using`/`reverse`/`carry_constraints` are refused
when loading.

## The key

The two tables must be keyed one to one: one table's whole primary key is a foreign key to the
other's whole primary key. That table is the *child*. ruin finds the key from that foreign key
(in either direction), so nothing names it twice, and uniqueness of the match is guaranteed by
the schema rather than by a data pre-check. Tables not keyed this way are refused with a message
saying what to declare.

The foreign key must be `on_delete = cascade` while the columns move: a parent row deleted by
either app version must take its child row along (a trigger would also do, but the database's own
cascade is simpler, works on every engine and is usually what a one-to-one extension table wants;
after `feature finish` it can be changed). Refused otherwise.

## Missing rows

**A missing child row reads as NULL in every moved column.** Child rows are created only where
there is a value to put in them:

- the copy (backfill) inserts a child row for each parent row with some moved column non-NULL
  that has no child row yet (split), or fills parent rows whose moved columns are all NULL from
  child rows with a value (merge);
- the triggers insert a missing child row when a parent write carries a value, and otherwise
  update the existing one.

Decided over "every parent row gets a child row" because of the new app version: it inserts the
parent (without the old columns, so the trigger creates nothing) and then its own child row,
which would conflict with a row the trigger had invented. With this rule only a write by the old
version that carries a value creates a child row, so the new version should still upsert child
rows (`ON CONFLICT DO UPDATE` / `ON DUPLICATE KEY UPDATE`) and read them with a LEFT JOIN; the
design note and the skill say so.

## Stages

| stage | old column | new column | rows | triggers |
|---|---|---|---|---|
| off | as declared | absent (the child table too, with a table-level `from`) | | |
| expand | `NOT NULL` relaxed | present, relaxed | copied across in batches | in place |
| migrate | as expand | as expand | copied again without sync (catch-up) | in place |
| contract | dropped (merge: the `until` table) | tightened (after `VerifyFilled`) | | dropped |

Rolling back (expand -> off, or from migrate) drops the new column (or table); with two-way sync
the old columns hold what the new version wrote, so it is allowed; with `sync = "forward"` or
`"none"` (MySQL: forward only) it would lose those writes and is refused unless `--allow-skip`
(see the rollback rules in [expand / migrate / contract](expand-migrate-contract.md)). Contract and rollback drops are destructive as for any lifecycle
feature (`--allow-destructive=<feature>`).

`CopyAcross` is a new logical operation (`copy bio, avatar from users to user_profiles`),
batched like a backfill and resumable the same way (a copied row no longer qualifies). Each moved
column is copied on its own, into rows where it is NULL and the source has a value (#24, #27):

- into a child, two passes: `INSERT INTO child (key, cols) SELECT ... FROM parent AS _s WHERE
  (any col NOT NULL) AND NOT EXISTS (SELECT 1 FROM child AS _t WHERE <key>) LIMIT n` for the rows
  the child lacks, then `UPDATE child SET col = coalesce(col, (SELECT ... FROM parent WHERE
  <key>)), ... WHERE child.key IN (SELECT ... WHERE (col IS NULL AND parent's col IS NOT NULL) OR
  ... LIMIT n)` for the rows it already has (a split into an existing table: before #24 those
  rows never got the value, and contract dropped it);
- into a parent: the same `UPDATE`, keyed by the parent (before, only rows whose moved columns
  were *all* NULL were filled); MySQL `UPDATE ... WHERE ... LIMIT n` (the subqueries read the
  other table, which MySQL allows).

As for column copies, the new column is added without its default while the copy runs (so
existing rows are NULL there until copied): until contract with two-way sync and for every
merge, until migrate for a split synced one way (its new side has no trigger to fill its
inserts), and not at all into a table the feature creates. A value already in the new copy is
kept, and the copy leaves both NULL where both are (the new column's default is for inserts
leaving both unset, and the rows the triggers insert, only where the old column has no default
and no unique key covers either column). With sync there is no catch-up
copy at migrate (see
[defaults](expand-migrate-contract.md#defaults-and-what-an-insert-trigger-does)). Plans warn
when the old column has a default the new one does not share.

## Triggers

A move's sync is one trigger per direction, each a `SyncTrigger` with a `link` (the other table,
the key pairs, the column pairs, whether the other table is the child). Named
`_ruin_sync_<table>_<first moved column>_<hash>`, so introspection, labels and the existing
drop/restore machinery treat them like column syncs. Every write is guarded by "only where the
values differ", so the trigger writing back changes nothing and the ping-pong stops after one
hop. Into a child, an update that finds no row inserts one if there is a value; into a parent
(the parent row always exists), an update; deleting a child row clears the parent's copies.

An insert follows the per-pair rules of column syncs (#27), column by column, where the other
row exists: a value in the new copy wins (the old version never writes it, and it has no
default yet), else the old copy's value is taken, else the new column's declared default (where
the old column has none); with
two-way sync the row just inserted is then updated to match (its own trigger finds nothing left
to write). Before, an insert wrote every moved column across, NULLs included, so the new version
inserting a child row without the moved column cleared the parent's value, and an old-version
insert overwrote what the new version had written. Where the other row is missing (a child row
not created yet), nothing is invented for a default: the pair reads NULL, as any missing child
row does, until contract gives the column its default.

- **Postgres:** an `AFTER INSERT OR UPDATE [OR DELETE]` row trigger running a plpgsql function:
  `UPDATE other ... WHERE key AND (col IS DISTINCT FROM NEW.col ...)`, then `IF NOT FOUND AND
  (a value) THEN INSERT ... ON CONFLICT DO NOTHING` (a concurrent insert by the new version
  wins). Locks: `SHARE ROW EXCLUSIVE` on the trigger's table only (checked by the live
  `declared_locks_match_pg_locks` test through the `table_split`/`table_merge` fixtures).
- **SQLite:** `AFTER` triggers per event (`_ins`, `_fwd` on `UPDATE OF` the moved columns, and
  `_rev` for the child-delete trigger, the suffix being free on a cross-table sync), with the
  same update-then-insert-if-missing body. When the other table is rebuilt, the trigger is
  dropped before and created again after, so it never names a dropped table.
- **MySQL:** `AFTER` triggers `_ins`, `_upd` and (into a parent) `_del`; `UPDATE ...; IF
  ROW_COUNT() = 0 AND (a value) THEN INSERT ... ON DUPLICATE KEY UPDATE k = k`. Introspection
  notes a `_del` part so dropping the sync drops it. **Two-way sync is refused**: MySQL refuses a
  trigger writing a table that the statement firing it uses (error 1442), which the trigger
  writing back always does. The plan stops with a message pointing at `sync = "forward"` (the
  new version then writes both copies, as with any forward sync) or `"none"`.

Ordering: triggers after the other table and its columns exist, copies after both triggers;
copies before the target is tightened and before the source is dropped. A dropped sync read
back from the database cannot say which other table it writes, so every `DropSync` now precedes
column and table drops and other tables' rebuilds (this adds one displayed dependency to one
existing SQLite snapshot, nothing else).

## Views

> A redesign is proposed in [view switching](view-switching.md) (#36): a correlated scalar
> subquery on the one-to-one key derives the other stage's shape, and a one-block `before`
> override replaces declaring the view twice. This section describes current behaviour.

Views are not rewritten across tables: turning `SELECT id, bio FROM users` into a join changes
the query's shape (join type, duplicate handling, other column references) in ways ruin cannot
check. A view reading a moved column at a stage that lacks it fails to load with a message
naming the move and the pattern to use: declare the view twice under the same name, one reading
the old column with `until = <feature>`, one reading the new one through a join with `from {
feature = <feature>.contract }`.

## Constraints

Constraints do not follow a column to another table (an index or check on `users.bio` may or
may not make sense on `user_profiles.bio`); they leave with the old column at contract, and
plans warn about each one that has no equivalent declared on the new column, and about foreign
keys referencing the moved column. Pre-checks treat the columns a copy fills as changed by the
plan (checked when the constraint is added), as for backfills.

## feature finish

Removes the `replaces` blocks and the `from` of the new table, deletes the old columns from the
source table's block (declared ones too, with the constraints on them) and an `until` table.

## Known gaps

- The child's key columns cannot change while the columns move (an update of the child's key is
  not synced).
- Deleting a child row with two-way sync clears the parent's copies; with forward sync on a split
  the new version's deletes are not seen by the old version.
- SQLite enforces the cascade only on connections with `PRAGMA foreign_keys = ON`; without it a
  deleted parent leaves its child row (as it would without ruin).
- During expand and migrate, a row inserted on the new side whose counterpart is missing (a
  merge's parent row with no child row) gets NULL rather than the new column's default; the
  default applies from contract.
- A split into a table that already has rows (#24): the copy and the triggers insert rows with
  only the key and the moved columns. Refused while another column of the child is NOT NULL
  without a default (the insert would fail); warned about otherwise, since the old version's own
  inserts into the child can then conflict with a row the trigger made (it must upsert), and
  rolling back to off keeps the rows they inserted (the moved columns go).
