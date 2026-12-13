# View switching

Issue #36. This redesigns how views get through a lifecycle feature. Reviewed design; the
owner's decisions are recorded under [Decisions](#decisions) and applied throughout. Slice 1
is built: items 1 and 2 (switch after the backfill, `ReplaceView` with the shared rule) in #63,
items 3 to 5 (`CAST`/`COLLATE` derivation, `validate`, the `SELECT *` error) in #65 (see
[As built](#as-built-slice-1b)). Phase 2 (`before`, cross-table derivation, the two-blocks
pattern removed) is built in #68 (see [As built, phase 2](#as-built-phase-2)). Where it describes
the behaviour before the redesign, it says so ("today"). The SQL it relies on was
checked on Postgres 17, MySQL 8.4 and SQLite 3.53 (see [Verification](#verification)).

Revised after the first review. The changes: the `SELECT *` claim is corrected, the merge and
split derivations are fixed, there are new rules for ordering against drops (contract and
rollback), read-only derived columns, collations, `validate` with several features in flight,
and views over views, and the work is sliced. The owner then settled the open questions.

**Wording** (shared with [table-level `replaces`](table-replaces.md) and [multi-column
`replaces`](multi-column-replaces.md)). *Derived* means anything ruin generates: a view's SQL at
a stage other than the one it is written for, and #41's compatibility view. `before` means only
a block the user writes.

**Build order:** this design is items 2 (slice 1) and 5 (phase 2) of six across #38, #39 and
#41, after #38's column resolver. See [Build order and slices](#build-order-and-slices).

## The problem today

A view that reads a column which a lifecycle feature changes gets one of three treatments.
Which one applies depends on how the column changes, and the user only finds out from
`validate`:

| Change | What happens today (`switch_views` in `crates/ruin-hcl/src/lib.rs`) |
|---|---|
| Plain copy (`replaces`, or `from { backfill = column.x }`) | The view switches automatically in either direction and keeps its output names. |
| `replaces` with `using` | Error: "has no column-copy replacement to switch to; update the view". |
| A column moving to another table | Error. You declare the view twice under one name, one with `until = f` and one with `from { feature = f.contract }`. |

Other problems:

- **Two blocks share one name.** This is the only place where the files don't show the final
  shape. It also breaks name uniqueness, and the two blocks can drift apart.
- **`feature finish` rewrites views that were written against the old column.** It renders
  the SQL with sqlparser, which loses formatting and comments (`crates/ruin-hcl/src/edit.rs`,
  `switched_views`).
- **`SELECT *` over a table that a feature changes only gets a warning** today, although the view's
  output changes at each stage. On SQLite it changes even when ruin doesn't touch the view (see
  [`SELECT *`](#select-)).
- **A changed view is always dropped and created again** (`diff.rs`, `optimizer.rs`). MySQL has
  no transactional DDL, so readers see the view missing between the two statements (measured
  below). On Postgres the drop also takes dependent views and grants with it, so ruin has to
  recreate those as well.
- **A final-shape view switches to the new column at the start of expand**, before the
  backfill in the same apply has filled it. On Postgres and MySQL backfill batches commit one at
  a time, so for the length of the backfill the view returns `NULL` for rows not filled yet.
  (This wasn't raised in the issue. It came up while reading the code.)

## One rule

**A view is written in its final shape, and ruin derives its shape at earlier stages.**

"Final shape" means the shape it has after contract, the same as tables in the schema files.
For each stage, ruin rewrites only the references to columns that are absent at that stage.
Each such reference is replaced by an expression that gives the same value, one row per row,
and the output name stays the same. A view's output columns therefore have the same names, in
the same order, at every stage. This is what makes `CREATE OR REPLACE` possible (see below).
Derivation works on explicit column lists: a `SELECT *` over a table that a feature changes is
an error (see [`SELECT *`](#select-)).

Views written against the old column are still accepted ("old-form" views). They are derived
in the other direction (at contract), where that is possible. `finish` still has to write those
views into the file, because after finish there is no mapping left to apply. A view that is
already in final shape is never rewritten.

### Derived expressions

When a view refers to column `R` of table `T` (through alias or table name `t`) and `R` is
absent at the current stage, `R` is replaced with:

| The feature | A final-shape view reads the new column; before it exists, use | An old-form view reads the old column; once it is gone, use |
|---|---|---|
| Plain copy (`email` → `email_address`) | `t.email AS email_address` | `t.email_address AS email` |
| `replaces { using = U, reverse = V }` | `CAST((U over t) AS <new type>) AS new` | `CAST((V over t) AS <old type>) AS old` |
| `replaces { using = U }` with no `reverse` | `CAST((U over t) AS <new type>) AS new` | Error: there is nothing to derive the old value from. The message names the three fixes: final shape, `reverse`, or `before`. |
| Split: `users.bio` → `user_profiles.bio` | A view over `user_profiles` (`t`), when the child already exists before expand (#24, PR #46; such splits are refused since #54): `(SELECT _m.bio FROM users _m WHERE _m.id = t.user_id) AS bio`. A view joining the child: see [Cross-table](#cross-table). | A view over `users` (`t`): `(SELECT _m.bio FROM user_profiles _m WHERE _m.user_id = t.id) AS bio` |
| Merge: `user_profiles.bio` → `users.bio` | A view over `users` (`t`): `(SELECT _m.bio FROM user_profiles _m WHERE _m.user_id = t.id) AS bio` | A view over `user_profiles` (`t`), if the child stays: `(SELECT _m.bio FROM users _m WHERE _m.id = t.user_id) AS bio`. If the child goes at contract, it can't be derived. |

- "`U` over `t`" is the `using` expression with each column reference *of the row* qualified by
  the view's alias for that table. Today's `qualify_columns` can't do this: it rewrites every
  identifier, including the columns of a lookup subquery inside `using` (`(SELECT s.code FROM
  statuses s WHERE s.id = status_id)`). It needs the scope-aware resolver (`row_columns`)
  specified in [multi-column replaces](multi-column-replaces.md#reading-the-row-the-relaxed-parse)
  (#38, its step 1). **That resolver ships first** (build order item 1). It also fixes the
  same bug in today's trigger bodies. A table read twice (a
  self-join) is handled per reference, since each reference resolves through its own qualifier.
- The `AS name` alias is added only where the reference is a bare select item, as
  `swap_columns` does today. In `WHERE`, `ORDER BY`, `JOIN ... ON` and nested expressions, the
  expression goes in as it is (in parentheses).
- **Every derived expression is cast to the declared type of the column it stands in for.**
  Postgres refuses `CREATE OR REPLACE VIEW` when a column's type changes. Typmods count:
  `numeric(10,2)` → `numeric` and `varchar(100)` → `varchar` (from `COALESCE`) both fail. The
  cast keeps types identical across stages, so the switch can always replace the view in place.
  A plain column copy gets no cast when the two declared types are equal. A scalar subquery keeps
  the column's typmod (verified), so it needs no cast either.
- **Collations count too.** Postgres refuses `OR REPLACE` when a column's collation changes
  (verified: `cannot change collation of view column "name" from "default" to "C"`). `CAST`
  keeps its input's implicit collation, so when the stand-in's collation differs from the
  declared column's, the derived expression gets an explicit `COLLATE`.
- Derivations always need `using`, never `reverse`. So the case that is an error today (a
  `using` transform with no `reverse`) works once the view is written in final shape. That is the
  main practical argument for the rule.

### Cross-table

**Cross-table views are derived automatically** (owner decision). Given an explicit column list,
a reference to a column that a one-to-one move puts in the other table becomes a correlated
scalar subquery on the move's key, for example
`(SELECT p.bio FROM user_profiles p WHERE p.user_id = users.id) AS bio`. The schema guarantees
at most one row, so the view's row count is unchanged. `before { sql }` is only an override,
for views ruin can't derive or where a hand-written join is wanted.

**The correlated subquery.** The subquery always reads the table that has the column at that
stage. Which direction the key goes (`_m.user_id = t.id` or `_m.id = t.user_id`) follows from
which side `t` is. In the table above, `_m` is a fresh alias, and the key pairs come
from the one-to-one foreign key that the move already requires. That key is the child's whole
primary key, referencing the parent's whole primary key, so the subquery returns at most one
row. This answers the objection in `table-split-merge.md` that a join "changes the query's
shape": a scalar subquery cannot add or remove outer rows. A missing child row gives `NULL`,
which is exactly what a missing child row means under the split's
["missing rows"](table-split-merge.md#missing-rows) rule. Without the key, engines differ:
Postgres and MySQL raise an error ("more than one row returned by a subquery used as an
expression" / `ERROR 1242`), and SQLite silently picks one row. The key is what makes the
subquery safe.

**Final-shape views over a split usually join the child:**

```sql
SELECT u.id, p.bio FROM users u LEFT JOIN user_profiles p ON p.user_id = u.id
```

With a new child table (a table-level `from`), `user_profiles` doesn't exist before expand, so
there is nothing to substitute into. Such a view needs [`before`](#the-before-override).

A narrow derivation was considered: a `LEFT JOIN` of the move's other table, on exactly the
move's key, read only for moved columns, dropped at earlier stages (exact under the one-to-one
key, since a `LEFT JOIN` then keeps every outer row and adds none). **It is not built** (owner
decision): `before` covers it.

**Other cases that can't be derived:**

- An old-form view that reads a table which goes at contract (a merge with `until` on the child)
  has nowhere to read from. It needs `before`, or the final shape.
- A final-shape split view written with the subquery itself (`SELECT u.id, (SELECT p.bio ...)`).
  Recognising it would mean matching subqueries, which is fragile. It needs `before`.

**Plans show the derived SQL.** Every view whose SQL differs from its file text at the planned
stage gets a line in the plan explanation, giving the derived SQL and the reason, for example
`users.email_address is absent at off; reads users.email`.

### `validate`

`ruin validate` derives each view at each stage of each feature and runs `unknown_columns` on the
result, so derivation failures show up there and not at apply.

- **Several features in flight:** each feature's stages are derived with every other feature
  held at its recorded stage, or at its target stage when the run targets one (`-F`, the
  environment file). It is not the cross product of all stages: those combinations can't occur
  in one environment.
- **Views over views.** A view that another view reads must keep the output columns its
  dependents use, at every stage. Switches keep them by construction. A `before` override, or any
  view change on MySQL (where `OR REPLACE` accepts anything), may not. Postgres refuses such a
  change. MySQL accepts it, and the dependent view then fails on every read (`ERROR 1356`). So
  `validate` checks each dependent view against its dependency's derived output columns at
  every stage.
- **Read-only derived columns** get the plan warning described under [Derived columns are
  read-only](#derived-columns-are-read-only), from `validate` too.

## The `before` override

This replaces the two-blocks-one-name pattern. It is only an override: for views whose shape
ruin can't derive, whose output really changes, or where a hand-written join is wanted.

```hcl
view "user_bios" {
  sql = "SELECT u.id, p.bio FROM users u LEFT JOIN user_profiles p ON p.user_id = u.id"
  before {
    feature = profile_split            # or profile_split.migrate; the stage defaults to contract
    sql     = "SELECT id, bio FROM users"
  }
}
```

- `before.sql` is used while the feature is below the named stage, and `sql` from that stage on.
  **`before` accepts a stage** (owner decision): `before { feature = f.migrate, sql = ... }`.
  The default stage, contract, matches `until`. A stage reference has the same form as
  everywhere else (`feature` or `feature.stage`).
- Both texts are checked against the schema at the stages where they are used. Neither is
  derived further. With `before`, the author has taken over the view for this feature.
- **At most one `before` per view.** A second feature that touches a view which already has a
  `before` is refused (owner decision), with the suggestion to create a new view for it.
- `feature finish` deletes the `before` block and never touches `sql`. The view's binding to the
  feature comes from the `before` block, not from a rewrite.
- `from`/`until` on views stay, for views that appear or disappear as a whole. **Two blocks with
  the same name are removed outright** (owner decision), with no deprecation period: they are an
  error when loading, whose message points at `before` and shows the equivalent block.
- If `before.sql` and `sql` have different output columns, the switch drops and recreates the
  view (see below). That's the honest outcome: its readers see a changed view.

## When a final-shape view switches

Today a final-shape view switches in the same apply that adds the new column, and the switch
runs before the backfill. The proposal is that the view keeps its derived shape until the new
column is complete:

| Stage | Final-shape view | Old-form view |
|---|---|---|
| off | Derived: reads the old column. | As written. |
| expand | Derived until this apply's backfill or copy finishes, then replaced in place with the final shape. With `sync = "none"`, stays derived. | As written. |
| migrate | Final shape. With `sync = "none"`, switches after migrate's catch-up backfill. | As written. |
| contract | Final shape. | Derived: reads the new column. |

- The derived shape at expand reads the old column, which is still there and always complete.
  So switching after the backfill costs nothing and closes the `NULL` window. It needs a
  `ReplaceView` op ordered after the feature's `Backfill`/`CopyAcross`. The current optimizer
  ordering (`CreateView` before `Backfill`, `optimizer.rs`) only holds for views that aren't
  switching.
- An apply interrupted mid-backfill leaves the derived view in place, which is correct. The
  rerun finishes the backfill and then replaces the view.
- With `sync = "none"`, old-app writes reach the new column only through migrate's catch-up
  backfill. So the view waits until then. Before that it is stale for new-app writes, and that is
  unavoidable without sync. Plans say so.

### Ordering against column drops, both ways

A view must stop reading a column before that column is dropped. Postgres refuses `DROP COLUMN`
while a view depends on it. MySQL lets the drop through, and the view then fails on every read
(`ERROR 1356`). Both were verified with `SELECT *` views (see [Verification](#verification)).
So:

- **Contract:** old-form views are replaced with their derived form (reading the new column)
  *before* the old column is dropped.
- **Rollback to off:** final-shape views are replaced with their derived form (reading the old
  column) *before* the new column or table is dropped. With `sync = "none"` the old column
  doesn't hold what the new app wrote, so the view reads stale values after rollback. Such a
  rollback is refused unless `--allow-backward` (#43's rules); the plan says so, as it already
  does for the data itself.
- **Expand:** the switch to final shape goes *after* the backfill (above). That only moves it
  later, past a column that was added in the same plan, so it doesn't conflict with the two
  rules above.

The optimizer gets these as dependencies: `ReplaceView` (to derived) before `DropColumn` /
`DropTable` of a column it stops reading, and `ReplaceView` (to final) after the feature's
`Backfill` / `CopyAcross`. They don't conflict, because a single plan never both drops a column
and backfills the same feature.

### Derived columns are read-only

A derived column can't be written through the view (verified):

- **Postgres:** a column that is a `CAST` with a real type change (including a typmod-only one),
  a `COALESCE` or a subquery is read-only: `cannot update column "p" of view "vw"`. The other
  columns stay updatable. A cast to the column's own type is removed by the parser, so the column
  stays updatable.
- **MySQL:** a subquery in the select list makes **the whole view** non-updatable: `ERROR 1288:
  The target table v of the UPDATE is not updatable`. `information_schema.VIEWS.IS_UPDATABLE`
  still says `YES`, so it can't be used to detect this.
- **SQLite:** views are never updatable.

An app that writes through a view would start failing at the stage where the view is derived.
**Read-only derived columns produce a plan warning** (owner decision), also from `validate`,
saying which columns, on which engine:

- **Plain renames** (`old AS new`) stay writable everywhere, and get no warning.
- **Only casts** (from `using`) **and subqueries** (cross-table) are affected. On Postgres, just
  that column is read-only. On MySQL, a subquery makes the whole view read-only (casts were not
  tested there, so MySQL's warning covers subqueries).
- The warning names the workarounds: write through the base table for that column during the
  window, or advance the feature to shorten the window. For example:

  ```
  ! view user_bios: bio is read-only on mysql from off until expand's backfill finishes (a subquery makes the whole view read-only); write the base tables (bio: user_profiles) directly meanwhile, or advance profile_merge to shorten the window
  ```

- No `INSTEAD OF` triggers are generated to make derived columns of user views writable. (#41's
  compatibility view is a separate case: on SQLite it gets `INSTEAD OF` triggers by #41's own
  decision, because there it is the whole table under its old name.)

## `SELECT *`

**Decided by the owner: `SELECT *` over a table that a feature changes is an error.** The
message comes with a fix-it that prints the explicit column list to paste in (the final-shape
columns, in declaration order). Once the list is explicit, the view is derived like any other.
A `SELECT *` over a table no lifecycle feature changes is unaffected. `finish` never rewrites a
`*` view.

The reasons follow. The engines don't agree on what `*` in a view means (verified):

- **Postgres** expands `*` when the view is created. Adding a column doesn't change the view,
  and dropping a column the view reads is refused ("view vs depends on column b").
- **MySQL** expands `*` when the view is created. Dropping a column the view reads succeeds,
  and the view then fails on every read (`ERROR 1356`, "references invalid table(s) or
  column(s)").
- **SQLite** expands `*` at query time. `ALTER TABLE s ADD COLUMN c` adds `c` to the view's
  output right away, without the view being recreated.

Today ruin warns. The issue offers two options: an error with an opt-out, or expanding `*` to an
explicit list that stays stable until contract.

The first version of this doc proposed expanding `*` to the final-shape columns in declaration
order, and claimed that at contract the user's `*` "equals the final list". **That is false.**
`*` follows the table's *physical* column order. `ADD COLUMN` appends, and ruin never reorders.
So after a rename, the physical order differs from the declared order:

- **Postgres** (verified): `CREATE OR REPLACE VIEW vs AS SELECT *` over a table that went
  `id, email` → `id, email, name, email_address` → `id, name, email_address` fails with
  `cannot change name of view column "email_address" to "name"`, when the view had been
  expanded in declared order (`id, email_address, name`).
- **SQLite**: the physical order after the same add and drop is `id, name, email_address`.
  #46's SQLite contract rebuild may reorder again.
- **MySQL** (verified): `OR REPLACE` accepts it and reorders the output silently
  (`id, name, email_address`).

The options that were put to the owner:

1. **Expand in physical order.** Compute each engine's physical order per stage: the introspected
   live order, minus dropped columns, plus appended ones, accounting for SQLite rebuilds. Exact,
   but engine-specific, and it couples view derivation to how each table is altered.
2. **Expand in declared order, and drop and recreate at contract**, with a plan note that the
   view's column order changes. Simple, but the view's readers see a reorder at contract, and
   Postgres loses dependent views and grants (ruin restores them).
3. **Keep the warning, or make it an error, and leave `*` expansion out of the first slice.**

Option 3 was chosen, as an error with a fix-it. Option 1 can be revisited once a user needs it.

## `CREATE OR REPLACE VIEW`

Switching only ever replaces a column reference with an expression of the same name, type and
collation, so the view's output columns don't change. One rule, shared with
[table-level `replaces`](table-replaces.md) (#41):

- **Existing columns unchanged in name, type, collation and order, with any new columns
  appended at the end:** `ReplaceView`, which is `CREATE OR REPLACE VIEW`.
- **Anything else:** drop and create, restoring dependent views and grants, as today.
- MySQL accepts any change through `OR REPLACE`, so there every view change is a `ReplaceView`.
  `validate` covers the dependent views (see [`validate`](#validate)). SQLite has no `OR
  REPLACE`, so there every change is a drop and create, in the plan's transaction.
- **`ReplaceView` is a non-drop.** Grants handling (`roles.rs`, `dropped`) leaves the view's
  grants alone, since they stay. It removes nothing even for a while, so unlike a drop and
  create it doesn't make a plan keep its transactions whole (#44's
  `LogicalPlan::keeps_transactions_whole`).

Each engine handles that as follows:

| Engine | Proposal | Why |
|---|---|---|
| Postgres | `CREATE OR REPLACE VIEW` for switches (derived ↔ final, expansions). Drop and create, as today, for anything else, including `before` switches with different output columns. | Postgres allows `OR REPLACE` only if column names and types are unchanged (new columns may be added at the end). The casts above guarantee that. It keeps grants and dependent views. A drop would take dependents with it, and ruin recreates them now. It takes `AccessExclusiveLock` on the view, the same as drop and create (verified). |
| MySQL | `CREATE OR REPLACE VIEW` for **every** view change. | MySQL allows renamed, retyped and added columns. It is atomic DDL. Drop and create is two auto-committed statements, so readers saw the view missing (1039 errors in the test below). Grants are kept either way (MySQL keys privileges by name). |
| SQLite | Drop and create, as today. | There is no `OR REPLACE` ("near "OR": syntax error"). The plan runs in one transaction, so readers never see the gap. |

This needs a dialect method, `replace_view` (Postgres and MySQL), and a `LogicalOp::ReplaceView`.
On Postgres the planner emits `ReplaceView` only when the rule above holds:

- A switch guarantees it by construction.
- #41's compatibility view goes through the same rule: `OR REPLACE` when its table only gains
  columns, drop and create when it loses or changes one.
- Anything else on Postgres keeps drop and create.

On Postgres, `ReplaceView` takes `AccessExclusiveLock` on the view only and doesn't scan or
rewrite anything. Under lock safety (#44, views since #55) it is locked up front with the
rest of its transaction when it follows a statement that holds others up, on the view alone
(see [lock-safety.md](lock-safety.md)); otherwise it waits under the plan's `lock_timeout`,
retried, like any brief statement.

## `feature finish`

| The view | What `finish` does |
|---|---|
| Final shape (derived at earlier stages) | Nothing. |
| Has `before { feature = <this> }` | Deletes the `before` block. Leaves `sql` alone. |
| `SELECT *` | Nothing. Over a table the feature changes it was an error throughout (see [`SELECT *`](#select-)). |
| Old form, plain copy or `reverse` | Writes the contract SQL into the file, as today, and reports it. |
| Old form, cross-table | Writes the subquery form, and suggests rewriting it as a `LEFT JOIN`. |

Two same-named blocks are an error when loading (see [`before`](#the-before-override)), so
`finish` never meets them.

For old-form views, `finish` re-renders the statement as today. A later step could splice the new
text into the original at the spans of the replaced identifiers instead (deferred; see [Build
order and slices](#build-order-and-slices)). sqlparser 0.63 (the version in `Cargo.lock`)
carries source spans on identifiers, so formatting and comments outside the changed references would survive. This
hasn't been prototyped. Plans and `validate` also show a note for old-form views
(`view user_emails is written against users.email; finish will rewrite it. Write it against
email_address to keep it as written`).

## E5: versioned view schemas

E5 is currently "optional, Postgres only": a view schema per app version, chosen with
`search_path`. With this redesign, views that ruin manages already present one stable interface
across stages. What E5 adds is a per-version view of **tables**, so that an app version reading
tables directly sees only its own columns.

Its first step, **table-level `replaces` in rename mode**, moves up: it is item 3 of the
[build order](#build-order-and-slices), right after this design's slice 1. Full versioned schemas stay
optional.

- A table rename is the one common change with no expand/contract story today. Done as "rename
  the table at expand, and keep a view under the old name until contract", it works on every
  engine. A single-table view of all columns can be written through on Postgres and MySQL
  (`INSERT`, `UPDATE` and `DELETE` through it were verified). SQLite views can never be written
  ("cannot modify clients because it is a view"), so there #41 generates `INSTEAD OF` triggers
  for the compatibility view, which ruin doesn't do today (its sync triggers are `AFTER`
  triggers).
- It reuses this design's `ReplaceView` rule. The compatibility view is derived, and never
  appears in the files, so `before` doesn't apply to it. [Table-level
  `replaces`](table-replaces.md) (#41) has the details.
- Full versioned schemas depend on `search_path`, which only Postgres has. They also change how
  apps connect, which is a bigger ask than anything else in ruin. Leave them optional until
  someone asks.

## Verification

These were run against `postgres:17` and `mysql:8.4` in Docker, and SQLite 3.53 through Python.
The scripts were throwaway and aren't committed.

| Check | Postgres 17 | MySQL 8.4 | SQLite 3.53 |
|---|---|---|---|
| A view with a correlated scalar subquery on a one-to-one key | Works. A filter on the key uses an index scan and a per-row `SubPlan` index lookup. | Works. The view isn't merged (it becomes `DERIVED`), but a filter on the key is pushed into it (`const`). | Works. `CORRELATED SCALAR SUBQUERY` with a primary-key search. |
| Filtering on the moved column through that view | Seq scan of the parent, running the subplan per row. | The derived table is fully materialised. | (not measured) |
| The subquery returns 2 rows (no unique key) | `ERROR: more than one row returned by a subquery used as an expression` | `ERROR 1242: Subquery returns more than 1 row` | Silently returns the first row. |
| `CREATE OR REPLACE VIEW` with the same columns from a different source | Works. Keeps the grant and the dependent view. | Works. Keeps grants. | Syntax error (unsupported) |
| `OR REPLACE` when a column's type changes (`numeric(10,2)` → `numeric`, `varchar(100)` → `varchar`) | `cannot change data type of view column` | Allowed | (n/a) |
| `OR REPLACE` with a `CAST` back to the declared type | Works | Works | (n/a) |
| `OR REPLACE` with a renamed column | `cannot change name of view column` | Allowed | (n/a) |
| `OR REPLACE` with a column added at the end | Works | Works | (n/a) |
| Locks | `AccessExclusiveLock` on the view for both `OR REPLACE` and drop and create | (atomic DDL) | (in the transaction) |
| A reader running 30,000 `SELECT`s while a writer does 1,000 drop-and-create cycles | (one transaction) | **1039 reader errors**: `ERROR 1146: Table 't.prices' doesn't exist` | (one transaction) |
| The same, with 1,000 `CREATE OR REPLACE` instead | (n/a) | **0 errors** | (n/a) |
| `SELECT *`, then add a column | The view keeps the old columns. | The view keeps the old columns. | The view gains the column. |
| `SELECT *`, then drop a column the view reads | Refused: `view vs depends on column b` | Allowed. The view then fails with `ERROR 1356`. | (not relevant) |
| Writing through a simple view of a renamed table (for E5) | `INSERT`/`UPDATE`/`DELETE` work | `INSERT`/`UPDATE`/`DELETE` work | `cannot modify clients because it is a view` |
| Updating a scalar-subquery column through the view | `cannot update column "bio" of view` (the other columns stay updatable) | `ERROR 1288`: the whole view isn't updatable, although `IS_UPDATABLE` says `YES` | (views are read-only) |
| Updating a `CAST` column with a real type change (`numeric` → `numeric(10,2)`, `varchar(50)` → `text`) | `cannot update column "p" of view` (a cast to the column's own type is removed by the parser, so stays updatable) | (not tested) | (views are read-only) |
| `OR REPLACE` with a changed collation | `cannot change collation of view column` | (not tested) | (n/a) |
| `OR REPLACE` over `SELECT *` after an add and a drop changed the physical order | `cannot change name of view column "email_address" to "name"` | Accepted, output reordered | (physical order `id, name, email_address`) |

A performance note follows from this. The subquery form is fine for lookups by key, but slow
for filtering on the moved column, on Postgres and MySQL. It is meant for derived stages, which
are transitional. That is another reason `finish` should suggest the `LEFT JOIN` for old-form
cross-table views instead of leaving the subquery in place for good.

## Build order and slices

This is for sizing; it isn't part of this PR.

**Build order** across the three lifecycle designs (#38 [multi-column
replaces](multi-column-replaces.md), #39 this doc, #41 [table-level
`replaces`](table-replaces.md) and [table rebuild](table-copy.md)):

1. #38's scope-aware column resolver (`row_columns`, scope-aware `qualify_columns` /
   `unqualify_table`) plus the single-row lookup rule. #39 builds its "`U` over `t`" on it.
2. **#39 slice 1:** switch after the backfill, `ReplaceView` with the shared rule, `CAST`/`COLLATE`
   derivation, `validate`, the `SELECT *` error.
3. #41 rename mode.
4. #38 groups.
5. **#39 phase 2:** `before`, cross-table derivation, the two-blocks pattern removed.
6. #41 `rebuild`.

**Slice 1** (item 2).

1. **Switch after the backfill.** This is a bug fix and stands alone. It needs `ReplaceView` and
   `Dialect::replace_view` (Postgres and MySQL). The op is ordered after the feature's `Backfill`
   / `CopyAcross`, and before drops on contract and rollback. Grants treat it as a non-drop.
2. **The `ReplaceView` rule**: existing columns unchanged in name, type, collation and order,
   with appended columns allowed → `OR REPLACE`. On MySQL, every view change. Otherwise drop and
   create, restoring dependents and grants.
3. **`using` derivation with `CAST`/`COLLATE`**, in `views.rs`. `ColumnSwap.new: Option<String>`
   becomes a stand-in that is a column or a typed expression.
4. **`validate`**: the multi-feature rule, views over views, and the read-only warnings.
5. **`SELECT *`**: an error over a table a feature changes, with a fix-it printing the explicit
   column list.

**Phase 2** (item 5).

1. `before` (with an optional stage), the two same-named blocks made an error pointing at it,
   the refusal of a second feature on a view with `before`, and deleting `before` in `finish`.
2. The cross-table correlated subquery stand-in, both directions.

**Not built:** the narrow `LEFT JOIN` derivation (owner decision), `INSTEAD OF` triggers for
derived views (owner decision), and `*` expansion. **Deferred:** span-splicing in `finish`
(re-rendering stays as today).

Tests for each slice: unit tests for each stand-in kind, and live tests per engine for the
in-place switch and for the ordering against drops (contract and rollback). On MySQL, add a
reader-during-switch test like the one in [Verification](#verification).

## As built (slice 1b)

#65 built slice 1 items 3 to 5. Where it settles something the sections above leave open:

- **Where the cast is spelled.** The schema files have no engine, so loading puts a placeholder
  in the derived SQL (`CAST((...) AS ruin_cast_0)`) and records the type on the view
  (`View::casts`). Planning renders it for the engine (`views::render_casts`,
  `Dialect::view_cast`, `view_cast_type` before #76), and refuses SQL it can't render: Postgres
  casts to the declared type. MySQL and SQLite read the bare expression in parentheses until
  #76, and cast since then (see [As built: casts on every engine](#as-built-casts-on-every-engine-76-73)).
  `feature finish` writes an old-form view's derived SQL as the project's engine
  spells it (each environment's `dialect`, else its URL), so the finished files plan no changes.
  Where the environments use different engines, or don't all say one, it writes the SQL uncast
  (which every engine accepts) and warns that the next apply in each environment changes the view
  to match. A `--url` of another engine than the environments' is refused.
- **`COLLATE`**: on Postgres every cast of a string type says the collation of the column it
  stands in for (as introspected, `Schema::collations`; a column not made yet has its type's
  default, `"default"`), since a cast keeps its input's collation, which the row's columns or a
  lookup's can decide. After contract has dropped an old column, its collation is no longer
  known, so a re-plan of an old-form view over a column that had a non-default collation drops
  and creates the view once.
- **Which columns derive.** A final-shape view reads `CAST((using) AS <type>)` for any column
  filled with an expression (`replaces { using }`, `from { backfill = sql() }`) while the column
  is absent and the expression's columns are present; an old-form view reads `CAST((reverse) AS
  <old type>)` for a `replaces` with `reverse` from contract. An expression that is just a
  column of the same type reads as that column (no cast, still writable). A plain copy reads the
  bare other column, never cast, even where the declared types differ (as before #65): a cast to
  the narrower type could fail (`integer out of range` for an `int` view of a `bigint`) or
  truncate (`varchar(50)`), and the column stays writable. Postgres then drops and creates the
  view on the switch, where the types differ. Without
  `reverse` the error names the final shape and `reverse` as the fixes (`before` comes in phase
  2).
- **Lookup aliases.** A stand-in's row references are qualified with the name the view reads the
  table by; a lookup in the expression that reads its own table by that same name is renamed
  first, to a name the expression doesn't use (`_ruin_s`, `_ruin_s_1`, ...), so it doesn't
  capture them.
- **`x AS x`.** A final-shape view that aliases the new column back to the old name (`SELECT
  email_address AS email`) reads plain `email` before expand: the view the database has before
  the feature, so declaring the feature at off plans nothing. Views are compared with `x AS x`
  read as `x`, so one an earlier ruin derived as `email AS email` plans nothing either.
- **The in-place rule** treats a cast output column as having the cast's type (an enum's name
  read as that enum) and its explicit collation (or that of the row columns it reads), so a
  derived column switches in place to and from a column reference of the same type and
  collation.
- **`SELECT *`** counts what decides the view's output: `*` and `t.*` in its select list,
  through the derived tables and CTEs they cover, and `TABLE t`; not a `*` inside `EXISTS
  (...)`. SQL the parser doesn't take (`TABLE ONLY t`) counts as `*` over each changed table it
  names. Only features that add or remove the table's columns count (not `tighten`). Loading
  only warns (so does `validate`), at every stage; planning refuses to move such a feature out
  of off as the database records it (`lifecycle::refuse_star_views`). A feature already past off
  goes on, and moving back is always allowed, so environments mid-feature when upgrading aren't
  stopped.
- **`validate`** loads and checks the schema at every other stage of each lifecycle feature,
  the others held at the stages the environment sets; contract with what it needs at contract
  (as `contract_reach` does), any stage past off with what the feature `requires`; combinations
  `requires` still rules out are skipped. Loading refuses a view that reads (by an unqualified
  name, not a CTE's) a table or view the stage leaves out. Views reading another view's columns are checked against that view's output
  columns where they can be told (an explicit list, or `*` over relations whose columns can be
  told), at every stage, as part of the schema check. The read-only warnings of the other
  stages are printed too.
- **Read-only warnings** are engine-neutral (loading has no engine): each names Postgres and
  MySQL, and MySQL's whole-view case where the expression has a subquery. Only for derived
  columns the view outputs, not ones it only filters or sorts by.
- **ruin-sim** no longer keeps column replaces off tables that views read. Its views over the
  table are written against the old column (read as the new one from contract) or, at random, in
  their final shape (`new AS old`, read as the old one before expand and again after a rollback).
  It doesn't yet generate `using`/`reverse` replaces (its model would have to compute the
  transforms its sync triggers apply) or moves back from contract. Splits still avoid viewed
  tables (cross-table derivation is phase 2).

## As built (phase 2)

#68 built phase 2. Where it settles something the sections above leave open:

- **`before`** is a block on a view: `before { feature = f[.stage], sql = "..." }`, the stage
  defaulting to contract (not off: `before` at off would never be used). `before.sql` is the
  view's SQL while `f` is below the stage, `sql` from it on; neither is derived, and the view is
  bound to `f` (plans label it `[f]`). Each text is checked at the stages it is used at: a
  reference to a column or table absent there is an error naming the text (`its \`before.sql\`
  reads user_profiles, which is absent`). The switch is an ordinary view change: in place where
  the in-place rule allows it (a join reading the same names and types, say), else dropped and
  created; either way before the old column is dropped.
- **One feature per `before`.** A second `before` block is an error, and so is a view whose
  `before` follows one feature while either text reads a column or table another feature adds or
  removes (`from`, `until`, `replaces`, a move; not `tighten`, which changes no shape), at every
  stage, not only where it would need deriving: `has \`before\` for f, and also reads
  users.email, which lifecycle feature g changes ... Declare a new view for g (or finish f
  first)`. So is `from`/`until` on such a view for another feature.
- **Two blocks under one name** are an error when loading, where either is lifecycle-bound: `view
  \`user_bios\` is declared 2 times`. Where they are the pattern (one `until = f[.s]`, one `from
  { feature = f[.s] }` at the same stage, with nothing else lifecycle-bound), the message prints
  the one block that is the same at every stage, `sql` from the `from` block and `before.sql`
  from the `until` one (both blocks' `depends_on` kept); otherwise the shape of the fix.
- **Upgrading** (decided: a clear load error, not a silent rewrite). A database a ruin before
  #68 applied with the two-block pattern, at any stage, gets that error from the unchanged
  files; with the printed block in their place it plans no changes, since each stage's SQL is
  the same (`two_view_blocks_upgrade_to_before`, on every engine). Single-block files plan as
  before: a view reading a moved column at a stage lacking it was an error before #68, so no
  database holds one, and nothing else about deriving changed.
- **Cross-table stand-in.** A reference to a moved column whose own copy is absent, where the
  other table and its copy exist, reads `CAST(((SELECT _m.<copy> FROM <other> _m WHERE _m.<k> =
  <qualifier>.<k'>)) AS <type>)`, the key pairs from the one-to-one foreign key the move requires
  (the child's whole primary key), in whichever direction the row is. It goes through the same
  machinery as a `using` stand-in: the row's key column is qualified with the view's name for the
  table, a view reading the table as `_m` gets the lookup renamed (`_ruin__m`), and MySQL and
  SQLite read it bare (cast since #76). The cast is to the copy's own type, never narrowed to the absent column's
  (a `varchar(100)` view column over a `text` copy would truncate): where the two types are the
  same, Postgres replaces the view in place across the switch; where they differ, it drops and
  creates it, as for a plain copy of another type (#74). Directions: an old-form view over a split's parent from contract; a
  final-shape view over a merge's parent before expand (switching after expand's copy, and back
  before a rollback drops the column); a view over an existing child before expand (such splits
  are refused on leaving off, #54). An old-form view over a merge's child at contract, and a
  final-shape view over a split's new child before expand, read a table that is absent then: the
  absent-relation error now suggests `before`.
- **Collation after contract** (Postgres), as for slice 1b's `COLLATE`: the cast says the
  collation of the column it stands in for, as introspected. Once a split's contract has dropped
  the parent's column, its collation is no longer known (`"default"`), so where it had another
  one, a re-plan of the old-form view drops and creates it once.
- **`before` at `.migrate` without sync** switches after migrate's catch-up copy (the existing
  edge after a `CopyAcross` or `Backfill` of a column the new SQL reads), so the view never reads
  the child's copy before it is complete.
- **On/off variants.** Two view blocks under one name gated only by on/off features (`enabled =
  feature.v2` / `enabled = !feature.v2`) are one view at a time, as tables are, and still load
  (both enabled at once is "defined twice"). Only groups where a block is lifecycle-bound
  (`until`, `from`, `before`) are the removed pattern.
- **`JOIN ... USING` and `NATURAL JOIN`** count as reading the joined columns (of each side) when
  deciding whether a view is recreated around a column change, and before a drop.
- **Read-only warnings** for the subquery name the other table's copy (`derived from
  user_profiles.bio (a subquery on the key); write user_profiles.bio directly meanwhile`) and
  MySQL's whole-view case.
- **`feature finish`** deletes a `before` block for the feature (its comments go with it; `sql`
  and the rest of the view stay as written) and never writes the view's SQL. An old-form
  cross-table view gets its derived subquery written, as any old-form view, and the command
  suggests rewriting it as a `LEFT JOIN`.
- **Recreating views around a column change** now asks whether the view reads that table's
  column (`may_read_column_of`), not any table's column of that name: a split's view joining the
  child (`p.bio`) is no longer dropped and created when the parent's `bio` goes.
- **ruin-sim** splits columns of tables views read. A view over the parent reads the moved column
  through the subquery from contract, as ruin derives it. "A finished feature plans no changes"
  holds for the files `finish` writes; the sim then renders those views itself (uncast, its own
  spacing), and a plan changing only them (and views over them) is applied, as a user tidying
  the finished files would. Any other change still fails the check. A column read that way isn't replaced or split again.
- From #76: the `*` gate's message for SQL ruin can't parse says so instead of "selects *";
  `finish` with mixed or unknown engines no longer ends by promising that every environment
  plans no changes.

## As built: casts on every engine (#76, #73)

The owner decided that derived columns are cast on MySQL and SQLite too, as on Postgres: a bare
stand-in changed how values look at the switch (MySQL `2.5000` from `cents / 100.0`, then
`2.50` from the `DECIMAL(10,2)` column; SQLite `250.0` from `price * 100`, then `250` from the
INTEGER column). The governing rule: **never narrow; where a cast can't be proven to give
exactly what the column stores, leave the stand-in bare.** So a stand-in is cast to the declared
type of the column it stands in for (the type the view's column has at the other stage) only
with a conversion proven to match the column's own, for every value the column takes and from
any source type, since ruin doesn't know the stand-in's type. `Dialect::view_cast` spells it;
plain copies stay uncast, as before.

- **MySQL** casts to `DECIMAL(p,s)`, `DOUBLE`, `FLOAT`, `DATE`, `DATETIME` (for `timestamp`
  without time zone) and `JSON`. For these, `CAST` was checked on 8.4 against assignment in
  strict mode from integers, decimals (`7 / 2`), doubles (halves, `1e20`, integers past 2^53),
  strings (`'1e3'`, `'2.5'`, `' 7 '`, dates, JSON text) and temporal values: wherever the column
  takes the value, the view shows what the column stores, and a strict write reading the view
  (`INSERT ... SELECT`) succeeds and stores the same (`mysql_view_casts_match_assignment`, a live
  test that renders each cast through the dialect). Everything else stays bare:
  - integers and `bool`: `CAST(... AS SIGNED)` truncates strings an integer column rounds (`'2.5'`
    is stored as 3 and cast as 2, `'1e3'` stored as 1000 and cast as 1; a strict write from the
    view then fails with 1292), and a decimal-then-integer cast rounds doubles the wrong way
    (`2.5e0` is stored as 2). So an integer stand-in that isn't whole reads unrounded until the
    switch;
  - strings (`varchar`, `char`, `text`, `uuid`, enums): `CAST(... AS CHAR)` writes decimals with
    fewer digits than a string column stores (`7 / 2`: `3.5000` against `3.500000000`), takes the
    connection's character set and collation (a `utf8mb4_bin` column's comparisons would turn
    case-insensitive), and with a length truncates;
  - `time` (edge strings: `'-0'` casts to `-00:00:00`, is stored as `00:00:00`), `timestamp with
    time zone` (`TIMESTAMP` converts through the session time zone), binary strings and
    `native(...)` types.

  A cast fails where the value isn't one the column takes, as assignment does. Mostly that
  can't happen, since the stand-in reads values the other column holds. `JSON` is the exception
  to keep in mind: in the contract direction (an old-form view reading `CAST((<reverse>) AS
  JSON)`), one row whose new column holds text that isn't JSON, written by the new app, makes
  every read of the view that reaches that row fail (MySQL 3141; Postgres casts to `json` too and
  fails the same way). The old app reading that view would have failed to store such a value in
  its JSON column anyway; validate the value in the new app, or write the view in final shape.

  Integers being bare is a visible trade-off: a decimal stand-in for an `int` column shows its
  scale until the switch (`units * 100` reads `250.00`, then `250` from the column); a stand-in
  the column would round reads unrounded until then. `derived_views_keep_their_values` pins this,
  so changing it is deliberate.
- **SQLite** has no cast that matches storage: a column's type is an affinity, and `CAST` to
  INTEGER truncates `2.5` (which an INTEGER column keeps as a real) and turns `'abc'` into 0. So
  the stand-in reads through a `CASE` that converts what the column's affinity converts and
  nothing else:
  - INTEGER and NUMERIC affinity (`int`, `bigint`, `decimal`, `bool`, `date`, `timestamp`, `json`):
    integers, numeric text and whole reals become integers, other numeric values reals, anything
    else stays as it is. `CASE WHEN v = CAST(v AS INTEGER) THEN CAST(v AS INTEGER) WHEN v =
    CAST(v AS REAL) THEN <the real, as an integer where it is whole> ELSE v END`: a comparison
    with a cast applies the same numeric conversion to text that storing does, so `'250'` and
    `' 250 '` match and `'12abc'` doesn't.
  - REAL affinity (`double`, `float`): numbers and numeric text become reals.
  - TEXT affinity (`text`, `varchar`, `char`): numbers become text; blobs stay blobs.
  - BLOB affinity (`bytes`, no type): nothing converts, so bare.

  `view_casts_follow_affinity` checks every value class against what the column stores. The
  stand-in appears several times in the `CASE`, so it is evaluated more than once per row (a
  cross-table lookup too). The derived SQL is long; `feature finish` writes it as it is, so the
  finished files plan no changes.

  **The values are the same, not every comparison.** A `CASE` has no affinity, while the column
  has. So a comparison with a literal of another class can differ at the switch: `WHERE pct =
  '25'` matches the INTEGER column (the literal takes its affinity) but not the derived `CASE`
  (an integer never equals text). This was already so with the bare stand-in, so it isn't a
  regression. What readers *get* is the same before and after; a filter on the view should
  compare with a literal of the column's own class.
- **Postgres** is unchanged (`CAST(... AS <type>)`, with `COLLATE` for strings). It has to cast,
  to replace views in place (`Dialect::view_cast_required`).
- **Projects on more than one engine.** `feature finish` writes one SQL for every environment,
  and only uncast SQL is accepted everywhere. So where the environments don't all say one engine
  (different engines, or a URL that is all `${VAR}`, without `dialect`, whose variable isn't
  set), planning reads derived stand-ins bare on MySQL and SQLite
  (`PlanOptions::uncast_derived_views`, set by the CLI from `ruin.toml`), as before #76: finishing
  then changes nothing those environments' readers see. A URL that is all `${VAR}` takes the
  engine of the variable's value where it is set; where it isn't, the plan prints a note that
  derived views are uncast because the environments don't all name one engine, and to set
  `dialect`.
  Postgres still casts; there `finish`'s uncast SQL drops and creates the view once and values
  lose the cast's form (a `numeric(10,2)` column read as `2.5000`), which `finish` warns about,
  naming the change and this section.
- **Upgrading.** A view a ruin before #76 derived on MySQL or SQLite (in a single-engine project)
  has the bare stand-in, so where a cast now applies, the first plan after upgrading changes it
  once: MySQL replaces it in place, SQLite drops and creates it in the plan's transaction. After
  that it plans no changes (`derived_views_recast_once`, on MySQL and SQLite). The values the
  switch then shows are the same before and after (`derived_views_keep_their_values`, on every
  engine: a decimal, an integer from a real, text from a number, a date; on MySQL, where integers
  and text read bare, with values whose bare form is the column's).
- **View attributes (#73).** On MySQL, `CREATE OR REPLACE VIEW` resets a view's `ALGORITHM` to
  `UNDEFINED`, its `SQL SECURITY` to `DEFINER` and its definer to ruin's user. Introspection now
  reads `SECURITY_TYPE` and `DEFINER` from `information_schema.VIEWS` and the algorithm from
  `SHOW CREATE VIEW`, and keeps those that aren't what a plain `CREATE VIEW` by ruin's user gives
  (`View::attributes`: an algorithm other than `UNDEFINED`, `INVOKER`, a definer other than
  `CURRENT_USER()`; the algorithm is left out if `SHOW VIEW` isn't granted). Planning carries
  them from the database's view to the desired one, so every `CREATE OR REPLACE VIEW` and `CREATE
  VIEW` of a view the database has restates them; a view with the defaults gets the plain
  statement, as before. The schema files don't model them, so a dump plans clean.
  - `ALGORITHM` and `SQL SECURITY` are always restated.
  - `DEFINER` is restated only where ruin can: its user holds `SET_ANY_DEFINER` (8.2+),
    `SET_USER_ID` (before 8.2) or `SUPER` globally (read from `SHOW GRANTS`; privileges that come
    only through a role aren't seen), the account still exists (`mysql.user`), and, where the
    definer holds `SYSTEM_USER` (`mysql.global_grants`; assumed where that can't be read), ruin's
    user holds it too. Otherwise
    restating it would fail the apply with 1227, or, for a dropped account, keep the view
    unreadable (1449). So the statement leaves it out, ruin's user becomes the definer (which
    also makes an orphaned view readable again), and the plan says so on the view: a
    `revokes access` hazard for a `SQL SECURITY DEFINER` view, whose readers then get ruin's
    user's privileges on what it reads, and a note for an `INVOKER` view, whose readers' privileges
    don't change (`view_changes_without_definer_privileges_warn`,
    `view_changes_drop_an_orphaned_definer`, `view_changes_leave_out_a_system_user_definer`,
    `view_changes_keep_algorithm_security_and_definer`).
    Refusing such a change instead (or gating it like a destructive one) was considered: it would
    also stop the view switches of lifecycle features, and before #73 the same replace silently
    made ruin's user the definer, so a hazard that names it is the smaller change. Recreate the
    view as its definer after the apply to restore it.

  Compatibility views keep their fixed `ALGORITHM = MERGE SQL SECURITY DEFINER`.

## Decisions

Decided by the owner in review:

1. **`SELECT *`** over a table a feature changes is an error. A fix-it prints the explicit
   column list ([`SELECT *`](#select-)).
2. **Cross-table views are derived automatically.** Given explicit lists, a one-to-one move
   becomes a correlated scalar subquery on the key, e.g. `(SELECT p.bio FROM user_profiles p
   WHERE p.user_id = users.id) AS bio`. The schema guarantees at most one row, so the row count
   is unchanged. `before { sql }` is only an override, for views ruin can't derive or where a
   hand-written join is wanted. The `LEFT JOIN` derivation is not built ([Cross-table](#cross-table)).
3. **Read-only derived columns produce a plan warning** saying which columns, on which engine.
   Plain renames (`old AS new`) stay writable everywhere. Only casts (`using`) and subqueries
   (cross-table) are affected: just that column on Postgres; on MySQL a subquery makes the whole
   view read-only. The warning names the workarounds: write through the base table for that
   column during the window, or advance the feature to shorten the window. No `INSTEAD OF`
   triggers to make derived views writable ([Derived columns are
   read-only](#derived-columns-are-read-only)).
4. **A second feature touching a view that already has `before` is refused**, with a suggestion
   to create a new view.
5. **The two same-named view blocks are removed outright**, with no deprecation period. They
   become an error pointing at `before`.
6. **`before` accepts a stage** (`before { feature = f.migrate, sql = ... }`), defaulting to
   contract.
7. **Wording:** "derived" means anything ruin generates (derived views, #41's compatibility
   view); `before` means only a block the user writes.
8. **Derived columns are cast on every engine** (#76), so readers see the same representation
   before and after a switch. Casts never narrow; plain copies stay uncast; where a cast can't
   be proven exact, the stand-in stays bare ([As built: casts on every
   engine](#as-built-casts-on-every-engine-76-73)). This closes the question slice 1b left open.
9. **A single-row lookup may be an aggregate with no `GROUP BY`** (`(SELECT max(s.id) FROM s
   WHERE ...)`): it returns one row whatever matches, so it passes the single-row rule. This was
   already allowed (`row_scope::aggregates_only`).
