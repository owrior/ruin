# Expand / Migrate / Contract

Status: design, not implemented. Builds on feature flags (`feature` blocks, `enabled = ...`).

## Problem

ruin plans a single jump from the current schema to the desired one. During a rolling deploy,
app version N and N+1 run at the same time, and any breaking change made in one jump (rename a
column, change its type, add `NOT NULL`, split a table) breaks one of them.

Expand/migrate/contract (EMC) splits a breaking change into phases, each compatible with every
app version running at that moment:

1. **Expand**: add the new structures alongside the old, in a permissive form.
2. **Migrate**: copy existing data across (backfill) and keep old and new in sync while both
   app versions run.
3. **Contract**: once only the new app runs, remove the old structures and tighten constraints.

## Prior art

- **pgroll** (Postgres): imperative JSON migrations, one versioned view schema per migration so
  each app version sees its own shape, plus triggers for dual writes. Postgres-only.
- **Reshape**: same idea, archived.
- Atlas, pgschema, sqldef: no native EMC.

ruin's angle: declarative, works across dialects, and built on the feature flags that already
exist.

## Core idea: lifecycle flags

A plain flag is on or off. A lifecycle flag has a **stage** per environment:

```
off → expand → migrate → contract → done
```

Schema elements bind to stages with `from` (present starting at a stage) and `until` (present
until a stage, i.e. removed when that stage is reached). `enabled` stays as the on/off form.

### Example: rename `users.email` → `users.email_address`

```hcl
feature "email_rename" { lifecycle = true }

table "users" {
  column "email" {
    type  = text
    null  = false
    until = feature.email_rename.contract
  }

  column "email_address" {
    type = text
    null = false
    from = feature.email_rename.expand

    migrate {
      backfill = sql("email")          # old → new: backfill + sync from old writers
      reverse  = sql("email_address")  # new → old: sync from new writers
    }
  }
}
```

```toml
[env.staging.features]
email_rename = "contract"

[env.prod.features]
email_rename = "expand"
```

Common changes get shorthand that expands to the long form:

```hcl
column "email_address" {
  type         = text
  null         = false
  renamed_from = column.email
  via          = feature.email_rename
}
```

Planned recipes: rename column, change column type, add `NOT NULL`, add foreign key, split
table.

## What ruin derives per stage

The schema files describe the **final** shape. ruin works out the safe shape for each
intermediate stage, which is the main value over hand-written migrations.

| Stage    | Columns in the database                | Extra objects                | Work done at apply             |
|----------|----------------------------------------|------------------------------|--------------------------------|
| off      | old only                               | none                         | none                           |
| expand   | old + new; new is **relaxed**          | sync triggers, both directions | none                         |
| migrate  | same as expand                         | sync triggers                | batched backfill, verification |
| contract | new only, **tightened**                | triggers dropped             | constraint validation          |
| done     | the flag and `from`/`until` are removed from the code; the diff is empty | none | none |

### Relaxation rules (automatic)

An element introduced by a lifecycle flag stays in its most permissive form until contract:

| Final form          | Before contract                         | At contract                                                 |
|---------------------|-----------------------------------------|-------------------------------------------------------------|
| `NOT NULL`          | nullable                                | Postgres: `CHECK (c IS NOT NULL) NOT VALID` → `VALIDATE` → `SET NOT NULL` (short lock); SQLite: rebuild |
| foreign key         | Postgres: `NOT VALID`; SQLite: left out | `VALIDATE CONSTRAINT` / rebuild                             |
| `CHECK`             | `NOT VALID`                             | `VALIDATE`                                                  |
| unique index        | not created (backfill may still collide)| `CREATE UNIQUE INDEX CONCURRENTLY` after verification       |

Elements being removed are relaxed as well. If an `until` column is `NOT NULL` with no default
and no `reverse` expression, the new app's inserts would fail. ruin rejects that at validate
time ("provide `reverse` or a default"), so the EMC hazard is caught before anything deploys.

## Dual writes (sync triggers)

While both app versions run, writes to either column must reach the other. ruin generates
triggers from `backfill` (old→new) and `reverse` (new→old). Each direction fires only when its
source column is the one that changed, which prevents the two triggers from updating each other
in a loop.

The dialects differ, so this is a logical op `CreateSyncTrigger { table, target, expr }`
lowered per dialect:

- **Postgres**: a `BEFORE INSERT OR UPDATE` trigger function that sets the target column on the
  incoming row.
- **MySQL**: `BEFORE` triggers can set the incoming row's columns the same way.
- **SQLite**: `BEFORE` triggers cannot modify the incoming row. Use
  `AFTER INSERT/UPDATE OF col ... UPDATE` with a `WHEN` guard instead (`recursive_triggers` is
  off by default).

