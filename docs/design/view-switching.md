# View switching

Issue #36. This redesigns how views get through a lifecycle feature. It is a proposal for
review: nothing here is built yet. Where it describes current behaviour, it says so. The SQL
it relies on was checked on Postgres 17, MySQL 8.4 and SQLite 3.53 (see
[Verification](#verification)).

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
| Split: `users.bio` → `user_profiles.bio`, referenced from `users` | (see [Cross-table](#cross-table)) | `(SELECT _m.bio FROM user_profiles _m WHERE _m.user_id = t.id) AS bio` |
| Merge: `user_profiles.bio` → `users.bio`, referenced from `user_profiles` (which stays) | `(SELECT _m.bio FROM users _m WHERE _m.id = t.user_id) AS bio` | (see [Cross-table](#cross-table)) |

- "`U` over `t`" is the `using` expression with its column references qualified by the view's
  alias for that table. The pieces already exist: `qualify_columns` and `unqualify_table` in
  `views.rs`. A table read twice (a self-join) is handled per reference, since each reference
  resolves through its own qualifier.
- The `AS name` alias is added only where the reference is a bare select item, as
  `swap_columns` does today. In `WHERE`, `ORDER BY`, `JOIN ... ON` and nested expressions, the
  expression goes in as it is (in parentheses).
- **Every derived expression is cast to the declared type of the column it stands in for.**
  Postgres refuses `CREATE OR REPLACE VIEW` when a column's type changes. Typmods count:
  `numeric(10,2)` → `numeric` and `varchar(100)` → `varchar` (from `COALESCE`) both fail. The
  cast keeps types identical across stages, so the switch can always replace the view in place.
  A plain column copy gets no cast when the two declared types are equal. A scalar subquery keeps
  the column's typmod (verified), so it needs no cast either.
- Derivations always need `using`, never `reverse`. So the case that is an error today (a
  `using` transform with no `reverse`) works once the view is written in final shape. That is the
  main practical argument for the rule.

### Cross-table

**The correlated subquery.** In the table above, `_m` is a fresh alias, and the key pairs come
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

Before expand, `user_profiles` may not exist at all (a table-level `from`), so there is nothing
to substitute into. ruin can derive this one narrow form: **a `LEFT JOIN` of the move's other
table, on exactly the move's key, read only for moved columns**. For earlier stages it drops the
join and reads `u.bio`. Under the one-to-one key a `LEFT JOIN` keeps every outer row and adds
none, so dropping it is exact. An inner join is not equivalent (users without a profile row
would vanish), and neither is a join on anything else. Anything outside the narrow form needs
[`before`](#the-before-override).

**Other cases that can't be derived:**

- An old-form view that reads a table which goes at contract (a merge with `until` on the child)
  has nowhere to read from. It needs `before`, or the final shape.
- A final-shape split view written with the subquery itself (`SELECT u.id, (SELECT p.bio ...)`).
  Recognising it would mean matching subqueries, which is fragile. It needs `before`.

**Plans show the derived SQL.** Every view whose SQL differs from its file text at the planned
stage gets a line in the plan explanation, giving the derived SQL and the reason, for example
`users.email_address is absent at off; reads users.email`. `ruin validate` derives each view at
each stage of each feature and runs `unknown_columns` on the result, so derivation failures show
up there and not at apply.

## The `before` override

This replaces the two-blocks-one-name pattern, for views whose shape can't be derived or whose
output really changes:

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
- At most one `before` per view. A view touched by two features that are in flight at once is an
  open question (below).
- `feature finish` deletes the `before` block and never touches `sql`. The view's binding to the
  feature comes from the `before` block, not from a rewrite.
- `from`/`until` on views stay, for views that appear or disappear as a whole. Two blocks with
  the same name under one feature keep loading for one release, with a warning that shows the
  equivalent `before` block. After that, they're an error.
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

## `SELECT *`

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

**Proposal: expand.** While a lifecycle feature touches a table that a view reads with `*` or
`t.*`, ruin expands the wildcard to that table's **final-shape columns**: the columns present
after contract, in declaration order. It then derives the earlier stages like any explicit list.
This is the one rule applied to `*`: the files describe the final shape, so `*` means the final
columns. The output is stable at every stage and on every engine, SQLite included.

- At contract, and once the feature is finished, ruin emits the user's `*` text unchanged. It
  equals the final list, so there is no plan change after `finish` and no rewrite by `finish`.
- An error with an opt-out was rejected. It would force the user to type the same list by hand,
  and the opt-out would bring back the stage-dependent output the error exists to prevent.
- Plans show the expanded SQL, as for any derived view.

## `CREATE OR REPLACE VIEW`

Switching only ever replaces a column reference with an expression of the same name and type, so
the view's output columns don't change. Each engine handles that as follows:

| Engine | Proposal | Why |
|---|---|---|
| Postgres | `CREATE OR REPLACE VIEW` for switches (derived ↔ final, expansions). Drop and create, as today, for anything else, including `before` switches with different output columns. | Postgres allows `OR REPLACE` only if column names and types are unchanged (new columns may be added at the end). The casts above guarantee that. It keeps grants and dependent views. A drop would take dependents with it, and ruin recreates them now. It takes `AccessExclusiveLock` on the view, the same as drop and create (verified). |
| MySQL | `CREATE OR REPLACE VIEW` for **every** view change. | MySQL allows renamed, retyped and added columns. It is atomic DDL. Drop and create is two auto-committed statements, so readers saw the view missing (1039 errors in the test below). Grants are kept either way (MySQL keys privileges by name). |
| SQLite | Drop and create, as today. | There is no `OR REPLACE` ("near "OR": syntax error"). The plan runs in one transaction, so readers never see the gap. |

On Postgres this needs a dialect method, `replace_view`, and a `LogicalOp::ReplaceView`. The
planner emits `ReplaceView` only when it can tell the output columns are unchanged, which a
switch guarantees by construction. For any other change on Postgres it keeps drop and create.
Grants handling (`roles.rs`, `dropped`) must not count a `ReplaceView` as a drop, since the
grants stay.

## `feature finish`

| The view | What `finish` does |
|---|---|
| Final shape (derived at earlier stages) | Nothing. |
| Has `before { feature = <this> }` | Deletes the `before` block. Leaves `sql` alone. |
| `SELECT *`, expanded during the feature | Nothing. |
| Old form, plain copy or `reverse` | Writes the contract SQL into the file, as today, and reports it. |
| Old form, cross-table | Writes the subquery form, and suggests rewriting it as a `LEFT JOIN`. |
| Two same-named blocks (deprecated) | Deletes the `until` block and the other block's `from`, as today. |

For old-form views, the rewrite should splice the new text into the original at the spans of the
replaced identifiers, rather than re-rendering the whole statement. sqlparser 0.63 (the version
in `Cargo.lock`) carries source spans on identifiers, so formatting and comments outside the
changed references would survive. This hasn't been prototyped. If spans prove unreliable,
fall back to re-rendering as today. Plans and `validate` also show a note for old-form views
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
- It reuses this design: the compatibility view is a derived view, with `CREATE OR REPLACE` and
  `before` semantics.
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
| Updating a scalar-subquery column through the view | `cannot update column "bio" of view` (the other columns stay updatable) | (not tested) | (views are read-only) |

A performance note follows from this. The subquery form is fine for lookups by key, but slow
for filtering on the moved column, on Postgres and MySQL. It is meant for derived stages, which
are transitional. That is another reason `finish` should suggest the `LEFT JOIN` for old-form
cross-table views instead of leaving the subquery in place for good.

## Implementation sketch

This is for sizing; it isn't part of this PR.

1. `views.rs`: change `ColumnSwap.new: Option<String>` to a stand-in that is a column, an
   expression with a type, or a keyed subquery. The swapper parses the stand-in, qualifies it
   with the reference's alias, wraps it in `CAST(...)` and `Expr::Nested`, and keeps the output
   alias as now. Add `LEFT JOIN` removal for the narrow cross-table form, and `*` expansion
   against a column list.
2. `ruin-hcl` `switch_views`: build stand-ins from column copies, `using`/`reverse` and moves,
   for each stage, in the final-shape direction first. Parse `before`. Warn about same-named
   blocks.
3. Core: `LogicalOp::ReplaceView` and `Dialect::replace_view` (Postgres and MySQL), with
   ordering after the feature's backfill or copy. The diff uses `ReplaceView` for a switch, and
   for every change on MySQL. Grants treat it as a non-drop.
4. `edit.rs`: delete `before` blocks, and rewrite old-form views by splicing at spans.
5. Tests: unit tests for each stand-in kind. Live tests per engine for the in-place switch.
   On MySQL, a reader-during-switch test like the one above.

## Open questions

- Two features in flight that both touch one view. Derivations compose (substitute for each
  absent column). A `before` block names one feature, though. Should a second feature touching a
  view that has `before` be refused?
- Should `before` accept a stage other than contract in practice? Allowing it costs nothing,
  but it's hard to think of a case that needs it.
- Is the narrow `LEFT JOIN` derivation worth building, or should every final-shape cross-table
  view use `before`? It covers the pattern the split design tells the new app to use.
- How long should the two same-named blocks stay deprecated before they become an error:
  one release, or until the next breaking release?
