# ruin-sim findings

Every ruin bug `ruin-sim` has found, how it found it, and how it would have surfaced otherwise. Add a
row when the simulator finds something new; keep the seed so it can be replayed at that commit.

**Difficulty** (to find without the simulator):
- *low*: an obvious change trips it, and an existing test or the first user would have found it.
- *medium*: a common real change trips it, but our tests didn't; a user would have found it
  first, in a failed apply.
- *high*: needs a combination of features or engine rules nobody writes a test for; it
  surfaces in production, rarely, and is hard to reproduce.

**Impact** is what happens to the user's database when it fires.

| # | Finding | Engine | Difficulty | Impact | Status |
|---|---------|--------|------------|--------|--------|
| 1 | [Pre-checks skip constraints on columns the plan adds](#1-pre-checks-skip-constraints-on-columns-the-plan-adds) | all | medium | failed apply; partial on MySQL | open (documented) |
| 2 | [Check on a column a foreign key's action writes (ERROR 3823)](#2-check-on-a-column-a-foreign-keys-action-writes-mysql-error-3823) | MySQL | high | partial apply | fixed 4f5dd16 |
| 3 | [Dropping the index a foreign key uses (ERROR 1553)](#3-dropping-the-index-a-foreign-key-uses-mysql-error-1553) | MySQL | medium | partial apply | fixed 4f5dd16 |
| 4 | [Keys over InnoDB's 3072 bytes (ERROR 1071)](#4-keys-over-innodbs-3072-bytes-mysql-error-1071) | MySQL | high | partial apply; index lost | fixed 4f5dd16 |
| 5 | [MySQL scripts ignored errors after their first statement](#5-mysql-scripts-ignored-errors-after-their-first-statement) | MySQL | high | silent: steps half-run, reported as done | fixed |
| 6 | [Planner refused a valid change: "dependency cycle"](#6-planner-refused-a-valid-change-dependency-cycle) | Postgres | medium | plan refused | fixed |
| 7 | [SQLite kept text that doesn't convert in an INTEGER column](#7-sqlite-kept-text-that-doesnt-convert-in-an-integer-column) | SQLite | medium | silent: wrong-typed values kept | fixed |
| 8 | [Shortening a column: "truncated" on MySQL, which refuses](#8-shortening-a-column-truncated-on-mysql-which-refuses) | MySQL | low | partial apply; wrong warning | fixed |
| 9 | [Column leaving the primary key changed too early](#9-column-leaving-the-primary-key-changed-too-early) | Postgres, MySQL | medium | failed apply | fixed |
| 10 | [Key changed while a dropped table's foreign key still used it](#10-key-changed-while-a-dropped-tables-foreign-key-still-used-it) | MySQL, Postgres | medium | partial apply | fixed |
| 11 | [Enum rename stopped part-way can't be planned again](#11-enum-rename-stopped-part-way-cant-be-planned-again) | MySQL | medium | plan refused after a failed apply; manual repair | fixed (#18) |
| 12 | [`replaces` on a column with a default loses the copy](#12-replaces-on-a-column-with-a-default-loses-the-copy) | all | medium | silent data loss at contract; or failed expand | fixed (#27) |
| 13 | [`feature finish` kept indexes on the removed column](#13-feature-finish-kept-indexes-on-the-removed-column) | all | medium | finished files don't load | fixed |
| 14 | [Splitting a NOT NULL column off a table: "dependency cycle"](#14-splitting-a-not-null-column-off-a-table-dependency-cycle) | all | medium | plan refused | fixed |
| 15 | [A MySQL sync trigger stopped half made read as complete](#15-a-mysql-sync-trigger-stopped-half-made-read-as-complete) | MySQL | high | silent: updates no longer synced | fixed |
| 16 | [Insert triggers turned a deliberate NULL into the default](#16-insert-triggers-turned-a-deliberate-null-into-the-default) | all | high | failed application writes during a migration | fixed (#27, before release) |
| 17 | [Renaming a column in an expression index next to a rebuilt foreign key: "dependency cycle"](#17-renaming-a-column-in-an-expression-index-next-to-a-rebuilt-foreign-key-dependency-cycle) | MySQL | high | plan refused | open |
| 18 | [Widening a column left its MySQL functional index at the old length (ERROR 3907)](#18-widening-a-column-left-its-mysql-functional-index-at-the-old-length-error-3907) | MySQL | medium | writes refused after the apply | open |
| 19 | [View created on a chain of views still broken further down (ERROR 1356)](#19-view-created-on-a-chain-of-views-still-broken-further-down-mysql-error-1356) | MySQL | high | partial apply | fixed (#80) |

### 1. Pre-checks skip constraints on columns the plan adds

- **Found**: SQLite, seeds 4298839674724264695 (round 99), 15885965877271734016 (round 95) and
  11793006401354087782 (round 300), at 68d6e7b, in the first few hundred seeds.
- **Shape**: add a column with a constant default to a table that has rows, plus a unique
  index on it (every row gets the same value) or a foreign key from it (the default is no
  parent's id).
- **What happened**: the pre-checks said "checked when applied", the plan said "may fail", and
  the apply failed. On SQLite and Postgres it rolled back cleanly. On MySQL the column stays
  added, because MySQL commits each DDL statement.
- **Without the simulator**: a user adding `status text default 'new'` with a unique index
  would see it fail at apply. It's caught before production, but it fails later than it should,
  because the rows the column will hold are known at plan time.
- **Status**: open, listed under known limitations in the ROADMAP. The simulator asserts the
  clean failure on atomic plans and skips the non-atomic case.

### 2. Check on a column a foreign key's action writes (MySQL ERROR 3823)

- **Found**: MySQL 8.4, smoke seeds 9 (round 11) and 11 (round 52), at 3e99af8, in the first
  run against a MySQL server.
- **Shape**: a check reads a column whose foreign key is `ON DELETE SET NULL` / `SET DEFAULT`
  or `ON UPDATE CASCADE` / `SET NULL` / `SET DEFAULT`, e.g. `parent_id ... on_delete =
  set_null` with `check (parent_id <> id)`. `ON DELETE CASCADE` is allowed, because it deletes
  the row instead of writing the column. The first version of the fix refused it too; the live
  suite caught that.
- **What happened**: MySQL refuses the statement when it runs. In seed 11 two table-copying
  `ALTER`s had already committed, so the database was left half-migrated.
- **Without the simulator**: an obscure MySQL rule (Postgres and SQLite allow this). Nobody
  writes the test, and it surfaces as a failed production apply on the one schema that combines
  the two.

### 3. Dropping the index a foreign key uses (MySQL ERROR 1553)

- **Found**: MySQL 8.4, seed 175099108754822736 (round 70), at 3e99af8, after about 60 seeds.
- **Shape**: a plan drops or replaces the only index covering a foreign key's columns, for
  example changing the index on `orders.customer_id` to `(customer_id, created_at)` or
  dropping a column that was in it. ruin drops the old index before creating the new one.
- **What happened**: MySQL refuses to drop an index a foreign key needs, so the apply stopped
  after the earlier steps had committed. Now the foreign key is dropped first and re-added after
  the new index.
- **Without the simulator**: a routine index change on a foreign key column. The first MySQL
  user to reshape such an index would have hit it, but in their apply rather than in our tests.

### 4. Keys over InnoDB's 3072 bytes (MySQL ERROR 1071)

- **Found**: MySQL 8.4, seed 13849932480533336469 (round 27), at 3e99af8, after about 60
  seeds.
- **Shape**: an index on `(lower(c), c)` over a `varchar(360)` widened to `varchar(442)`, in a
  round that also renamed another column of the table. utf8mb4 counts 4 bytes a character, so
  the key grows past 3072 bytes.
- **What happened**: ruin drops expression indexes around a column rename (MySQL ERROR 3837)
  and re-creates them afterwards. The re-create failed, and because MySQL had committed the
  drop, the table was left **without the index**: a silent performance cliff and, for a unique
  index, a lost constraint. Now ruin computes a key's maximum size and refuses the schema at
  plan time.
- **Without the simulator**: experienced MySQL users know the limit, but here it took three
  of ruin's own steps together (drop around a rename, widen, re-create) to turn a refusal into
  a lost index. Very hard to find by hand.

### 5. MySQL scripts ignored errors after their first statement

- **Found**: MySQL 8.4, seed 7510632699621970737 (round 48), at 4f5dd16. The first run with
  application writes between a plan's statements found it.
- **Shape**: any SQL with more than one statement run through the MySQL driver. That includes
  ruin's own plan steps: dropping a foreign key also drops the index MySQL made for it, using
  `SET`, `PREPARE` and `EXECUTE` in the same step. The test fixtures' `seed.sql` files go
  through this path too.
- **What happened**: the `mysql` crate's `query_drop` reports only the first statement's
  error. Dropping the result discards the errors of the rest, so MySQL stopped at the failing
  statement and ruin carried on as if everything had run. In the simulator a batch of
  application writes lost its last rows without any error; replayed after the fix, the hidden
  error was a duplicate key.
- **Without the simulator**: practically invisible. Nothing fails, and the symptom (a step's
  tail not run, an index left behind, a test seeded with fewer rows than written) looks like
  something else. Every statement of a script is now drained and its error returned; a live
  test covers it, and the full MySQL suite still passes (no fixture had been silently
  half-seeded).

### 6. Planner refused a valid change: "dependency cycle"

- **Found**: Postgres 17, seed 17573836342009158318 (round 100), at 4f5dd16, after the
  simulator moved to up to 8 edits a round.
- **Shape**: in one plan on one table, rename a column a self-referencing foreign key uses,
  drop that foreign key, add a column with a new self-referencing foreign key, and drop a
  partial index (`where ...`). Fixture `self_foreign_key_swap`.
- **What happened**: three ordering rules made a loop: drop the foreign key before dropping
  an index on the table it references, drop the index before the rename, and rename before
  everything. The middle rule exists for expression indexes that read the renamed column, but
  it fired for any rename on the table, whenever the index had an expression or a `where`.
  Now it only fires when the index reads that column. The cycle error now names the loop's
  steps instead of just the table.
- **Without the simulator**: a user would have hit it on a busy refactor of one table and got
  a refusal naming only the table, with no workaround other than splitting the change into
  several applies.

### 7. SQLite kept text that doesn't convert in an INTEGER column

- **Found**: SQLite, seeds 15711366470631813760, 13854661891582916484 and 3715965864029950704,
  as soon as the simulator learned to convert columns between integer and text.
- **Shape**: change a `text` column holding `'v461'` to `bigint`. SQLite makes the change by
  rebuilding the table.
- **What happened**: two gaps together. Pre-checks tested conversions only for in-place
  type changes, not for those a rebuild makes, so the change wasn't checked at all. And had it
  been listed, SQLite's entry said "the apply stops at the first value that does not convert",
  which is false: SQLite never refuses a value, and the copy kept `'v461'` as text in the
  INTEGER column. The plan applied cleanly. The first sign was a later `CHECK (c < 419)`
  failing on rows that "were" integers.
  Now a rebuild's type changes are pre-checked like in-place ones, and SQLite tests what its
  copy would store (an integer, or text that reads as one: `' 12 '`, `'007'`, `'1e3'`). The
  message for conversions SQLite can't test says what it does instead.
- **Without the simulator**: hard. Nothing fails at the time; an app reading the column as an
  integer gets text back for some rows, possibly much later.

### 8. Shortening a column: "truncated" on MySQL, which refuses

- **Found**: MySQL 8.4, seeds 9910610769613333242, 9693939832375663729, 15904291158706488026
  and 1999209181211610931, once the simulator narrowed columns.
- **Shape**: `text` (or `varchar(50)`) to `varchar(3)` with a longer value in a row.
- **What happened**: the plan said "DATA LOSS: longer values are truncated", which is
  Postgres's behaviour (`USING col::varchar(3)` truncates). MySQL's strict mode, the default,
  refuses instead: `ERROR 1406 Data too long`. That happens at apply time, part-way through a
  plan MySQL can't roll back, and nothing pre-checked it. On MySQL the change is now "may
  fail", and the pre-checks count values longer than the new length (`CHAR_LENGTH`).
- **Without the simulator**: easy to hit (shrinking a column is common), and the warning
  pointed the wrong way: an operator who accepted "truncated" got a failed apply instead.

### 9. Column leaving the primary key changed too early

- **Found**: Postgres 17, seed 9822992402102255573 (round 122); then MySQL 8.4, seed
  8691838115557656240 (round 145), the same rule with a type change.
- **Shape**: primary key `(id, region)` to `(id)`, and `region` becomes nullable, in one plan.
  Fixture `primary_key_column_leaves`.
- **What happened**: the rule "columns reach their final shape before keys are set" ordered
  `DROP NOT NULL` before the key change, and Postgres refused: `column "region" is in a
  primary key`. On MySQL, converting such a column to `text` failed the same way
  (`ERROR 1170`: TEXT in a key needs a length). Now any change to a column leaving the key runs
  after the key changes.
- **Without the simulator**: a plausible refactor (dropping a column from a composite key),
  but rare enough that it could have gone unnoticed for a long time. The fix was to split the
  change into two applies.

### 10. Key changed while a dropped table's foreign key still used it

- **Found**: MySQL 8.4, seed 17406096397745928007 (round 299).
- **Shape**: drop a table with a foreign key to `regions(id)`, and change `regions`' primary
  key, in one plan. Fixture `key_change_drops_child`.
- **What happened**: dropped tables go last, so the key change ran first, while the doomed
  table's foreign key still needed the old key: `ERROR 1553 Cannot drop index 'PRIMARY':
  needed in a foreign key constraint`, with the earlier statements already committed. Postgres
  refuses the same change too. A dropped table now goes before a key change on a table it
  references.
- **Without the simulator**: plausible in a consolidation (retire a child table, rekey the
  parent), and the error points at the parent, not at the table being dropped.

### 11. Enum rename stopped part-way can't be planned again

- **Found**: MySQL 8.4, seeds 5964775373659837841 (round 68), 15968101748116775535 (round 44)
  and 2831818266970631799 (round 95), at fc7f750, in the first 130 seeds with enum edits and
  crash injection.
- **Shape**: a one-shot `renamed_values = { x177 = "x210" }` on MySQL, interrupted after the
  check is widened (`x210` admitted alongside `x177`) or after the rows are rewritten, before
  the check is narrowed. MySQL commits each DDL statement, so the widened check stays.
- **What happened**: planning again with the same schema files is refused: "renamed_values
  renames "x177" to "x210", but the database already has both values", the guard against
  using a rename to merge two values. The enum-value-renames design says the next apply
  finishes an interrupted rename; it can't, and the user has to narrow the check by hand or
  remove the hint and add a data step.
- **Fix**: the check alone can't tell an interrupted rename from a schema declaring both
  values, so `apply` now records the plan's one-shot renames in `_ruin_meta` before its first
  statement (on engines whose DDL commits as it goes) and clears them when the statements have
  run. Planning lets a rename through the merge guard when exactly that rename is recorded. A
  partial rewrite (some rows still on the old value) is covered too, which refusing only when
  rows hold both values would not have been: MySQL commits each rewrite batch.
- **Without the simulator**: needs a failed or interrupted apply in the middle of a rename (a
  lost connection, a deploy timeout); then the error blames the user's schema, not the
  interruption.

### 12. `replaces` on a column with a default loses the copy

- **Found**: SQLite, seeds 17962559220228619881 (round 21) and 14215764265475453171 (round
  12), at 86ba82b, in the first 200 seeds with lifecycle rounds; confirmed by hand.
- **Shape**: `column "b" { default = "d" ... replaces { column = column.a } }`, the new column
  declared like the old one (a rename), on a table with rows.
- **What happened**: expand adds `b` with its default, which fills every existing row, so the
  backfill (`WHERE b IS NULL`) copies nothing; contract then drops `a` and its values. With a
  unique constraint carried to `b`, expand fails instead (every row has the same value). The
  sync triggers copy only into a NULL side, so a default on either column defeats them too.
- **Without the simulator**: renaming a column that has a default is common, and nothing fails
  until someone reads the values after contract.
- **Fix** (#27, for new migrations): the new column is added without its default while the copy
  runs (until contract with sync, until migrate without), insert triggers apply explicit
  per-pair rules instead of filling a NULL side, `CopyAcross` copies column by column (and fills
  a split's existing child rows, #24), and synced copies have no catch-up at migrate. See
  [the design note](design/expand-migrate-contract.md#defaults-and-what-an-insert-trigger-does).
  Tests: `replaces_with_default_keeps_values`, `default_for_both_unset_on_insert`,
  `unsynced_copy_gets_its_default_at_migrate`, `table_split_into_existing_table` (since #54 `table_split_into_existing_table_is_refused`: such splits are refused) and others,
  every engine. The simulator now picks columns with a default (except unique ones, see #16)
  in the cases it models: both columns with the same default, two-way sync (forward on MySQL
  splits).
- **Not repaired**: a database already at expand or migrate under an older ruin keeps the rows
  the default filled; plans now warn about such columns, and the user has to compare and fix
  them before contract.

### 13. `feature finish` kept indexes on the removed column

- **Found**: SQLite, 27 of 300 seeds with lifecycle rounds, at 86ba82b (e.g. 6874602257336481499,
  round 67).
- **Shape**: `replaces` on a column with an index written with `key { column = ... }` or
  `key { expr = sql("lower(c)") }` blocks, a `where` or an `include`.
- **What happened**: `ruin feature finish` removes the replaced column and the constraints on
  it, but found a constraint's columns only in `columns = [...]` and a check's `expr`. Those
  indexes stayed, naming a column that is gone, and the finished files fail to load ("unknown
  column").
- **Fix**: `finish` reads every column a constraint block names: `columns`, `include`, `where`,
  `expr`, and each `key` block's `column` and `expr`.
- **Without the simulator**: needs a `replaces` on a column with an expression, descending or
  partial index; the user would find it once, at `finish`, with a confusing error.

### 14. Splitting a NOT NULL column off a table: "dependency cycle"

- **Found**: SQLite, 35 of 150 seeds with table splits, at 86ba82b; then Postgres 17 and MySQL
  8.4 in their first runs with splits.
- **Shape**: `replaces { column = table.users.column.bio }` (a table split) where `users.bio` is
  NOT NULL.
- **What happened**: expand relaxes the source's NOT NULL: SQLite rebuilds `users`, Postgres
  and MySQL alter the column. Rules meant for contract (copy before the source column changes or
  goes) put the copy before that change, while the new table (whose foreign key references
  `users`) waits for it and the copy waits for the new table. Planning refused: "dependency cycle
  ... copy bio from users to user_profiles -> rebuild table users -> create table user_profiles"
  (or "-> alter column users.bio").
- **Fix**: the copy precedes only a rebuild that removes a moved column, or an alter that does
  more than relax NOT NULL. Test: `table_split_not_null` (every engine).
- **Without the simulator**: the fixtures split nullable columns; any user splitting a NOT NULL
  column would hit it at the first plan.

### 15. A MySQL sync trigger stopped half made read as complete

- **Found**: MySQL 8.4, seeds 2880501572013375248 (round 138, at 86ba82b) and
  17295088165908399344 (round 78, at 4eb48d8), with lifecycle rounds and crash injection.
- **Shape**: an expand (`replaces`) interrupted between the statements creating a sync: MySQL
  makes one as two or three triggers (`_ins`, `_upd`, `_del`), each its own statement that
  commits on its own.
- **What happened**: introspection folded the parts into one sync by name, so a sync with only
  some of them read back as complete, and planning again ran just the backfill. The missing
  update trigger meant later updates to the old column never reached the new one: the two
  copies diverged silently, and contract kept the stale one.
- **Fix**: the insert trigger, which every sync has, is now created last; introspection marks a
  sync without it as incomplete, and the diff drops it (`IF EXISTS`, part by part) and creates
  it again. Test: `half_made_sync_is_made_again` (MySQL live).
- **Without the simulator**: needs a lost connection or killed deploy in the middle of an
  expand on MySQL, then nothing fails: only the data drifts.

### 16. Insert triggers turned a deliberate NULL into the default

- **Found**: SQLite, seed 17617094406747141641 (round 84), on the #27 work in progress, in the
  first run with `replaces` on columns with a default.
- **Shape**: `replaces` on a nullable column with a default and a unique constraint (carried to
  the new column); the old version inserts rows writing NULL to it.
- **What happened**: the first version of #27's rule 3 ("both columns unset: the new column's
  default, reversed into the old one") treated the old version's explicit NULL as unset and gave
  both columns the default, so the second such insert broke the unique constraint: a write the
  old version had always been able to make started failing at expand.
- **Fix**: the default applies only to plain copies whose old column has no default of its own
  (in a column with a default, NULL is never what an insert leaving it out gets, so it was
  written on purpose) and where no unique key covers either column (the review of #46 showed the
  same failure with an old column without a default, and keys declared for contract only count
  too); rows from before expand are copied as they are. What remains is inherent and documented: a new-version
  insert writing NULL into the new column gets the old column's value copied (its default, if
  the insert left the old column out), which a unique key can reject; the simulator leaves
  unique columns with a default out of `replaces`. Test: `default_for_both_unset_on_insert`.
- **Without the simulator**: the rule came from the design review; a unique column with a
  default and NULL inserts is rare enough that it would have surfaced in production, as
  failed writes mid-migration.

### 17. Renaming a column in an expression index next to a rebuilt foreign key: "dependency cycle"

- **Found**: MySQL 8.4, seed 10278784352648575954 (round 86), at 143cf22 (the #32 branch); it
  replays the same at a7641a2 (main), so it predates the keyset batching.
- **Shape**: table `t3025` has an expression index `i3026 ((lower(c1933)) DESC, c2536)` and a
  foreign key `fk2535 (c2536) -> t2212(id)`, plus a view over it. One change renames `c1933`,
  renames the table, drops another table and adds a column with a foreign key to `t2212`.
- **What happened**: planning refused: "dependency cycle in plan involving: t3140, v3012 (drop
  foreign key fk2535 on t3140(c2536) -> t2212 -> drop index i3026 on t3140 -> rename column
  t3140.c1933 -> c3137 -> back to the first)". The index is dropped and recreated around the
  rename (its expression names the column), and the foreign key it shares a column with is
  dropped and recreated around the index (finding 3's rule), which the rename then has to
  follow.
- **Status**: open. Replay: `scripts/sim-server.sh mysql 8.4 -- run 10278784352648575954`.
- **Without the simulator**: needs an expression index over a renamed column sharing a column
  with a foreign key, in one change; a user would see the plan refused.

### 18. Widening a column left its MySQL functional index at the old length (ERROR 3907)

- **Found**: MySQL 8.4, seed 1396072953914043297 (round 111), at 143cf22 (the #32 branch); it
  replays the same at a7641a2 (main).
- **Shape**: `t168.c169 varchar(3)` with a functional index `i200 ((lower(c169)) DESC)`; later
  rounds widen the column to `varchar(63)`, then `varchar(76)`.
- **What happened**: MySQL keeps a functional index as a hidden generated column typed when
  the index was created (`varchar(3)` here). `MODIFY COLUMN` widens the column but not the
  hidden one, so after the widening every write of a value longer than 3 characters fails:
  "ERROR 3907 (22001): Data too long for functional index 'i200'". The schema reads back as
  converged, so ruin never repairs it.
- **Fix (to do)**: on MySQL, a type change of a column that a functional index's expression
  reads drops and recreates that index around the change.
- **Status**: open. Replay: `scripts/sim-server.sh mysql 8.4 -- run 1396072953914043297`.
- **Without the simulator**: widening a column under an expression index is ordinary; the
  first long value the application writes afterwards fails, in production.

### 19. View created on a chain of views still broken further down (MySQL ERROR 1356)

- **Found**: MySQL 8.4, seed 11238629041238835742 (round 38), at db47b43 (#80).
- **Shape**: a chain `v274 -> v223 -> v9 -> t110`; one round renames `t110` and replaces `v9`
  to read the new name, keeps `v223`, and adds `v274` on top of it.
- **What happened**: the optimizer ordered a view's creation (or replacement) only after what it
  reads directly. `v274` reads `v223`, which the plan leaves alone, so it was created right after
  the rename and before `v9` was replaced. MySQL checks the whole chain when a view is created:
  "ERROR 1356 ... references invalid table(s)", with the rename already applied.
- **Fix**: a view created or replaced also goes after what it reads through views the plan leaves
  alone, down the chain (`optimizer::indirect_view_reads`).
- **Status**: fixed (#80). Replay: `scripts/sim-server.sh mysql 8.4 -- run 11238629041238835742`.
- **Without the simulator**: needs a new view over an unchanged view over one being changed, in
  one plan; a user would see the apply fail part-way.

## Tally

| Engine | Seeds run | ruin bugs |
|---|---|---|
| SQLite | thousands | 6 (1 limitation open, 5 fixed) |
| Postgres 17 | 625+ | 3 (fixed) |
| MySQL 8.4 | 886+ | 12 (10 fixed, 2 open) |
