# Expand / Migrate / Contract

Status: **E1–E4 implemented**: lifecycle features, stage tracking, batched backfill,
verification before contract, dual-write triggers, automatic view switching, shorthands
(`replaces`, `tighten`), `ruin features` and `ruin feature finish`; table splits and merges
([design](table-split-merge.md)); rollbacks by sync mode and feature dependencies (`requires`).
E5 remains. A runnable example is in
[`examples/rename-column`](../../examples/rename-column).

## Problem

ruin plans a single jump from the current schema to the desired one. During a rolling deploy,
app version N and N+1 run at the same time, and any breaking change made in one jump (rename a
column, change its type, add `NOT NULL`, split a table) breaks one of them.

Expand/migrate/contract (EMC) splits a breaking change into phases, each compatible with every
app version running at that moment:

1. **Expand**: add the new structures alongside the old ones, and copy existing data across
   (backfill). The new app version rolls out while the old one still runs.
2. **Migrate**: once the rollout is done, catch up what old instances wrote meanwhile (without
   sync; with sync the triggers already copied every write, so there is nothing to catch up). Only the
   new version runs; the old structures stay, so it can still be rolled back.
3. **Contract**: once the old version need not come back, remove the old structures and tighten
   constraints.

## Which app versions run at each stage

This is the one definition the stage rules, the docs and `ruin feature advance --plan-only`
(which prints it) share. "Old" is the app version from before the feature, "new" the one
written for its final shape.

| Stage    | App versions that may run |
|----------|---------------------------|
| off      | only the old one |
| expand   | the old and the new one side by side: the new one rolls out during expand |
| migrate  | only the new one: every old instance is gone. The old one may come back only through a rollback the feature's sync allows (below) |
| contract | only the new one, which no longer touches the old structures |

So `advance` to migrate means "the rollout is finished", and `advance` to contract means "we no
longer need to roll the app back". Enum value renames read the same table with "new" being a
version that reads both values (see [enum value renames](enum-value-renames.md)).

## Prior art

- **pgroll** (Postgres): imperative JSON migrations, one versioned view schema per migration so
  each app version sees its own shape, plus triggers for dual writes. Postgres-only.
- **Reshape**: same idea, archived.
- Atlas, pgschema, sqldef: no native EMC.

ruin's angle: declarative, works across dialects, and built on feature flags.

## Lifecycle features

On/off flags are unchanged (`enabled = feature.x`) and remain the tool for simple additions. A
*lifecycle* feature instead has a stage per environment:

```
off → expand → migrate → contract
```

```hcl
feature "email_rename" {
  lifecycle   = true
  description = "Rename users.email to email_address"
}

table "users" {
  column "email" {
    type  = text
    null  = false
    until = email_rename               # removed at contract (the default for until)
  }

  column "email_address" {
    type = text
    null = false
    from {
      feature  = email_rename.expand   # added at expand (the default for from)
      backfill = column.email          # or sql("lower(email)")
    }
  }

  unique "users_email_key"         { columns = [column.email] }
  unique "users_email_address_key" { columns = [column.email_address] }
}
```

```toml
[env.prod.features]
email_rename = "expand"
```

