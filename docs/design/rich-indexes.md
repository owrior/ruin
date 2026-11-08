# Rich indexes

Status: done. Step 1 of the coverage plan (see ROADMAP "Next").

## Problem

ruin models an index as a name, a list of columns and a `unique` flag. Postgres planning refuses
every other index (expressions, `WHERE`, `INCLUDE`, `DESC`/`NULLS`, access methods other than
b-tree, operator classes, collations, `NULLS NOT DISTINCT`) unless an `ignore` rule hides it, and
MySQL refuses prefix, descending, functional, fulltext and spatial indexes. These are the indexes
real schemas use most after plain ones: `lower(email)` uniques, partial indexes on soft-deleted
rows, GIN indexes on `jsonb` and `tsvector`. SQL Server (step 3) needs filtered and `INCLUDE`
indexes too, so the model should hold them before that dialect lands.

## Model

```rust
pub struct Index {
    pub name: String,
    pub unique: bool,
    pub keys: Vec<IndexKey>,
    pub using: IndexMethod,          // btree (default), hash, gin, gist, brin, spgist, fulltext, spatial
    pub include: Vec<String>,        // non-key columns (Postgres 11+, SQL Server)
    pub predicate: Option<String>,   // partial index: SQL text
    pub nulls_distinct: bool,        // false = NULLS NOT DISTINCT (Postgres 15+); default true
}

pub struct IndexKey {
    pub part: KeyPart,               // Column(name) | Expr(sql)
    pub desc: bool,
    pub nulls: Option<NullsOrder>,   // only when not the engine default for the direction
    pub opclass: Option<String>,     // Postgres operator class, when not the type's default
    pub collation: Option<String>,   // when not the column's own
    pub prefix: Option<u32>,         // MySQL prefix length
}
```

`Index::columns()` stays as the list of plain key columns (what most callers mean today: foreign
keys backed by an index, prechecks for a unique index, carrying constraints across a rename).
`Index::referenced_columns()` adds `include` and the columns read by expression keys and the
predicate (through `views::referenced_columns`), for dependency ordering, validation of unknown
columns, `ignore` refusals and "is this column still used" checks.

`NULLS` is normalised: `ASC NULLS LAST` and `DESC NULLS FIRST` are the defaults on every engine
that has them, and are stored as `None`, so writing the default doesn't churn.

A unique index with expressions or a predicate is not a key a foreign key can reference. It is
left out wherever ruin looks for one.

## Syntax

The plain form stays:

```hcl
index "posts_user_idx" { columns = [column.user_id] }
```

`key` blocks, in order, replace `columns` when a key needs more than a column name (the two are
mutually exclusive):

```hcl
index "users_email_lower_uq" {
  unique = true
  key { expr = sql("lower(email)") }
}

index "posts_live_recent" {
  key { column = column.user_id }
  key {
    column = column.created_at
    desc   = true
  }
  include = [column.title]
  where   = sql("deleted_at IS NULL")
}

index "docs_body_search" {
  using = gin
  key {
    column  = column.body
    opclass = "jsonb_path_ops"
  }
}

index "users_name_prefix" {
  key {
    column = column.name
    prefix = 16
  }
}

index "orders_ref_uq" {
  unique         = true
  columns        = [column.ref]
  nulls_distinct = false
}
```

`key` attributes: exactly one of `column` or `expr`; `desc` (bool), `nulls` (`first`/`last`),
`opclass`, `collation` (strings) and `prefix` (number). `dump` writes `columns = [...]` when every
key is a plain ascending column and `key` blocks otherwise.

## Support per engine

Each dialect's `validate_schema` refuses what its engine can't build, naming the index and the
property, before anything is planned.

