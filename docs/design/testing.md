# Testing: `ruin test` and data contracts

Issue #100. Status: **design only**, nothing built. This note proposes `ruin test`, an optional
component for structural tests, SQL tests and app data contracts on throwaway databases, plus a
separate Python package, `ruin-pydantic`, that turns Pydantic models into those contracts and
checks them at runtime. The owner's two priorities shape all of it:

- **Modular.** The core `ruin` binary stays as it is: no Docker client, no JSON Schema
  machinery, no test runner. People who want tests download them.
- **Pydantic contracts are the headline.** "Will this migration break the app that is running?"
  answered before deploy, at every lifecycle stage, against the old and the new app version.

Decisions are summarised first; each section then gives the reasons and the detail. Open
questions for the owner are at the end.

## Summary of decisions

1. **Packaging.** A separate `ruin-test` binary, found by `ruin test` the way git finds
   `git-<name>` (and cargo `cargo-<name>`). No cargo feature on `ruin-cli`. Both binaries are
   built from this workspace at the same version and share the crates (`ruin-core`, `ruin-hcl`,
   the drivers), so they never disagree about what a schema means.
2. **Test files live in `tests/`**, not `schema/`. The core loader errors on unknown blocks
   (`unknown block` in `crates/ruin-hcl/src/lib.rs`), and that is right: a `contract` block in the
   schema directory would break `ruin plan` for everyone without `ruin-test`. `ruin.toml` gets a
   `[test]` section, which core `ruin` already ignores (its `Config` doesn't deny unknown keys).
3. **Contracts are language-neutral**: a `contract` block maps a JSON Schema file to a table, view
   or query, with a direction (`read`, `write`, `both`) and an app version. Pydantic is one
   producer; zod, Go or hand-written JSON Schema work the same way.
4. **Static checks need no database.** They compare the model with the *effective schema* of the
   relation at each lifecycle stage: what an app actually sees, computed by the loader that
   `ruin validate` already runs at every stage (relaxed NOT NULL, derived views, compatibility
   views, sync-filled columns).
5. **One severity rule.** A mismatch where both sides declare a bound and they conflict is an
   **error**; a mismatch where one side declares no bound is a **warning** (`--strict` turns
   warnings into errors). Type families that can't meet, missing columns and nullability are
   errors.
6. **App versions are sides of lifecycle features.** `app "v1" { features = { email_rename =
   old } }`. The old side must hold at off, expand and (while a rollback is allowed) migrate; the
   new side from expand on. The stages come from ruin's own table of which versions run when.
7. **The Python package talks to ruin over a subprocess**, two ways: one-shot `ruin test ...
   --json` (format 1, stable, like `ruin features --json`) and a long-lived `ruin test serve`
   speaking newline-delimited JSON over stdio (protocol 1) for pytest. No Python bindings, no
   network port.
8. **Throwaway databases**: SQLite files in a temp directory, Docker containers ruin-test starts
   and removes, or an admin URL under which each run creates and drops its own database (the same
   model as `ruin-sim --url`). `ruin test` never writes to a `ruin.toml` environment unless it is
   `disposable`.
9. **First slice:** the `ruin-test` binary, the `contract` block, static and lifecycle-static
   checks on SQLite and Postgres, `--json`. No databases, no Python.

## 1. Packaging

### `ruin-test`, found as `ruin test`

`ruin` gains one small, permanent piece: an external subcommand. Clap's
`allow_external_subcommands` hands any unknown subcommand to `main`, which looks for
`ruin-<name>` next to its own executable, then on `PATH`, and `exec`s it (Unix; spawn and
forward the exit code on Windows) with the remaining arguments. Two environment variables go
with it:

- `RUIN_BIN`: the path of the `ruin` that dispatched, so the plugin can call back into the same
  build if it needs to;
- `RUIN_VERSION`: its version, for the compatibility check below.

Global options parsed by `ruin` (`-e`, `--config`, `-F`, `--url`, `--schema`, `-v`,
`--trust-role`, `--allow-untrusted-roles`) are passed through unchanged in front of the
subcommand's own arguments, so `ruin -e staging test contracts` and `ruin test -e staging
contracts` mean the same.

If `ruin-test` isn't installed:

```console
$ ruin test
error: `ruin test` is an optional component that isn't installed.
Install it with one of:
  cargo install --git https://github.com/owrior/ruin ruin-test
  (or download ruin-test from the release page, next to ruin)
```

**Why a binary and not a cargo feature.** The owner wants people to opt in by downloading.

- A cargo feature only reaches people who build from source, and they have to rebuild `ruin` to
  get it. Once pre-built binaries ship (README: "coming"), a feature means either two builds of
  `ruin` or everyone carrying the test machinery. A second binary is one more download and leaves
  `ruin` alone.
- The test component pulls in things that have no place in a tool that applies to production:
  JSON Schema parsing and validation, random data generation, JUnit and GitHub output, a
  process supervisor for Docker. It also changes faster. Keeping it out of `ruin` keeps the
  binary that touches production small and reviewed at its own pace.
- The git/cargo convention is well understood, costs ~40 lines in `ruin-cli` and opens the
  door to other add-ons (`ruin-<name>`) without new design.
- What a feature would give, a single build, is still there for anyone who wants it: the code is
  a library crate (`ruin-test`, with `src/lib.rs` and a thin `src/main.rs`), so a later `test`
  feature on `ruin-cli` could link it in. Not now.

*Rejected:* a cargo feature on `ruin-cli` (above); a separate repository (the two binaries must
move in lockstep with `ruin-core`; one workspace makes that automatic).

### Crates

```
crates/
  ruin-cli/        ruin; gains external-subcommand dispatch, and loses its config code to:
  ruin-project/    NEW: ruin.toml + ruin.local.toml loading, environments, ${VAR} expansion,
                   feature precedence (moved out of ruin-cli/src/main.rs unchanged, so both
                   binaries read projects identically)
  ruin-test/       NEW (lib + bin `ruin-test`): test-file loader, contracts, effective schemas,
                   targets (SQLite/Docker/URL), runner, reporters, `serve`
  ruin-testkit/    unchanged; ruin-test reuses its stage helpers once they move (below)
```

The stage helpers in `ruin-testkit` (`plan_stages`, `apply_stage`, `current_state_for`,
`read_feature_stages`) are the CLI's planning sequence in library form. `ruin-test` needs exactly
that, without the `assert!`s, so they move into `ruin-core` (or `ruin-project`) as
`stage::plan_at` / `stage::apply_at` returning results, and `ruin-testkit` keeps thin asserting
wrappers. The CLI's `walk_steps` moves with them. One implementation of "plan this stage the way
`ruin apply` would" then serves the CLI, the testkit, the simulator and `ruin-test`.

### The Python package: `ruin-pydantic`

On PyPI, pure Python, no compiled parts. It depends on `pydantic>=2.6` and, optionally,
`hypothesis` and `hypothesis-jsonschema` (`pip install ruin-pydantic[hypothesis]`). It finds the
binary through, in order: `RUIN_TEST_BIN`, `ruin-test` on `PATH`, `ruin` on `PATH` (then `ruin
test`). It never bundles a binary in the first version (see open question 2).

It talks to ruin two ways, both subprocesses:

1. **One-shot JSON commands** for CI and the CLI wrapper: `ruin test contracts --json`, `ruin
   test effective --json`. The Python side only parses the output.
2. **`ruin test serve --stdio`** for pytest: a long-lived process holding the throwaway
   databases, speaking newline-delimited JSON requests and responses (below). One process per
   pytest session; databases are created and torn down through it.

*Rejected:* Python bindings (PyO3) — a compiled wheel per platform and Python version, and a
second way to get the Rust code that has to track the first; a local HTTP server — a port to
secure and clean up, for no gain over stdio; Python connecting to Docker itself — two programs
managing the same containers.

### JSON output, format 1

Every command takes `--json`. The rules are those of `ruin features --json` (see
[feature-flags.md](feature-flags.md#7-ruin-features---json-and---env-exports)): a top-level
`format`, fields only added, a breaking change bumps it.

```json
{
  "format": 1,
  "ruin": "0.3.0",
  "protocol": 1,
  "run": { "id": "rt-6f2a91", "targets": ["sqlite", "postgres@17"], "strict": false },
  "results": [
    {
      "kind": "contract",
      "name": "user_v1",
      "app": "v1",
      "target": "postgres@17",
      "stages": { "email_rename": "expand" },
      "status": "failed",
      "findings": [
        {
          "severity": "error",
          "code": "enum_values",
          "direction": "read",
          "field": "status",
          "column": "users.status",
          "message": "the column admits \"archived\"; the model accepts only \"active\", \"suspended\"",
          "fix": "add \"archived\" to the model's Literal before the schema change ships, or move the value in with replaces_values",
          "location": { "file": "tests/contracts.hcl", "line": 3 },
          "schema_location": { "file": "schema/users.hcl", "line": 14 }
        }
      ]
    }
  ],
  "summary": { "passed": 11, "failed": 1, "warnings": 4, "skipped": 0 }
}
```

Finding `code`s are a closed, documented list (`missing_column`, `type_family`, `nullability`,
`width`, `range`, `precision`, `scale`, `enum_values`, `timezone`, `not_null_uncovered`,
`not_writable`, `opaque_check`, `extra_columns`, `row_invalid`, `roundtrip`, ...), so tools can
match on them; `message` and `fix` are for people and may change wording.

### `ruin test serve`, protocol 1

Requests and responses are one JSON object per line on stdin/stdout; logs go to stderr. Every
request has an `id`; every response echoes it with `ok` or `error`. Methods:

| method | params | result |
|---|---|---|
| `hello` | `{ "protocol": [1, 1] }` (range the client speaks) | `{ "protocol": 1, "ruin": "0.3.0", "targets": [...] }` |
| `up` | `{ "target": "postgres@17", "stages": {"email_rename": "expand"}, "fixtures": ["two_users"] }` | `{ "db": "d1", "url": "postgres://ruin_test:...@127.0.0.1:55432/rt_6f2a91_d1", "dialect": "postgres", "version": "17.2" }` |
| `stage` | `{ "db": "d1", "stages": {"email_rename": "migrate"} }` | walks the database there (as `ruin apply --walk`); `{ "plan": "..." }` |
| `effective` | `{ "db": "d1", "relation": "users" }` | the effective relation (columns, logical and physical types, nullability, defaults, checks) |
| `rows` | `{ "db": "d1", "relation": "users", "fields": ["id", "email"], "limit": 1000, "order": "random" }` | `{ "columns": [{ "name": "id", "type": "bigint" }, ...], "rows": [[1, "a@x.io"], ...] }` |
| `insert` | `{ "db": "d1", "relation": "users", "rows": [{...}], "rollback": true }` | `{ "inserted": 1 }` or an error with the engine's message |
| `query` | `{ "db": "d1", "sql": "SELECT ...", "params": [] }` | same shape as `rows` |
| `down` | `{ "db": "d1" }` | `{}` |

Values cross the protocol in one canonical JSON form per logical type (the same canonical forms
data blocks already compare in, `ruin_core::data::canonical`):

| logical type | JSON |
|---|---|
| smallint, int, bigint | number (bigint beyond 2^53 as a string) |
| real, double | number; `"NaN"`, `"Infinity"`, `"-Infinity"` as strings |
| decimal(p,s) | string, `"12.50"` (never a float) |
| bool | `true`/`false` (MySQL `TINYINT(1)` and SQLite 0/1 normalised; anything else is a `row_invalid` finding, not coerced) |
| varchar, char, text, enum | string (char(n) as the engine returns it: padded on Postgres) |
| date, time | `"2026-12-14"`, `"13:45:00.123456"` |
| timestamp | `"2026-12-14T13:45:00.123456"` (no offset) |
| timestamptz | `"2026-12-14T13:45:00.123456Z"` (UTC; read through epoch where the engine returns session time, as `SqlWriter::read_value` already does) |
| uuid | string |
| bytes | `{ "base64": "..." }` |
| json | the JSON value itself |
| native(...) | string, as the engine prints it |

`insert` takes the same forms and writes them through the data-block literal path, so a value
that a data block would refuse (a decimal with more places than the scale) is refused the same
way.

### Versions and compatibility

- **`ruin` and `ruin-test`** come from one workspace, one version number, one release. `ruin-test`
  compares `RUIN_VERSION` with its own: the same `major.minor` (before 1.0: the same minor) is
  required, a patch difference is fine. Otherwise:
  `error: ruin 0.3.1 dispatched to ruin-test 0.2.4; they must share a minor version (the test
  component reads schema files with ruin's own loader). Install ruin-test 0.3.x.`
  Run directly (`ruin-test ...`), it checks nothing: it *is* a full loader.
- **`ruin-pydantic` and `ruin-test`** meet only at the protocol number and the JSON `format`. The
  package declares the protocol range it speaks (`hello`); `ruin-test` serves every protocol from
  the oldest it still supports. A mismatch says which side to upgrade. The package is versioned
  on its own (semver), and its release notes list the protocol range.
- **Test files** follow the schema files' rule: a newer `ruin-test` reads older files; a block it
  doesn't know is an error, never ignored.
- **Exported JSON Schemas** carry `"x-ruin-export": {"tool": "ruin-pydantic", "version":
  "0.1.0", "pydantic": "2.10.3", "mode": "validation", "by_alias": true}`, so a stale or
  differently-exported file is visible in review and in findings.

## 2. Infrastructure: where tests run

### Targets

A *target* is an engine and version to run on. Configured in `ruin.toml`:

```toml
[test]
dir     = "tests"                                  # default
targets = ["sqlite", "postgres@17", "mysql@8.4"]   # default: ["sqlite"]

# A server someone else runs: each run creates (and drops) its own database under it.
[test.target.ci_pg]
url = "${TEST_PG_ADMIN_URL}"                       # postgres://ruin:...@db:5432/postgres

# A Docker image other than the default for the engine.
[test.target.pg_postgis]
image   = "postgis/postgis:17-3.5"
dialect = "postgres@17"
```

`--target` (repeatable) overrides the list for a run: `ruin test --target postgres@14 --target
postgres@18`. Three kinds:

| kind | spelled | database per run | needs |
|---|---|---|---|
| SQLite | `sqlite` | a file in a fresh temp directory | nothing |
| Docker | `postgres@14`..`postgres@18`, `mysql@8.0`, `mysql@8.4`, or `image = ...` | a container per engine version per run, a database per test group | `docker` (or `podman`, `RUIN_TEST_DOCKER=podman`) |
| URL | `[test.target.<name>] url = ...` | `CREATE DATABASE rt_<run>_<n>` under the admin URL | a server and a role that can create databases |

- **SQLite in memory** was considered and dropped: `:memory:` can't be shared between
  `ruin-test` and the Python process, and a file in tmpfs is as fast. The file is the database.
- **Docker** is driven through the `docker` CLI (`docker run -d --rm -p 127.0.0.1::5432 ...`),
  not a Rust Docker client: no new dependency, and podman and remote contexts work. Containers
  get a random password, listen on 127.0.0.1 only, and carry the label `ruin-test.run=<run id>`.
  Postgres runs with `fsync=off`, `synchronous_commit=off`, `full_page_writes=off`; MySQL with
  `--innodb-flush-log-at-trx-commit=0 --skip-log-bin`. The same TLS-off defaults as
  `scripts/test-postgres.sh`; `tls = true` on a target turns TLS on (the live suite's setup), for
  testing the client side.
- **Supported versions** are ruin's own: Postgres 14–18, MySQL 8.0/8.4, the bundled SQLite.
  Anything else is refused before starting a container (MariaDB is refused, as by `ruin`).
- **URL targets** follow `ruin-sim --url`: each run creates its databases, drops them when done,
  keeps them on failure with `--keep-failed` (and names them in the report). Postgres runs the
  trust checks of [security.md](security.md) as usual; a fresh database owned by ruin's role passes
  them unless the server's template is unusual.
- **Speed on Postgres**: a test group's databases come from a template: the schema is applied
  once per stage combination to `rt_<run>_tpl_<stage-hash>`, then each test gets `CREATE DATABASE
  ... TEMPLATE`. MySQL and SQLite rebuild from the fixture (SQLite copies the file).

### The matrix

The matrix is targets × stage combinations × apps. Each test or contract says which stage
combinations it needs (section 3); the runner groups them so each database is walked once
(off → expand → migrate → contract, applying fixtures where the test says) and every test valid
at a stage runs there before the walk goes on. `ruin test --list` prints the matrix without
running it, and `ruin test --list --json` is what CI uses to fan it out (section 8).

### Cleanup

- Containers and databases are removed when the run ends, on success, failure, Ctrl-C (a signal
  handler) or a panic (a drop guard).
- A run killed hard leaves labelled containers. `ruin test clean` removes every container with a
  `ruin-test.run` label whose run is no longer alive (the run id embeds the PID and start time),
  and `rt_*` databases under URL targets older than an hour. Each run does the same for runs older
  than a day at start.
- `--keep` keeps everything and prints how to connect: `kept postgres@17 at
  postgres://ruin_test:...@127.0.0.1:55432/rt_6f2a91_d3 (docker rm -f ruin-test-6f2a91-pg17 to
  remove)`.
- `--reuse` keeps one container per image across runs (`ruin-test-postgres-17`), creating only
  databases per run: the fast local loop.

### Environments, `disposable`, `ruin.local.toml`

- `ruin test` **never writes to a `ruin.toml` environment by default**: every target is a database
  it created. `-e` only chooses whose feature values hold the features a test doesn't set (as
  `ruin validate` does with the environment's stages), and which schema directory to load.
- `ruin test --env-db` runs against the environment's own database instead, and only if that
  environment is `disposable` (the same check as apply's: `ruin.toml`, or `ruin.local.toml` where
  `allow_local_disposable`). Tests write fixtures and walk stages there, exactly what disposable
  promises is fine. Without disposable: `error: ruin test --env-db writes fixtures and moves
  stages; [env.staging] isn't disposable`.
- Contract checks against a live, non-disposable database are read-only and explicit: `ruin test
  contracts --live -e staging` introspects and samples rows with `SELECT` only (section 6).
- `ruin.local.toml` may set `[test] targets` for one checkout (an engineer without Docker sets
  `["sqlite"]`), and the "Local overrides" line names it, as for features. Nothing else under
  `[test]` is local: what CI checks is a team decision. (Open question 5.)

## 3. Test files

### Layout

```
ruin.toml
schema/            the schema, as today
tests/
  fixtures.hcl     fixture blocks
  contracts.hcl    app and contract blocks
  views.hcl        test blocks
  rules.hcl        the rules block
  pipelines/
    daily_revenue.hcl
    daily_revenue/orders.csv
    daily_revenue/expected.csv
contracts/         JSON Schema files (exported by ruin-pydantic, or written by hand)
  v1/User.json
  v2/User.json
```

`ruin-test` loads `schema/` with ruin's loader, then `tests/*.hcl` (recursively) with its own,
which knows `fixture`, `test`, `pipeline`, `rules`, `app` and `contract`. References into the
schema use the schema's own syntax: `table.users`, `view.active_users`, `step.backfill_owners`,
`email_rename.expand`. A reference to something the schema doesn't declare is an error naming
it. `file()` paths are relative to the `.hcl` file, as in data blocks.

### Fixtures: data blocks, reused

```hcl
fixture "two_users" {
  data "orgs" {
    table = table.orgs
    rows  = [{ id = 1, name = "Acme" }]
  }
  data "users" {
    table = table.users
    rows = [
      { id = 1, org_id = 1, email_address = "a@acme.io", status = "active" },
      { id = 2, org_id = 1, email_address = "b@acme.io", status = "suspended" },
    ]
  }
}

fixture "many_orders" {
  requires = [fixture.two_users]          # loaded first
  data "orders" {
    table = table.orders
    rows  = file("data/orders.csv")       # CSV or JSON, as for data blocks
  }
  sql = "UPDATE orders SET placed_at = CURRENT_TIMESTAMP - INTERVAL '1 day' * id"   # optional, after the rows
}
```

(The examples share one schema: `users` with `org_id`, and the `email_address` rename of
section 4.) The `data` block inside a fixture is the schema's data block, parsed by the same code
(`ruin_hcl::data::parse_block`, made public), with one difference: `key` defaults to the
primary key, because a fixture inserts rows once into an empty table rather than converging.
`ref()` works as in schema data blocks (the parent needs a fixture row with that key), CSV and
JSON files too, values are checked against column types the same way, and `bytes` columns are
refused as they are in data blocks (open question 8). `prune` is not allowed.

**Stage-dependent fixtures.** Rows are written in the shape of the stage they are loaded at, and a
column absent at that stage is an error, as for data blocks. A fixture loaded before a feature's
expand names the old columns:

```hcl
fixture "users_at_off" {
  at = { email_rename = off }             # the stage it is written for
  data "users" {
    table = table.users
    rows  = [{ id = 1, email = "a@acme.io" }]   # `email`: the column at off
  }
}
```

A test that uses it loads it at off and walks forward, so the expand backfill and the sync
triggers carry the rows into `email_address`: the fixture tests the migration of its own rows.

### `test`: SQL assertions with expected rows

```hcl
test "active_users_lists_active_only" {
  fixtures = [fixture.two_users]
  query    = "SELECT id, email_address FROM active_users ORDER BY id"
  expect {
    rows = [{ id = 1, email_address = "a@acme.io" }]
  }
}

test "emails_are_unique" {
  fixtures = [fixture.two_users]
  exec     = "INSERT INTO users (id, org_id, email_address) VALUES (3, 1, 'a@acme.io')"
  expect {
    error = "users_email_address_key"     # must fail; the engine's message must contain this
  }
}

test "no_orphan_orders" {
  fixtures = [fixture.many_orders]
  query    = "SELECT o.id FROM orders o LEFT JOIN users u ON u.id = o.user_id WHERE u.id IS NULL"
  expect { empty = true }
}
```

- One of `query` (rows compared) or `exec` (a statement run; then `expect { error }` or
  `expect { changed = 2 }`), then `query` may follow `exec` to look at the result. Each test runs
  in a transaction rolled back afterwards where the engine allows (SQLite and Postgres; MySQL DDL
  can't be rolled back, so tests on MySQL that run DDL get their own database).
- `expect { rows = [...] }` compares canonically per column type, as data blocks do (`9.90` =
  `9.9`, `t` = `true`, timestamptz in UTC). Order matters only if the query has `ORDER BY`; `order
  = "any"` makes it explicit. `rows = file("expected/active.csv")` for long results. `count = 3`,
  `empty = true` and `error = "..."` are the other forms; one per `expect`.
- Values in `query` and `exec` are SQL as written (engine-specific SQL is fine; `query_postgres =
  "..."` / `query_mysql` / `query_sqlite` override per engine, as `check.<dialect>.sql` does for
  ruin's fixtures).

**At which stages a test runs.** By default, at the stages each environment's `ruin.toml`
values give (every feature at its target, what `ruin apply` would build). Two ways to say more:

```hcl
test "active_users_through_the_rename" {
  fixtures = [fixture.users_at_off]
  stages   = { email_rename = [off, expand, migrate, contract] }   # or `all`
  query    = "SELECT id, email_address FROM active_users"
  expect { rows = [{ id = 1, email_address = "a@acme.io" }] }
}

test "old_app_query_still_works" {
  app      = app.v1                        # runs where app v1 may run (section 4)
  fixtures = [fixture.users_at_off]
  query    = "SELECT id, email FROM users WHERE email = 'a@acme.io'"
  expect { count = 1 }
}
```

`query` is written in the shape of the stages it runs at; a test that needs different SQL at
different stages takes a `before` block, exactly like a view's:

```hcl
test "lookup_by_email" {
  stages = { email_rename = all }
  query  = "SELECT id FROM users WHERE email_address = 'a@acme.io'"
  before {
    feature = email_rename.expand          # used below expand, `query` from expand on
    query   = "SELECT id FROM users WHERE email = 'a@acme.io'"
  }
  fixtures = [fixture.users_at_off]
  expect { rows = [{ id = 1 }] }
}
```

### `rules`: structural checks

One `rules` block per project. Each rule is `"error"`, `"warn"` or `"off"`; they run on the
effective schema of every stage combination in the matrix, without a database.

```hcl
rules {
  primary_keys          = "error"   # every table has a primary key
  foreign_key_indexes   = "warn"    # every foreign key's columns lead some index
  unique_nullable       = "warn"    # a unique key over nullable columns (NULLs don't collide)
  timestamps_with_zone  = "warn"    # timestamp columns are timestamptz
  money_not_float       = "error"   # columns named *price*, *amount*, *total* aren't real/double
  text_without_limit    = "off"     # text/varchar without a length
  select_star_views     = "error"   # no SELECT * in views
  enum_as_text          = "off"     # text columns with an IN (...) check that could be an enum
  naming {
    tables  = "^[a-z][a-z0-9_]*$"
    columns = "^[a-z][a-z0-9_]*$"
    indexes = "^[a-z0-9_]+_(idx|key|uq)$"
  }
  allow = ["primary_keys:audit_log", "foreign_key_indexes:orders.orders_user_id_fkey"]
}

# Rules that are queries: one per block, against the test database's catalog.
rule "every_table_has_created_at" {
  severity = "warn"
  query_postgres = <<-SQL
    SELECT c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE n.nspname = current_schema() AND c.relkind = 'r' AND c.relname NOT LIKE '\_ruin%'
      AND NOT EXISTS (SELECT 1 FROM pg_attribute a WHERE a.attrelid = c.oid AND a.attname = 'created_at')
  SQL
  # every row returned is a finding
}
```

The built-in rules run on ruin's schema model, so they are engine-independent and free. `rule`
blocks with SQL need a database and run once per target.

### `pipeline`: load inputs, run transforms, compare outputs

For views, data steps and SQL transforms whose output is the point:

```hcl
pipeline "daily_revenue" {
  input {
    data "orders" {
      table = table.orders
      rows  = file("daily_revenue/orders.csv")
    }
  }
  run = [step.backfill_order_totals]        # data steps, in order (each run as `apply` runs it)
  # or: run_sql = file("daily_revenue/transform.sql")

  output "by_day" {
    query = "SELECT day, revenue FROM daily_revenue ORDER BY day"   # a view over orders
    rows  = file("daily_revenue/expected.csv")
  }
  output "totals_filled" {
    query = "SELECT count(*) AS n FROM orders WHERE total IS NULL"
    rows  = [{ n = 0 }]
  }
}
```

- A `step` in `run` runs with its own rules: `set` steps batch, `verify` is checked, `before`
  steps run ahead of their constraint. This is the way to test a data step before it meets a real
  database. A step attached to a lifecycle stage runs at that stage (the pipeline walks there).
- `ruin test --bless pipelines/daily_revenue` writes the actual output over the expected files
  (like `INSTA_UPDATE=always`), for review in the diff.
- Mismatches print a row diff (`similar`, as ruin's snapshots do):

```console
pipeline daily_revenue on postgres@17: output by_day differs
   day         revenue
   2026-12-01  120.00
-  2026-12-02   80.00
+  2026-12-02   79.99
   2026-12-03  310.50
  (1 of 3 rows differ; expected: tests/pipelines/daily_revenue/expected.csv)
```

## 4. The `contract` block

### Syntax

```hcl
app "v1" {
  description = "api 1.x, live in prod"
  features    = { email_rename = old }     # old | new, per lifecycle feature
}

app "v2" {
  features = { email_rename = new }
}

contract "user_v1" {
  schema    = file("../contracts/v1/User.json")   # JSON Schema; validation mode for reads
  # schema  = { read = file("...User.json"), write = file("...User.serialization.json") }
  # definition = "#/$defs/User"                   # when the file bundles several models
  relation  = table.users                         # table.x | view.x | query (below)
  direction = both                                # read | write | both
  app       = app.v1

  field "id"        { write = false }             # server-assigned (identity): never written
  field "email"     { column = "email" }          # where the field and column names differ
  field "is_admin"  { computed = true }           # not stored: neither read nor written
  exclude = ["password_confirm"]                  # not part of the contract at all

  select = fields                                 # fields | all (what the app's SELECT reads)
  # stages = [email_rename.off, email_rename.expand]   # override the stages `app` implies
  # strict = true                                       # warnings fail this contract
}
```

| attribute | meaning |
|---|---|
| `schema` | A JSON Schema (draft 2020-12, what Pydantic emits; draft 7 accepted). One file for both directions, or `{ read, write }`: reads compare the *validation* schema (what the model accepts), writes the *serialization* schema (what `model_dump` produces). |
| `definition` | A JSON pointer into a bundle (`#/$defs/User`). |
| `relation` | `table.<t>` or `view.<v>`, named as in the files (the **final shape**, like every name in ruin); ruin resolves the name the app sees at each stage (a renamed table's compatibility view, say). Or `query = "SELECT ..."` instead, read only. |
| `direction` | `read`: rows the app loads must validate. `write`: values the app sends must be storable. `both`. |
| `app` | The app version the model belongs to (an `app` block). Without it: the app as the files describe it now, checked at every environment's stages. |
| `field "<name>"` | Per field: `column` (the column it maps to, when the property name differs: aliases, ORM names), `write = false` (never written: identity, server timestamps), `read = false`, `computed = true` (both false: Pydantic `computed_field`), `nullable_ok = true` (accept a nullable column for a required field: the app filters NULLs itself), `allow = ["width"]` (silence finding codes for this field). |
| `exclude` | Fields left out entirely. |
| `select` | `fields`: the app selects the model's columns (default). `all`: the app selects every column (`SELECT *`, ORM loading the whole row), so columns the model doesn't declare matter when the model forbids extra fields. |
| `stages` | Explicit stage list, overriding what `app` implies. |
| `strict` | This contract's warnings fail it. |

**`app` blocks** name an app version once, for every contract and test of that version. Its
`features` map says, per lifecycle feature, whether this version is the **old** or the **new**
one. Stages follow from ruin's own table (SKILL "Which app versions may run at each stage"):

| side | stages checked |
|---|---|
| `old` | off, expand, and migrate **when a rollback from migrate is allowed** for the feature (every pair bidirectional, or a feature without pairs: what `lifecycle::refusals` already decides): the old version can come back there |
| `new` | expand, migrate, contract |

Features an `app` doesn't list are held at the environment's stage, one check per environment
(`-e` limits it), the same way `ruin validate` holds the other features. An `app` listing two
features checks the product of their stages, minus combinations `requires` forbids.

**Query contracts** are read-only. Statically, the output columns are resolved through ruin's
view machinery (`views::output_names` and the column resolver used for derived views); columns
whose type can't be resolved (expressions, functions) are reported as `opaque` and checked only
against a database (section 6).

```hcl
contract "order_summary" {
  schema    = file("../contracts/v2/OrderSummary.json")
  query     = <<-SQL
    SELECT o.id, o.total, u.email_address AS customer_email
    FROM orders o JOIN users u ON u.id = o.user_id
  SQL
  direction = read
  app       = app.v2
}
```

### Example: a v1 → v2 model across a column rename

The schema (final shape, as usual):

```hcl
feature "email_rename" { lifecycle = true }

table "users" {
  column "id" {
    type     = bigint
    identity = true
  }
  column "email_address" {
    type = varchar(255)
    null = false
    replaces {
      column  = column.email
      feature = email_rename
    }
  }
  column "status" {
    type    = enum.user_status
    null    = false
    default = "active"
  }
  primary_key { columns = [column.id] }
  unique "users_email_key" { columns = [column.email] }
}
```

The two app versions' models:

```python
# api 1.x (deployed)                      # api 2.x (this branch)
class User(BaseModel):                    class User(BaseModel):
    id: int | None = None                     id: int | None = None
    email: EmailStr = Field(max_length=255)   email_address: EmailStr = Field(max_length=255)
    status: Literal["active", "suspended"]    status: Literal["active", "suspended"] = "active"
```

The contracts:

```hcl
contract "user_v1" {
  schema    = file("../contracts/v1/User.json")
  relation  = table.users
  direction = both
  app       = app.v1                     # email_rename = old: off, expand, migrate
  field "id" { write = false }
}

contract "user_v2" {
  schema    = file("../contracts/v2/User.json")
  relation  = table.users
  direction = both
  app       = app.v2                     # email_rename = new: expand, migrate, contract
  field "id" { write = false }
}
```

What the checks see:

| stage | `user_v1` (field `email`) | `user_v2` (field `email_address`) |
|---|---|---|
| off | `users.email varchar(255) NOT NULL`: ok | not checked (v2 doesn't run at off) |
| expand | `users.email varchar(255)`, NOT NULL relaxed, **filled by sync from `email_address`**: read ok (the new version's inserts get `email` from the trigger); write ok | `users.email_address`, relaxed, filled by sync from `email`: ok |
| migrate | as expand; checked because the rename's sync is bidirectional, so a rollback to expand is allowed | as expand |
| contract | not checked (v1 must be gone) | `users.email_address varchar(255) NOT NULL`: ok |

Had the rename been written as `renamed_from = "email"` (instant, no lifecycle), there is no
feature for `app.v1` to be old on; an unversioned `user_v1` contract (the deployed app, checked at
every environment's stages) fails at once:

```console
$ ruin test contracts
contract user_v1 (relation users, read+write) on postgres@17, env prod
  FAILS  field email: no column users.email at this shape (schema/users.hcl:8 renames it to
         email_address with renamed_from)
         The app that reads and writes `email` breaks the moment this applies. Rename with a
         lifecycle feature so both run side by side:
           replaces { column = column.email, feature = email_rename }
```

### Example: a table rename

With `table "accounts" { replaces { table = table.users, feature = rename_users } }`, a v1
contract names the final shape, `relation = table.accounts`, and `app = app.v1` (`rename_users =
old`). ruin resolves it to the table `users` at off and to the **compatibility view** `users` at
expand and migrate, with that view's limits: through it, the write check knows SQLite's `INSTEAD
OF` triggers report 0 changed rows and refuse UPSERT, and reports
`not_writable` findings as warnings for those (`RETURNING` doesn't work on SQLite through the
view: an ORM relying on it to read back the id breaks). The limits are the ones
[table-replaces.md](table-replaces.md#limits-of-the-view) lists; the effective schema carries them.

## 5. Static contract checks

### What "compatible" means

Each field and its column have a *domain*: the set of values each side accepts.

- **read**: every value the column can hold must be accepted by the field:
  `column domain ⊆ field domain`. The column's domain is its type, narrowed by NOT NULL, CHECK
  constraints ruin can read (below), enum values and the engine's enforcement.
- **write**: every value the model can produce (serialization schema) must be storable *and
  read back unchanged*: `field domain ⊆ column domain`, plus round-trip: the stored value
  converts back to the same Python value (rounding, time zones and precision lose that).

**Severity.** Domains are compared bound by bound (length, range, digits, scale, values, null):

- **error** when both sides declare the bound and they conflict (`max_length=300` into
  `varchar(255)`), when the families can't meet (string into integer), when a field has no
  column, when nullability conflicts, and when an enum's value sets conflict;
- **warning** when one side declares no bound at all (`str` with no `max_length` into
  `varchar(255)`: values over 255 fail, but nothing says they occur);
- nothing when the domains nest.

`--strict` or `strict = true` makes warnings fail. `allow = ["width"]` on a field silences a code
for that field, with the reason in a comment, the way `ignore` entries carry one.

### CHECK constraints ruin understands

Checks are parsed with sqlparser (already a dependency) and recognised when they bound one
column with literals: `c >= 0`, `c > 0 AND c <= 100`, `c BETWEEN 1 AND 5`, `c IN ('a', 'b')`
(the same shape `~ widen check` recognises), `length(c) <= 80` / `char_length(c)`, `c <> ''`,
`c IS NOT NULL`, ANDed together. Others are *opaque*: for reads they only narrow, so they are
ignored; for writes the column may refuse values the model allows, so each opaque check gives one
`opaque_check` warning per contract (not per field) naming it, and the database-backed write check
(generated instances) is what covers it.

### JSON Schema hints Pydantic doesn't emit

Pydantic's JSON Schema leaves out what the checks need most: `Decimal` digits and places, and
whether a `datetime` is aware. JSON Schema allows extra keywords, so `ruin-pydantic` adds them
(and any producer may):

| keyword | on | meaning |
|---|---|---|
| `x-ruin-decimal: {"max_digits": 12, "decimal_places": 2}` | Decimal fields | the `max_digits` / `decimal_places` constraints |
| `x-ruin-tz: "aware" \| "naive" \| "any"` | `format: date-time` | `AwareDatetime`, `NaiveDatetime`, plain `datetime` |
| `x-ruin-int: "strict-bool"` | integer fields | the field refuses `bool` (strict int) |
| `x-ruin-float: {"allow_inf_nan": false}` | number fields | Pydantic's `allow_inf_nan` |
| `x-ruin-strict: true` | the model | `model_config["strict"]`: no lax coercion on read |
| `x-ruin-export: {...}` | the root | how the file was made (section 1) |

Without them, decimals compare by type only and datetimes are treated as `any`, with a note saying
so once per contract.

### Type mapping

The column side is ruin's logical type and what each engine stores
(`render_type` in each dialect): `bool` is `boolean` / `TINYINT(1)` / `BOOLEAN`; `uuid` is `uuid` /
`CHAR(36)` / `UUID`; `timestamptz` is `timestamptz` / `TIMESTAMP` / `TIMESTAMPTZ`; `json` is `json`
/ `JSON` / `JSON` (jsonb through `native("jsonb")`); enums are a native type on Postgres and text
with a generated check on MySQL (`VARCHAR(255)`) and SQLite (`TEXT`). SQLite stores by affinity:
lengths are not enforced and `decimal` is stored as INTEGER or REAL.

"PG / My / Lite" columns say how each engine behaves where it differs; "read" and "write" give
what is checked and the severity.

| Pydantic | JSON Schema | compatible columns | read | write | PG / My / Lite |
|---|---|---|---|---|---|
| `int`, `conint(ge, le, gt, lt)` | `type: integer`, `minimum`, `maximum`, `exclusiveMinimum`, `exclusiveMaximum` | `smallint` (±2^15), `int` (±2^31), `bigint` (±2^63), `decimal(p,0)` | column range (type ∩ checks) ⊆ field bounds. Field `ge=0` on a column with `CHECK (c >= 0)`: ok; without the check: warning; with `CHECK (c >= -1)`: error | field bounds ⊆ column range. Unbounded `int` into `int`/`smallint`: warning (`2147483648` fails); into `bigint`: ok (Python ints past 2^63 are not worth a warning; `--strict` still doesn't flag it) | SQLite doesn't enforce `smallint`/`int` widths: write width findings become notes there, reads assume 64-bit |
| `bool` | `type: boolean` | `bool` | ok. Raw-driver reads on MySQL return `0`/`1`: lax models accept them, `x-ruin-strict` models don't (warning, unless reads go through ruin, which normalises) | ok | My: `TINYINT(1)` holds -128..127; a `2` written by another writer fails validation: warning on MySQL unless `CHECK (c IN (0, 1))`. Lite: any value; same warning |
| `float` | `type: number` | `real`, `double` | `double` ok; `real` ok; `decimal(p,s)` → float: warning (precision: `0.1` is not exact) | into `double`: ok; into `real`: warning (32-bit rounding breaks round-trip); into `decimal(p,s)`: warning (rounded to `s` places). `allow_inf_nan` (Pydantic's default) into MySQL: warning (MySQL refuses NaN/Infinity) | |
| `Decimal`, `condecimal(max_digits, decimal_places)` | `anyOf [number, string]` + `x-ruin-decimal` | `decimal(p,s)` | needs `max_digits ≥ p` and `decimal_places ≥ s` (when declared): error otherwise; `max_digits - decimal_places ≥ p - s` | needs `max_digits ≤ p`, `decimal_places ≤ s`: error otherwise (PG rounds extra places silently, MySQL rounds with a warning: either way the round-trip fails); undeclared: warning | Lite: stored as REAL: warning on every decimal contract (reads return binary floats: `Decimal("0.1000000000000000055511151231257827")` fails `decimal_places=2`) |
| `str`, `constr(max_length, min_length, pattern)` | `type: string`, `maxLength`, `minLength`, `pattern` | `varchar(n)`, `char(n)`, `text`, enum (as a string) | `varchar(n)` into `max_length=m`: error if `m < n`; `text` into `max_length`: warning. `min_length`/`pattern`: warning unless a check bounds it (regex checks are opaque: never compared) | `max_length=m` into `varchar(n)`: error if `m > n`; no `max_length`: warning; into `text`: ok. Into an enum column: warning (the check refuses other strings) | PG: `char(n)` returns values space-padded to `n` (a `pattern` without trailing spaces fails: warning). My: `VARCHAR` without a length in the files is `VARCHAR(255)`. Lite: lengths not enforced: write width findings are notes |
| `datetime` | `type: string, format: date-time` + `x-ruin-tz` | `timestamp`, `timestamptz` | `aware` from `timestamp`: error (naive values); `naive` from `timestamptz`: error; `any`: ok, with a note that values mix | `aware` into `timestamp`: error (PG drops the offset, storing the wall-clock time); `naive` into `timestamptz`: warning (read in the session's time zone); `any`: warning | My: `timestamptz` is `TIMESTAMP`: range 1970-01-01 to 2038-01-19 (write: warning), and drivers return it naive in the session zone (raw-driver reads of `aware` models: error; reads through ruin are UTC). My: `DATETIME`/`TIMESTAMP` without fractional seconds: microseconds are rounded (write: round-trip warning). Lite: stored as text as written |
| `date` | `format: date` | `date` | ok; from `timestamp`: error (type family) | ok | |
| `time` | `format: time` | `time` | ok | aware `time` into `time`: warning | |
| `UUID` | `format: uuid` | `uuid` | ok | ok | My (`CHAR(36)`), Lite: any string can be stored, so reads: warning unless a check bounds it; `str` field from `uuid` column: ok |
| `bytes` | `format: binary` | `bytes` | ok (`maxLength` vs nothing: warning) | ok | |
| `Enum`, `Literal[...]` | `enum: [...]` / `const` (via `$defs`) | enum, `varchar`/`text` with `CHECK (c IN (...))` | column values ⊆ model values, else error naming the extra values; unbounded `text`: warning | model values ⊆ column values, else error | IntEnum / `Literal[1, 2]`: int columns with an `IN` check |
| `list[X]`, `tuple`, `set` | `type: array, items` | `json`; Postgres arrays (`native("text[]")`) | `json`: contents unknown statically: note (runtime reads check them); array: items' type as above | `json`: ok; array: items' type | My/Lite: no arrays |
| `dict[str, X]`, nested model | `type: object`, `$ref` | `json` | as lists | ok | a nested model on a non-json column: error (`type_family`), unless its fields are mapped with `field "address.city" { column = "city" }` (open question 7) |
| `X \| None`, `Optional[X]` | `anyOf [X, {type: null}]` | nullable column | nullable column into a non-optional field: **error** (`nullability`), unless `nullable_ok` | optional field into a NOT NULL column: **error** (`None` is sent as NULL), unless the field is `write = false` | |
| field default | not in `required`, `default` | — | a field with a default whose column is missing: ok (the default fills it; a note) | NOT NULL columns without a default, identity or generated expression, not covered by any written field: **error** (`not_null_uncovered`: the insert fails). Field default ≠ column default: note | |
| `ge`/`le`/`gt`/`lt` | `minimum` etc. | CHECK | see `int`; also applies to `float`, `Decimal`, dates | | |
| `multiple_of` | `multipleOf` | — | warning (no SQL counterpart is recognised) | ok | |
| `computed_field` | `readOnly: true` (serialization schema only) | — | not compared (computed by the model) | never written | |
| `extra="forbid"` | `additionalProperties: false` | — | with `select = all`: columns the model doesn't declare make every row fail: **error** (`extra_columns`), listing them | — | |

Columns the model doesn't mention are otherwise fine for reads (the app selects its fields) and for
writes as long as `not_null_uncovered` holds. Generated columns and columns the effective schema
marks read-only (a derived cast column in a view) are `not_writable` if a field writes them.

### Output

```console
$ ruin test contracts
Contracts (static; postgres@17, sqlite; env dev):

contract user_v2 (users, read+write, app v2)
  expand    ok
  migrate   ok
  contract  ok

contract order_v2 (orders, write, app v2)
  contract  FAILS
    ! width      field note (str, max_length=2000) -> orders.note varchar(500)
                 the model allows 2000 characters; postgres refuses more than 500
                 (tests/contracts.hcl:31, schema/orders.hcl:12)
    ! precision  field total (Decimal, max_digits=12, decimal_places=4) -> orders.total decimal(12, 2)
                 postgres rounds the 3rd and 4th places: what the app wrote isn't what it reads
    ~ width      field reference (str) -> orders.reference varchar(64)
                 the model sets no max_length; values over 64 characters fail (warning)
  sqlite: same, except width is a note (sqlite doesn't enforce varchar lengths) and
    ~ precision  orders.total is decimal on sqlite: stored as REAL, reads return binary floats

2 contracts, 1 failed (2 errors, 2 warnings). --strict would fail on warnings too.
```

`!` is an error and `~` a warning, matching the `!` hazard lines in plans.

## 6. Lifecycle contract checks

### The effective schema of a relation

For each stage combination in a contract's matrix, `ruin-test` loads the schema with the stages as
overrides, as `validate_stages` in `ruin-cli` already does for `ruin validate`
(`ruin_hcl::load(path, overrides)`). The `Loaded` result is the database ruin would build at that
stage, and already contains what contracts care about:

- columns relaxed to nullable at expand and migrate, defaults absent while a copy runs
  (`Loaded.schema`);
- derived views at every stage (final-shape views read the stand-in before expand, cast
  columns, cross-table subqueries) and `before` blocks;
- compatibility views of renamed tables (derived into the desired schema at expand and migrate,
  [table-replaces.md](table-replaces.md#the-view-in-ruins-model));
- the pairs and their sync mode (`Loaded.pairs`), backfills, column moves, carried constraints,
  enum values admitted at each stage (`replaces_values` admits both at expand).

A new module, `ruin_test::effective` (or `ruin_core::effective` if the CLI later wants it for
`ruin explain`), turns that into one **effective relation** per name: what an app sees.

```rust
pub struct EffectiveRelation {
    pub name: String,                 // as the app names it at this stage ("users")
    pub kind: RelationKind,           // Table | View | CompatibilityView { of } | Query
    pub columns: Vec<EffectiveColumn>,
    pub write_limits: Vec<String>,    // e.g. SQLite compatibility view: no UPSERT, no RETURNING
}

pub struct EffectiveColumn {
    pub name: String,
    pub ty: LogicalType,              // ruin's type
    pub physical: String,             // dialect.render_type(ty), e.g. "TINYINT(1)"
    pub nullable: Nullability,        // NotNull | Nullable | Relaxed { filled_by: Option<Fill> }
    pub default: Option<DefaultSource>, // Literal | Expr | Identity | Generated | SyncTrigger { from }
    pub domain: Domain,               // bounds from type, checks, enum values (per engine)
    pub writable: Result<(), String>, // derived cast columns, generated columns
    pub origin: Origin,               // file:line of the column / view declaration
}
```

Two pieces need care:

- **Sync-filled columns.** At expand, `email` is relaxed (nullable) because both versions write,
  but a bidirectional pair fills it from `email_address` on every insert and update. The
  effective column says `Relaxed { filled_by: Sync { from: "email_address" } }`. A read contract
  of the old version doesn't get a `nullability` error for it *if* the new version's write
  contract (when there is one) makes `email_address` required; otherwise it gets a warning
  explaining which writer could leave it NULL. With `sync = "forward"` the old column is filled
  only from the new one's writes, the same rule; with `"none"` it isn't filled: error.
- **Engines.** Domains are per dialect (MySQL's `TINYINT(1)`, SQLite's affinity), so the effective
  relation is computed once per stage per target dialect. Static checks run for every engine in
  `[test] targets` (or `dialect` on environments) without starting anything.

### Which stages, which model

Per contract: the `app`'s side per feature (section 4) gives the stages; other features hold at
each environment's values (`-e` limits it); `requires` prunes combinations. A failure is reported
as what it means:

```console
contract user_v1 (users, read, app v1) on mysql@8.4
  migrate (email_rename)  FAILS
    ! enum_values  field status (Literal["active", "suspended"]) reads users.status
                   from migrate, status_rename turns writes of "active" into "enabled" and
                   rewrites the rows (enum account_status, replaces_values, schema/users.hcl:31)
                   app v1 can run at migrate only if a rollback from migrate is allowed, and it
                   would read "enabled". Either:
                     - make v1 read both values (deploy that before expand), or
                     - put status_rename after email_rename: requires = [feature.email_rename.contract]
```

This is the guarantee the issue asks for: **a schema change that would break the contract of an
app version still able to run at some stage fails before anything is deployed**, by the same
loader `ruin apply` plans with, so the check and the apply can't disagree about the stage.

How it fits with planning: the effective schema is the *desired* schema at the stage, not a plan.
Plans add nothing an app can see that the desired schema doesn't already say, except the transient
state *during* an apply (a column added before its backfill commits). That window is what
[view-switching.md](view-switching.md) already handles for views; for tables, a contract reading a
column added at expand sees NULLs until the backfill ends. The read check states that once per
column added at expand by a batched backfill (a note, not a finding), since it can't be fixed by
the model.

### The database-backed variant

`ruin test contracts --db` runs the same checks against real databases, per target:

1. Create a database, apply the schema at the first stage of the contract's matrix, walk forward
   (the `--walk` sequence, through the shared `stage::apply_at`), loading fixtures where the
   contract's tests say.
2. At each stage, **introspect** the relation and compare it with the effective relation computed
   statically. A difference is a bug in ruin (the static model is wrong), reported as such
   (`internal: effective schema differs from the database at expand: users.email nullable (static)
   vs NOT NULL (postgres)`). The same comparison runs in ruin's own testkit for every lifecycle
   fixture, so the static check stays honest.
3. Check the contract against the introspected relation, which knows what static checks can't:
   the types a query's expressions produce, a view's column types as the engine computed them,
   MySQL's actual `VARCHAR` lengths.
4. **Read rows**: fixture rows (default), a random sample (`--sample 1000`) or all
   (`--sample all`), fetched through the `rows` path (typed canonical JSON), validated against the
   JSON Schema in Rust (`jsonschema` crate). Each failing row is a `row_invalid` finding with its
   primary key and the JSON Schema error path. This is the language-neutral runtime check; Pydantic
   validators come from the Python side (section 7).
5. **Write rows** (`--generate 200`): instances generated from the serialization schema in Rust
   (a small generator over the keywords ruin understands: types, bounds, lengths, enums, formats,
   nullability; `pattern` only for simple character classes, else skipped with a note), inserted
   in a rolled-back transaction, read back, compared: insert failures are `write_failed`, changed
   values `roundtrip`. The Python side does this better with hypothesis (section 7); the Rust
   generator exists so zod or Go users get write checks too.

Against a live environment: `ruin test contracts --live -e staging [--sample 1000]` runs steps 3
and 4 only, read-only (`SELECT` and catalog reads, in a read-only transaction where the engine has
one, with `statement_timeout` / `max_execution_time` of 30 s per query), against the environment's
database at the stage it recorded. Useful to answer "would v2 read today's staging rows?" before
moving staging on. It never applies, walks or loads fixtures.

## 7. The Pydantic plugin (`ruin-pydantic`)

### Configuration and discovery

In `pyproject.toml`:

```toml
[tool.ruin]
project = "."                     # where ruin.toml is (default: walk up from pyproject.toml)
contracts_dir = "contracts"       # where exported JSON Schemas go
by_alias = true                   # model_json_schema(by_alias=...) and model_dump(by_alias=...)

[tool.ruin.models]
# Explicit: name -> import path. The name is the file name under contracts/<version>/.
User         = "myapp.models:User"
Order        = "myapp.models.orders:Order"
OrderSummary = "myapp.reports:OrderSummary"

# Or discovery: every BaseModel subclass *defined* (not imported) in these modules,
# named <Class>; a clash between modules is an error naming both.
[tool.ruin.discover]
modules = ["myapp.models"]
exclude = ["*Create", "*Patch"]   # globs on class names
```

Explicit lists are the recommendation: the contract files' names are a public interface, and
discovery makes them change when someone moves a class. Discovery is for getting started.

### Export

```console
$ ruin-pydantic export                 # writes contracts/current/<Name>.json (+ .serialization.json)
$ ruin-pydantic export --check         # CI: fails if the committed files are stale
$ ruin-pydantic snapshot v1            # copies contracts/current to contracts/v1, read-only from now on
```

- For each model: `Model.model_json_schema(mode="validation", by_alias=...)` to `<Name>.json`,
  and `mode="serialization"` to `<Name>.serialization.json` when the two differ (computed fields,
  serializers, `Decimal` as string). The HCL then says `schema = { read = file(...json), write =
  file(...serialization.json) }`; `ruin-pydantic scaffold` prints contract blocks for every model
  whose name matches a table (`User` → `users`), to paste and edit.
- The exporter walks each model's fields (`model_fields`, `FieldInfo.metadata`) and adds the
  `x-ruin-*` keywords of section 5 (`Decimal` constraints from `annotated_types`/`pydantic`
  metadata, `AwareDatetime`/`NaiveDatetime`, `Strict`, `allow_inf_nan`), with a
  `GenerateJsonSchema` subclass so nested models get them too.
- Output is deterministic (sorted keys, two-space indent, newline at the end) so `--check` and
  review diffs are meaningful.

**Old versions.** The deployed app's models are code from another commit. Rather than import old
code, the contract for v1 is the JSON exported *when v1 was current*: before changing the models,
`ruin-pydantic snapshot v1` freezes `contracts/current` as `contracts/v1`. The v1 contracts then
need no Python at all, static or database-backed (JSON Schema reads in Rust, generated writes).
What is lost is v1's custom validators (below). `snapshot --from-ref v1.4.0` (export from a git
ref in a temporary worktree, which needs that version's dependencies importable) is a later slice.

### Runtime read checks

```python
from ruin_pydantic import check_reads

report = check_reads(db, User, relation="users", sample=1000)   # db: from the pytest fixture
assert report.ok, report.explain()
```

- Rows come through `serve`'s `rows` method (typed canonical JSON) and are converted to the Python
  values a typical driver returns, using the column types in the response: `timestamptz` → aware
  `datetime` in UTC, `timestamp` → naive, `decimal` → `Decimal`, `bool` → `bool`, `uuid` →
  `UUID`, `bytes` → `bytes`, `json` → parsed. Then `Model.model_validate(row, strict=...)` in
  Python mode, with the model's own `strict` setting. Only the fields' columns are fetched
  (`select = fields`), mapped back through `field { column = ... }` and aliases.
- `fetch="driver"` instead connects with the target's URL through the user's own driver
  (`psycopg`, `pymysql`, `sqlite3`, or a SQLAlchemy engine passed in) and validates what it returns
  untouched: slower to set up, but it shows exactly the driver's quirks (MySQL's naive `TIMESTAMP`,
  `TINYINT` as `int`, SQLite's text datetimes), which is what the app sees.
- `sample=` takes `"fixtures"` (only fixture rows; the default under pytest), a number (random
  sample: `ORDER BY random()` on small tables, `TABLESAMPLE` on large Postgres ones) or `"all"`.
- Failures carry the row's primary key, the field, the value and Pydantic's message:

```console
read check User <- users (postgres@17, email_rename=expand): 2 of 40 rows fail
  users[id=17] email: value is not a valid email address: An email address must have an @-sign.
               (value 'legacy-import' written before validation existed)
  users[id=31] status: Input should be 'active' or 'suspended' (value 'archived')
```

This is where custom validators (`field_validator`, `model_validator`, `EmailStr`) are checked:
the static checks never see them.

### Write checks with hypothesis

```python
from ruin_pydantic import check_writes

report = check_writes(db, User, relation="users", examples=200)
```

- Instances are generated with `hypothesis-jsonschema`'s `from_schema` over the *validation*
  schema, then `Model.model_validate`d (instances a custom validator refuses are dropped with
  `hypothesis.assume`; if over 90% are dropped, the check says so instead of passing on a handful).
  Each survivor is `model_dump(mode="json", by_alias=..., exclude=<computed and write=false
  fields>)`, sent through `insert` (rolled back), read back with `rows`, re-validated and compared
  with the original instance.
- Findings: the insert failed (`write_failed`, with the engine's message and the shrunk example
  hypothesis found), or the value came back different (`roundtrip`: `Decimal('1.005')` stored as
  `1.01`, an aware datetime that came back naive, microseconds lost on MySQL).
- `st.register_type_strategy` and `from_schema(..., custom_formats=...)` hooks are passed through
  for formats hypothesis-jsonschema doesn't know (`email`).
- The hypothesis example database goes in `.hypothesis/` as usual, so failures replay.

### The pytest plugin

Registered through the `pytest11` entry point, active once the package is installed.

```python
# conftest.py: nothing needed; options in pyproject.toml:
# [tool.ruin.pytest]
# targets = ["sqlite", "postgres@17"]     # default: ruin.toml's [test] targets
```

Fixtures and markers:

- `ruin_db` (function scope, a factory): `ruin_db(stage={"email_rename": "expand"},
  fixtures=["two_users"], target=None)` returns a `RuinDb` with `.url`, `.sqlalchemy_url`,
  `.dialect`, `.rows(...)`,
  `.query(sql)`, `.insert(...)`, `.advance(stage=...)` (walk on), `.effective(relation)`. Each call
  gets its own database (Postgres: from a template), dropped after the test.
- `ruin_server` (session scope): the `serve` process and its containers; started on first use.
- `@pytest.mark.ruin_app("v2")`: parametrizes the test over every stage combination where app v2
  runs (from the `app` block) and every target; the test receives the combination as the
  `ruin_stages` fixture (a dict for `ruin_db(stage=...)`). Test ids read
  `test_user_contract[postgres@17-email_rename=expand]`.
- `@pytest.mark.ruin_stages(email_rename=["off", "expand"])`: explicit stages instead.
- Command-line: `pytest --ruin-target postgres@17`, `--ruin-keep` (keep databases of failed tests,
  printing their URL), `--ruin-static` (also run `ruin test contracts` once at session start and
  fail the session on errors).

```python
import pytest
import sqlalchemy
from myapp.models import User
from myapp import repo

from ruin_pydantic import check_reads, check_writes


@pytest.mark.ruin_app("v2")
def test_user_contract(ruin_db, ruin_stages):
    db = ruin_db(stage=ruin_stages, fixtures=["two_users"])
    check_reads(db, User, relation="users").assert_ok()
    check_writes(db, User, relation="users", examples=100).assert_ok()


def test_v2_reads_rows_v1_wrote(ruin_db):
    # v1 writes at expand; the rows must still validate as v2 models at migrate and contract.
    db = ruin_db(stage={"email_rename": "expand"})
    db.query("INSERT INTO users (email, status) VALUES ('old@acme.io', 'active')")  # v1's shape
    db.advance(stage={"email_rename": "migrate"})
    check_reads(db, User, relation="users", sample="all").assert_ok()
    db.advance(stage={"email_rename": "contract"})
    check_reads(db, User, relation="users", sample="all").assert_ok()


@pytest.mark.ruin_stages(email_rename=["expand", "migrate", "contract"])
def test_repository_round_trip(ruin_db, ruin_stages):
    # The app's own data layer against the test database.
    db = ruin_db(stage=ruin_stages)
    engine = sqlalchemy.create_engine(db.sqlalchemy_url)
    user = repo.create_user(engine, User(email_address="n@acme.io"))
    assert repo.get_user(engine, user.id) == user
```

### Limits

- **Custom validators** (`field_validator`, `model_validator`, `AfterValidator`, `EmailStr`'s
  check) don't reach JSON Schema: static checks can't see them; runtime reads and hypothesis
  writes run them. A v1 contract frozen as JSON loses them for good.
- **`computed_field`** appears only in the serialization schema (`readOnly`); the plugin marks it
  `computed` automatically. A computed field that *is* stored by the app (written, then recomputed
  on read) needs `field "x" { read = false }` by hand.
- **`model_validator(mode="before")`** that reshapes input (an ORM row into fields, `"a,b"` into a
  list) means the row the database gives is not what JSON Schema describes. Such models need
  `fetch="driver"` runtime checks, and their static read check is unreliable: the plugin warns when
  a model has a before-validator.
- **Discriminated unions** (`Annotated[Cat | Dog, Field(discriminator="kind")]`): mapped to a
  `json` column they are checked as JSON (runtime only). Spread over columns of one table (single
  table inheritance) they need one contract per variant with `field` mappings; static checks of
  the union as a whole are not supported (`oneOf` is reported once as unsupported, not field by
  field). hypothesis-jsonschema handles `oneOf` slowly; `examples` is lowered for them.
- **ORM aliases** (SQLAlchemy `mapped_column("email_address")`, SQLModel `sa_column=Column(...)`):
  the column name lives in the ORM mapping, not the Pydantic model. The exporter reads
  `__table__.columns` of a SQLModel `table=True` class, or of a SQLAlchemy class named in
  `[tool.ruin.models]` as `{ model = "...", orm = "myapp.db:UserRow" }`, and writes `x-ruin-column`
  per property; contracts use it as `field { column }`. Models mapped by hand in repository code
  need the `field` blocks written out.
- **Field order, `extra="allow"`, `populate_by_name`** have no effect on the checks;
  `extra="forbid"` matters only with `select = all`.
- **Pydantic v1** is not supported (`model_json_schema` is v2).

## 8. CI

### GitHub Action

A composite action in this repository, `owrior/ruin/actions/setup@v0`, downloads `ruin` and
`ruin-test` release binaries for the runner (Linux and macOS, x86_64 and arm64), verifies their
checksums and puts them on `PATH`. With `version: main` it builds from source instead (cached by
`Swatinem/rust-cache`). The template, `ruin test init --ci github` writes it:

```yaml
# .github/workflows/schema-tests.yml
name: schema tests
on:
  pull_request:
    paths: ["schema/**", "tests/**", "contracts/**", "ruin.toml", "myapp/models/**"]

jobs:
  static:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: owrior/ruin/actions/setup@v0
        with: { version: "0.3" }
      - run: ruin validate
      - run: ruin test contracts --static --format github   # every engine in [test] targets, no database
      - run: ruin test rules --format github

  matrix:
    runs-on: ubuntu-latest
    outputs:
      targets: ${{ steps.list.outputs.targets }}
    steps:
      - uses: actions/checkout@v4
      - uses: owrior/ruin/actions/setup@v0
        with: { version: "0.3" }
      - id: list
        run: echo "targets=$(ruin test --list --json | jq -c '[.targets[].name]')" >> "$GITHUB_OUTPUT"

  db:
    needs: matrix
    runs-on: ubuntu-latest
    strategy:
      fail-fast: false
      matrix:
        target: ${{ fromJSON(needs.matrix.outputs.targets) }}   # ["sqlite", "postgres@17", "mysql@8.4"]
    steps:
      - uses: actions/checkout@v4
      - uses: owrior/ruin/actions/setup@v0
        with: { version: "0.3" }
      - uses: actions/setup-python@v5
        with: { python-version: "3.12", cache: pip }
      - run: pip install -e . ruin-pydantic[hypothesis]
      - run: ruin-pydantic export --check
      - uses: actions/cache@v4
        with:
          path: .hypothesis
          key: hypothesis-${{ matrix.target }}-${{ github.sha }}
          restore-keys: hypothesis-${{ matrix.target }}-
      - run: ruin test --target "${{ matrix.target }}" --db --format github --junit ruin-test.xml
      - run: pytest --ruin-target "${{ matrix.target }}" --junitxml pytest.xml
      - if: always()
        uses: actions/upload-artifact@v4
        with:
          name: reports-${{ matrix.target }}
          path: "*.xml"
```

- **Docker in the runner**, not service containers: `ruin-test` starts what the target needs, the
  same way it does on a laptop, so CI and local runs can't differ. Teams that must use service
  containers declare a URL target (`[test.target.ci_pg] url = "${TEST_PG_ADMIN_URL}"`) and set it
  in the workflow.
- **Caching**: the binaries (the action caches by version), pip, `.hypothesis` (failures replay
  across runs), and Docker images where the runner keeps them (GitHub's hosted runners don't
  between jobs; pulling `postgres:17` takes ~10 s, so no `docker save` cache by default).
- **Cost**: the static job needs no database and runs in seconds; it is what every PR should
  run. The database matrix is the expensive part; with Actions minutes free on public repositories
  the full matrix is fine, and private ones can limit `targets` on PRs and run the rest on `main`,
  as ruin's own `ci.yml` does.

### Reporting

- `--format human` (default): the console output shown throughout.
- `--format github`: the same, plus `::error file=tests/contracts.hcl,line=31,title=contract
  order_v2::width: field note ...` and `::warning` annotations, attached to the HCL line of the
  contract and, where the cause is in the schema, a second annotation on the schema line (so a
  PR that narrows a column gets the annotation on the column it narrowed). A Markdown summary goes
  to `$GITHUB_STEP_SUMMARY`: a table of contracts × stages × targets with ✓ / ✗ / ~.
- `--junit FILE`: one `testsuite` per target, one `testcase` per contract × stage, test, rule and
  pipeline output, for any test reporter.
- `--json`: format 1 (section 1).
- **Exit codes**: 0 everything passed (warnings allowed unless `--strict`), 1 a check failed, 3
  the run couldn't happen (bad test files, Docker missing, a target unreachable). Not 2: `ruin
  plan --detailed-exitcode` uses 2 for "changes", and a script mixing the two shouldn't misread one
  as the other.

A good failure says what broke, where, for which app at which stage, and what to do:

```console
contract user_v1 (users, write, app v1) on postgres@17, env prod (email_rename at off)
  FAILS  ! not_null_uncovered  users.org_id bigint NOT NULL has no default, and app v1 doesn't write it
         (added by schema/users.hcl:22 in this branch). Every insert app v1 makes will fail once
         this applies.
         Add it as a lifecycle change: nullable at first, NOT NULL once v1 is gone:
           column "org_id" {
             type = bigint
             null = false
             tighten {
               feature = org_required
               fill    = sql("(SELECT min(id) FROM orgs)")
             }
           }
```

## 9. Phasing

Each slice is useful alone and ships behind the same binary.

**Slice 1: static contracts, no Python, no database** (≈ 3–4 weeks)
- `ruin-project` crate (config moved out of `ruin-cli`), external-subcommand dispatch in `ruin`,
  the `ruin-test` crate and binary, version check.
- Test-file loader: `app`, `contract` (tables and views; not `query`).
- Effective relations from `Loaded` at a stage, for column-level lifecycle changes (`replaces`,
  `from`/`until`, `tighten`, `replaces_values`) and derived views; Postgres and SQLite domains.
- The static checks and the mapping table of section 5, `x-ruin-*` hints read when present.
- `ruin test contracts`, `--json` format 1, `--format github`, `--strict`.
- Tests: unit tests per mapping row; one fixture per lifecycle feature kind with v1/v2 JSON
  Schemas; a testkit property that each lifecycle fixture's effective schema matches
  introspection at every stage (Postgres in the live suite, SQLite in `cargo test`).

**Slice 2: `ruin-pydantic` export** (≈ 1–2 weeks)
- `export`, `export --check`, `snapshot`, `scaffold`, `x-ruin-*` hints, deterministic output.
- A `ruin-pydantic check` command that exports to a temp directory and runs `ruin test contracts
  --json`, printing findings against model source lines (`myapp/models.py:12`).

**Slice 3: databases, fixtures, tests, rules** (≈ 4 weeks)
- Targets: SQLite files, Docker, URL; cleanup, `--keep`, `--reuse`, `clean`; Postgres templates.
- The shared `stage::apply_at` / walk out of the testkit and CLI.
- `fixture`, `test` (with `before`, `stages`, `app`), `rules` and `rule`, `--db` contract checks
  (introspection comparison, rows sampled and validated in Rust), `--junit`, `--list`.
- MySQL domains and targets.

**Slice 4: runtime Python checks and pytest** (≈ 3 weeks)
- `ruin test serve` protocol 1; `check_reads`, `check_writes` (hypothesis), `fetch="driver"`;
  the pytest plugin, markers and options.

**Slice 5: the rest** (≈ 3–4 weeks, splittable)
- `pipeline` blocks and `--bless`; query contracts; table renames, splits/merges and `rebuild` in
  effective relations (compatibility views' write limits); the Rust instance generator for
  non-Python write checks; `--live` read-only checks; the GitHub Action, release binaries for
  `ruin-test`, `ruin test init --ci github`; ORM column mapping in the exporter;
  `snapshot --from-ref`.

## 10. Open questions for the owner

1. **Old side at migrate.** This design checks the old app version at migrate only when a
   rollback from migrate is allowed (bidirectional sync). The issue says "off through migrate"
   unconditionally. Checking it always is stricter (and flags forward-sync features where v1 can't
   come back anyway). Which?
2. **Shipping the binary through PyPI.** A `ruin-bin` wheel per platform (as ruff and maturin
   projects do) would make `pip install ruin-pydantic[bin]` all a Python team needs. It means
   building wheels in release CI. Worth it in slice 4, or later?
3. **Where test files live.** `tests/` beside `schema/` (this design) keeps the core loader
   strict. The alternative is a `*.test.hcl` suffix inside `schema/`, which the core loader would
   have to learn to skip. Agree with `tests/`?
4. **Severity of unbounded integers.** Unbounded `int` into `int` is a warning, into `bigint`
   nothing. Many Pydantic models never bound ints; is a warning on every `int` column the right
   amount of noise, or should it need `--strict`?
5. **`ruin.local.toml` and `[test]`.** Allowing `[test] targets` locally (an engineer without
   Docker) widens the local file's scope, which was kept to `features` and `disposable` on
   purpose. Allow it, or use `--target` / `RUIN_TEST_TARGETS` only?
6. **Live read-only checks.** `ruin test contracts --live -e prod` would read production rows
   (sampled, read-only, with timeouts). Allowed on any environment, or only on environments marked
   `allow_test_reads = true` in `ruin.toml`?
7. **Nested models over columns.** Mapping `address.city` → `city` (a nested model flattened over
   columns) is common with ORMs. In scope for the static checks, or `json` columns only?
8. **`bytes` in fixtures.** Data blocks refuse `bytes` columns. Fixtures could accept `{ base64 =
   "..." }` (the protocol's form), which would also let data blocks have them later. Do both now?
9. **A Rust instance generator.** Writing one for non-Python users (slice 5) duplicates what
   hypothesis does well. Is zod/Go write-checking worth that, or should write checks be
   Python-only until someone asks?
10. **Naming.** `contract` collides in conversation with the *contract* stage ("the contract
    contract"). Alternatives: `model`, `data_contract`, `shape`. Keep `contract` (the issue's word),
    or rename before the syntax is public?
