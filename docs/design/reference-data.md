# Reference data

Status: **implemented** (`data` blocks, inline rows and CSV/JSON files, `ref()`, `prune`,
row-level plans on SQLite, Postgres and MySQL, `ruin dump --data`).

## Problem

Schemas come with rows the application cannot run without: plans, capabilities, the starter set
of roles, and the link tables between them. Teams keep them in an app `seed` command that the
deploy pipeline must remember to run after `ruin apply` and before the new app version rolls
out. The rows then live apart from the schema they belong to: a plan adds a column, the seed
fills it, and the two are reviewed, versioned and deployed separately.

ruin should own those rows the way it owns the tables: declared in the schema files, diffed
against the database, shown in the plan, applied by `ruin apply`.

## Prior art

- **Terraform** resources: declared state, diffed and converged; the model ruin follows.
- **Liquibase `loadUpdateData`**, **Flyway repeatable migrations**: upsert CSV rows by key on
  every run, imperatively; no plan, and no deletion unless written by hand.
- **Rails/Django fixtures and seeds**: app code, run by hand or by the pipeline.
- **Atlas, sqldef, pgschema**: schema only.

## Syntax

```hcl
data "plans" {
  table = table.plans
  key   = [column.key]            # identifies a row; must be the primary key or a unique key
  prune = false                   # default: rows not declared here are left alone
  rows = [
    { key = "free", name = "Free", monthly_credits = 1000 },
    { key = "pro",  name = "Pro",  monthly_credits = 40000 },
  ]
}

data "plan_capabilities" {
  table = table.plan_capabilities
  key   = [column.plan_id, column.capability_id]
  prune = true
  rows = [
    { plan_id = ref(table.plans, "pro"), capability_id = ref(table.capabilities, "vat.validate") },
  ]
}

data "capabilities" {
  table   = table.capabilities
  key     = [column.code]
  enabled = feature.vat             # on/off features gate data blocks like anything else
  rows    = file("data/capabilities.csv")   # or .json
}
```

- The label names the block (for messages). `table` names the table; one `data` block per table,
  so ownership (and `prune`) is never split.
- Values: strings, numbers, `true`/`false`, `null`, and objects or lists for `json` columns.
  Numbers keep their source text (HCL numbers are 64-bit floats; `123456789012345678.55` must not
  round), as defaults do.
- **Files.** `file("path")`, relative to the `.hcl` file that names it, by extension:
  - `.csv`: a header row of column names, then one record per row (RFC 4180 quoting). An empty
    unquoted field is `NULL`; `""` is the empty string. Values are text, converted by column type.
  - `.json`: an array of objects, with JSON's own types.
  Both are parsed without new dependencies: CSV by a small hand-written reader (quoting,
  doubled quotes, embedded newlines, CRLF), JSON by `serde_json`, already used across the
  workspace.

## Semantics

- **Ownership by key.** ruin owns exactly the rows whose key is declared: a missing one is
  inserted, a changed one updated. Rows with other keys are left alone, unless `prune = true`,
  which deletes them (a `DATA LOSS` hazard, refused by plain `apply` and deferred by
  `--apply-non-destructive`, like a dropped column; `--allow-destructive=<feature>` never covers
  it, since no lifecycle feature owns it).
- **Ownership by column.** Only the columns a row names are managed for that row. Others keep
  their values, and get their defaults on insert. So adding `name` to the rows later only
  updates `name`; removing it from the rows stops managing it (the value stays).
- **Keys** must be the primary key or a unique constraint/index (exactly those columns), so an
  `UPDATE ... WHERE key` touches one row. Key values cannot be `NULL`, nor `json`.
- **Inserts must succeed**: every row names each `NOT NULL` column without a default (other than
  identity columns). Checked when the files load, not when the `INSERT` fails.
- **A disabled data block** (`enabled = false`) manages nothing: its rows are left as they are,
  not deleted. Turning a feature off is not a request to delete reference data.

### Foreign keys: `ref()`

Reference data is linked by natural keys, but databases link by surrogate ids that differ per
environment (`plans.id` is 3 in staging and 7 in prod). So a link table names its parents by
their data-block key: `ref(table.plans, "pro")`, or `ref(table.x, ["a", 1])` for a composite
key. Plain values (`plan_id = 7`) also work, for tables keyed by natural values.

- The column must have a single-column `foreign_key` to that table, which says which column
  the id comes from (`plans.id`).
- The referenced table must have a `data` block (its `key` is the lookup), and the key must be one
  of its declared rows, so the parent exists when the child is written.
- SQL looks the id up in place: `INSERT ... VALUES ((SELECT "id" FROM "plans" WHERE "key" =
  'pro'), ...)`. Reading the live rows does the reverse, `(SELECT p.key FROM plans p WHERE p.id =
  t.plan_id)`, so a link row is compared by its parents' keys and plans "No changes" whatever the
  ids are.
- A reference to the same table is refused (MySQL cannot read the table an `UPDATE` writes).

Undecided alternative: a `ref` naming any unique column of a table without a data block. Left
out until asked for; requiring the data block keeps the parent's existence checkable offline.

