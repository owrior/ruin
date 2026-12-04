# View switching

Issue #36. This redesigns how views get through a lifecycle feature. It is a proposal for
review: nothing here is built yet. Where it describes current behaviour, it says so. The SQL
it relies on was checked on Postgres 17, MySQL 8.4 and SQLite 3.53 (see
[Verification](#verification)).

Revised after the first review, then updated with the owner's decisions (see
[Decisions](#decisions)). The changes: the `SELECT *` claim is corrected and the
options are put to the owner, the merge and split derivations are fixed, there are new rules
for ordering against drops (contract and rollback), read-only derived columns, collations,
`validate` with several features in flight, and views over views, and the work is sliced.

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
- **`SELECT *` over a table that a feature changes only gets a warning**, although the view's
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
| Split: `users.bio` → `user_profiles.bio` | A view over `user_profiles` (`t`), when the child already exists before expand (#24, PR #46): `(SELECT _m.bio FROM users _m WHERE _m.id = t.user_id) AS bio`. A view joining the child: see [Cross-table](#cross-table). | A view over `users` (`t`): `(SELECT _m.bio FROM user_profiles _m WHERE _m.user_id = t.id) AS bio` |
| Merge: `user_profiles.bio` → `users.bio` | A view over `users` (`t`): `(SELECT _m.bio FROM user_profiles _m WHERE _m.user_id = t.id) AS bio` | A view over `user_profiles` (`t`), if the child stays: `(SELECT _m.bio FROM users _m WHERE _m.id = t.user_id) AS bio`. If the child goes at contract, it can't be derived. |

- "`U` over `t`" is the `using` expression with each column reference *of the row* qualified by
  the view's alias for that table. Today's `qualify_columns` can't do this: it rewrites every
  identifier, including the columns of a lookup subquery inside `using` (`(SELECT s.code FROM
  statuses s WHERE s.id = status_id)`). It needs the scope-aware resolver (`row_columns`)
  proposed in [multi-column replaces](multi-column-replaces.md) (#38). **That resolver ships
  first.** It also fixes the same bug in today's trigger bodies. A table read twice (a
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
there is nothing to substitute into. **ruin doesn't derive joins** (decided): a view that joins
the move's other table uses [`before`](#the-before-override). The way to get derivation is to
read the moved column through the base table with an explicit column list (`SELECT id, bio
FROM users`), which ruin derives with the correlated subquery above. A narrow
`LEFT JOIN`-removal derivation was considered and isn't built.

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

## The `before` override

This replaces the two-blocks-one-name pattern. It is only an override: for views ruin can't
derive, or where a hand-written join is wanted. "Derived" in this doc means anything ruin
generates (derived views, and #41's compatibility view). `before` means only the block a user
writes.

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
  The default stage, contract, matches `until`. A stage reference has the same form as
  everywhere else (`feature` or `feature.stage`).
- Both texts are checked against the schema at the stages where they are used. Neither is
  derived further. With `before`, the author has taken over the view for this feature.
- At most one `before` per view. **A second feature touching a view that has `before` is
  refused** while the first is in flight. The message suggests creating a new view instead.
- `feature finish` deletes the `before` block and never touches `sql`. The view's binding to the
  feature comes from the `before` block, not from a rewrite.
- `from`/`until` on views stay, for views that appear or disappear as a whole. **The
  same-named two-blocks pattern is removed outright** (there are no users yet): two blocks
  with one name is an error that shows the equivalent `before` block.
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
  doesn't hold what the new app wrote, so the view reads stale values after rollback. The plan
  says so, as it already does for the data itself.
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
**Decided: warn, don't refuse.** Plans and `validate` warn whenever a derivation makes an
updatable view, or one of its columns, read-only, and say which columns on which engine:

- A plain rename (`email AS email_address`) stays writable on every engine. No warning.
- A `CAST` (from `using`) or a subquery (cross-table) is affected. On Postgres, only that
  column becomes read-only. On MySQL, a subquery makes the whole view read-only.
- The warning names the workarounds: write that column through the base table during the
  window, or advance the feature to shorten the window.
- ruin won't generate `INSTEAD OF` triggers to make derived views writable.

## `SELECT *`

**Decided: `SELECT *` (or `t.*`) over a table that a lifecycle feature changes is an error.**
The fix-it prints the explicit column list. ruin doesn't expand `*`. Why the original
expansion proposal was dropped:

The engines don't agree on what `*` in a view means (verified):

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

The options that were considered:

1. **Expand in physical order.** Compute each engine's physical order per stage: the introspected
   live order, minus dropped columns, plus appended ones, accounting for SQLite rebuilds. Exact,
   but engine-specific, and it couples view derivation to how each table is altered.
2. **Expand in declared order, and drop and recreate at contract**, with a plan note that the
   view's column order changes. Simple, but the view's readers see a reorder at contract, and
   Postgres loses dependent views and grants (ruin restores them).
3. **Keep the warning, or make it an error, and leave `*` expansion out of the first slice.**

Option 3 was chosen, as an error. `finish` never rewrites a `*` view.

## `CREATE OR REPLACE VIEW`

Switching only ever replaces a column reference with an expression of the same name, type and
collation, so the view's output columns don't change. One rule, shared with
[table-level `replaces`](table-replaces.md) (#41):

- **Existing columns unchanged (names, types and collations, in order), with any new columns
  appended at the end:** `ReplaceView`, which is `CREATE OR REPLACE VIEW`.
- **Anything else:** drop and create, restoring dependent views and grants, as today.
- MySQL accepts any change through `OR REPLACE`, so there every view change is a `ReplaceView`.
  `validate` covers the dependent views (see [`validate`](#validate)).

Each engine handles that as follows:

| Engine | Proposal | Why |
|---|---|---|
| Postgres | `CREATE OR REPLACE VIEW` for switches (derived ↔ final, expansions). Drop and create, as today, for anything else, including `before` switches with different output columns. | Postgres allows `OR REPLACE` only if column names and types are unchanged (new columns may be added at the end). The casts above guarantee that. It keeps grants and dependent views. A drop would take dependents with it, and ruin recreates them now. It takes `AccessExclusiveLock` on the view, the same as drop and create (verified). |
| MySQL | `CREATE OR REPLACE VIEW` for **every** view change. | MySQL allows renamed, retyped and added columns. It is atomic DDL. Drop and create is two auto-committed statements, so readers saw the view missing (1039 errors in the test below). Grants are kept either way (MySQL keys privileges by name). |
| SQLite | Drop and create, as today. | There is no `OR REPLACE` ("near "OR": syntax error"). The plan runs in one transaction, so readers never see the gap. |

This needs a dialect method, `replace_view` (Postgres and MySQL), and a `LogicalOp::ReplaceView`.
On Postgres the planner emits `ReplaceView` only when the rule above holds:

- A switch guarantees it by construction.
- #41's compatibility view only gains columns, which also satisfies it.
- Anything else on Postgres keeps drop and create.

Grants handling (`roles.rs`, `dropped`) treats `ReplaceView` as a non-drop, since grants stay.

## `feature finish`

| The view | What `finish` does |
|---|---|
| Final shape (derived at earlier stages) | Nothing. |
| Has `before { feature = <this> }` | Deletes the `before` block. Leaves `sql` alone. |
| `SELECT *` | Can't occur: it is an error while a feature changes the table. |
| Old form, plain copy or `reverse` | Writes the contract SQL into the file, as today, and reports it. |
| Old form, cross-table | Writes the subquery form, and suggests rewriting it as a `LEFT JOIN`. |

For old-form views, `finish` re-renders the statement as today. A later step could splice the new
text into the original at the spans of the replaced identifiers instead (deferred; see
[Build order](#build-order)). sqlparser 0.63 (the version in `Cargo.lock`) carries source spans on
identifiers, so formatting and comments outside the changed references would survive. This
hasn't been prototyped. Plans and `validate` also show a note for old-form views
(`view user_emails is written against users.email; finish will rewrite it. Write it against
email_address to keep it as written`).

## E5: versioned view schemas

E5 is currently "optional, Postgres only": a view schema per app version, chosen with
`search_path`. With this redesign, views that ruin manages already present one stable interface
across stages. What E5 adds is a per-version view of **tables**, so that an app version reading
tables directly sees only its own columns.

**Recommendation:** move its first step, **table-level `replaces` in rename mode**, up to the
next lifecycle item after this one. Leave full versioned schemas optional.

- A table rename is the one common change with no expand/contract story today. Done as "rename
  the table at expand, and keep a view under the old name until contract", it works on every
  engine. A single-table view of all columns can be written through on Postgres and MySQL
  (`INSERT`, `UPDATE` and `DELETE` through it were verified). SQLite views can never be written
  ("cannot modify clients because it is a view"), so there it needs `INSTEAD OF` triggers, which
  ruin doesn't generate yet (its sync triggers are `AFTER` triggers).
- It reuses this design's `ReplaceView` rule (append-only → `CREATE OR REPLACE`). The
  compatibility view is generated, and never appears in the files, so `before` doesn't apply to
  it. [Table-level `replaces`](table-replaces.md) (#41) has the details.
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

## Build order

This is for sizing; it isn't part of this PR. The order is decided across #38, #39 and #41:

1. **#38's column resolver** (`row_columns`, scope-aware `qualify_columns` /
   `unqualify_table`).
2. **#39 slice 1:**
   - Switch after the backfill. This is a bug fix and stands alone. It needs `ReplaceView` and
     `Dialect::replace_view` (Postgres and MySQL). The op is ordered after the feature's
     `Backfill` / `CopyAcross`, and before drops on contract and rollback. Grants treat it as
     a non-drop.
   - `ReplaceView` with the shared rule: existing columns unchanged plus appended → `OR
     REPLACE`. On MySQL, every view change. Otherwise drop and create.
   - `using` derivation with `CAST`/`COLLATE`, in `views.rs`. `ColumnSwap.new:
     Option<String>` becomes a stand-in that is a column or a typed expression.
   - `validate`: the multi-feature rule, views over views, and the read-only warnings.
   - The `SELECT *` error, with the fix-it.
3. **#41 rename mode.**
4. **#38 groups.**
5. **#39 phase 2:** `before` (with a stage), the cross-table correlated subquery in both
   directions, and removing the same-named two-blocks pattern.
6. **#41 copy mode.**

**Not built:** the `LEFT JOIN` derivation, `*` expansion, and `INSTEAD OF` triggers for
derived views. Span-splicing in `finish` is deferred; re-rendering stays as today.

Tests for each step: unit tests for each stand-in kind, and live tests per engine for the
in-place switch and for the ordering against drops (contract and rollback). On MySQL, add a
reader-during-switch test like the one in [Verification](#verification).

## Decisions

The owner settled the open questions:

| Question | Decision |
|---|---|
| `SELECT *` over a table a feature changes | An error. The fix-it prints the explicit column list. |
| Cross-table views | Derived automatically for explicit column lists (the correlated subquery). `before` is only an override. The `LEFT JOIN` derivation isn't built. |
| A derivation makes a view or column read-only | Warn in the plan, naming the columns and engines and the workarounds. No `INSTEAD OF` triggers. |
| A second feature touching a view with `before` | Refused. The message suggests a new view. |
| The same-named two-blocks pattern | Removed outright, with no deprecation. It becomes an error pointing at `before`. |
| A stage on `before` | Accepted (`before { feature = f.migrate, sql = ... }`), defaulting to contract. |
| Wording (shared with #41) | "Derived" means anything ruin generates. `before` means only the block a user writes. |
