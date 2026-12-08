# Generated columns

Status: done (2026-12-01). Issue #35, from the design review of 2026-12-01.

## The problem

Generated (computed) columns were detected and refused: planning stopped at a table with one
until an `ignore` rule left the column unmanaged. Before that refusal they were misread (Postgres
reported the expression as a default) or silently dropped (a SQLite rebuild never saw them).
They are worth modelling:

- they are the natural answer to a derived column, where ruin offers no cross-table sync today;
- on engines with virtual columns, a virtual column is a cheap compatibility shim for a rename
  (the old name computed from the new one).

## Engines

| Engine     | Stored                                   | Virtual                                  |
|------------|------------------------------------------|------------------------------------------|
| Postgres   | `GENERATED ALWAYS AS (expr) STORED`, 12+ | `GENERATED ALWAYS AS (expr) VIRTUAL`, 18+ |
| MySQL      | `AS (expr) STORED`                       | `AS (expr) VIRTUAL` (the engine default) |
| SQLite     | `GENERATED ALWAYS AS (expr) STORED`, 3.31+ | `... VIRTUAL` (the engine default)     |

Postgres 18 makes `VIRTUAL` the default when neither keyword is written. ruin always writes the
keyword, so the same file means the same thing on every engine and version.

## Syntax

```hcl
table "order_lines" {
  column "price" { type = decimal(12, 2) }
  column "qty"   { type = int }

  column "total" {
    type      = decimal(12, 2)
    generated = sql("price * qty")
  }

  column "email_lower" {
    type      = varchar(255)
    generated = sql("lower(email)")
    virtual   = true
  }
}
```

- `generated` is the expression, `sql("...")` or a plain string (as `check`'s `expr`).
- Stored is the default: it is the one kind every engine has (Postgres before 18 has no
  virtual columns). `virtual = true` asks for a virtual column; `virtual` without `generated` is
  an error.
- `null = false` is allowed: the engine refuses rows whose expression is NULL.

Refused by `validate`, before planning:

- `default` or `identity` on a generated column (engines refuse both);
- a generated column in the primary key (Postgres and SQLite refuse it; MySQL only for virtual
  columns, so the portable rule is "never");
- an expression naming a column the table does not have (as far as it parses);
- a `data` block row giving a value for a generated column (engines refuse inserts into one);
- a sync trigger reading or writing a generated column: a lifecycle `replaces` or table move
  into or out of one, or a `from` backfill with `sync`. The trigger would see the generated
  column as NULL (engines compute it after `BEFORE` triggers run), and engines refuse or
  silently ignore writes to one. Checked in the schema files and against the database (an
  undeclared old column). A `backfill` without `sync` is a one-off `UPDATE` and may read one.
  Otherwise change the expression, or turn the column plain, instead;
- `virtual = true` on Postgres before 18 (by the dialect, naming the version);
- on Postgres, a generated column reading another ("cannot use generated column"), and indexes,
  unique constraints and foreign keys on a virtual column (18 refuses them);
- on MySQL, a generated column reading a generated column declared after it;
- on MySQL, which refuses these only when the statement runs (ERROR 1215, 3104, 3733), after
  earlier DDL has committed: a foreign key on a column a stored generated column reads with
  `cascade`, `set_null` or `set_default` (on delete or on update); a foreign key on a stored
  generated column with `set_null`/`set_default`, or `on_update = cascade`; and a foreign key on,
  or referencing, a virtual generated column. Found by ruin-sim.

## Model

```rust
pub struct Column {
    // ...
    pub generated: Option<Generated>,
}

pub struct Generated {
    pub expr: String,
    pub stored: bool,
}
```

`default` is always `None` on a generated column (introspection reads Postgres' expression out
of `pg_attrdef` into `generated`, not `default`).

## Expression normalization

Engines rewrite generation expressions like check expressions: Postgres returns
`(price * (qty)::numeric)`, MySQL `` (`price` * `qty`) `` with charset introducers, SQLite keeps
the text but ruin reads it through sqlparser. The `_ruin_meta` `expressions` record that holds
checks gains a `generated` map, keyed `table.column`, with the source as written and the
rendering read back after the apply. When the live schema is read, a rendering that still
matches its record is replaced by its source, so desired and current compare source to source;
a column changed outside ruin no longer matches and shows as drift. On top of that, both sides
are compared through `Dialect::normalize_check`, so a database adopted without a record
(`ruin init --from-db`, `ruin dump`) plans clean against its own dump.

## Planning

- **Add**: `ADD COLUMN ... GENERATED ALWAYS AS (expr) STORED|VIRTUAL`.
  - A **stored** column added to an existing table computes the expression for every row: a
    `table rewrite` hazard says so ("computes price * qty for every existing row"). Postgres
    rewrites under `ACCESS EXCLUSIVE`, MySQL copies the table, and SQLite cannot add a stored
    column in place at all, so it rebuilds the table (whose own hazard says so).
  - A **virtual** column is metadata only: MySQL adds it instantly, SQLite in place, Postgres 18
    without a rewrite.
  - `null = false`: `may fail` if the expression is NULL for an existing row.
- **Drop**: `DROP COLUMN`. Not DATA LOSS: the values are computed from the rest of the row, so
  nothing is lost that re-adding the column would not bring back. `--apply-non-destructive`
  does not defer it.
- **Turning plain** keeps the values where the engine can: Postgres 13+ `ALTER COLUMN ... DROP
  EXPRESSION` and MySQL `MODIFY` (stored columns only; MySQL copies the table), and a SQLite
  rebuild, which copies the values into the plain column (`Dialect::keeps_values_turning_plain`).
  Then it is an `~ alter column` like any other, with the other changes (type, `null`) after.
  A virtual column on Postgres 18 or MySQL, and a stored one on Postgres 12, can't: it is dropped
  and added again empty, which is **DATA LOSS** (`--apply-non-destructive` keeps it generated
  and lists it as deferred).
- **Change**: any other change to a generated column (its expression after normalization, stored
  vs. virtual, type, nullability), and a column turning generated, is a **drop and re-add**
  (`± replace column`). Postgres 17's `SET EXPRESSION` and MySQL's `MODIFY` could change some of
  these in place, but drop-and-add is one rule on every engine, loses nothing for a generated
  column, and engines restrict in-place changes differently. What uses the column is carried
  across: indexes, unique constraints, checks and foreign keys on it are dropped first and
  created again after (the engine drops them with the column), and views reading it are
  recreated (as for any dropped column). A plain column turning generated loses its stored
  values, which is DATA LOSS as any column drop: `--apply-non-destructive` keeps it plain and
  lists it as deferred.
- **Column order**: a replaced column is added back at the end of the table, so `SELECT *` lists
  it last afterwards (a SQLite rebuild follows the order of the schema files instead). ruin
  doesn't compare column order, so this plans clean.
- **Dependents**: a generated column reading a replaced one (MySQL, SQLite) is replaced too,
  transitively: dropped first, added after it (MySQL needs the generated column it reads
  declared first, and refuses to drop a column a generated column reads).
- **Pre-checks**: a unique constraint or NOT NULL on a generated column the plan adds or
  replaces is checked before anything changes, by computing the new expression over today's
  rows (`GROUP BY (expr) HAVING count(*) > 1`, `(expr) IS NULL`), when the expression reads only
  columns the plan leaves alone. Otherwise it is checked when applied. MySQL, whose DDL commits
  statement by statement, would else fail after the column was replaced, without its unique.
- **Ordering**: a generated column is added after the columns its expression reads are added or
  changed, and dropped before they are dropped or changed. A generated column is never part of a
  key, so its drop and re-add don't wait on a primary key change (which closed cycles ruin-sim
  found). A column whose type changes while a
  generated column reads it gets the generated column replaced around the change (Postgres
  refuses `ALTER COLUMN TYPE` on a column a generated column uses).
