# Multi-column `replaces`: splitting and merging columns

Status: **proposed**, issue #34. Builds on the sync and copy rules of #27 ("new column IS
NULL" no longer means "not yet copied"), so it is implemented after that lands. The relaxed
column parse (see [Reading the row](#reading-the-row-the-relaxed-parse)) does not depend on #27
and can ship first.

## Problem

`replaces` maps one old column to one new column, so it can't express either of these:

- **Split:** `name` becomes `first` + `last`. Two `replaces` blocks naming `column.name` are
  refused ("replaced by more than one column"). The long form, two `from { backfill = sql(...),
  reverse = sql(...) }` blocks, validates but installs two triggers that both write `name`. Their
  order is undefined, and each recomputes `name` from a row the other may not have finished.
- **Merge:** `first` + `last` become `full_name`. `using = sql("first || ' ' || last")` works
  forward only: `reverse` "needs a backfill that reads exactly one column". So the old app's
  readers go stale as soon as the new app writes.
- **Lookups:** that same "exactly one column" parse counts every identifier in the expression,
  subqueries included. So `(SELECT s.code FROM statuses s WHERE s.id = orders.status_id)` is
  refused for reading two columns (`id` matches `orders.id`), when it reads only `status_id`.

## Scope

In scope:

- one column into several, and several into one, on the same table, with a transform in each
  direction;
- relaxing the one-column parse.

Out of scope:

- **Many to many** (`a, b` → `c, d`): do it in two features, a merge and then a split.
- **Groups across tables:** moves copy values unchanged (see [table split and
  merge](table-split-merge.md)). Move the columns first, then split or merge them.
- **Plain copies in a group:** a column that only copies another is a rename. Rename it with its
  own `replaces`, in a separate feature.

## Syntax

The files show the final shape, as with every `replaces`. The `replaces` block goes on the new
column (or columns). The side that is one column holds the single expression. The side that is
several columns holds one expression per column.

### Merge: several old columns into one

```hcl
feature "name_merge" { lifecycle = true }

table "users" {
  column "first" { type = text }    # declared: a group's old columns always are
  column "last"  { type = text }

  column "full_name" {
    type = text
    null = false
    replaces {
      columns = [column.first, column.last]
      feature = name_merge
      using   = sql("first || ' ' || last")
      reverse = {
        first = sql("split_part(full_name, ' ', 1)")
        last  = sql("substr(full_name, length(split_part(full_name, ' ', 1)) + 2)")
      }
    }
  }
}
```

- `columns` replaces `column`. A block has one or the other.
- `using` is required: there is no plain copy of several columns.
- `reverse` is a map with exactly one entry per column in `columns`. Leave it out to sync
  forward only (`sync` defaults to `"forward"` without it, `"bidirectional"` with it, as today).
  A partial map is refused, because a write to `full_name` would leave the unlisted column stale.
- What each expression may read:
  - `using` must read at least one of `columns` and must not read `full_name`.
  - Each `reverse` entry must read `full_name` and must not read any column in `columns`.
  - Both may also read other columns of the row (say `middle`, or a key for a lookup).

  These rules let a trigger make every assignment in one pass without temporaries. Nothing a
  pass writes is read by the same pass.

### Split: one old column into several

```hcl
feature "name_split" { lifecycle = true }

table "users" {
  column "name" { type = text }      # declared: its definition differs from the new ones

  column "first" {
    type = text
    null = false
    replaces {
      column  = column.name
      feature = name_split
      using   = sql("split_part(name, ' ', 1)")
      reverse = sql("first || coalesce(' ' || last, '')")
    }
  }

  column "last" {
    type = text
    replaces {
      column  = column.name
      feature = name_split
      using   = sql("nullif(substr(name, length(split_part(name, ' ', 1)) + 2), '')")
      reverse = sql("first || coalesce(' ' || last, '')")
    }
  }
}
```

- This is today's single-column block, unchanged. A split is several blocks naming the same old
  column, and together they form one group.
- The "replaced by more than one column" error is lifted when every block in the group has
  `using`. It still applies when any block is a plain copy, with the hint "a split needs `using`
  on every column".
- Every block in the group must agree on `feature`, `sync` and `reverse` (compared after
  whitespace normalisation). `batch_size` must agree, or be given on one block only.
  Disagreement is an error naming the blocks.
- `reverse` is repeated on each block on purpose. Each block stays self-contained and reads the
  same as a single-column `replaces`. The rule above catches the copies drifting apart.
- What each expression may read:
  - Each `using` must read `name` and must not read any sibling new column.
  - `reverse` must read at least one new column of the group and must not read `name`.
- **Alternative for review:** one `replaced_by { columns = [...], using = { first = ...,
  last = ... }, reverse = sql(...) }` block on the old column. It mirrors the merge form
  exactly and states `reverse` once. But it adds a keyword, and nothing on `first` or `last`
  would show that they are lifecycle columns. The per-column form is recommended. Owner's call.

### Rules for both forms

- A column belongs to at most one group or pair: it can't be the old or new side of two
  `replaces`, and can't be both moved and replaced.
- A group's `using` and `reverse` may not read a column that another pair or group in a
  *different* feature replaces. That chain would have one feature's trigger reading a column
  another feature is rewriting. This answers the open question in
  [expand-migrate-contract.md](expand-migrate-contract.md) ("two lifecycle features touching
  the same column? probably reject") for groups.
- Primary key columns can't be in a group: contract would drop or rewrite the key while rows
  reference it.
- `carry_constraints = true` is refused on a group (see [Constraints](#constraints)).
- `sync = "bidirectional" | "forward" | "none"` and `batch_size` mean what they mean today.
- Expressions are passed through as written, so they must be valid for the engine. On MySQL
  `||` is logical OR unless `PIPES_AS_CONCAT` is set, so use `concat()` / `concat_ws()` there.
  The examples above are Postgres/SQLite.

## Reading the row: the relaxed parse

The trigger and backfill code needs to know which of the table's columns an expression reads.
Today `views::referenced_columns` collects every identifier, subqueries included, and
`build_sync` keeps those that are columns of the table. The proposal is a scope-aware resolver,
`row_columns(expr, table, schema)`:

- **Outer level** (outside any subquery): an unqualified name, or one qualified by the table's
  own name, is a column of the row.
- **Inside a subquery:**
  - a name qualified by the outer table's name (`orders.status_id`) is a column of the row: a
    correlated reference;
  - a name qualified by one of the subquery's own aliases or tables (`s.id`) is not;
  - an unqualified name resolves the way SQL does. If a table in the subquery's `FROM` has that
    column (from the desired schema), it belongs to the subquery; otherwise it is the row's.
  - If a `FROM` table is not managed by ruin, an unqualified name that is also a column of the
    row is ambiguous and refused, with "qualify it as `<table>.<column>`". This is the same rule
    views already use for ambiguous names.
- The same scoping drives the rewriting in trigger bodies (`unqualify_table`, then
  `qualify_columns` → `NEW.col`). Only references that belong to the row become `NEW.col`. Today
  an unqualified `code` inside the lookup would wrongly become `NEW.code` if `orders` also had
  a `code` column.

Check expressions keep using `referenced_columns`, since engines don't allow subqueries in
checks.

Effects:

- The issue's lookup reads exactly `status_id`. So `replaces { column = column.status_id, using =
  sql("(SELECT s.code FROM statuses s WHERE s.id = orders.status_id)"), reverse = sql("(SELECT
  s.id FROM statuses s WHERE s.code = orders.status_code)") }` gets a `reverse` target and syncs
  both ways. This also fixes single-column `replaces`, which is why the parse can ship before
  groups.
- The sync triggers' "source changed" lists (`source_columns`) use the same resolver, so a
  change to `status_id` re-runs the lookup.
- **Not synced:** changes to the *looked-up* table. Renaming `statuses.code` doesn't rewrite
  `orders.status_code`. Plans note this for any `using` or `reverse` with a subquery. If it
  matters, keep the lookup table stable for the duration of the feature.

## Sync semantics

One trigger per group. It evaluates every assignment from one view of the row and writes both
sides consistently. N independent pair triggers can't do that: they run in an undefined order,
each sees the row half-updated by the others, and two of them write the same column.

The rules are #27's per-pair rules, lifted from "the column" to "the side". The **old side** is
`name` for a split, or `first` and `last` for a merge. The **new side** is `first` and `last`
for a split, or `full_name` for a merge. "Has a value" means NOT NULL, under the #27 convention
that new columns have no default until contract.

**Insert.** Exactly one rule applies, checked in this order:

1. **Some column of the new side has a value**: the new version wrote the row. Set each old
   column from its `reverse` (bidirectional only). New columns the new version left NULL stay
   NULL, since it may have meant that.
2. **Every column of both sides is NULL**: neither version supplied the group. Give each new
   column its declared default (none declared: it stays NULL), then set the old side from
   `reverse` of those values (bidirectional only).
3. **Otherwise** (the old side has a value and the new side has none): the old version wrote
   the row. Set each new column from its `using`.

**Update.** A side is *changed* if any of its columns is distinct from its old value.

- **Forward:** the old side changed, the new side did not, *and* the old side is not already
  what `reverse` gives for the new side. Set the new side from `using`.
- **Reverse** (bidirectional only): the new side changed, the old side did not, *and* the new
  side is not already what `using` gives for the old side. Set the old side from `reverse`.
- **Both sides changed:** do nothing. The writer wrote both sides, so trust it (as today).

The two "not already" clauses are the loop guards:

- The reverse clause is today's "backfill must not write back" guard. The backfill writes
  exactly `using(old)`, so the reverse trigger stays quiet.
- The forward clause is new, and SQLite needs it (below). It also stops a lossy round-trip from
  overwriting a value. Skipping is correct: if the old side already equals what the new side
  implies, the new side is still a faithful source for it.

**Forward-only** (`sync = "forward"`): rules 2 (defaults only) and 3, and the forward update. As
today, the new version must write both sides itself.

Reverse expressions see partial rows. A new version that writes `first` but leaves `last` NULL
gets `name = reverse(first, NULL)`. With `first || ' ' || last` that is NULL, so write `reverse`
to tolerate NULLs (`coalesce`, `concat_ws`). Plans flag a `reverse` that reads several columns
and contains none of `coalesce`, `concat_ws` or `ifnull`. This is a hint, not an error.

#27's limit carries over: a trigger can't tell an explicit NULL from an omitted column. So rule
2 also fires when an old-version insert explicitly writes NULL into every old column.

### Postgres

- One `BEFORE INSERT OR UPDATE ... FOR EACH ROW` trigger running a plpgsql function, as today
  (`EXECUTE FUNCTION` from 11, `EXECUTE PROCEDURE` before).
- Rules map to `IF / ELSIF` on `TG_OP`, comparing with `IS DISTINCT FROM`. Assignments are
  `NEW.col := expr`.
- Because of the read rules, no assignment reads a column the same branch writes. So the
  assignments run one after another without temporaries.
- Writing `NEW` never fires another trigger.

```sql
IF TG_OP = 'INSERT' THEN
  IF NEW.full_name IS NOT NULL THEN
    NEW.first := <reverse.first>; NEW.last := <reverse.last>;
  ELSIF NEW.first IS NULL AND NEW.last IS NULL THEN
    NEW.full_name := <default or NULL>; NEW.first := <reverse.first>; NEW.last := <reverse.last>;
  ELSE
    NEW.full_name := <using>;
  END IF;
ELSIF (NEW.first IS DISTINCT FROM OLD.first OR NEW.last IS DISTINCT FROM OLD.last)
      AND NEW.full_name IS NOT DISTINCT FROM OLD.full_name
      AND NOT (NEW.first IS NOT DISTINCT FROM <reverse.first> AND NEW.last IS NOT DISTINCT FROM <reverse.last>) THEN
  NEW.full_name := <using>;
ELSIF NEW.full_name IS DISTINCT FROM OLD.full_name
      AND NEW.first IS NOT DISTINCT FROM OLD.first AND NEW.last IS NOT DISTINCT FROM OLD.last
      AND NEW.full_name IS DISTINCT FROM <using> THEN
  NEW.first := <reverse.first>; NEW.last := <reverse.last>;
END IF;
RETURN NEW;
```

Rule 2's line is left out when there is no `reverse` and no default.

### SQLite

- `AFTER` triggers that `UPDATE` the row by primary key (or `rowid`), as today:
  - `_ins` is `AFTER INSERT`. Its body holds one `UPDATE` per insert rule, each with `WHERE <row>
    AND <rule condition on NEW>`. The conditions are exclusive, so at most one changes the row.
  - `_fwd` is `AFTER UPDATE OF <old side>`.
  - `_rev` is `AFTER UPDATE OF <new side>`.
  - `WHEN` guards carry the update conditions above, using `IS` / `IS NOT`.
- Each `UPDATE` sets a whole side in one `SET`. SQLite evaluates every right-hand side against
  the row before the update, so the assignments are simultaneous anyway.
- **Nested firing.** With `recursive_triggers` off (the default), SQLite stops a trigger firing
  *itself*. It still fires *other* triggers from inside a trigger body. (The current design doc
  says triggers don't re-fire. That holds only for the same trigger.) So an UPDATE from `_ins`
  rule 1, which writes the old side, fires `_fwd`. The forward guard's "not already" clause makes
  that a no-op.

  Without that clause, a lossy round-trip overwrites what the new version wrote. **This affects
  today's single-column syncs too.** Verified with the statements `SqliteDialect::create_sync`
  generates for `cents` with `using = sql("price * 100")` and `reverse = sql("cents / 100")`:
  inserting `cents = 150` with `price` omitted leaves `cents = 100`. `_ins` sets `price = 1`,
  then `_fwd` fires on `price` and recomputes `cents`. The fix is the same guard, and it belongs
  in #27's trigger rules, so it is raised there rather than fixed here.
- A rebuild drops the table's triggers, and ruin recreates them afterwards, as today.

### MySQL

- `BEFORE INSERT` (`_ins`) and `BEFORE UPDATE` (`_upd`) triggers. They are
  `IF / ELSEIF` bodies setting `NEW.col` and comparing with `<=>`, the same shape as Postgres.
  As today, the insert trigger is created last, so introspection reads a sync without it as half
  made.
- Modifying `NEW` in a `BEFORE` trigger writes no table, so error 1442 doesn't arise. Groups sync
  both ways on MySQL, unlike table moves.
- Groups are disjoint and each has its own trigger, so the creation order of triggers on the same
  event (MySQL runs them in creation order unless `FOLLOWS` / `PRECEDES` is given) doesn't
  change the result.
- A `using` whose subquery reads *the same table* is refused on MySQL at plan time. The batched
  `UPDATE t ... (SELECT ... FROM t)` fails with error 1093. Lookups into other tables are fine.

### Data model and naming

- `SyncTrigger` gains a third variant beside `rewrite` and `link`:

  ```rust
  pub group: Option<SyncGroup>,

  pub struct SyncGroup {
      pub old: Vec<String>,                        // old side
      pub forward: Vec<(String, BackfillSource)>,  // new column, its `using`
      pub reverse: Vec<(String, BackfillSource)>,  // old column, its `reverse` (empty: forward only)
      pub defaults: Vec<(String, String)>,         // new column, declared default (rule 2)
  }
  ```

  `column` is the group's first new column, which names and labels the trigger, as `link`
  syncs do. `source` and `reverse` are unset.
- Name: `_ruin_sync_<table>_<first new column>_<hash of the group>` (a `group_sync_name` next to
  `link_sync_name`). Introspection finds it by prefix, and SQLite's / MySQL's per-event suffixes
  work as today. A changed group is a drop plus a create.
- Ordering is unchanged:
  - triggers are created after every column of the group exists, and before the backfill;
  - they are dropped before contract drops the old side.
- The plan shows one sync operation per group, labelled with its feature.

## Backfill

There is one batched backfill per group. It sets every column of the target side in one
`UPDATE`, so a row is never half copied:

```sql
-- split, shown with today's pending predicate; #27 decides the final one
UPDATE users SET first = <using.first>, last = <using.last>
WHERE id IN (SELECT id FROM users
             WHERE first IS NULL AND last IS NULL                       -- new side not filled
               AND (<using.first> IS NOT NULL OR <using.last> IS NOT NULL)  -- something to copy
             LIMIT 1000)
```

- **Pending rows** use #27's not-yet-copied predicate, lifted to the side: a row is pending
  while *every* column of the new side is pending. Rows where every `using` is NULL are skipped.
  A copied row then has a new-side value, so the loop terminates, as today.
- `Backfill` gets the same optional `group` as the trigger: the new column and `using` for each
  member. The driver, its batching and the progress report (rows, batches) don't change.
  MySQL keeps its `UPDATE ... LIMIT n` form.
- **Failing transforms:** the existing pre-check (`SELECT count((expr)) * 0 FROM t` over every
  row, before any trigger is installed) runs once per `using` in the group.
- **Verification before contract:** unchanged. Each new column that is `NOT NULL` in its final
  shape must have no NULLs. Rolling back to off re-verifies the old side.
- **`NOT NULL` relaxation:** unchanged. Every column on both sides is relaxed from expand to
  migrate.

## Constraints

Carrying maps each constraint from one column to one column. A group has no such mapping:

- A `unique(name)` is not `unique(first, last)` unless the split is a bijection.
- A `unique(first, last)` is not `unique(full_name)` when the separator can occur inside a value.

So nothing is carried automatically:

- `carry_constraints` defaults to off for groups, and `= true` is refused, with "declare the
  constraints the new columns should have".
- Plans and `ruin validate` warn about each constraint on an old-side column with no counterpart
  on the new side. This is the existing long-form warning. Composite constraints that mix group
  columns with other columns get the same warning.
- Foreign keys **referencing** an old-side column can't follow a transform. They are dropped at
  contract with a warning, as with single-column `using`.
- Foreign keys **from** an old-side column leave with it, with a warning. A merge of
  `status_id` into `status_code` through a lookup usually wants a new key on `status_code` →
  `statuses.code`, declared explicitly.
- Constraints declared on the new columns follow their stage, as for any `from` column: added at
  expand and enforced from then on. A not-yet-backfilled row is NULL there, which unique, check
  and foreign-key constraints all accept.

## Views

Views aren't switched for groups. That is the current rule for any `sql()` transform:

- A view reading an old-side column at contract, or a new-side column at off, fails to load,
  with a message naming the group.
- `ruin validate` reports it up front, while checking that every feature can reach contract.
- The pattern to use, as for table moves: declare the view twice under one name, one reading
  the old side with `until = <feature>` and one reading the new side with `from { feature =
  <feature>.contract }`.

**Possible later extension (not in this proposal):** switching by expression rather than by
column. At contract, rewrite `SELECT first FROM users` to `SELECT <reverse.first> AS first`. At
off, rewrite `SELECT full_name` to `SELECT <using> AS full_name`. This would apply equally to
single-column `using` / `reverse` pairs. It changes what a `WHERE` or `JOIN` on that column can
use as an index, so it should be its own design.

## `ruin feature finish`

- **Merge:** removes the `replaces` block from `full_name` and deletes the declared old columns
  (`first`, `last`) and the constraints on them, including composite ones that also cover other
  columns. Those were already warned about.
- **Split:** removes every `replaces` block in the group and deletes the old column (`name`) and
  its constraints.
- No derived constraints or view SQL need writing out, since none were derived.
- The feature block, its `ruin.toml` entries and its `step` blocks go as today. Afterwards
  `ruin plan` shows no changes in each environment.

## Interaction with #27

The design depends only on #27's direction:

- New columns are added without their default until contract.
- Inserts follow the explicit three-way rule instead of `coalesce`.
- There is a new not-yet-copied marker.

Groups reuse whichever predicate and trigger skeleton #27 lands, generalised from one column to
a side. If #27 settles on a different insert precedence or marker, the group rules follow it
with the same lifting. Raised for #27:

- the SQLite nested-firing clobber shown above, which the forward guard fixes;
- #27's planned `validate` refusal of `replaces` when either column has a default. It covers
  groups too until #27 ships; after that, the "different defaults" warning compares each new
  column's default with what `using` gives for the old side's defaults.

## Implementation plan (after review and #27)

1. **Scope-aware column resolution** (`row_columns`, scope-aware `qualify_columns` /
   `unqualify_table`), used by `build_sync`, `source_columns` and the trigger emitters. This
   doesn't depend on #27, and it fixes single-column lookups.
2. **HCL** (`ruin-hcl`):
   - `columns` and the `reverse` map in `replaces_spec`;
   - grouping sibling blocks by old column in the table pass;
   - the agreement, read-rule, disjointness and carry checks;
   - `Presence` gains the group membership.
3. **Core:** `SyncGroup` on `SyncTrigger` and `Backfill`, `group_sync_name`, the constraint
   warnings, plan labels.
4. **Dialects:** a `create_group_sync` per engine, introspection of group triggers, the backfill
   statement.
5. **`feature finish` edits** (`ruin-hcl/src/edit.rs`).
6. **Tests:**
   - testkit cases on all three engines: split and merge, every insert rule from both app
     versions, forward and reverse updates, a lossy round-trip, a lookup `using`;
   - plan snapshots;
   - an example in `examples/`;
   - groups added to ruin-sim's lifecycle generator (`crates/ruin-sim/src/sim/lifecycle.rs`).
