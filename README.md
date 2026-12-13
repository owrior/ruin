# ruin

Declarative, Terraform-style schema management for SQLite, Postgres and MySQL.

You describe the schema you want in HCL files. `ruin plan` compares them with the live database
and shows exactly what it would change, with the SQL; `ruin apply` runs it. There are no
migration files to number, order or squash: the schema files are the source of truth, and the
database is the state.

```hcl
table "users" {
  column "id" {
    type     = bigint
    identity = true
  }
  column "email" {
    type = varchar(255)
    null = false
  }
  column "created_at" {
    type    = timestamp
    default = sql("CURRENT_TIMESTAMP")
  }

  primary_key { columns = [column.id] }

  index "users_email_uq" {
    columns = [column.email]
    unique  = true
  }
}
```

```console
$ ruin plan
ruin will perform the following actions:

#0 + add column posts.published_at
      published_at timestamp
#1 - drop column posts.title
      ! DATA LOSS: drops column posts.title
      lock: write lock on the database: writes wait while it rewrites posts (time grows with the table)

Plan: 1 to add, 0 to change, 1 to destroy.

SQL (sqlite 3.54.1; `-v` shows each statement's locks):

-- #0
ALTER TABLE "posts" ADD COLUMN "published_at" TIMESTAMP;

-- #1
ALTER TABLE "posts" DROP COLUMN "title";

This plan deletes data. `ruin apply` will refuse it unless given --allow-destructive (apply all)
or --apply-non-destructive (skip those changes).
```

## Why

- **One schema, many people.** Several branches change the schema at once without fighting over
  migration numbers. Merging is merging text.
- **Safe by default.** Every plan lists its hazards: data loss, changes that may fail on existing
  rows, the locks each statement takes. `apply` refuses to delete data unless you say so, and
  checks constraints against existing rows before adding them.
- **"No changes" is the proof.** A clean plan means the database matches the files exactly.
  `ruin plan --detailed-exitcode` turns that into a drift check for CI.
- **Zero-downtime changes are built in.** Renames, type changes, new `NOT NULL` columns, table
  splits, table renames and table rebuilds (a new primary key, `int` to `bigint`) run as expand /
  migrate / contract stages, with backfills, dual-write triggers, shadow-table copies and
  compatibility views, so old and new versions of an app can run side by side.
- **Plans are artifacts.** Save a plan with `-o plan.json`, review it, and apply exactly that plan
  later. ruin refuses if the database changed in between.
- **No shadow database.** Planning works from the schema files and the live database alone.

## Install

Pre-built binaries are coming. For now, build from source with Rust 1.89 or newer:

```bash
cargo install --git https://github.com/owrior/ruin ruin-cli
```

All three engines are included by default. To build fewer, use
`--no-default-features --features sqlite` (or `postgres`, `mysql`).

## Quick start

```bash
mkdir myapp && cd myapp
mkdir schema
```

`ruin.toml`:

```toml
[env.dev]
url    = "sqlite://dev.db"
schema = "schema"

[env.prod]
url    = "${PROD_DATABASE_URL}"   # e.g. postgres://user:pass@host/db, mysql://user:pass@host/db
schema = "schema"
```

Put the `users` table above in `schema/users.hcl`, then:

```bash
ruin plan            # show what would change
ruin apply           # apply it (asks for confirmation)
ruin plan            # "No changes. The database matches the schema."
ruin plan -e prod    # the same files against another environment
```

Already have a database? Adopt it in one step:

```bash
ruin init --from-db postgres://user@host/db
```

This writes `ruin.toml` and the schema files from the live database, then checks they plan
clean against it.

## What it covers

- Tables, columns, primary keys, unique constraints, indexes, foreign keys (including cycles),
  check constraints, views and enums, on all three engines.
- Indexes beyond plain columns, where the engine has them: expression keys, partial indexes
  (`where`), descending keys, `INCLUDE`, Postgres access methods (gin, gist, brin, hash, spgist),
  operator classes and collations, `NULLS NOT DISTINCT`, and MySQL prefix and fulltext indexes.
- Renames (`renamed_from`), so a renamed column keeps its data.
- **Feature flags** (`feature` blocks, `enabled = feature.x`) for schema that is still in
  development, switched on per environment.
- **Lifecycle features** for zero-downtime changes:
  `replaces` (rename or transform a column, or rename a table), `tighten` (add `NOT NULL`),
  `until` (retire a column), moving columns between tables, and `rebuild` (copy a table into a
  new shape through a shadow table, swapped in at contract, with the old copy kept current for a
  rollback until the feature is finished). `ruin feature advance` moves an environment one
  stage on; `ruin feature finish` rewrites the files once every environment is done.
- **Reference data** (`data` blocks) kept in step like the schema.
- **One-off data steps** (`step` blocks) that run once per database, with verification gates.
- **Roles and grants.**
- **Personal dev databases** per checkout (`ruin.local.toml`), and guards against applying to the
  wrong database.
- Postgres specifics: concurrent index builds (unique constraints and primary keys too), `NOT
  VALID` constraints and NOT NULL validated without blocking writes, `lock_timeout` with retries
  so a long transaction can't stall a table behind ruin. MySQL: single-statement check
  replacement, warnings that its DDL isn't transactional. On every engine an apply lock keeps two
  applies apart.

See [`examples/`](examples) for runnable projects, including a column rename done both the long
way and with the shorthand, and a soft-delete rollout.

## Commands

| Command | Does |
|---|---|
| `ruin plan` | Show the changes needed to make the database match the schema files |
| `ruin apply [plan.json]` | Apply a saved plan, or plan and apply in one go |
| `ruin init --from-db URL` | Adopt an existing database |
| `ruin dump` | Print the live schema as HCL |
| `ruin validate` | Check the schema files without touching a database |
| `ruin diff FROM TO --dialect postgres` | Plan between two schema files offline |
| `ruin features` | Show every feature's value in every environment |
| `ruin feature advance/set/finish` | Move a feature through its stages, or clean it up |

`ruin <command> --help` lists every option. The full reference, covering schema syntax,
lifecycle features, data blocks and steps, roles and personal databases, is
[`.claude/skills/ruin/SKILL.md`](.claude/skills/ruin/SKILL.md). It doubles as a skill for
Claude Code, so an agent working in a project that uses ruin knows how to drive it.

## Status

ruin is young (0.1). It has been field-tested in a simulated team of engineers changing one
schema across dev, staging and prod, but not yet in production elsewhere. Supported
engines: SQLite, Postgres 14–18 and MySQL 8.0/8.4. MariaDB is refused rather than
half-supported.

Postgres planning refuses objects ruin doesn't model yet (partitioned tables, exclusion
constraints, deferrable keys and others) unless an `ignore` rule covers them. It also refuses
to plan or apply where a role ruin's role doesn't trust could make it run its code (`CREATE` on
`public` before Postgres 15, an app role owning the tables), unless the role is trusted by name
(`--trust-role`, `trusted_roles`) or, as a last resort, given `--allow-untrusted-roles`: see [`docs/design/security.md`](docs/design/security.md). See [`docs/ROADMAP.md`](docs/ROADMAP.md) for what's done, what's deferred and the
known limitations, and [`docs/design/`](docs/design) for the design of each feature.

## Development

```bash
cargo test --workspace                 # SQLite and offline lowering
scripts/test-postgres.sh [14 ... 18]   # live Postgres in Docker
scripts/test-mysql.sh [8.0 8.4]        # live MySQL in Docker
```

Every fixture in [`fixtures/`](fixtures) is applied on each engine and must converge: a second
plan is empty.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in
ruin by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any
additional terms or conditions.