New capability flag: `before_trigger_can_modify_row`.

## Backfill and verification

The logical op `Backfill { table, column, expr, batch_size }` is not a single statement. It
needs a new physical step kind that the driver runs in a loop, one transaction per batch:

```sql
UPDATE users SET email_address = email
WHERE id IN (SELECT id FROM users WHERE email_address IS NULL LIMIT 1000)
-- repeat until 0 rows affected
```

The `WHERE ... IS NULL` filter makes each batch idempotent, so an interrupted backfill can simply
be re-run. ruin derives a verification query from the backfill:

```sql
SELECT count(*) FROM users WHERE email_address IS NULL   -- must be 0
```

Moving from migrate to contract requires verification to pass. It is checked at plan time and
checked again inside the apply transaction, before any constraint is tightened.

Physical plan change: `Step` gains a kind: `Sql` (today), `Batched { sql }` and
`Check { sql, expect }`. Non-transactional steps (`CONCURRENTLY`) use the existing
`transactional: false`.

## State table

Introspection can't tell which stage a database is in or whether its backfill finished, so ruin
records that in the target database itself:

```sql
CREATE TABLE _ruin_state (
  feature    TEXT PRIMARY KEY,
  stage      TEXT NOT NULL,
  progress   TEXT,            -- JSON: backfill checkpoints, verification results
  updated_at TIMESTAMP NOT NULL
);
```

- It is written in the same transaction as the apply.
- It is included in the plan fingerprint, so a saved plan goes stale when the stage changes.
- It is also the natural home for the `_ruin_meta` expression hashes, which solve default and
  check-expression normalization without a shadow database.

## Transition rules

- An environment advances one stage at a time: off → expand → migrate → contract. Skipping is
  refused, except with `--allow-skip`, intended for dev databases and empty tables.
- migrate → contract requires verification to pass.
- Going backwards:
  - expand → off is allowed. It drops the new structures, so the destructive gate applies.
  - Once contract has dropped the old structures it is permanent. Undoing it means starting a
    new forward change.
- The contract stage's drops are destructive, so plain `apply` refuses them and
  `--apply-non-destructive` defers them. The rules don't change for EMC.

## Coordinating with app deploys

ruin cannot know when app versions are deployed. A suggested pipeline:

1. **PR 1** adds the new column with a lifecycle flag. Set prod to `expand`, run `ruin apply`,
   then deploy app v2, which reads and writes the new column. The triggers keep the old column
   correct for v1 instances.
2. Set prod to `migrate`, then `ruin apply` runs the backfill and verification.
3. Once no v1 instance remains, set prod to `contract`, then
   `ruin apply --allow-destructive`.
4. **PR 2**, cleanup: delete the `until` elements, the `from` annotations and the flag. The diff
   is empty because the database already matches.

`ruin status` should show each flag's stage for every environment, with verification results,
so CI can gate stage changes.

Later, Postgres-only option: pgroll-style versioned view schemas, so app versions don't need to
know about both columns at all.

## Engine changes

| Area     | Change                                                                       |
|----------|------------------------------------------------------------------------------|
| ruin-hcl | lifecycle flags, `from`/`until`, `migrate {}` block, recipe expansion          |
| ruin-core| a **transition** layer: (final schema, stage) → stage target schema + extra ops. `Schema` stays a pure target. |
| logical  | `CreateSyncTrigger`, `DropSyncTrigger`, `Backfill`, `Verify`, `ValidateConstraint` |
| physical | step kinds `Sql`, `Batched`, `Check`                                         |
| dialect  | lower triggers and `NOT VALID`; capability flags for both                    |
| Database | `read_state()`; state written inside `execute`                               |

## Phased build

1. **E1**: lifecycle flags, `from`/`until`, per-environment stages, `NOT NULL`/foreign key
   relaxation. Enough for additive changes.
2. **E2**: `_ruin_state`, backfill and verification, batched steps, `ruin status`.
3. **E3**: dual-write triggers for SQLite and Postgres.
4. **E4**: recipes (rename, change type, add `NOT NULL`, split table).
5. **E5** (optional, Postgres): versioned view schemas.

## Open questions

- Should reaching contract count as approval for drops of that flag's own elements (scoped
  destructive approval), instead of a global `--allow-destructive`?
- How should two lifecycle flags touching the same column interact? Probably reject it.
- Splitting a table needs a backfill of the `INSERT ... SELECT` form, not just `UPDATE`.
- SQLite contract steps rebuild the table, which is fine at SQLite scale but worth surfacing in
  the plan.
