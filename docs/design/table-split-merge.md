# Table split and merge

Item 8 of the api-market backlog: moving columns from one table to another (`users` ->
`users` + `user_profiles`) while old and new app versions run side by side. Before this, ruin
could only rename or replace a column within its table; a split meant a hand-written
`INSERT ... SELECT`, cross-table triggers and a careful drop.

## Scope

In scope: columns moving between two tables **keyed one to one**, in either direction. A
*split* moves columns from the parent to a child table the feature creates; a *merge* moves them
from the child back into the parent, usually dropping the child at contract. Both are the same
mechanism with the roles swapped. A split into a table that already exists is refused (see
[splits into an existing table](#splits-into-an-existing-table-54)).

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
  from { feature = profile_split }       # required for a split: the table appears at expand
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
  ... LIMIT n)` for the rows it already has (a split into an existing table that left off
  before #54 refused those: before #24 its rows never got the value, and contract dropped it);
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

## Splits into an existing table (#54)

**Decided: refused, with no opt-in.** A split into a table the feature does not create (no
table-level `from { feature = ... }`) stops the feature leaving off, with a message suggesting a
new table instead, or dropping or reworking the existing table before the split. The owner judged
it an edge case not worth an attribute or runtime machinery. Details:

- The check is a transition rule (`Refusal::Unsupported`), not a loading error. Loading marks the
  feature's pairs (`Pair::refuses_expand`), and the rules refuse off → anything for them. So a
  feature that left off under an older ruin keeps loading, moving and rolling back as before.
  `--allow-skip`/`--allow-backward` do not lift it. An empty database does: there is no old app
  version to collide with.
- Merges are unaffected: their target is the parent, whose row always exists, so nothing is
  inserted into a table the old version writes.
- The warning #46 added (old-version inserts must upsert, rollback leaves rows) is gone. The
  refusal of a split while another column of the child is `NOT NULL` without a default stays,
  for features already past off.
- `table_split_into_existing_table_is_refused` (testkit, every engine) and the simulator (which
  still picks an existing child now and then, and expects the refusal) check it.

Why: a split into an existing table puts rows into a table the old app version already owns.
During expand the copy and the parent's trigger insert a child row for every parent row that has
a value and no child row. Two failures follow:

1. **The old version's own child inserts collide.** It inserts `users (id, email, bio)`, the
   trigger creates `user_profiles (user_id, bio)`, then its `INSERT INTO user_profiles (user_id,
   nickname)` fails on the primary key. The same happens later to an old version that creates the
   child row lazily for a parent the copy already gave one. The new version is told to upsert;
   the old one cannot be.
2. **Rolling back leaves the rows.** expand → off drops the triggers and `user_profiles.bio` but
   keeps the rows, so the old version's insert from (1) keeps failing after the rollback.
3. **The old version sees rows it did not make.** Anything that reads "a child row exists" as a
   fact (a `has_profile` check, a count, an admin listing, a `JOIN` instead of a `LEFT JOIN`)
   changes meaning during expand, whatever ruin does about (1) and (2).

The trigger's own insert is not the problem: it already yields on conflict (`ON CONFLICT DO
NOTHING`, `ON DUPLICATE KEY UPDATE k = k`, `NOT EXISTS`). Making the triggers upsert is what
they already do; the statement that fails is the app's.

The options considered follow, as proposed in #57, for the record.

### Options considered

All SQL below was run against Postgres 17, SQLite 3.53 and MySQL 8.4 with `users` / `user_profiles
(user_id, nickname NOT NULL DEFAULT '')` and a forward split of `bio`; the scripts are in the
description of #57.

**A. Refuse, unless the files say the old version copes** (proposed; the owner chose to refuse
with no opt-in). Loading refuses a split into an
existing table unless the `replaces` block says what the old version does with the child table:

```hcl
column "bio" {
  type = text
  replaces {
    column              = table.users.column.bio
    feature             = profile_split
    old_version_inserts = "none"    # or "upsert"
  }
}
```

`"none"`: the old version never inserts child rows (only reads or updates them). `"upsert"`: it
inserts with `ON CONFLICT` / `ON DUPLICATE KEY` / `INSERT OR IGNORE`. Either way it claims that
rows it did not make are harmless to it, which covers (1), (2) and (3). Both values behave the
same in ruin; the plan shows the claim on the copy and trigger steps. Like `sync`, every column
moving between the pair must agree. Not needed (and refused) for a table the feature creates or
for a merge (the parent row always exists). The refusal says the alternatives: fix the old
version first, or move the columns to a new table (`user_profile_bios`) and merge later.

Same on every engine, no SQL, no new objects. Cost: a release of the old app that upserts, or a
new table, before a split into an existing one. For a feature already past off when this ships,
the attribute is only required on entering expand, so features in flight keep loading (with
today's warning).

**B. Mark the rows ruin creates, and delete them on rollback.** Fixes (2) only.

Where the marker lives:

- *A column on the child* (`_ruin_created boolean`) is rejected: it changes a table the old
  version reads and writes. `SELECT *` and strict ORM mappings see it, and an `INSERT INTO
  user_profiles VALUES (...)` without a column list breaks. Dropping it is a rebuild on SQLite
  before 3.35.
- *A ruin-owned side table* is the one that works: `_ruin_rows_<hash> (<child key columns>
  PRIMARY KEY REFERENCES child ON DELETE CASCADE)`, created at expand and dropped at contract or
  rollback. The cascade drops the marker when either version deletes the row, or when its
  parent goes (checked on all three engines).

Marking: in the parent's trigger, insert the marker only if the child insert inserted a row
(Postgres `ON CONFLICT DO NOTHING RETURNING ... INTO k`; MySQL `INSERT IGNORE` then `ROW_COUNT() =
1`; SQLite `changes() > 0` after the `INSERT ... SELECT ... WHERE NOT EXISTS`). In the copy:
Postgres `WITH ins AS (INSERT ... RETURNING key) INSERT INTO _ruin_rows SELECT key FROM ins`;
SQLite and MySQL collect the batch's missing keys first (MySQL into a temporary table: `CREATE
TEMPORARY TABLE ... SELECT ... FOR UPDATE` is refused, error 1746, so create, then `INSERT ...
SELECT`), insert the child rows with a plain `INSERT` (a duplicate means the app got there first:
retry the batch), then the markers, in one transaction.

A marked row becomes the app's when a column other than the key and the moved ones changes: an
`AFTER UPDATE` trigger on the child deletes its marker (Postgres generically, `(to_jsonb(NEW) -
'bio') IS DISTINCT FROM (to_jsonb(OLD) - 'bio')`; SQLite and MySQL list the columns). An update
to a moved column only keeps the mark: the parent holds that value, so the old version loses
nothing it knows about. Rollback, after the triggers are dropped (the child's delete trigger
would clear the parent's copy) and before the column goes: `DELETE FROM child WHERE key IN
(SELECT key FROM _ruin_rows_<hash>)`. Checked on all three: the off state comes back exactly,
apart from rows the app has adopted, and the old version's inserts for those parents succeed.

Costs: an object per move, one more write per created row, and a destructive rollback step
(rows another table references by foreign key may block it or cascade further). (1) and (3)
stay.

**C. Keep the triggers out of the old version's way.** Three ways, none on every engine:

- *C1. Create child rows at commit* (Postgres only): the immediate trigger only updates an
  existing child row, and a `CREATE CONSTRAINT TRIGGER ... AFTER INSERT OR UPDATE OF bio ON users
  DEFERRABLE INITIALLY DEFERRED` runs `INSERT ... SELECT` from the parent's current row `ON
  CONFLICT (key) DO UPDATE SET bio = excluded.bio WHERE child.bio IS NULL`. Checked: the old
  version inserting parent and child in one transaction now succeeds, and the child gets the
  value. But only the same-transaction case: a later, lazy insert collides as before (also
  checked), and copy-created rows are untouched. SQLite and MySQL have no deferred triggers.
- *C2. Let the old version's insert take over a ruin-made row* (Postgres and SQLite; needs B's
  marker): a `BEFORE INSERT` trigger on the child that, when the key is marked, carries the moved
  values into `NEW` and deletes the marked row, so the insert goes through. Checked on both, for
  same-transaction and lazy inserts; rows the app made still conflict, as they should. SQLite
  `BEFORE` triggers cannot assign `NEW`, so an `AFTER INSERT` trigger fills the moved column back
  from the parent. **MySQL refuses it** (error 1442: a trigger cannot modify the table its
  statement uses), and nothing else on MySQL can turn the app's `INSERT` into something else.
  Also: a trigger on every child insert, a delete and reinsert of a row other tables may
  reference already, the new version's upsert takes the insert path instead of `DO UPDATE`, and
  SQLite calls a `BEFORE` trigger that changes the table "undefined" for the rows being
  changed (here the deleted row is a different one, and it worked, but it is close).
- *C3. Never create child rows during expand*, only update existing ones, and create the rest at
  migrate. The value stays in the parent, so the new version, which reads the child, sees NULL
  for every parent the old version wrote during the rollout. Rejected. A Postgres conditional
  `DO INSTEAD` rule turning the old version's insert into an update is rejected too: Postgres then
  refuses every `INSERT ... ON CONFLICT` on the table, the new version's upserts and ruin's own
  trigger included (checked).

**D. Combinations.** B + C2 fixes (1) and (2) on Postgres and SQLite. It still needs A on MySQL,
and (3) needs A everywhere. A + B makes a rollback restore off exactly for users who opted in;
under A's claim leftover rows are harmless, so B only buys tidiness.

### Comparison

| | (1) collisions | (2) rollback | (3) unexpected rows | Postgres | SQLite | MySQL | new objects |
|---|---|---|---|---|---|---|---|
| A. opt-in | user claims | user claims | user claims | ✓ | ✓ | ✓ | none |
| B. side-table marker | – | fixed | – | ✓ | ✓ | ✓ | table + child trigger |
| C1. deferred creation | same transaction only | – | – | ✓ | ✗ | ✗ | constraint trigger |
| C2. take-over insert | fixed | – | – | ✓ | ✓ | ✗ | `BEFORE INSERT` trigger + B |
| C3. no rows in expand | fixed | fixed | fixed | new version reads NULL: rejected | | | |

### Recommendation (proposed)

A, the only option that covers (3), works the same on all three engines and adds no runtime
objects; B as an add-on if rollbacks should restore off exactly. The decision above keeps A's
refusal and drops its opt-in.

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
- A feature that left off before #54 with a split into an existing table keeps the old
  behaviour: the copy and the triggers insert rows with only the key and the moved columns, the
  old version's own inserts into the child can conflict with them, and rolling back to off keeps
  them (the moved columns go).
