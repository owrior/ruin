---
name: ruin
description: Use when managing a SQL database schema with ruin (declarative, Terraform-style plan/apply for SQLite, Postgres and MySQL), writing or editing ruin HCL schema files, planning/applying schema changes, running zero-downtime expand/migrate/contract migrations with lifecycle features, or adding ruin test fixtures. Triggers - ruin plan, ruin apply, ruin.toml, schema/*.hcl, lifecycle feature, expand migrate contract, replaces, tighten, renamed_from, ruin feature advance, ruin feature set, ruin feature finish, --allow-destructive.
---

# ruin

ruin keeps a database in step with schema files. You describe the **desired** schema in HCL;
`ruin plan` diffs it against the live database and shows the SQL; `ruin apply` runs it. There
are no migration files: the schema files are the source of truth, and the live database is the
state.

## Setup

```bash
cargo install --path crates/ruin-cli      # from the repo; or use target/debug/ruin
```

A project is a `ruin.toml` plus a directory of `.hcl` files:

```toml
project = "tessera"                   # optional: databases record whose they are (below)

[env.dev]
url    = "sqlite://dev.db"           # or postgres://u:p@host/db, mysql://u:p@host/db
schema = "schema"                     # directory of .hcl files (or one file)

[env.dev.features]
comments     = true                   # on/off feature
email_rename = "expand"               # lifecycle feature stage

[env.prod]
url    = "postgres://..."
schema = "schema"
```

Keep passwords out of `ruin.toml` with `${VAR}` in `url`, read from the environment when ruin
connects: `url = "${PROD_DATABASE_URL}"` or `url = "postgres://app:${PG_PASSWORD}@db/app"` (a
value inside a URL must be percent-encoded, so prefer the whole URL in one variable). `$${`
writes a literal `${`. `validate` doesn't need the variables unless the scheme itself comes
from one.

Select an environment with `-e prod` (default `dev`), or bypass the config with
`--url ... --schema ...`.

### Database identity (`project`)

With `project` set, the first apply *claims* the database: `_ruin_meta` records the project and
the environment, plus who last applied (env, `user@host`, the ruin.toml path, time). Later:

- `plan`/`apply` **refuse** a database claimed by another project, or by another environment of
  this one (staging's URL pointing at prod). The error names both. `--reclaim` overrides and
  records the new owner (e.g. after renaming an environment). With `--url` and no `-e`, only the
  project is compared.
- An unclaimed database that already has tables gets a warning on plan; apply claims it.
- Same project and env, but last applied by someone else or from another checkout, and the plan
  drops or rebuilds objects: a `! ... is this the right database?` line naming who and where.
  (Everyone's personal database is `dev`, so this is what catches a URL pointing at a
  teammate's or the shared one.)
- `ruin features --live` lists each env's claim under `Databases:` (`MISMATCH` when wrong).
- Saved plans carry the claim; applying one refuses if the claim changed since.
- No `project`: nothing is checked or recorded (a note if the database has a claim).

Postgres URLs follow libpq `sslmode` (`disable`, `prefer` (default), `require`, `verify-ca`,
`verify-full`, plus `sslrootcert=path`). MySQL URLs take the driver's TLS options
(`root_cert_path=...`, `danger_accept_invalid_certs=true` for self-signed test servers).

## Commands

| Command | Does |
|---|---|
| `ruin plan [-o plan.json] [--non-destructive] [--allow-skip] [--detailed-exitcode] [--reclaim]` | Show changes (and SQL); optionally save the plan. `--detailed-exitcode`: exit 0 no changes, 2 changes, 1 error (CI drift checks). |
| `ruin apply [plan.json] [--auto-approve] [--allow-destructive[=FEATURE,...] \| --apply-non-destructive] [--allow-skip]` | Apply. Refuses data loss unless told how to handle it. A saved plan refuses to run if the database changed since. |
| `ruin dump [--check]` | Print the live schema as HCL (to adopt an existing database). `--check` plans the dump against the same database instead: exit 0 clean, 2 otherwise. |
| `ruin validate` | Check the schema files, including that every lifecycle feature can reach contract. |
| `ruin diff FROM TO --dialect postgres@14` | Plan between two schema files offline (`sqlite`, `postgres`, `mysql`, optional `@version`). |
| `ruin features [--live]` | Every feature in every environment; `--live` adds each database's recorded stage where it differs (`expand (db at off: apply pending)`) and each database's claim. |
| `ruin feature advance NAME [-e ENV] [apply flags]` | Move a lifecycle feature one stage past what the env's database recorded: writes it into ruin.toml, then applies. |
| `ruin feature set NAME VALUE [-e ENV] [apply flags]` | Set a stage (or on/off) in ruin.toml, then apply. ruin.toml is restored if the apply fails or is declined. |
| `ruin feature advance/set ... --plan-only` | Preview the move: plan, checks and the approval it needs (`--allow-destructive=NAME`); nothing applied, ruin.toml unchanged. For pipelines' review step. |
| `ruin feature finish NAME [--yes] [--force] [--check-db]` | Clean up a lifecycle feature once it is at contract everywhere. |

`-F name=value` overrides a feature for one run (`-F comments=off`, `-F email_rename=migrate`).

- `plan` and `apply` refuse schema files that describe no tables, views or enums when the
  database has some (usually a wrong schema path or environment); `--allow-empty-schema`
  overrides.
- On a new SQLite project, `plan` plans from empty without creating the file (a note says
  `apply` will create it). `dump` and other read-only commands error on a missing file.
- `plan --detailed-exitcode` doesn't relax planning: a lifecycle stage skip is still an error
  (exit 1), since apply would refuse it too. Add `--allow-skip` to only report.

## Schema syntax

```hcl
table "users" {
  column "id" {
    type     = bigint
    identity = true                 # auto-increment
  }
  column "email" {
    type = varchar(255)
    null = false                    # columns are nullable unless null = false
  }
  column "status" {
    type    = enum.user_status
    default = "active"              # literals; sql("CURRENT_TIMESTAMP") for expressions
  }
  column "created_at" {
    type    = timestamp             # timestamptz for time zones
    default = sql("CURRENT_TIMESTAMP")
  }

  primary_key { columns = [column.id] }

  index "users_created_idx" { columns = [column.created_at] }
  unique "users_email_key" { columns = [column.email] }
  check "email_has_at" {
    expr = sql("email LIKE '%@%'")
  }
  foreign_key "users_org_fk" {
    columns    = [column.org_id]
    references = [table.orgs.column.id]
    on_delete  = cascade            # no_action, restrict, cascade, set_null, set_default
  }
}

enum "user_status" {
  values = ["active", "suspended"]
}

view "active_users" {
  sql = <<-SQL
    SELECT id, email FROM users WHERE status = 'active'
  SQL
}
```

Names that aren't HCL identifiers (spaces, dots, quotes, leading digits) use index syntax in any
reference: `columns = [column["sel ect"]]`, `references = [table["Order Items"].column["ID"]]`,
`type = enum["Mood"]`. `ruin dump` writes this form when needed. The string form
`references = ["t.c"]` works only when neither name contains a dot.

Types: `smallint int bigint real double decimal(p,s) varchar(n) char(n) text bool bytes date
time timestamp timestamptz uuid json enum.<name> native("engine_type")`.

Notes per engine:

- SQLite rebuilds tables for most changes, and copies rows across.
- MySQL can't index `text`, `bytes` or `json`. Use `varchar(n)` for anything indexed, unique or
  referenced.
- MySQL commits DDL statement by statement, so a failed apply leaves earlier steps done.
- Enums are native on Postgres, and a generated `CHECK` elsewhere.

## Everyday changes

Edit the HCL, then `ruin plan`, read it, then `ruin apply`. Plan markers: `+` add, `-` drop,
`~` change, `±` rebuild or replace, `?` check. Lines starting with `!` are hazards (DATA LOSS,
table rewrite, may fail).

- **Destructive changes.** Plain `apply` refuses them. `--apply-non-destructive` applies
  everything else and lists what it deferred; `--allow-destructive` applies all;
  `--allow-destructive=email_rename` (repeatable, or comma-separated) approves only the changes
  labelled with that lifecycle feature, and still refuses any other data loss in the plan.
- **Instant rename:** `renamed_from = "old"` on a table or column, for when no running app
  depends on the old name.
- **On/off features:** `feature "x" { default = false }` plus `enabled = feature.x` on an
  element, for work in progress kept out of some environments.
- **Foreign key names count:** renaming a `foreign_key` block renames the key (Postgres) or
  drops and re-adds it (MySQL, SQLite rebuild). A SQLite key declared without a name matches any.
- **Adopting an existing database:** see below.

## Adopting an existing database

`ruin dump > schema/schema.hcl` writes the live schema as HCL; `ruin plan` should then say "No
changes". `ruin dump --check` is that acceptance test in one go (exit 0 clean, 2 with the residual
plan). Both list on stderr what the dump left unmanaged.

Objects ruin does not model yet (partial, expression or non-btree indexes, partitioned tables,
per-column collations, deferrable or `MATCH FULL` keys, triggers on views, ...) are all reported
at once, and plan/apply refuse until each is listed in an `ignore` block. `dump` writes that block,
with a comment per entry saying why:

```hcl
ignore {
  tables      = ["measurements", "audit_*"]     # globs: * and ?
  views       = ["legacy_report"]
  columns     = ["orders.note"]                 # "<table>.<name>" for everything but tables/views
  indexes     = ["shops.shops_name_hash", "*.tmp_*"]
  constraints = ["shops.shops_region_fk"]       # unique, check, foreign key, primary key
  triggers    = ["v.v_ins"]
}
```

- Ignored objects are left unmanaged: not diffed, never created, changed or dropped. Ignoring a
  table covers its indexes, constraints and triggers. Anything can be ignored, not only what ruin
  can't model (e.g. tables another tool owns).
- What uses an ignored column (an index, constraint, foreign key) is unmanaged too.
- A plan that would harm an ignored object as a side effect is refused, naming it: dropping its
  table or a column it uses, a SQLite table rebuild, dropping or renaming what an ignored view
  reads. Change the object by hand first.
- Declaring an object that an ignore rule also matches is an error.
- A new environment built from the files won't have ignored objects; foreign keys to an ignored
  table only work where that table exists.

## Zero-downtime changes (expand / migrate / contract)

Use these when old and new app versions run at the same time. Declare a lifecycle feature and
move each environment through `off -> expand -> migrate -> contract`, one stage per apply:
`ruin feature advance email_rename -e prod` writes the next stage into ruin.toml and applies it
(`ruin feature set email_rename expand` names the stage instead).

```hcl
feature "email_rename" { lifecycle = true }

# Shorthand: rename (old column derived; backfill, two-way sync, views switched,
# constraints carried over)
column "email_address" {
  type = varchar(255)
  null = false
  replaces {
    column  = column.email
    feature = email_rename
    # using = sql("lower(email)")   transform; then declare the old column yourself
    # carry_constraints = false     don't give the new column the old one's constraints
  }
}

# Shorthand: add NOT NULL to an existing column
column "status" {
  type = text
  null = false
  tighten {
    feature = status_required
    fill    = "draft"
  }
}
```

The long form, for full control:

```hcl
column "email" {
  type  = varchar(255)
  null  = false
  until = email_rename                 # removed at contract
}
column "email_address" {
  type = varchar(255)
  null = false
  from {
    feature    = email_rename.expand   # added at expand
    backfill   = column.email          # or sql("...")
    sync       = "bidirectional"       # or "forward"; sql() needs reverse = sql("...")
    batch_size = 1000
  }
}
```

What each stage does:

- **expand:** adds the new structures. `NOT NULL` is relaxed on both columns, because old and
  new app instances are both writing. Other constraints stay enforced, and they follow their
  columns' stage. Backfills existing rows and installs sync triggers.
- **migrate:** a catch-up backfill.
- **contract:** checks that tightened columns have no NULLs (and refuses otherwise), drops the
  old structures, and switches views to the new columns, keeping the views' output names.
  Needs `--allow-destructive=email_rename` (approves only this feature's drops).
- **finish:** once every environment is at contract, `ruin feature finish email_rename`
  rewrites the files into the final shape (carried constraints and moved foreign keys written
  out). `ruin plan` then shows no changes.

`replaces` carries the old column's constraints over: each unique constraint, index, check
(expression rewritten) and foreign key on `email` gets an equivalent on `email_address`, present
from expand, named by swapping the column name inside the constraint's name
(`users_email_key` -> `users_email_address_key`, else `<name>_<new column>`; cut with a hash
past 63 bytes). Keep declaring the old column's constraints as they are: the old ones go at
contract. Foreign keys in other tables referencing `email` move to `email_address` at contract.
One declared already on the new column is not duplicated. `carry_constraints = false` opts out,
and plans then warn about each constraint that would vanish.

`ruin features` shows where each environment is. Plans label operations `[feature]`, say where
each stage stands (`f: ruin.toml says expand; the database recorded off: applying moves it to
expand`), and what to do next.

## Testing ruin itself

- Shared fixtures live in `fixtures/<name>/`:
  - `from.hcl`, the starting schema;
  - `seed.sql` (optional), rows inserted after `from` is applied;
  - `to.hcl`, the target schema;
  - `check.sql` plus `check.expected` (optional), a query run afterwards and its expected
    output. `check.<dialect>.sql` overrides it where the SQL differs.
- Each fixture is applied and must **converge**: a second plan is empty.
- Register a new fixture in `crates/ruin-testkit/src/lib.rs`, in both `FIXTURES` and
  `fixture_tests!`. A guard test fails otherwise.
- Behaviour beyond from/to (lifecycle stages, app writes in between) goes in a testkit function
  plus an entry in `fixture_tests!`.
- Commands:
  - `cargo test --workspace` runs SQLite and offline lowering.
  - `scripts/test-postgres.sh [14 ... 18]` and `scripts/test-mysql.sh [8.0 8.4]` run live
    servers in Docker.
- Snapshots (insta): review the diffs, then accept with `INSTA_UPDATE=always`.

Things worth checking in any scenario:

- **Convergence:** plan, apply, then plan again should show "No changes".
- **Data survival:** no row or value lost without a `DATA LOSS` hazard.
- **SQL:** what's shown matches what runs.
- **Errors:** they name the problem and the fix.
- **Lifecycle safety:** each stage stays compatible with both app versions.
