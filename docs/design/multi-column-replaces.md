# Multi-column `replaces`: splitting and merging columns

Status: **proposed**, issue #34. Built on the copy and trigger rules of #46 (the implementation
of #27). Views follow #39 ([view switching](view-switching.md)).

Delivery is in two parts:

1. **The scope-aware column resolver** ([Reading the row](#reading-the-row-the-relaxed-parse)).
   It is small, depends on neither #46 nor #39, fixes lookups in single-column `replaces`, and
   #39 needs it. Proposed to ship now as its own PR.
2. **Groups.** They follow #46 and #39's `using` derivation.

Questions for the owner are collected at the [end](#owner-questions).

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

The `replaces` block goes on the new column (or columns). The side that is one column holds the
single expression. The side that is several columns holds one expression per column.

The examples are **Postgres**. `split_part` doesn't exist in SQLite (use `substr` / `instr`).
On MySQL use `SUBSTRING_INDEX`, and use `concat` / `concat_ws` for joining: `||` is logical OR
there unless `PIPES_AS_CONCAT` is set. Expressions are passed through as written, so they must
be valid for the engine.

### Merge: several old columns into one

```hcl
feature "name_merge" { lifecycle = true }

table "users" {
  column "first" { type = text }    # see owner question 2: declared, or `before`
  column "last"  { type = text }

  column "full_name" {
    type = text
    null = false
    replaces {
      columns = [column.first, column.last]
      feature = name_merge
      using   = sql("concat_ws(' ', first, last)")
      reverse = {
        first = sql("split_part(full_name, ' ', 1)")
        last  = sql("nullif(substr(full_name, length(split_part(full_name, ' ', 1)) + 2), '')")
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

- **The old columns must be declared** in the files. Unlike a single-column plain copy, their
  definitions can't be derived from `full_name`. This is the one place the files don't show the
  final shape alone. The alternative is a `before { column "first" { ... } column "last" { ... }
  }` inside `replaces`, the form #41 proposes for table copies and #39 for views. That is owner
  question 2.

### Split: one old column into several

```hcl
feature "name_split" { lifecycle = true }

table "users" {
  column "name" { type = text }      # declared, as for any `using` today

  column "first" {
    type = text
    null = false
    replaces {
      column  = column.name
      feature = name_split
      using   = sql("split_part(name, ' ', 1)")
      reverse = sql("concat_ws(' ', first, last)")
    }
  }

  column "last" {
    type = text
    replaces {
      column  = column.name
      feature = name_split
      using   = sql("nullif(substr(name, length(split_part(name, ' ', 1)) + 2), '')")
      reverse = sql("concat_ws(' ', first, last)")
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
- **Alternative** (owner question 1): one `replaced_by { columns = [...], using = { first =
  ..., last = ... }, reverse = sql(...) }` block on the old column. It mirrors the merge form
  exactly and states `reverse` once. But it adds a keyword, and nothing on `first` or `last`
  would show that they are lifecycle columns. The per-column form is recommended. Whichever form
  the owner picks, the other is dropped from this doc.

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

## Reading the row: the relaxed parse

The trigger, backfill and view code needs to know which of the table's columns an expression
reads. Today `views::referenced_columns` collects every identifier, subqueries included, and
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
  `qualify_columns` → `NEW.col`) and #39's "`U` over `t`" qualification for views. Only
  references that belong to the row are rewritten. Today an unqualified `code` inside the lookup
  would wrongly become `NEW.code` if `orders` also had a `code` column.

Check expressions keep using `referenced_columns`, since engines don't allow subqueries in
checks.

Effects:

- The issue's lookup reads exactly `status_id`. So `replaces { column = column.status_id, using =
  sql("(SELECT s.code FROM statuses s WHERE s.id = orders.status_id)"), reverse = sql("(SELECT
  s.id FROM statuses s WHERE s.code = orders.status_code)") }` gets a `reverse` target and syncs
  both ways.
- The sync triggers' "source changed" lists (`source_columns`) use the same resolver, so a
  change to `status_id` re-runs the lookup.
- **Not synced:** changes to the *looked-up* table. Renaming `statuses.code` doesn't rewrite
  `orders.status_code`. Plans note this for any `using` or `reverse` with a subquery. If it
  matters, keep the lookup table stable for the duration of the feature.

### Lookups run inside the app's writes

A `using` or `reverse` with a scalar subquery runs inside the app's `INSERT` / `UPDATE`, through
the trigger. If it can match more than one row:

- Postgres and MySQL raise "more than one row returned by a subquery used as an expression"
  (MySQL `ERROR 1242`) and fail the app's write;
- SQLite silently picks a row.

So the subquery must be **provably single-row**:

- one table in its `FROM`;
- a `WHERE` that is a conjunction of equalities covering every column of a primary key, unique
  constraint or unique index of that table (`s.code = orders.status_code` needs `unique(code)`
  on `statuses`).

Anything else is refused, naming the missing key. This is the argument #39 makes for its
cross-table subqueries. It applies to single-column `replaces` too, so it ships with the
resolver (owner question 5).

### Unique constraints on new columns

A unique constraint on a new column is enforced from expand. An old-version insert whose `using`
value collides with an existing row then fails *the old app's write*, inside the trigger. The
backfill would already fail on collisions among existing rows. So:

- before installing a group's triggers, the plan checks each `using` for duplicates over the
  existing rows (`SELECT 1 FROM t GROUP BY (using) HAVING count(*) > 1 LIMIT 1`, NULLs
  excluded), next to the existing "transform fails" pre-check, and stops if it finds any;
- plans flag a trigger that computes a uniquely-constrained column from a transform, since future
  writes can still collide.

This applies equally to single-column `using`.

## Sync semantics

One trigger per group. It evaluates every assignment from one view of the row and writes both
sides consistently. N independent pair triggers can't do that: they run in an undefined order,
each sees the row half-updated by the others, and two of them write the same column.

The rules are #46's per-pair rules, lifted from "the column" to "the side". The **old side** is
`name` for a split, or `first` and `last` for a merge. The **new side** is `first` and `last`
for a split, or `full_name` for a merge. Under #46, new columns have no default until contract,
so **NULL in a new column is the not-yet-copied marker**. There is no other marker.

**Insert.** Exactly one rule applies, checked in this order:

1. **Some column of the new side has a value**: the new version wrote the row. Set each old
   column from its `reverse` (bidirectional only), overriding the old columns' defaults (#46
   rule 1). New columns the new version left NULL stay NULL, since it may have meant that.
2. **Otherwise copy forward:** set each new column from its `using`.
3. **If that leaves the whole new side NULL, and no old-side column has a default of its
   own:** give each new column its declared default (none declared: it stays NULL), then set
   the old side from `reverse` of those values (bidirectional only).

   This is #46 rule 3, lifted to a side. #46 applies the default only where the old column has
   no default, because a NULL in a column with a default was written on purpose. For a side,
   the proposal is "*no* old-side column has a default". An insert that left out an old column
   with a default would have stored that default, not NULL. So an all-NULL old side that
   includes a defaulted column was written on purpose, and is copied as NULL. "Any" is the
   alternative (owner question 3).

**Update.** As in #46, an update carries a changed side over. A side is *changed* if any of its
columns is distinct from its old value.

- **Forward:** the old side changed and the new side did not. Set the new side from `using`.
  On SQLite only, add: *and* the old side is not already what `reverse` gives for the new side
  (see below).
- **Reverse** (bidirectional only): the new side changed, the old side did not, *and* the new
  side is not already what `using` gives for the old side. Set the old side from `reverse`. This
  is today's "the backfill must not write back" guard: the backfill writes exactly `using(old)`.
- **Both sides changed:** do nothing. The writer wrote both sides, so trust it (as today).

**Forward-only** (`sync = "forward"`): rules 2 and 3 (defaults only), and the forward update. As
today, the new version must write both sides itself.

Reverse expressions see partial rows. A new version that writes `first` but leaves `last` NULL
gets `name = reverse(first, NULL)`, so write `reverse` to tolerate NULLs (`concat_ws`,
`coalesce`). Plans flag a `reverse` that reads several columns and contains none of `coalesce`,
`concat_ws` or `ifnull`. This is a hint, not an error.

#46's limits carry over:

- A trigger can't tell an explicit NULL from an omitted column.
- With differing defaults, the old and new versions' inserts look alike, so `validate` warns.
  With `using` the values differ by design, so as in #46 this warning is for plain copies only
  and doesn't apply to groups.

No catch-up backfill runs at migrate for synced groups (#46). The trigger has already copied
every write since expand.

### Postgres

- One `BEFORE INSERT OR UPDATE ... FOR EACH ROW` trigger running a plpgsql function, as today
  (`EXECUTE FUNCTION` from 11, `EXECUTE PROCEDURE` before).
- Rules map to `IF / ELSIF` on `TG_OP`, comparing with `IS DISTINCT FROM`. Assignments are
  `NEW.col := expr`.
- Because of the read rules, no assignment reads a column the same branch writes, so the
  assignments run one after another without temporaries.
- Setting `NEW` fires no other trigger, so the forward update needs no "not already" guard.

```sql
IF TG_OP = 'INSERT' THEN
  IF NEW.full_name IS NOT NULL THEN
    NEW.first := <reverse.first>; NEW.last := <reverse.last>;
  ELSE
    NEW.full_name := <using>;
    -- rule 3, only when neither first nor last has a default
    IF NEW.full_name IS NULL AND <full_name has a default> THEN
      NEW.full_name := <default>; NEW.first := <reverse.first>; NEW.last := <reverse.last>;
    END IF;
  END IF;
ELSIF (NEW.first IS DISTINCT FROM OLD.first OR NEW.last IS DISTINCT FROM OLD.last)
      AND NEW.full_name IS NOT DISTINCT FROM OLD.full_name THEN
  NEW.full_name := <using>;
ELSIF NEW.full_name IS DISTINCT FROM OLD.full_name
      AND NEW.first IS NOT DISTINCT FROM OLD.first AND NEW.last IS NOT DISTINCT FROM OLD.last
      AND NEW.full_name IS DISTINCT FROM <using> THEN
  NEW.first := <reverse.first>; NEW.last := <reverse.last>;
END IF;
RETURN NEW;
```

The rule 3 branch is emitted only when it can apply: a declared default on the new side and no
default on the old side.

### SQLite

- `AFTER` triggers that `UPDATE` the row by primary key (or `rowid`), as in #46:
  - `_ins` is `AFTER INSERT`. Its body holds one `UPDATE` per insert rule, each with `WHERE <row>
    AND <rule condition on NEW>`. `NEW` keeps the inserted values throughout, so the conditions
    stay exclusive.
  - `_fwd` is `AFTER UPDATE OF <old side>`.
  - `_rev` is `AFTER UPDATE OF <new side>`.
  - `WHEN` guards carry the update conditions above, using `IS` / `IS NOT`.
- Each `UPDATE` sets a whole side in one `SET`. SQLite evaluates every right-hand side against
  the row before the update, so the assignments are simultaneous.

**Nested firing: the forward guard.** With `recursive_triggers` off (the default), SQLite stops
a trigger firing *itself*. It still fires *other* triggers from inside a trigger body. (The
expand/migrate/contract design says triggers don't re-fire. That holds only for the same
trigger.) With a lossy round-trip, the write-back from one trigger fires the other and
overwrites what the app wrote.

This is in #46 as built. Verified with the statements it generates for `cents` ←
`price`, `using = sql("price * 100")`, `reverse = sql("cents / 100")`:

- **insert** `cents = 150`, `price` omitted: `_ins` sets `price = 1`, then `_fwd` fires and sets
  `cents = 100`;
- **update** `cents = 250` on a row `(price 1, cents 100)`: `_rev` sets `price = 2`, then `_fwd`
  fires and sets `cents = 200`.

The fix is the forward guard: skip when the old side already equals `reverse(new side)`. After
either write-back, the old side was just computed by `reverse` from the new side, so `_fwd`
becomes a no-op. The reviewer of this design has asked #46 to add it. Groups use the same guard.

The guard has a cost. An old-version update that sets the old side to exactly `reverse(new
side)` is then not carried forward, so the new side keeps its value. That is the intended
outcome when the update came from a write-back. For a real write, the new side still maps to
that same old value; only a lossy transform can make them disagree.

The guard is needed only where triggers nest, which is SQLite. Postgres and MySQL set `NEW` in a
`BEFORE` trigger, so nothing nests there, and the guard would only drop such writes. The
proposal is SQLite only (owner question 4).

**#46's SQLite caveat applies.** `AFTER` triggers run after the row is stored, so the old
columns' defaults are checked by the old side's constraints before rule 1 replaces them. A
unique constraint on an old column can reject a new-version insert that leaves the old side
out, once another row holds the default.

A rebuild drops the table's triggers, and ruin recreates them afterwards, as today.

### MySQL

- `BEFORE INSERT` (`_ins`) and `BEFORE UPDATE` (`_upd`) triggers. They are `IF / ELSEIF`
  bodies setting `NEW.col` and comparing with `<=>`, the same shape as Postgres. As today, the
  insert trigger is created last, so introspection reads a sync without it as half made.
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
      pub defaults: Vec<(String, String)>,         // new column, declared default (rule 3)
      pub old_has_default: bool,                   // rule 3 is off when true
  }
  ```

  `column` is the group's first new column, which names and labels the trigger, as `link`
  syncs do. `source` and `reverse` are unset.
- Name: `_ruin_sync_<table>_<first new column>_<hash>`, from a `group_sync_name` next to
  `link_sync_name`. As in #46, the hash covers the rules version and the defaults, so a
  database whose triggers were made by an older ruin gets them replaced. Introspection finds the
  trigger by prefix, and SQLite's / MySQL's per-event suffixes work as today. A changed group is
  a drop plus a create.
- Ordering is unchanged:
  - triggers are created after every column of the group exists, and before the backfill;
  - they are dropped before contract drops the old side.
- The plan shows one sync operation per group, labelled with its feature.

## Backfill

There is one batched backfill per group. It sets every column of the new side in one `UPDATE`,
so a row is never half copied:

```sql
UPDATE users SET first = <using.first>, last = <using.last>
WHERE id IN (SELECT id FROM users
             WHERE first IS NULL AND last IS NULL                           -- new side not copied
               AND (<using.first> IS NOT NULL OR <using.last> IS NOT NULL)  -- something to copy
             LIMIT 1000)
```

- **The pending predicate is per side, not per column.** A row is pending only while *every*
  new column is NULL. This differs from #46's per-column copies (`col IS NULL AND value IS NOT
  NULL` for each column, and `CopyAcross`'s per-row "moved columns all NULL" into a parent).

  The reason: the expand backfill runs after the triggers exist, so it can meet rows the new
  version already wrote. A row where the new version set `first` and left `last` NULL on purpose
  is not pending under the per-side rule. A per-column rule would fill `last` from `using`,
  overwriting that NULL, the same harm #46 removed from the migrate catch-up.
- Rows where every `using` is NULL are skipped. A copied row then has a new-side value, so the
  loop terminates.
- Stored NULLs are copied as they are, with no default applied (#46).
- No catch-up at migrate for synced groups (#46). With `sync = "none"`, the catch-up runs with
  the same per-side predicate.
- `Backfill` gets the same optional `group` as the trigger: the new column and `using` for each
  member. The driver, its batching and the progress report (rows, batches) don't change.
  MySQL keeps its `UPDATE ... LIMIT n` form.
- **Pre-checks**, before any trigger is installed:
  - the existing check that a transform doesn't fail (`SELECT count((expr)) * 0 FROM t` over
    every row), once per `using`;
  - the uniqueness check above, for each `using` into a uniquely-constrained column.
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
  expand and enforced from then on (see [Unique constraints on new
  columns](#unique-constraints-on-new-columns)).

## Views

Views follow #39 ([view switching](view-switching.md)): a view is written in its final shape,
and ruin derives the earlier stages, casting each derived expression to the declared type of the
column it stands in for. A group adds four entries to #39's table of derived expressions:

| Reference | Absent when | Replaced by |
|---|---|---|
| Final-shape view reads `full_name` (merge) | before expand | `CAST((using over t) AS <type of full_name>)` |
| Final-shape view reads `first` (split) | before expand | `CAST((using.first over t) AS <type of first>)`, from `first`'s own block |
| Old-form view reads `first` (merge) | at contract | `CAST((reverse.first over t) AS <type of first>)` |
| Old-form view reads `name` (split) | at contract | `CAST((reverse over t) AS <type of name>)`, the group's single `reverse` |

- "Over `t`" is #39's qualification by the view's alias, done by the scope-aware resolver above.
  A lookup subquery inside `using` keeps its own aliases.
- With no `reverse` (forward-only groups), old-form views at contract are an error, as in #39.
  Its message names the fixes: the final shape, `reverse`, or `before`.
- Anything #39 can't derive takes #39's `before` override. The two-blocks-one-name pattern is
  deprecated there and isn't recommended here.

## `ruin feature finish`

- **Merge:** removes the `replaces` block from `full_name` and deletes the declared old columns
  (`first`, `last`) and the constraints on them, including composite ones that also cover other
  columns (those were already warned about). If owner question 2 lands on `before`, the old
  columns go with the block.
- **Split:** removes every `replaces` block in the group and deletes the old column (`name`) and
  its constraints.
- **Views:** as #39 says for `using` / `reverse`:
  - old-form views get their contract SQL written into the file;
  - `before` blocks bound to the feature are deleted;
  - final-shape views are untouched.
- No constraints are written out, since none were derived.
- The feature block, its `ruin.toml` entries and its `step` blocks go as today. Afterwards
  `ruin plan` shows no changes in each environment.

## Implementation plan

1. **Now, on its own:**
   - the scope-aware column resolver (`row_columns`, scope-aware `qualify_columns` /
     `unqualify_table`), used by `build_sync`, `source_columns` and the trigger emitters;
   - the single-row lookup rule;
   - tests for single-column lookups on all three engines.

   #39 builds its "`U` over `t`" on this.
2. **HCL** (`ruin-hcl`), after #46 and once #39's derivation exists:
   - `columns` and the `reverse` map in `replaces_spec`;
   - grouping sibling blocks by old column in the table pass;
   - the agreement, read-rule, disjointness and carry checks;
   - `Presence` gains the group membership.
3. **Core:**
   - `SyncGroup` on `SyncTrigger` and `Backfill`, and `group_sync_name`;
   - the uniqueness pre-check, the constraint warnings, plan labels;
   - group entries in #39's derived-expression table.
4. **Dialects:** a `create_group_sync` per engine (with the SQLite forward guard), introspection
   of group triggers, the per-side backfill statement.
5. **`feature finish` edits** (`ruin-hcl/src/edit.rs`).
6. **Tests:**
   - testkit cases on all three engines: split and merge, every insert rule from both app
     versions (with and without old-side defaults), forward and reverse updates, the lossy
     round-trip on insert and on update, a lookup `using`, a `using` collision under a unique;
   - plan snapshots;
   - an example in `examples/`;
   - groups added to ruin-sim's lifecycle generator (`crates/ruin-sim/src/sim/lifecycle.rs`).

## Owner questions

1. **Split syntax:** per-column `replaces` blocks (recommended), or one `replaced_by` block on
   the old column? The other is dropped from this doc once decided.
2. **A merge's old columns:** declared in the files (as drafted), or a `before { column ... }`
   inside `replaces`, like #41's table copies and #39's views? `before` keeps the files in final
   shape. If chosen, the same question applies to the split's old column and to single-column
   `using`.
3. **Rule 3's default:** apply the new side's defaults when *no* old-side column has a default
   (recommended, conservative), or when *any* old-side column lacks one?
4. **The forward guard:** SQLite only (recommended: only SQLite nests triggers), or on every
   engine for uniform behaviour, at the cost of dropping old-version writes that equal
   `reverse(new)`?
5. **Lookups:** require a unique key on the matched columns of every lookup subquery
   (recommended), or allow an override?