## Planning

1. **Reading.** For each data block whose table exists, ruin reads the key and managed columns
   of every row (`SELECT ... FROM t`, refs resolved as above), converts each value to a
   canonical form, keeps the declared keys' rows (all rows with `prune`), and sorts them. Tables
   and columns renamed in the same plan are read under their current names. These rows are part
   of the current state (`Schema::rows`), so the saved-plan **fingerprint covers them**; the
   plan records what it read (`Plan::data_reads`) so `apply plan.json` reads the same again and
   refuses a stale plan.
2. **Diffing** canonical values per key: `InsertRow`, `UpdateRow` (only changed columns),
   `DeleteRow` (prune).
3. **Ordering.** Row operations come after every schema change (the table, its new columns and
   constraints exist by then): inserts and updates parents first (foreign keys and `ref()`s
   between data blocks), then deletes, children first. A cycle between data blocks is an error.
   Except rows something in the plan reads: a lifecycle transform looking values up in another
   table (`using = sql("(SELECT s.id FROM statuses s WHERE s.code = orders.status)")`) is tried
   on every row and backfilled after `statuses` is in its final shape (the optimizer orders it
   after every change to the tables its subqueries name), and the inserts and updates of
   `statuses`' data block, and of the data blocks those rows need first, go just before the
   first such operation. If one of those tables still changes after that point, the plan is
   refused, naming the operation and the change, rather than failing on the rows.
4. **Lowering**: one parameter-free statement per row through `SqlWriter`
   (`insert_row`, `update_row`, `delete_row`), literals via the dialect's `quote_literal` (MySQL
   doubles backslashes, which it would otherwise read as escapes), numbers bare, booleans
   `TRUE`/`FALSE`.

Plan output:

```
#7 + row plans[free]
      key = "free"
      monthly_credits = 1000
#8 ~ row plans[pro]
      monthly_credits: 30000 -> 40000
#9 - row plans[legacy]
      ! DATA LOSS: deletes row plans[legacy] (prune = true)

Plan: 1 to add, 1 to change, 1 to destroy.
```

`ruin diff FROM TO` (offline) treats `FROM`'s data blocks as the rows already there.

### Canonical values

Every value, declared or read, is converted by the column's declared type before comparing, so
the engine's spelling never shows as a change:

| Type | Canonical form | Engine spellings it absorbs |
|---|---|---|
| int | decimal digits | `+5`, `007` |
| decimal(p,s) | trailing zeros dropped | Postgres/MySQL `19.90`; more places than `s` is an error (it would round and never converge) |
| real, double | shortest round-trip (`f32` for real) | `1e+20`, `0.1` read back as `float4` |
| bool | true/false | `t`/`f` (Postgres), `1`/`0` (SQLite, MySQL); declared `"true"`, `1`, ... |
| date, time | `YYYY-MM-DD`, `HH:MM:SS[.f]` | fraction zeros |
| timestamp | `YYYY-MM-DD HH:MM:SS[.f]` | `T` separator, missing seconds |
| timestamptz | the instant in UTC, `...+00:00` | offsets; read as epoch seconds (Postgres `extract(epoch ...)`, MySQL `UNIX_TIMESTAMP`) so the session time zone does not matter |
| uuid | lowercase | |
| char(n) | trailing spaces dropped | Postgres pads |
| json | keys sorted, compact | MySQL/jsonb reformatting |
| text, varchar, enum | as is | |

`bytes` columns are refused for now (no literal syntax that all three engines share and read
back the same).

## Lifecycle features

- `enabled = feature.x` gates a data block like any element.
- **A data block follows its table.** On a table a lifecycle feature adds (`from`) or removes
  (`until`), the data block manages nothing while the table is absent, and its rows are written
  in the plan that creates the table. So a feature can introduce a seeded lookup table: at `off`
  (say, prod before the feature starts) the block is simply not there, at `expand` the table is
  created and filled, before any backfill that reads it (above). No `from`/`until` on the data
  block itself: it would only ever repeat its table's.
- A data block naming a column that does not exist at the environment's lifecycle stage (on a
  table that does) is refused, naming the feature and its stage: rows written at expand for a
  column that only exists from migrate cannot be applied. Leave the column out of the rows until
  the stage that has it.
- Columns `renamed_from` are read under their old name, so an instant rename plans no row changes.

## Dump

`ruin dump` never writes data blocks. `ruin dump --data plans` prints a `data` block for the
table's current rows (key: the primary key, else its first unique key), to adopt existing rows;
`ref()`s are not reconstructed.

## Limitations

- MySQL compares strings by collation: keys differing only in case (or trailing spaces under PAD
  SPACE collations) are the same row there. ruin compares exactly.
- Postgres identity columns given explicit values do not advance their sequence. Prefer a
  natural key and let identity columns default.
- `DATETIME` on MySQL rounds fractional seconds (fsp 0), and SQLite stores decimals as floats:
  values that the column cannot hold exactly do not converge.
- One statement per row: meant for reference data (hundreds of rows), not bulk loads.