- The feature is always named by one keyword, `feature`: `from { feature = email_rename }` and
  the shorthands' `replaces { feature = ... }` / `tighten { feature = ... }`. `until =
  email_rename` is the one exception, an attribute, since it never says more than the feature.
- Each has exactly one form. `from` is always a block, because it is where `backfill`, `sync`
  and `batch_size` live (where the new column's data comes from); a second, attribute form for
  the cases without them would be two spellings of the same thing. `until` is always an
  attribute. A reference is `email_rename` or `email_rename.migrate` (the stage defaults to
  expand for `from` and contract for `until`).
- They work on tables, columns, indexes, unique constraints, checks, foreign keys, views and enums.
- Mixing the two kinds is an error: `enabled` on a lifecycle feature, `from`/`until` on an
  on/off one, or an on/off value (`on`) for a lifecycle feature.
- Stages can be overridden per run: `-F email_rename=migrate`.

## What each stage looks like

The schema files describe the final shape. ruin derives the shape for each stage.

| Stage    | Old column | New column | Constraints | Runs |
|----------|------------|------------|-------------|------|
| off      | as declared | absent | old only | none |
| expand   | `NOT NULL` relaxed | present, `NOT NULL` relaxed, no default (a copied column) | old and new, enforced | backfill (fills existing rows) |
| migrate  | same as expand | same as expand (without sync: its default) | same as expand | without sync: backfill again (catches up) |
| contract | removed | as declared (tightened) | new only | none |

### Why only `NOT NULL` is relaxed

The data copy is not the problem; backfill fills existing rows from the old column. The problem
is the rollout window. During expand, old app instances are still running and their `INSERT`s
don't know the new column exists, so a `NOT NULL` new column would reject them. In the same way,
the new app stops writing the old column, so its `NOT NULL` would reject the new app's inserts.
Both stay relaxed through migrate, where a rollback may bring the old version back, until
contract.

Everything else stays enforced from expand. Unique, check and foreign-key constraints all accept
NULL, which is exactly how a not-yet-backfilled row looks. So new-app writes can't violate them,
and a backfill that would collide (say `lower(email)` producing duplicates) fails at expand or
migrate, not at contract.

### Constraints follow their columns

A constraint inherits the lifecycle of the columns it references: one on `email_address` appears
with it, and one on `email` disappears with it. Check expressions are parsed to find their
columns. No separate annotation is needed, though constraints accept `from`/`until` too.

`replaces` carries the old column's constraints to the new one (see Shorthands). In the long
form, or with `carry_constraints = false`, a constraint on the old column that has no
counterpart on the new one (say `unique` on `email` but nothing on `email_address`) would
silently vanish at contract, so `ruin plan` and `ruin validate` warn about it, as they do about
a foreign key referencing the old column that cannot move (no unique key on the new column, or
a `using` transform changing the values) and is dropped at contract.

A foreign key *referencing* a column of a copy pair follows the pair rather than the column:
while both exist it keeps referencing the old column, which is filled (the new one is not
backfilled yet, so pointing at it would reject existing rows); once the old one is gone, at
contract, it references the new one. A key written against the old column is likewise moved to
the new one at contract. This needs a primary key, unique constraint or unique index on the
column it moves to.

## Backfill

`backfill` fills the new column where it is NULL:

- on **entering expand**, to fill existing rows as soon as the column exists, and
- on **entering migrate**, to catch up rows that old app instances wrote during the rollout (only
  without sync: a sync trigger already copied them, see [defaults](#defaults-and-what-an-insert-trigger-does)).

It runs in **batches**, by default 1000 rows; set this with `from { batch_size = 5000 }`.
Batches walk the table in primary key order (keyset batching): each reads the next batch's keys,
then fills the rows up to the last of them:

```sql
SELECT id FROM users WHERE id > :after ORDER BY id LIMIT 1000;   -- this batch's keys
UPDATE users SET email_address = email
WHERE email_address IS NULL AND email IS NOT NULL AND id > :after AND id <= :last;
-- until a batch finds fewer than 1000 keys; that last batch has no upper bound
```

- Each batch reads about `batch_size` keys, and one walk reads each row once, so a backfill is
  linear in the table's size. (Picking "the next 1000 rows still NULL" instead would rescan the
  rows already filled, and on Postgres their dead tuples, every batch: quadratic on a large
  table.) A walk starts from the beginning each time it runs (a resumed apply walks the table
  again, filling only what is still NULL).
- Rows whose source is NULL are left alone, and not looked at again in the same walk.
- **Keys.** A composite key is compared as a row value (`(a, b) > (...)`) on Postgres and
  SQLite; on MySQL, which gets no range scan from a row value comparison, it is spelled out
  (`a > x OR (a = x AND b > y)`). Keys read back as text and are written into the next batch as
  numbers or quoted literals, by the type the column has after the plan's DDL; binary keys
  (`bytea`, `BINARY`/`VARBINARY`/`BLOB`) are read as hex and written as hex literals.
- **SQLite** always walks the `rowid`, which is the table's own b-tree key (the primary key
  itself for an `INTEGER PRIMARY KEY`): a declared SQLite key may hold NULLs or BLOBs.
- **Fallback.** A table with no primary key on Postgres or MySQL, or keyed by a MySQL `ENUM` or
  `SET` column (ordered by its index, but compared with a string as text, so a walk would skip
  rows), repeats one statement until it changes no rows:
  `UPDATE ... WHERE ctid IN (SELECT ctid ... WHERE <still NULL> LIMIT n)` on Postgres,
  `UPDATE ... WHERE <still NULL> LIMIT n` on MySQL.
- **After the walk**, a backfill or enum value rewrite counts the rows still pending (one scan)
  and, if any are left (written behind the walk, or put back by a trigger undoing the change),
  runs the keyless repeated statement for them, under the guard against a change that never
  finishes: it stops with an error once it has changed far more rows than were pending without
  their number falling. When a statement changes no rows, the pending rows are counted once more;
  any left get one more statement (they may have been written since), and if that changes none
  either the apply fails the same way: MySQL counts only rows whose values changed, so a
  `BEFORE UPDATE` trigger setting each row back (`SET NEW.c = NULL`) makes the first statement
  report 0, which otherwise ended the loop with the rows unfilled and no error (#50). The keyless
  fallback above, which counts the same pending rows, is checked the same way. Rows written
  after that are not copied by this apply: with sync, the
  triggers copy them as they are written (which is why a synced copy has no catch-up at
  migrate); without sync, the migrate catch-up takes those written since expand, and contract
  refuses to tighten a column that still has NULLs (see "Verification before contract"). Copies
  across a table move have no such count.
- Copying columns across a table split or merge (`CopyAcross`) and rewriting the rows of a
  renamed enum value batch the same way. A split's insert of the missing child rows walks the
  parent; the fill of rows the destination already has walks the destination (each by its
  primary key, the link's columns). The rewrite walks its own table (not by the column it
  rewrites).
- On Postgres and MySQL each batch commits on its own, so a large table isn't locked for the
  whole backfill. SQLite runs the whole plan, batches included, in one transaction: it has a
  single writer anyway, and its table rebuilds need that transaction.
- **Pausing between batches**: `ruin apply --batch-pause 200ms` (or `batch_pause = "200ms"` on an
  environment in `ruin.toml`, or in `ruin.local.toml` for one checkout) sleeps between batches
  that commit on their own (not on SQLite, where a pause would only hold the write lock longer),
  to leave room for replicas to catch up and for other writers. Batched data steps
  (`step { set }`) pause the same way. The pause is a setting of the apply, not of the plan: the
  same plan runs as fast as it can against a development database and gently against
  production. Pausing on measured replication lag (`max_lag`) is not implemented.
- **Progress**: a batched change that runs for more than a few seconds prints how far it has got
  to stderr every few seconds: rows walked of the table's estimated size (read once the change
  has run two seconds: Postgres `pg_class.reltuples`, MySQL `information_schema.TABLES.TABLE_ROWS`,
  SQLite `count(*)`), rows changed, batches and time.
- Resuming is free. An interrupted apply leaves the stage unrecorded, so the next apply runs the
  backfill again, and it picks up only the rows still NULL.
- Backfills run after the plan's DDL, views included: a view recreated by the same plan is back
  before the (possibly long, batch-committed) backfill starts.
- **Transforms that read other tables.** A `using` (or `backfill = sql(...)`) whose subqueries
  read another table, a lookup, runs after that table is in its final shape and holds its
  reference rows: the check that tries the transform on every row, and the backfill, follow the
  plan's changes to the tables it names, and the inserts of their `data` blocks come just before
  (see [reference data](reference-data.md#planning)). `ruin plan` runs such a check at apply
  time, in place, rather than against the database before the plan. Only changes that affect
  what the transform reads order it (the table created or renamed, a column it or the rows
  mention added, renamed or retyped), so two transforms reading each other's tables still plan.
  A transform reading a table that does not exist at the stage it runs, is not created by the
  plan and is not ignored or otherwise outside ruin's view gets a note in the plan naming the
  table (its check would fail at apply). See [the enum → lookup table example](#enum--lookup-table).
- `apply` reports how many rows were backfilled, and in how many batches.

## Sync triggers

`from { ..., sync = "bidirectional" }` keeps the two columns in step during expand and migrate,
whichever app version writes:

- Inserting without the new column fills it from the source, and inserting without the old
  column fills it back.
- Updating the source carries over to the new column, so there are no stale copies.
- Updating the new column independently carries back to the old one, so anything still reading
  the old column (old instances, reports, other services, replicas) stays correct.

Two modes (the choice also decides which rollbacks are safe, see below):

- `"bidirectional"`: the above. Automatic for column copies. For a `sql()` backfill it needs
  `reverse = sql("...")`, which writes the one column the backfill reads.
- `"forward"`: old → new only, and the old column is never written. Use it when the old column is
  being repurposed rather than replaced, or when the transform can't be reversed.

Implementation:

- **Postgres:** a `BEFORE INSERT OR UPDATE` trigger function sets the incoming row directly.
  `EXECUTE FUNCTION` is used from Postgres 11, `EXECUTE PROCEDURE` before.
- **SQLite:** `BEFORE` triggers cannot modify the row, so `AFTER` triggers (insert, update of the
  source, update of the new column) update it by primary key or `rowid`. `WHEN` guards limit
  each trigger to the change it handles, and SQLite does not re-fire triggers from within
  triggers by default.
- **The backfill must not write back.** The backfill's own `UPDATE` fires the triggers. The
  reverse direction therefore only fires when the new column changes to something other than
  what the source gives, which is a genuinely independent write; the backfill's writes always
  match.
- **Schema objects.** Triggers exist only during expand and migrate. Their names embed a hash of
  the definition (`_ruin_sync_users_email_address_321cb93e`), so a changed definition is a drop
  plus a create. The hash leaves the table out (#64): a trigger is matched by the table it is
  on, its column and its hash, so it survives a table rename under the name it was made with.
- **Ordering.** They are created after the column exists and before the backfill, and dropped
  before contract drops the old column.
- **SQLite rebuilds.** A rebuild drops a table's triggers, so ruin recreates them after any
  rebuild during the migration.
- **Expressions.** A `sql()` transform (or `reverse`) may qualify columns with the table's own
  name (`p.price`); inside trigger bodies those become `NEW.price`.
- **Transforms that can fail.** A trigger computing a transform makes the old app's writes fail
  whenever the transform errors on a value they write (a cast that does not convert), so plans
  flag such triggers. Before installing one, the plan evaluates the transform over every
  existing row (`SELECT count((expr)) * 0 FROM t`), so a transform that fails on existing data
  stops the plan, up front and before anything changes, instead of failing in the backfill after
  the trigger is already committed. (MySQL only warns on bad casts in a `SELECT`, so there the
  check catches less.)

### Defaults, and what an insert trigger does

Issues #21, #24 and #27. Copies used to treat "the new column is NULL" as "not copied yet", so
a default on either column defeated them: adding the new column with its default filled every
existing row, so the backfill (`WHERE new IS NULL`) copied nothing and contract dropped the
original; insert triggers (`coalesce`, `WHEN new IS NULL`) left a defaulted side alone. Now:

- **The new column is added without its default while the copy runs**, so existing rows are
  NULL there until copied and an old-version insert leaves it NULL. With sync, until contract:
  the triggers fill inserts that leave it out meanwhile. Without sync (and for a split synced
  one way, whose new side has no trigger), until migrate, so the new version's inserts get it
  from then on (the review of #46 found the until-contract version left them NULL for good). A
  merge keeps it back until contract whatever the sync: the parent's default would read as a
  value the new version wrote and win over the old version's inserts of the child row, which
  the old version still makes at migrate. A table the feature creates has no rows for a default
  to mask, so its columns keep theirs throughout. The old column keeps its default: the old
  version may rely on it. Setting the default is `ALTER ... SET DEFAULT` on Postgres and MySQL;
  SQLite cannot alter a default, so it rebuilds the table for it (at migrate or contract).
- **Without sync, the default comes before the catch-up.** The plan's DDL (the `SET DEFAULT`)
  runs before its batched copies, so an old-version insert made while the migrate catch-up runs
  (or any time after it) gets the default rather than a copy; without sync, rows the old
  version writes after the catch-up were never copied anyway. Use sync where that matters.
- **Insert triggers apply one rule per column pair**, instead of filling whichever side is NULL:
  1. The new column has a value: the new version wrote it (the old one never does, and it has
     no default yet). With two-way sync it is mirrored to the old column, overriding the old
     column's default.
  2. Otherwise the old column's value is copied to the new one.
  3. If that leaves the new column NULL (both unset) and it declares a default, the default is
     applied, and with two-way sync reversed into the old column, so the row reads the same
     either way and at contract. Only for a plain copy (with a transform a NULL result need not
     mean a NULL source), whose old column has no default of its own (a NULL in one with a
     default was written on purpose: an insert leaving it out gets the default), and where no
     unique key covers either column (every such row would get the same value, and a write the
     old version could always make would start failing), counting keys declared for any stage
     (one only added at contract too).
  Rule 3 is for inserts only (and for the rows a move's triggers insert): rows from before
  expand are copied as they are, so an existing row whose old column is NULL keeps NULL in
  both, while a row inserted after expand with neither column set gets the default in both.
  Rewriting history at expand, before any new version is deployed, would change what the old
  version reads and survive a rollback.
  Update triggers are unchanged: they carry a changed side over, whatever was there.
- **A trigger cannot tell an explicit NULL from an omitted column.** The new column has no
  default yet, so a NULL in it may be the old version leaving it out or the new version writing
  NULL: an insert writing NULL to the new column gets the old column's value copied, its default
  included, which a unique key on the pair can then reject a second time. Where the old column
  has no default, an insert writing NULL to both gets the new column's default (rule 3).
- **SQLite mirrors after the insert.** Its triggers run `AFTER` the row is stored, so the old
  column's default is checked by the old column's constraints before rule 1 replaces it: a unique
  constraint on the old column can reject a new-version insert that omits it once another row
  holds the default. Postgres and MySQL set the row in a `BEFORE` trigger.
- **Differing defaults are ambiguous**: when the old column has a default and the new one
  declares another (or none), "the old version omitted the old column" and "the new version
  omitted the new one" look the same to the trigger, and the new version's insert gets the old
  default copied. `ruin validate` and plans warn about such pairs (plain copies and moved
  columns; with `using` the values differ by design).
- **SQLite's forward trigger skips the reverse's own write.** Its triggers update the row after
  the fact, so the reverse filling the old column fired the forward trigger, which copied it
  back over the new column: with a lossy pair (`cents` from `price * 100`, reverse
  `cents / 100`) every new-version write of `cents` was clobbered. The forward trigger now skips
  an old value equal to the reverse of the new one (an old-version write of exactly that value
  changes nothing it reads).
- **Databases already at expand or migrate under an older ruin** hold the new column with its
  default, which filled the rows the copy was to fill. Plans warn about such columns (compare
  them with their source before contract); the plan drops the default until then.
- **No catch-up at migrate for synced columns.** With a sync trigger every write after expand is
  already copied (the expand backfill runs after the triggers exist), and the catch-up could
  only do harm: it would overwrite a NULL the new version wrote on purpose with the old value.
  Columns without sync still get the catch-up, which cannot tell such a NULL apart.
- Sync trigger names hash a rules version and the new column's default, so databases at expand
  or migrate with triggers made by an older ruin get them replaced.

`NOT NULL` stays relaxed even with triggers. Postgres could enforce it from expand, since its
trigger fills the row before the check, but SQLite's `AFTER` triggers run only after the
`NOT NULL` check has already rejected the row. With triggers the data is filled either way.
Enforcing early on Postgres is a possible later refinement.

## Views switch automatically

> A redesign is proposed in [view switching](view-switching.md) (#36): views in final shape,
> derived earlier shapes for `using` and cross-table moves, a `before` override, switching
> after the backfill and `CREATE OR REPLACE VIEW`. This section describes current behaviour.

A view may be written against either column of a column-copy pair (`backfill = column.email`,
with `email` marked `until`). ruin rewrites it to read whichever column exists at each stage,
and keeps the view's output names, so its readers are unaffected:

| Stage | View written as `SELECT id, email FROM users` | View written as `SELECT id, email_address FROM users` |
|---|---|---|
| off | unchanged | `SELECT id, email AS email_address FROM users` |
| expand, migrate | unchanged | unchanged |
| contract | `SELECT id, email_address AS email FROM users` | unchanged |

- References are resolved through table aliases and qualified names. An unqualified name that
  another table in the query also has is ambiguous: switching it is refused (the view would
  silently read the other table's column), with a request to qualify it.
- A view selecting `*` from a table whose columns a feature changes gets different output
  columns at each stage, so plans and `ruin validate` warn about it.
- Any view reading a column that no table it reads has is an error, lifecycle or not.
- Views that don't need switching keep their original text.
- A view reading an absent column with no copy to switch to (say, a `sql()` backfill) is an
  error. `ruin validate` checks that every lifecycle feature can reach contract, so this shows
  up early.
- `ruin feature finish` writes the switched SQL into the schema file, since afterwards there is
  no mapping left to apply.

## Shorthands

The common changes have one-block forms that expand to everything above. A runnable example
is in [`examples/shorthands`](../../examples/shorthands).

**Rename, or swap a column for a transformed one: `replaces`.**

```hcl
column "email_address" {
  type = text
  null = false
  replaces {
    column  = column.email
    feature = email_rename
  }
}
```

- The old column is removed at contract, and the new one is backfilled from it and synced.
- With a plain copy, the old column need not be declared: ruin derives it from the new column's
  definition. Keep declaring any constraints it has; they follow it out, and are carried over.
- **Constraints are carried over.** Each unique constraint, index (unique or not), check and
  foreign key using the old column gets an equivalent using the new column: composite ones with
  the old column swapped for the new, checks with their expression rewritten. The carried ones
  are constraints on the new column like any other, so they follow its stage: added at expand
  with the column (enforced from then on; a not-yet-backfilled row is NULL there, which they all
  accept, and a backfill that would violate one fails at expand), while the old ones leave at
  contract with the old column. A foreign key referencing the old column moves to the new one at
  contract (see above), which the carried unique key makes possible.
  - Names are deterministic, the same in every environment and at every stage: the old column's
    name swapped for the new one inside the constraint's name where it appears as a whole
    `_`-separated word (`users_email_key` -> `users_email_address_key`), else `<name>_<new>`. A
    name past 63 bytes (Postgres' limit, within MySQL's 64 characters), or one the table already
    declares, is cut and given a hash suffix.
  - An equivalent constraint already declared on the new column is not carried again.
  - `carry_constraints = false` turns this off; the warnings above then apply.
  - With `using` the new column's values differ: review what is carried (a check may not make
    sense for the new type) or opt out. Foreign keys referencing the old column cannot follow a
    transform and are dropped at contract, with a warning.
- `using = sql("...")` transforms the value (say, a type change). In that case declare the old
  column, since its definition differs. Sync defaults to `"forward"`, or `"bidirectional"` if
  you give `reverse`.
- A column cannot replace itself, and an old column can be replaced only once. A derived
  (undeclared) old column must exist in the database whenever its table does; a plan otherwise
  stops, since the name is almost certainly a typo.
- Other options: `sync = "bidirectional" | "forward" | "none"`, `batch_size`.

**Enum → lookup table.** A feature can replace an enum column with a foreign key to a new,
seeded lookup table; [`examples/enum-to-lookup`](../../examples/enum-to-lookup) is the whole
schema as written for SQLite and MySQL; the `enum_to_lookup_table` test runs it through every
stage on all three engines, with the Postgres casts below swapped in:

```hcl
table "statuses" {
  from { feature = status_lookup }        # created at expand
  ...
}
data "statuses" {                         # follows its table: absent at off
  table = table.statuses
  key   = [column.code]
  rows  = [{ id = 1, code = "new" }, { id = 2, code = "paid" }, { id = 3, code = "shipped" }]
}
table "orders" {
  column "status" { type = enum.order_status }   # enum order_status { until = status_lookup }
  column "status_id" {
    type = int
    null = false
    replaces {
      column  = column.status
      feature = status_lookup
      using   = sql("(SELECT s.id FROM statuses s WHERE s.code = orders.status)")
      reverse = sql("(SELECT s.code FROM statuses s WHERE s.id = orders.status_id)")
    }
  }
  foreign_key "orders_status_fk" {
    columns    = [column.status_id]
    references = [table.statuses.column.id]
  }
}
```

At expand the plan creates `statuses`, inserts its rows, tries the lookup on every order, adds
`status_id` with its triggers and backfills it, in that order. Columns of the replaced table in
the transforms are written qualified with its name (`orders.status`); others, qualified with
their own alias (`s.code`), are left alone. On Postgres compare and convert the enum
explicitly: `s.code = CAST(orders.status AS TEXT)`, `CAST(s.code AS order_status)`.

Caveats:
- The check at expand only proves the lookup *evaluates* on every row; a code with no row in
  `statuses` gives NULL there, which only the `NOT NULL` check at contract catches. Seed every
  value the enum has (or add a verify-only step at migrate that no `status_id` is NULL).
- On MySQL, adding the foreign key at expand copies the table (`ALGORITHM=COPY,
  LOCK=SHARED`: writes wait while it does), so that step is not online there; the plan shows the
  lock.
- Where the engine commits DDL statement by statement (MySQL), a plan stopped after seeding
  `statuses` (a failing lookup check, say) leaves the table and its rows in place while the
  feature stays recorded at off; the next apply carries on from there.

**Add `NOT NULL` to an existing column: `tighten`.**

```hcl
column "status" {
  type = text
  null = false
  tighten {
    feature = status_required
    fill    = "draft"   # or sql("..."), or column.other
  }
}
```

- The column stays nullable until contract.
- `fill` fills NULLs at expand and again at migrate.
- Contract verifies there are no NULLs left, then sets `NOT NULL`.

`ruin feature finish` removes the shorthand blocks, the replaced column and the constraints on
it, and writes the carried constraints out explicitly (each in the place of the one it was
carried from), since afterwards nothing derives them.

Separately, instant renames (`renamed_from`) now rewrite check expressions that mention the
renamed column, as the database itself does, so those checks don't churn.

## Verification before contract

Moving to contract tightens every column the feature added that is `NOT NULL` in its final
shape. Before that, ruin checks each one has no NULL rows (`SELECT count(*) ... WHERE col IS
NULL` must be 0):

- `ruin plan` runs the checks against the database and warns if they fail.
- `ruin apply` refuses up front if they fail.
- The checks are also the plan's first steps, in the same transaction as the changes, so a
  failure there aborts before anything changes and the stage stays at migrate.

A failing check usually means rows whose backfill source is NULL, which no backfill can fill.
Fix the data, then apply again.

Rolling back from expand or migrate to off makes the old columns `NOT NULL` again, and the new
app may have left them NULL, so the same checks run there, for the old columns.

Without `sync`, a row that an old app instance *updates* after it was copied keeps the stale
copy, because catch-up only fills NULLs. Sync triggers (below) close that gap.

## Stage tracking and transitions

Each database records the stage it has reached per feature in `_ruin_meta`. Plans compare the
configured stage against that record:

- Allowed moves are staying put, one step forward, and the rollbacks below.
- Skipping a stage is refused unless `--allow-skip` (or `--walk`, which applies each stage in
  turn) is given. Empty databases may skip, since there is nothing to migrate.
- Moving a feature off → expand is refused when the schema can't reach contract for it (what
  `ruin validate` checks, e.g. a view reading a column removed at contract with no
  replacement): the migration would start with no way to finish. A feature already past off
  gets a warning in the plan instead, so the fix can still be applied. Features that reach
  contract only together (a view `until = b` reading a column `until = a`) get a warning about
  the order instead.

### Rollbacks follow the sync mode

A rollback (expand → off, migrate → expand, migrate → off) brings the old app version back, so it
is safe only if every write the new version made is where the old one reads it. That depends on
how each of the feature's *pairs* is kept in step, not on the stage. A pair is a structure the
feature retires together with what replaces it: a `replaces` or `from { backfill }` column whose
source the same feature removes (`until`, or derived by `replaces`), a column moving to another
table, an enum value and its new name. A column derived from one that stays (`backfill =
sql("lower(email)")` with `email` kept) is no pair: the old version keeps writing `email`, so a
rollback loses nothing.

| Pair synced | expand → off | migrate → expand | migrate → off |
|---|---|---|---|
| `"bidirectional"` | allowed | allowed | allowed |
| `"forward"` or `"none"` | refused | refused | refused |
| enum value rename | allowed (rows rewritten back) | refused (rows say the new value) | allowed (trigger dropped, then rows rewritten back) |

- With `"forward"` or `"none"`, rows the new version writes from expand on exist only in the new
  structures, so even expand → off would lose them (the old column of those rows is NULL or
  stale, and the rollback drops the new one). The refusal names the pairs; `--allow-backward` rolls
  back anyway.
- With `"bidirectional"` the old structures stay current whichever version writes, so migrate is
  no different from expand: the old version can come back from either.
- A feature with no pairs (`tighten`, a standalone `until`, new tables or columns with no source)
  may roll back from expand or migrate. What it drops is new data the old version never read,
  and dropping it is DATA LOSS, so the rollback needs `--allow-destructive=<feature>`.
- Back from contract is always refused (the old structures are gone), unless `--allow-backward`.
  Forced, it recreates them empty: a `replaces`'s old column (declared or derived) and a moved
  column's old copy come back with NULL in every existing row, an enum's old value is admitted
  again (rows keep the new one). The check that a derived old column exists in the database is
  skipped for a feature recorded at contract, since contract dropped it (#52). No backfill runs
  backwards; with `"bidirectional"` sync the triggers fill the old column only for rows written
  from then on. Going further back to off restores the old column's `NOT NULL` (if it had one),
  which the empty rows fail: the constraint pre-check refuses it until they are filled (a data
  step, say).
- **`tighten { fill }` on a column a `"bidirectional"` `replaces` adds** writes the fill into the
  new column, and the reverse sync carries it into the old one, like any write the new version
  makes. A rollback keeps it: the old column then holds the fill where it held NULL (in one
  repro, 4,286 NULLs read `'none'` afterwards). This is not treated as a lossy rollback, so it
  needs no `--allow-backward`: nothing the old version wrote is lost or overwritten (only its
  NULLs are filled), the rollback cannot tell fill writes from the new version's own, and
  refusing would make every rollback of such a feature need the force flag, hiding the
  rollbacks that do lose writes. Where the old version must keep seeing NULL (it treats NULL as
  "unset", say), use `sync = "forward"` on the `replaces` (rollbacks are then refused as lossy).
  Or put the `tighten` under a second feature that `requires` the first at contract, so the
  fill runs once contract has dropped the old column and nothing carries it back (rolling the
  second feature back keeps the fill, but no old column or old version is left to see it). A
  data step does not help: at migrate the reverse sync carries what it writes into the old column
  just the same, and at contract it runs after the DDL, so the `NOT NULL` pre-check refuses the
  unfilled rows first (`before` does not take `NOT NULL`).
- `--allow-skip` lifts only `Skip`; `--allow-backward` lifts `LossyRollback` and `FromContract`;
  nothing lifts `Requirement`. (`--allow-skip` used to lift rollbacks too; it still does, with a
  deprecation warning.)
- Data steps that ran are not undone by a rollback.
- `ruin_core::lifecycle::refusals` says why each move is refused (`Skip`, `LossyRollback`,
  `FromContract`, `Requirement`), so the CLI can gate each kind with its own flag;
  `ruin features --live` uses it to say whether applying a setting rolls back or is refused.
- Batched steps (backfills, value rewrites) guard against never finishing: once more rows have
  changed than were pending (twice over, plus slack), the pending rows are counted again, and the
  apply fails if their number has not fallen (a trigger undoing each batch, as the enum rename's
  did on a rollback from migrate before it was ordered first).
- A move is recorded even when it needs no DDL (say, rolling back a `tighten`, whose column is
  nullable until contract anyway).
- Saved plans record the stages they were made against and go stale if those change.
- Contract's drops are destructive, so plain `apply` refuses them; `--allow-destructive` applies
  them and `--apply-non-destructive` defers them. `--allow-destructive=email_rename` approves
  only the data loss that belongs to that feature (repeatable, or comma-separated): each
  dropped table or column is attributed to the features bound to it, one by one, so a SQLite
  rebuild that drops the feature's old column and an unrelated one still refuses the unrelated
  drop, naming it. Deferring them leaves the feature recorded at
  its previous stage, since the old structures still exist; the next apply with
  `--allow-destructive` completes the move.

## Moving a stage

`ruin feature advance email_rename [-e prod]` reads the stage the environment's database has
recorded, writes the next one into `[env.prod.features]` of `ruin.toml` (keeping its formatting),
and then runs the same flow as `ruin apply`: the plan, the confirmation (`--auto-approve` skips
it), the destructive-change gate (`--allow-destructive[=feature]`, `--apply-non-destructive`).
Going from the database's record rather than the file means a move that was deferred or never
applied is not skipped. It refuses at contract, pointing at `ruin feature finish`.

`ruin feature set email_rename <stage>` writes a given stage instead, so it can also roll back;
backwards moves follow the rules above, with the same messages. Further NAME VALUE pairs (`ruin
feature set g off f migrate`) set several features in one apply, checked together: for moves
`requires` allows only together. Either way, if the apply fails or
is declined, `ruin.toml` is put back as it was, so the file never claims a stage the database
did not reach.

## Seeing what is in progress

- Plans label each operation with its feature (`[email_rename]`). The plan header lists the
  migrations in progress for that environment, with the next step for each as a command
  (`ruin feature advance email_rename -e prod`).
- `ruin features` shows every feature in every environment and flags lifecycle features that are
  *in progress* or *ready to finish*. `--live` also reads each database's recorded stage and
  shows mismatches: a feature is only ready to finish once every database has recorded
  contract, and features a database has recorded but no schema declares are listed.

```
FEATURE       KIND       dev       staging           prod
email_rename  lifecycle  contract  migrate           expand (db: off)  <- in progress
```

## Finishing

Once a feature is at contract everywhere, its `until` elements, `from` bindings and declaration
are dead code. `ruin validate` points this out, and `ruin feature finish <name>` cleans up:

- It deletes elements marked `until` the feature, and the constraints on them, including those
  on an old column `replaces` derived without a declaration.
- It drops `from` bindings, so those elements become permanent.
- It writes out what ruin derived at contract: constraints `replaces` carried, and foreign keys
  referencing a removed column pointed at its replacement (or deleted, if they were dropped).
- It removes the feature block and its `ruin.toml` entries, and drops it from other features'
  `requires` (a requirement on a finished feature always holds).
- It deletes the `step` blocks attached to the feature (see [data steps](data-steps.md)); their
  records stay in the databases.
- Edits preserve formatting (via `hcl-edit` and `toml_edit`). It shows a diff and asks first.
- It refuses unless every environment is at contract (`--force` overrides). `--check-db` also
  requires every database to have recorded contract.

Afterwards, `ruin plan` in each environment shows no changes.

## Still to build

### Splitting a table

Done: `replaces` naming a column of another table, see [table split and merge](table-split-merge.md).

### Splitting and merging columns

Proposed: `replaces` over several columns (`name` → `first` + `last`, and back), see
[multi-column replaces](multi-column-replaces.md).

### Renaming and rebuilding tables

Proposed: table-level `replaces` (a rename with a compatibility view under the old name), see
[table-level `replaces`](table-replaces.md), and `rebuild` (a shadow-table copy for key changes
and widening), see [table rebuild](table-copy.md).

### E5: versioned view schemas (optional, Postgres only)

pgroll-style: each app version connects with a `search_path` pointing at a view schema that
shows its own shape, so apps don't need to know about both columns. [View
switching](view-switching.md#e5-versioned-view-schemas) proposes moving its first step,
table-level `replaces` in rename mode, up.

## Feature dependencies

`requires` orders lifecycle features:

```hcl
feature "email_trim" {
  lifecycle = true
  requires  = [feature.email_rename.contract]   # the stage defaults to contract
}
```

- `email_trim` may leave off only once `email_rename` is at contract (or the stage named). A move
  that breaks this is refused whatever the flags: `email_trim` moving forward while
  `email_rename` is short of the stage, or `email_rename` rolling back below it while
  `email_trim` is past off (`plan`/`apply` against the recorded stages; `feature advance` and
  `feature set` before they write ruin.toml).
- Files already out of order (a `requires` added while both features were at expand, say) still
  load: moves that leave the violation as it was or narrow it (advancing `email_rename`, setting
  `email_trim` back to off) go ahead, so the state can be put right. `validate` reports it as an
  error, and so does a load that fails because of it (a feature ahead of one it requires may name
  columns the other has not added).
- **Emergency rollback of a feature and one requiring it** goes in one apply: `ruin feature set
  g off f migrate --allow-backward` (further NAME VALUE pairs) writes both values, checks the
  moves together and applies them at once (#53). One feature at a time is refused for f while g is
  past off, so it would take two applies, dependent first. `ruin apply -F g=off -F f=migrate`
  also moves both but leaves ruin.toml saying otherwise, and recording the stages there one
  `feature set` at a time is refused (or applies the other feature's stale value), so it is not
  the way.
- `--walk` holds a feature at its stage until the step meets its requirements: walking both to
  contract from off takes `email_rename` through expand and migrate first, then moves it to
  contract and `email_trim` to expand in one step.
- `ruin features` marks a feature whose requirements are not met in an environment: `off
  (blocked: requires email_rename.contract)`, or past off `expand (out of order: requires
  email_rename.contract)`.
- `requires` names declared lifecycle features other than its own; a cycle is refused, since
  none of its features could ever start.

**Two features touching one column** must be ordered by `requires`, the later one waiting for the
earlier one's *contract* (directly, or through other features); otherwise the load is refused,
naming the column and suggesting the declaration. An earlier stage is not enough: with `c
replaces b` under g requiring only `f.expand`, g's contract would drop `b` while f's new app
version still uses it. Without an order, each environment could run them in either order, and one would
find the column shaped by the other's stage: a chained rename (`b replaces a` under f, `c
replaces b` under g) with g ahead of f failed on the missing `b`.

`tighten` may also sit on a column that `replaces` adds, under the same feature or another one
waiting for its contract: its `fill` runs as a second backfill after the copy, for the rows whose old value is
NULL, so the new column can be `NOT NULL` at contract although the old one was not. With
bidirectional sync the filled value is written back to the old column too, and a rollback keeps
it there (see "Rollbacks follow the sync mode").

## Open questions

- Should reaching contract count as approval for that feature's own drops? For now the approval
  is explicit but can be scoped: `--allow-destructive=<feature>`.
- `from` means three things: the stage binding (`from { feature = f.expand }`), the backfill
  source inside it (`backfill = column.x`), and `ruin init --from-db`. They are documented apart
  (SKILL.md, under the long form). A rename of the binding (`appears { feature = f }` or
  `since = f`, the counterpart of `until = f`) would read better, but changes the most-used
  lifecycle syntax; not done until there is a second reason to touch it, and then with the old
  name kept and a deprecation warning, as for `rename_values`.
