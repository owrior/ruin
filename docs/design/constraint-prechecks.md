# Constraint pre-checks

From the api-market backlog (item 3): a plan that adds or tightens a constraint on a table with
rows only learns whether the rows satisfy it when `apply` runs the DDL. Then it fails midway
(MySQL keeps the statements before it; Postgres keeps what ran before a `NOT VALID` +
`VALIDATE`, which runs outside the plan's transaction), or, for a SQLite rebuild, after copying
the whole table. The plan's `! may fail` line said only that it might. The team approved such
plans with `APPROVE=1` without knowing whether any row was in the way.

Now `plan` counts the rows that would violate each such constraint, shows a few of them, and
refuses the plan when any would fail. `apply` does the same before changing anything.

## What is checked

Each constraint a plan adds or tightens on a table that exists (`ruin_core::prechecks`, derived
from the plan's operations and the current schema):

| Constraint | Violating rows |
|---|---|
| unique constraint, unique index, primary key | duplicate groups among rows whose key columns are all non-NULL (NULLs are distinct on every engine). The count is groups and rows; the sample is groups, largest first. |
| foreign key | rows whose key columns are all non-NULL (MATCH SIMPLE) with no parent row. A parent table the plan creates is empty, so every such row counts. |
| check (new, or a narrowed replacement) | rows where `NOT (expr)` is true. NULL (unknown) passes, as it does for the constraint. A widening (`checks::widens`) is not checked. |
| NOT NULL tightened (`AlterColumn`, a rebuild, lifecycle `tighten`/contract `VerifyFilled`) | rows where the column `IS NULL` |
| new NOT NULL column without a default | any row (the table must be empty). Not on MySQL, which fills such a column instead (its own `fills existing rows` hazard). |
| type change classified "may fail" (`casts`) | values that would not convert, where the dialect can test that without converting (`Dialect::cast_fails`) |
| enum value removed (Postgres `RecreateEnum`) | rows using a removed value. Elsewhere enums are generated checks, so this is the check case. |

The sample (5 rows by default) identifies rows by primary key and shows the offending column
values. Text-like values are quoted. A table without a primary key shows only the values.

```
Constraint pre-checks against existing rows:
  FAILS  users: email NOT NULL: 2 rows are NULL
           id = 3
           id = 7
  FAILS  users: unique users_email_key (email): 2 duplicated values across 5 rows
           email = 'a@example.com' (3 rows)
           email = 'b@example.com' (2 rows)
  ok     users: check users_id_positive (id > 0)
  FAILS  orders: foreign key orders_user_fk (user_id) -> users (id): 2 rows with no matching users row
           id = 2: user_id = 99
           id = 4: user_id = 98

Fix these rows first, then plan again: by hand, or with a data step ...
Error: refusing the plan: existing rows violate 3 constraint(s) it adds or tightens ...
```

Constraints the table already has are skipped: foreign keys dropped and re-added around a type
change (MySQL), checks moved around a rename, uniques a rebuild carries over. Constraints on
tables the plan creates have no rows to check.

## Decisions

**One mechanism, derived from the plan.** Pre-checks are computed from the logical plan and the
current schema each time they run, not stored in the plan. A saved plan is therefore checked
again at apply with no format change, and editing the file can't remove a check (the operations
are re-derived anyway). The existing NOT NULL verification before contract (`VerifyFilled`)
stays as an in-plan check step, since it must hold right before the tighten, but its plan-time
report now comes from the pre-checks: it and the NOT NULL it guards are one constraint, reported
once with the offending rows. `VerifyEvaluates` (a sync transform that must evaluate on every
row) stays as it is: it is about expressions raising errors, not rows violating a constraint,
and can't be counted row by row.

**Plan time and apply time.** `plan` runs the checks (read-only aggregate queries) and refuses:
it prints the plan and the report, then fails with exit 1 and does not save `--out`. A plan that
can't apply is an error, also under `--detailed-exitcode` (whose 2 means "apply would do
this"). `apply` runs them again before changing anything, for a fresh plan and for a saved one
(rows may have changed since it was saved; rows are not part of a plan's fingerprint, so the
saved plan stays valid once the rows are fixed). `feature set/advance --plan-only` reports them
under "To apply". They are best-effort: rows written between the check and the DDL are still
caught by the engine.

**Rows the plan changes first are checked at apply.** A constraint reading a column the plan
adds (its default fills existing rows), backfills, or converts to a type that may change its
values can't be judged on today's rows. Those are listed under "Checked when applied (this plan
changes the rows first)" with the reason, and left to the engine (and, for NOT NULL after a
backfill, to the in-plan `VerifyFilled`). Data steps and `data` rows run after the DDL of the
same apply, so they don't defer anything; the hint says so (fix the rows in an earlier apply).

**Renames.** Plans use the new names; the queries use the names the database has now. Table and
column renames in the plan are mapped back, check expressions rewritten with
`views::rename_column_in_expr` (an expression that can't be rewritten is listed as not
pre-checked). Sample rows show the current column names, which is what a fix written now
would use.

**Type changes.** Only where a safe test exists. Postgres 16+ has `pg_input_is_valid(text,
type)`, which reports what the input function would do without raising. That is exactly what
`USING col::type` does from a string type or an enum (converted through text), and it gives the
same answer for integer and decimal narrowing (the text of an integer or decimal is a valid
literal of the target if and only if the value fits). Other conversions (`bool` to `int`, say)
are casts of their own, so they are not tested this way. Postgres before 16 and MySQL list type
changes under "Not pre-checked" with what happens instead (the apply stops at the first value
that doesn't convert). SQLite never converts: a type change is a rebuild that copies values
unchanged. A conversion to an enum the plan creates or changes is not tested either.

**Cost and the opt-out.** Each check is one aggregate scan of its table (plus a sample query
only when something fails), the same work the engine does when it validates the constraint. On
very large tables that can be long, so `--skip-prechecks` (on `plan`, `apply` and `feature
set/advance`) skips them; plan output then says how many constraints went unchecked. The
engine still enforces them. On Postgres, checks and foreign keys added to existing tables are
already validated with `NOT VALID` + `VALIDATE` (no long lock); the pre-check still helps there,
because a failed validation happens after the earlier statements committed, outside the plan's
transaction. A query that fails (an expression the engine can't evaluate on its own) is reported
as "could not check" and does not refuse the plan.

**Hazards are unchanged.** `! may fail` stays on the operations: the pre-check says what the
rows look like now, the hazard what the operation can do. A clean pre-check doesn't remove the
need to review.

## Known gaps

- Constraints deferred to apply get the engine's error, not a report with rows (except NOT NULL
  after a backfill, which `VerifyFilled` reports by count).
- No per-environment setting to skip pre-checks (e.g. for one very large production database);
  the flag is per run.
- Type changes on MySQL and on Postgres before 16 are not pre-checked.
- MySQL compares unique keys by collation (case-insensitive by default), and so does the
  pre-check's `GROUP BY`; a column whose collation changes in the same plan is not modelled.
