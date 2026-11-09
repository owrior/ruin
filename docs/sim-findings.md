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

## Tally

| Engine | Seeds run | ruin bugs |
|---|---|---|
| SQLite | thousands | 1 (limitation, open) |
| Postgres 17 | 140+ | 1 (fixed) |
| MySQL 8.4 | 200+ | 4 (fixed) |