| Property | Postgres | MySQL 8 | SQLite | SQL Server (step 3) |
|---|---|---|---|---|
| expression keys | yes | yes (8.0.13+, functional key parts) | yes | no (computed column instead) |
| `where` | yes | no | yes | yes (filtered) |
| `desc` | yes | yes | yes | yes |
| `nulls` | yes | no | no | no |
| `include` | 11+ | no | no | yes |
| `using` | btree, hash, gin, gist, brin, spgist | btree, fulltext, spatial | btree | btree |
| `opclass` | yes | no | no | no |
| `collation` | yes | no | yes | no |
| `prefix` | no | yes | no | no |
| `nulls_distinct = false` | 15+ | no | no | no |

MySQL accepts `USING HASH` on InnoDB and silently builds a b-tree, so ruin refuses `hash` there
rather than plan a change that never converges.

On MySQL (checked on 8.0 and 8.4 by forcing each algorithm): a unique index with expression
keys is created and dropped only by copying the table (`ALGORITHM=COPY`); other expression
indexes, fulltext and spatial indexes build `INPLACE` with `LOCK=SHARED` (writes wait); prefix and
descending indexes build online. A table with a spatial index runs no change with `LOCK=NONE`,
which plans add as a lock on every such statement. MySQL also refuses to rename a column a
functional index reads, so those indexes are dropped before the rename and created again after,
as checks are.

## Comparing expressions

Engines rewrite index expressions and predicates as they store them (`lower(email)` reads back as
`lower((email)::text)` on Postgres). ruin handles them the way it handles defaults and checks
(`state.rs`): apply records, per index (`table.index`), the expressions as written and as the
engine reported them back. When the live schema is read, an index whose expressions still match
the recorded rendering gets the written form back, so desired and current compare like for like.
An index changed outside ruin no longer matches and shows as drift.

Before anything is recorded (an adopted database, `dump`), expressions are compared in their
canonical form (`views::canonical_expr`), as checks are.

## Planning

- Any change to an index is a drop and a create, as today. On Postgres an index on an existing
  table is built `CONCURRENTLY`, outside the transaction; that already covers every method.
- Hazards: a new unique index (any form) is "may fail" on existing rows, and the unique-index
  precheck counts duplicates over its keys (expressions included) and predicate, treating NULLs
  as equal when `nulls_distinct = false`.
- Renames: a column rename rewrites expression keys and predicates
  (`views::rename_column_in_expr`). If the rewrite fails (unparseable expression), the index is
  dropped and recreated.
- Lifecycle `replaces` carries an index over to the new column with the same rewrite. An index
  whose expression can't be rewritten is not carried; `feature finish` writes the carried form.
- Table moves (split/merge) carry only indexes whose every referenced column moves.
- Dropping a column drops indexes that reference it anywhere (key, `include`, expression or
  predicate), as engines do.

## Introspection

- **Postgres:** `pg_get_indexdef(indexrelid, k, true)` per key gives the column or expression
  text; `pg_get_expr(indpred, indrelid, true)` the predicate; `indoption` bits give `DESC` and
  `NULLS FIRST`; the operator class name when it isn't the type's default; the collation when it
  differs from the column's; `amname`; the `INCLUDE` columns past `indnkeyatts`; and
  `indnullsnotdistinct` on 15+. Indexes on other schemas' objects and exotic access methods from
  extensions (e.g. `bloom`, `rum`) stay refused, naming the method.
- **MySQL:** `information_schema.STATISTICS`: `COLUMN_NAME` or `EXPRESSION`, `COLLATION`
  (`A`/`D`), `SUB_PART`, `INDEX_TYPE`. Invisible indexes stay refused.
- **SQLite:** `PRAGMA index_xinfo` for direction, collation and expression keys (`cid = -2`);
  expression text and the `WHERE` clause from the index's stored `CREATE INDEX` statement.

## Out of scope here

- Postgres `CREATE INDEX ... ON ONLY` and partitioned indexes (with partitioned tables, step 6).
- MySQL invisible indexes, SQL Server clustered and columnstore indexes (with their dialect
  steps).
- Unique *constraints* with `INCLUDE` or `NULLS NOT DISTINCT` stay refused on Postgres; the
  same properties are supported on unique indexes, which can be used instead.