- **Renames**: `RENAME COLUMN` rewrites generation expressions on every engine that allows the
  rename; ruin mirrors that on the current schema (as for checks and index expressions), so a
  rename does not churn the generated column. MySQL refuses to rename a column a generated column
  reads, so there the generated column is dropped before the rename and added back after (like
  checks there).
- **SQLite rebuilds** create the new table with the generated columns and copy only the plain
  columns: stored columns are recomputed as the rows go in.

## Adoption

`ruin dump` and `ruin init --from-db` write `generated = sql("...")` (and `virtual = true`) with
the engine's rendering, which plans clean against the database it came from (`dump --check`).
The `ignore` entries `dump` used to write for generated columns are gone; other column quirks
(domains, collations, MySQL invisible columns) are still refused as before.

## Testing

- Fixture `generated_columns` on every engine: a stored NOT NULL column added to a table with
  rows (computed for existing rows), an expression change (drop and re-add, carrying its index),
  a column turning generated, a dropped generated column, and a rename of a column a dropped
  generated column read. Virtual columns in `to.sqlite.hcl` and `to.mysql.hcl`.
- Adoption on every engine (`generated_columns_round_trip`): a table with stored and virtual
  columns (virtual on Postgres 18 only) made by hand dumps to files that plan clean; files
  written by hand then change an expression, apply, and plan clean through the `_ruin_meta`
  record. `generated_columns_are_validated` covers the refusals; a CLI test adopts a SQLite
  database with `init --from-db` (including SQLite's short `AS (...)` form) and applies a change.
- Fixture `generated_columns_turn_plain`: a stored column turning plain (and NOT NULL) keeps
  its values on every engine. Fixture `generated_unique_precheck`: an expression change under a
  unique constraint whose new values collide is reported by the pre-checks on every engine, which
  refuse the apply.
- Kit tests: `generated_columns_reading_generated` (refused on Postgres; elsewhere replaced
  transitively), `generated_columns_turning_plain` (a virtual column: values kept on SQLite,
  DATA LOSS and deferred on Postgres 18 and MySQL), `replaces_from_generated_is_refused`
  (declared, and undeclared from the database).
- Unit tests: the diff (replace, carried index, retype of a column it reads, a respelled
  expression is no change, turning plain where values can't be kept), the record, HCL parsing
  and writing, Postgres and MySQL validation.
- ruin-sim: an `AddGeneratedColumn` edit (`<int column> + n`, stored or, where the engine has
  them, virtual). The model computes its values when comparing rows; drops, renames and widenings
  of the column it reads happen around it.

## Not yet

- In-place expression changes (Postgres 17 `ALTER COLUMN ... SET EXPRESSION`, MySQL `MODIFY`
  for virtual columns) as an optimization of the drop and re-add, which would also keep the
  column's place in the table.
- Turning a virtual column plain without losing its values (add a plain column, copy, swap).
- Turning a column generated without losing what it stored (a lifecycle "materialise" step).
- Pre-checks of checks and foreign keys on a replaced generated column (checked when applied).
- An expression ruin can't parse (MySQL's `a div 10`, say) skips the unique and NOT NULL
  pre-checks of a replaced column: they are checked when applied, and on MySQL, whose DDL commits
  statement by statement, a failure there leaves the column replaced without its unique.
- ruin-sim edits that change an expression or turn a column plain.
- Cross-table derivations: a generated column reads its own row only.
