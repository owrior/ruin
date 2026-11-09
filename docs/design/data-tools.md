# Data tools: diff, checks, fingerprints

Status: proposed (2026-11-09), from real use in nible (a SQLite database built by scripts and
shipped inside an app). There the schema was about 5% of the work; the rest was finding which
rows differed between two builds and why.

The boundary: ruin **describes and checks** data; it doesn't produce it. Build scripts own
derived data. `data` blocks (reference data ruin owns, see
[`reference-data.md`](reference-data.md)) remain the only rows ruin writes.

## `ruin data diff A B`

Compares the rows of two databases (URLs or SQLite paths; any engine, each side its own).

```
ruin data diff build.db shipped.db [--table t ...] [--ignore t.c ...] [--json] [--examples 5]
```

**Matching, per table**:
- Columns compared: those both sides have, minus ignored ones. Columns and tables only one side
  has are listed, not compared (v1 vs v2 databases differ in schema).
- With a **key** (`key = [...]`, else the primary key unless it is ignored): rows are matched
  by key. The report gives rows only in A, only in B, and changed rows.
- With **no key** (the primary key is a surrogate assigned in a different order each build,
  e.g. `search_nodes.id`): rows compare as a multiset. The report gives rows added and removed,
  with counts for duplicates (`food_portions` repeats `(fdc_id, description)`).
- Optional **ordered groups**: `group = [fdc_id]`, `order_by = [id]` means "the same sequence of
  rows within each group".
- Values compare **exactly**. An optional per-column `tolerance` is for deliberate arithmetic
  changes; it is never the default.

**Report** (what found every cause in nible, in order):
1. Per table, counts of rows only in A, only in B and changed.
2. For changed rows, a count per column (`display_name 100, display_uk 24, variant_prep 7`).
3. 3–5 example rows per column, old → new.

Tables and columns on only one side are listed too. `--json` gives the same structure for agents
and scripts. Exit codes: 0 means no differences, 1 means differences, 2 means an error.

**Settings** live with the schema, so the build and people share them:

```hcl
compare "search_nodes"   { ignore = ["id"] }
compare "food_portions"  { ignore = ["id"] }
compare "embed_surfaces" {
  ignore   = ["id"]
  group    = ["fdc_id"]   # optional: same order within each food
  order_by = ["id"]
}
compare "foods" { tolerance = { calories_per_100g = 1e-9 } }
```

Columns are names, not `column.x` references: the two sides may have different schemas, and
neither has to match the HCL.

**Implementation**: keyed tables are read in key order on both sides and merged as streams.
Multiset tables keep a hash-to-count map of canonical row encodings, holding full rows only for
the examples; memory grows with the number of distinct rows. Fingerprints (below) let it skip
tables whose rows are equal.

## Data checks: `assert` blocks and `ruin check`

Rules about the data, kept next to the schema and run after a build: `ruin check` on its own,
or `ruin apply --check` after an apply.

```hcl
assert "no_alias_to_hidden" {
  message = "an alias resolves to a hidden food"
  sql     = <<-SQL
    SELECT a.alias FROM food_aliases a JOIN foods f USING (fdc_id) WHERE f.hidden = 1
  SQL
}

assert "hidden_count" {
  sql      = "SELECT count(*) FROM foods WHERE hidden = 1"
  expect   = 391      # a pinned count: changes on purpose with each batch
  severity = error    # or warn
}
```

There are two shapes:
- **must be empty** (the default): the query returns the violating rows. The report shows the
  count and the first 5 rows.
- **`expect = N`**: the query returns one value, which must equal `N`. A mismatch says what to
  bump: `hidden_count: expected 391, got 395; if intended, set expect = 395
  (schema/checks.hcl:14)`.

Behaviour:
- Severity is `error` (exit 1) or `warn` (reported, exit 0).
- `plan` never runs asserts: they are about data, not schema.
- `ruin check --list --json` prints each assert's name, SQL, `expect`, severity, file and line.
  Other test suites (nible's Swift tests) can then run the same rules from the HCL, so there is
  one copy that can't drift.
- Rules SQL can't express (nible's "every alias is stored folded", which calls the app's own
  Swift `foldQuery`) stay in the application's tests.

The name is `assert`, not `check`, because `check` is the table constraint. Asserts are SQL
passed through as written, like `sql(...)` elsewhere, run on the target engine.

## `ruin fingerprint`

A one-line answer to "is this the same database?", and a way to diff only the tables that
differ.

```
ruin fingerprint shipped.db [--json]
schema  3f1c…   data  a92e…
foods        schema 11d0…  data 7be2…  7,012 rows
search_nodes schema 52aa…  data 0c41…  18,330 rows
...
```

- **Order-independent**: a table's data hash is the sum, mod 2^128, of a fixed 128-bit hash of
  each row's canonical encoding. That encoding is the value text in column-name order, typed,
  with NULL distinct from ''. Insertion order and surrogate ids (when ignored) don't change it.
- **Schema and data are hashed separately**, per table and overall: "same data, different
  schema" shows in one line.
- It uses the same `compare` settings (ignored columns) as the diff.
- The hash function is pinned (like the simulator's PRNG), so fingerprints compare across ruin
  versions and machines.

## Order

1. `ruin data diff`: the tool nible needed most (its author wrote a throwaway diff twice).
2. `assert` + `ruin check` (+ `--list --json`).
3. `ruin fingerprint` (it also speeds up diff).
