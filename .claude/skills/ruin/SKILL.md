---
name: ruin
description: Use when managing a SQL database schema with ruin (declarative, Terraform-style plan/apply for SQLite, Postgres and MySQL), writing or editing ruin HCL schema files, planning/applying schema changes, running zero-downtime expand/migrate/contract migrations with lifecycle features, or adding ruin test fixtures. Triggers - ruin init, adopting an existing database, ruin plan, ruin apply, ruin.toml, schema/*.hcl, lifecycle feature, expand migrate contract, replaces, tighten, renamed_from, renaming an enum value (renamed_values, replaces_values, formerly rename_values), splitting or merging tables (moving columns to another table, replaces with table.<t>.column.<c>), renaming a table with both app versions live (table-level replaces { table = table.<old> }, compatibility view), rebuilding a table with both app versions live (rebuild { feature, before }: changing a primary key, widening int to bigint, shadow table, _ruin_copy_, _ruin_old_), ruin feature advance, ruin feature set, ruin feature finish, rolling back a lifecycle feature, feature dependencies (requires), --allow-destructive, data blocks, reference/seed data, ref(), prune, data steps, step blocks, one-off data migrations, backfill a column once, verify gates, personal dev databases, ruin.local.toml, disposable, --walk, database behind the schema files, stages more than one behind, app feature flags read from the database, _ruin_features, ruin features --json, --env-exports, database roles and grants (role, grant blocks, read-only role, GRANT SELECT, adopting a hand-made role).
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
writes a literal `${`. `validate` doesn't need the variables. When the whole URL is a variable,
it can't tell the engine, so set `dialect = "postgres"` (or `sqlite`, `mysql`; optionally
`postgres@14`) on the environment, or pass `--dialect`, to check the engine's rules too.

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

### Personal databases (`ruin.local.toml`, `disposable`)

When each engineer has their own database under one env name (`dev`, URL from `${VAR}`):

```toml
# ruin.toml (committed)
[env.dev]
url        = "${DEV_DATABASE_URL}"
disposable = true                 # throwaway: data loss needs no flag, stages walk (below)
# allow_local_disposable = true   # instead: let each checkout's ruin.local.toml decide
```

```toml
# ruin.local.toml (this checkout only; add it to .gitignore)
[env.dev.features]
latency_rename = "migrate"        # try a stage on my database without touching ruin.toml
[env.dev]
disposable = true                 # refused unless ruin.toml allows it for dev
```

- Feature precedence: `-F` > ruin.local.toml > ruin.toml > the schema's default. Plans say which
  (`f: ruin.local.toml says migrate; ...`) and print `Local overrides (...)` while any apply;
  `ruin features` marks them `(local)`. The local file may set only `features` and `disposable`,
  for environments ruin.toml defines.
- `ruin feature advance f --local` / `feature set f S --local` write ruin.local.toml instead of
  ruin.toml. Without `--local`, changing ruin.toml for a feature the local file overrides is
  refused (it would have no effect). `feature finish` cleans both files.
- **`disposable`** implies `--allow-destructive` (a `Note:` says so; hazards are still listed;
  `--apply-non-destructive` still defers) and `--walk`. It does **not** skip the confirmation
  (`--auto-approve` as usual), and it does not cover a plan flagged "is this the right database?"
  (last applied from another checkout). `ruin features` lists `Disposable:` environments.
- **Behind or ahead:** `ruin plan` ends with one line. `Your database is behind the schema
  files: 1 table, 2 columns to add; lifecycle f off -> expand. Run: ruin apply -e dev` means
  applying only catches up (the command includes any flag it needs). `The database has objects
  the schema files don't declare: table experiments, column t.scratch` means applying drops
  them: usually another branch's work (apply that branch's files to keep them) or a hand edit;
  it also points at finished features the database still records.

Postgres URLs follow libpq `sslmode` (`disable`, `prefer` (default), `require`, `verify-ca`,
`verify-full`, plus `sslrootcert=path`). MySQL URLs take the driver's TLS options
(`root_cert_path=...`, `danger_accept_invalid_certs=true` for self-signed test servers).

## Commands

| Command | Does |
|---|---|
| `ruin plan [-v] [-o plan.json] [--non-destructive] [--walk \| --allow-skip] [--allow-backward] [--detailed-exitcode] [--reclaim] [--skip-prechecks]` | Show changes (and SQL), ending with whether the database is behind the files or has objects they don't; optionally save the plan. `--detailed-exitcode`: exit 0 no changes, 2 changes (including a stage to record or an unclaimed database to claim), 1 error (CI drift checks; also when existing rows violate a constraint the plan adds, see "Constraint pre-checks"). |
| `ruin apply [plan.json] [--auto-approve] [--allow-destructive[=FEATURE,...] \| --apply-non-destructive] [--walk \| --allow-skip] [--allow-backward] [--skip-prechecks] [--lock-timeout 2s] [--lock-retries 5] [--no-state]` | Apply. Refuses data loss unless told how to handle it (or the env is `disposable`). A saved plan refuses to run if the database changed since. Holds an apply lock (Postgres advisory lock, MySQL `GET_LOCK`: from before planning, so a second apply waits and plans after; SQLite write lock: while the schema changes, a stale plan is refused; data steps, including those run ahead of a constraint with `before`, run outside it with foreign keys and `ON DELETE` actions working, so on SQLite a second apply can start while the first's data steps run). Postgres: statements whose lock makes reads or writes wait run under `lock_timeout` and are retried after a pause (`--lock-timeout 0` waits as long as it takes). Re-runs the constraint pre-checks first (each step of a walk). `--no-state` removes ruin's own tables afterwards, for a database built from scratch and shipped (refused with lifecycle features or data steps). |
| `ruin init --from-db URL [--project P] [--dir D] [--table GLOB]... [--exclude GLOB]... [--split table\|prefix\|none] [--force]` | Adopt an existing database: write `ruin.toml` (password as `${VAR}`) and split schema files with an `ignore` block, then check they plan clean (exit 0, else 2). Read-only. See "Adopting an existing database". |
| `ruin dump [--check]` | Print the live schema as HCL (to adopt an existing database). `--check` plans the dump against the same database instead: exit 0 clean, 2 otherwise. |
| `ruin dump --data TABLE` | Print a `data` block holding TABLE's current rows (keyed by its primary key, else first unique key), to adopt reference data. Repeatable. |
| `ruin validate [--dialect D]` | Check the schema files, including that every lifecycle feature can reach contract, and the engine's rules (engine from the URL, `dialect` on the environment, or `--dialect`). |
| `ruin diff FROM TO --dialect postgres@14` | Plan between two schema files offline (`sqlite`, `postgres`, `mysql`, optional `@version`). |
| `ruin features [-e ENV] [--live]` | Every feature in every environment (or `-e`'s); `--live` adds each database's recorded stage where it differs (`expand (db at off: apply pending)`), flags whose `_ruin_features` row differs (`on (db says off: apply pending)`) and each database's claim. Also lists data steps per environment (with `--live`, from each database's records). |
| `ruin features --json [-e ENV] [--live]` | The same values as JSON (format 1, stable; see "Feature values for applications"). |
| `ruin features -e ENV --env-exports [--prefix APP_] [--live]` | `export APP_NAME=true\|false\|<stage>` lines for a deploy script; `-e` required. |
| `ruin feature advance NAME [-e ENV] [apply flags]` | Move a lifecycle feature one stage past what the env's database recorded: writes it into ruin.toml, then applies. |
| `ruin feature set NAME VALUE [NAME VALUE ...] [-e ENV] [apply flags]` | Set a stage (or on/off) in ruin.toml, then apply. Several pairs move together in one apply (e.g. rolling back a feature and one that `requires` it). ruin.toml is restored if the apply fails or is declined. |
| `ruin feature advance/set ... --plan-only` | Preview the move: plan, checks and the approval it needs (`--allow-destructive=NAME`); nothing applied, ruin.toml unchanged. For pipelines' review step. |
| `ruin feature advance/set ... --local` | Write the stage into ruin.local.toml (this checkout's database only) instead of ruin.toml. |
| `ruin feature finish NAME [--yes] [--force] [--check-db]` | Clean up a lifecycle feature once it is at contract everywhere. |

`-F name=value` overrides a feature for one run (`-F comments=off`, `-F email_rename=migrate`).

- `plan` and `apply` refuse schema files that describe no tables, views or enums when the
  database has some (usually a wrong schema path or environment); `--allow-empty-schema`
  overrides.
- Postgres: `plan`, `apply`, `dump` and `init` refuse where a role ruin's role doesn't trust
  could run code as it (it owns or can create in a schema on the search path, owns a managed
  table or code one runs, holds `TRIGGER`, or a trigger ruin didn't make is on a managed table);
  `--trust-role R` (or `trusted_roles = ["R"]` under `[env.x]`) trusts a role that is yours;
  `--allow-untrusted-roles` (or `allow_untrusted_roles = true`) warns instead, as a last resort.
  See "Postgres: roles ruin doesn't trust".
- On a new SQLite project, `plan` plans from empty without creating the file (a note says
  `apply` will create it). `dump` and other read-only commands error on a missing file.
- `plan --detailed-exitcode` doesn't relax planning: a lifecycle stage skip is still an error
  (exit 1), since apply would refuse it too. Add `--walk` (or `--allow-skip`) to only report.
- **A database more than one stage behind** (a teammate advanced `dev` twice): `ruin apply
  --walk` applies each stage in turn, as successive applies would (pre-checks, backfills, data steps, verify
  gates and checks of every stage, each step planned, shown and confirmed after the one before
  ran); a failing gate stops it at a stage the database can stay at. Default in `disposable`
  envs; elsewhere explicit, since the pause between stages is when app versions roll.
  `--allow-skip` instead jumps straight there, skipping the data steps in between. `plan
  --walk` shows step 1 and lists the rest (can't be saved with `-o`).
- **Moving backwards** follows the rollback rules below; a refused rollback (one that would lose
  the new version's writes, or any move back from contract) is forced with `--allow-backward`.
  `--allow-skip` only lifts forward skips; it used to force rollbacks too and still does, with
  a deprecation warning. A move breaking a `requires` is refused whatever the flags.
- `plan`/`apply` refuse to move a feature off → expand when the schema can't reach contract for
  it (the same check as `ruin validate`); a feature already past off gets a warning instead.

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
  column "email_lower" {
    type      = varchar(255)
    generated = sql("lower(email)")   # computed by the engine (see "Generated columns")
    # virtual = true                # computed on read; stored (on write) by default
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

Views are created after (and dropped before) the tables and views they read, and dropped and
recreated around a change to a table they read that the engine would refuse under a view (a
SQLite rebuild, a column type change). What they read is found by parsing `sql`. When the
parser can't see a dependency (SQL it can't parse, a set-returning function reading a table),
name it: `depends_on = [table.users, view.active_users]` (added to what is detected; a
dependency switched off by a flag is an error naming the flag).

### Indexes beyond plain columns

`key` blocks, in order, replace `columns` when a key needs more than a column name (use one or
the other):

```hcl
index "users_email_lower_uq" {
  unique = true
  key { expr = sql("lower(email)") }        # expression key
}
index "posts_live_recent" {
  key { column = column.user_id }
  key {
    column = column.created_at
    desc   = true
    nulls  = last                            # first | last (Postgres)
  }
  include = [column.title]                   # INCLUDE (Postgres 11+)
  where   = sql("deleted_at IS NULL")        # partial index (Postgres, SQLite)
}
index "docs_body_gin" {
  using = gin                                # btree hash gin gist brin spgist (Postgres); fulltext spatial (MySQL)
  key {
    column  = column.body
    opclass = "jsonb_path_ops"               # Postgres operator class
  }
}
index "users_name_prefix" {
  key {
    column = column.name
    prefix = 16                              # MySQL prefix length (lets MySQL index text)
  }
}
index "orders_ref_uq" {
  unique         = true
  columns        = [column.ref]
  nulls_distinct = false                     # NULLS NOT DISTINCT (Postgres 15+)
}
```

`collation = "C"` on a key sets its collation (Postgres, SQLite). Each engine refuses what it
can't build before planning, naming the index and the property:

| | Postgres | MySQL 8 | SQLite |
|---|---|---|---|
| `expr` keys | yes | yes | yes |
| `where` | yes | no | yes |
| `desc` | yes | yes | yes |
| `nulls`, `opclass` | yes | no | no |
| `include` | 11+ | no | no |
| `collation` | yes | no | yes |
| `prefix` | no | yes | no |
| `nulls_distinct = false` | 15+ | no | no |

- Only b-tree indexes can be `unique`. A unique index with expression keys or a `where` can't be
  referenced by a foreign key; use a `unique` constraint for that.
- Engines rewrite expressions as they store them; ruin records what you wrote, so plans compare
  your text, not the engine's. Renaming a column rewrites the expressions that read it.
- MySQL: a unique index with expression keys is built and dropped by copying the table (writes
  wait); fulltext, spatial and other expression indexes block writes while they build; a table
  with a spatial index runs no change online. Plans say so per statement.
- A new unique index is pre-checked against existing rows the way the engine will count
  duplicates: over its expressions, only rows its `where` keeps, NULLs equal when
  `nulls_distinct = false`.

Names that aren't HCL identifiers (spaces, dots, quotes, leading digits) use index syntax in any
reference: `columns = [column["sel ect"]]`, `references = [table["Order Items"].column["ID"]]`,
`type = enum["Mood"]`. `ruin dump` writes this form when needed. The string form
`references = ["t.c"]` works only when neither name contains a dot.

Types: `smallint int bigint real double decimal(p,s) varchar(n) char(n) text bool bytes date
time timestamp timestamptz uuid json enum.<name> native("engine_type")`.

Notes per engine:

- SQLite rebuilds tables for most changes, and copies rows across, rowids included.
- MySQL can't index whole `text`, `bytes` or `json` columns. Use `varchar(n)` for anything
  indexed, unique or referenced, or index a `prefix` of the column (not for keys).
- MySQL commits DDL statement by statement, so a failed apply leaves earlier steps done.
- Enums are native on Postgres, and a generated `CHECK` elsewhere.

### Generated columns

```hcl
column "total" {
  type      = decimal(12, 2)
  generated = sql("price * qty")    # or a plain string
}
column "name_lower" {
  type      = varchar(255)
  generated = sql("lower(name)")
  virtual   = true                  # not on Postgres before 18
}
```

- Stored by default (every engine has it); `virtual = true` for computed-on-read. ruin always
  writes `STORED`/`VIRTUAL` (Postgres 18 would otherwise default to virtual).
- No `default`, `identity` or primary key on a generated column; its expression reads only its
  own row's columns; `data` rows can't give it a value; a `replaces` (or a backfill with
  `sync`) can't go into or out of one (change the expression, or drop `generated`, instead); a
  one-off `backfill` without `sync` may read one.
- Postgres: a generated column can't read another, and virtual columns (18) can't be indexed,
  unique or in a foreign key. MySQL: a generated column can only read generated columns declared
  before it.
- MySQL: a foreign key on a column a **stored** generated column reads can only be
  `no_action`/`restrict`; foreign keys can't use virtual columns. ruin refuses these when planning.
- Removing `generated` keeps the values where the engine can (a stored column on Postgres 13+ or
  MySQL; any column on SQLite): `~ alter column`. A virtual column on Postgres 18/MySQL can't:
  it is dropped and re-added empty, DATA LOSS.
- Any other change (expression, stored/virtual, type, `null`) drops and re-adds the column (and
  generated columns reading it), carrying its indexes, unique constraints, checks and foreign
  keys (`± replace`); views reading it are recreated. The column moves to the end of the table
  (except on SQLite). Uniques and NOT NULL on it are pre-checked against the new expression.
  Dropping one is not DATA LOSS; turning a plain column generated is (its values go).
- Adding a **stored** column to a table with rows computes every row: a `table rewrite` hazard
  (Postgres rewrites under `ACCESS EXCLUSIVE`, MySQL copies, SQLite rebuilds). A virtual one is
  metadata only. Prefer virtual on a large busy table where the engine has it.
- Engines rewrite the expression when storing it (`(price * qty)`, `` `price` * `qty` ``); ruin
  records what you wrote in `_ruin_meta`, so that never shows as a change. `dump` writes the
  engine's spelling, which also plans clean.

### Virtual tables (SQLite: FTS5, R-tree)

```hcl
virtual_table "foods_fts" {
  using = "fts5"
  args  = "name, display_name, content=foods, content_rowid=fdc_id, tokenize='trigram'"
}
```

- `args` is the text inside `USING fts5(...)`, passed through. Comments and spacing don't count
  as changes.
- Shadow tables (`foods_fts_data`, `_idx`, ...) are SQLite's: never declare or ignore them.
- With `content=` (FTS5 external content), `validate` checks that the table and the listed
  columns exist. ruin creates the index after the table and fills it (`'rebuild'`).
- Changing `args` replaces the table: free for an external-content index, which is rebuilt
  from its table; DATA LOSS for one holding its own rows.
- Keeping the index in sync after writes is the application's job (triggers or `'rebuild'`).
- An `ignore { tables = [...] }` naming a virtual table still leaves it unmanaged.

## Roles and privileges (`role`, `grant`)

For roles applications log in as (a status page's read-only role, a reporting user), on Postgres
and MySQL. Don't create them in deploy scripts; declare them:

```hcl
role "status_page" {
  login = true          # default false. No passwords in ruin: set one outside it
}                       # (ALTER ROLE ... PASSWORD / your secret manager)

grant {
  role       = role.status_page
  privileges = ["select"]          # select insert update delete truncate(PG) references trigger
  on         = [table.calls, view.daily_latency]
}
```

- Roles are server-wide; each database records in `_ruin_meta` the roles ruin manages *from it*.
  Roles it doesn't manage are never touched, whatever their privileges.
- A declared role that already exists (made by hand) is **adopted**: from then on its table
  privileges here follow the files (undeclared ones are revoked). `ruin init --from-db` lists
  such roles; declare them to adopt them. Superusers and ruin's own user are refused.
- Removing a managed role **drops** it (DATA LOSS: needs `--allow-destructive`) after revoking its
  privileges here, or **releases** it (revokes here, stops managing, keeps it) when it is used
  outside this database's plan (other databases, `GRANT CONNECT`, owned objects): the plan says
  why. Two databases on one server can declare the same role.
- Revokes show `! revokes access:` (not destructive, but the app using it may break).
- Privileges follow renames and recreated views automatically. MySQL accounts are `'name'@'%'`;
  ruin needs `SELECT` on the `mysql` schema there.
- SQLite plans leave the blocks out with a note. Out of scope: passwords, default privileges,
  schema `USAGE`/database `CONNECT`, column privileges, role membership.

### Postgres: roles ruin doesn't trust

ruin runs as a privileged role. Before reading anything, Postgres `plan`, `apply`, `feature
set/advance`, `dump` and `init --from-db` refuse (listing each finding with its fix) where a role
ruin's role can't trust could make ruin run its code. Trusted: ruin's role, roles named in
`trusted_roles`/`--trust-role`, and any role whose every login-capable member (itself included,
if it can log in) can act as ruin's role (superuser, or `SET ROLE` to ruin's role or a
superuser): so a `NOLOGIN` owner group with only ruin's role in it is fine, one the app's role
is also in is not. Findings:

- it owns, or can `CREATE` in, a schema on ruin's search path (`public` before Postgres 15; a
  database it owns, whose `public` it then owns; a `$user` schema it made). Fix: `REVOKE CREATE ON
  SCHEMA public FROM PUBLIC` (before 15, after `GRANT CREATE ON SCHEMA public TO` ruin's role, if
  that was its only way to create there), change the owner;
- it owns a declared table or view (or a `_ruin_*` table), or holds `TRIGGER` on one (`GRANT ALL`
  includes it). Fix: `ALTER TABLE ... OWNER TO` ruin's role, or run ruin as that role
  (`?options=-c%20role%3Dapp_owner` in the URL), `REVOKE TRIGGER`;
- it owns a function, operator or type a declared table runs (trigger, check, index, default,
  policy, view, domain; a policy only where ruin's role doesn't bypass RLS). Fix: give it to
  ruin's role;
- a trigger ruin didn't make is on a declared table. Fix: drop it, or allow it (if a trusted role
  made it, e.g. an audit trigger) with `ignore { triggers = ["table.trigger"] }`;
- it may execute ruin's trigger functions. Fix: `REVOKE EXECUTE`.

The checks run again inside each transaction of the apply, so nothing changes under it.
`--allow-untrusted-roles` / `allow_untrusted_roles = true` (per environment in ruin.toml) warns
instead: ruin's own statements still resolve only to `pg_catalog` and its triggers stay locked
down, but the schema files' own SQL and code on the tables are then the user's risk.
`features --live` only warns. Splits' and merges' triggers run as the tables' owner
(`SECURITY DEFINER`, pinned search path), so app roles with DML on only one side can write. A
`NOT VALID` check plans as a difference (dropped, or validated if declared; keep an undeclared
one with `ignore { constraints = ["t.check"] }`); `dump`/`init` declare it. Link triggers compare
keys with the key type's own btree equality (an extension's, like `citext`'s), refusing one a
role but a superuser or ruin's owns. Details: `docs/design/security.md`.

## Reference data (`data` blocks)

Rows the app needs (plans, capabilities, link tables) live with the schema instead of a seed
command. `plan` shows them row by row and `apply` writes them, after the DDL.

```hcl
data "plans" {
  table = table.plans
  key   = [column.code]             # primary key or a unique key of the table
  prune = false                     # true: delete rows whose key is not declared (DATA LOSS)
  rows = [
    { code = "free", name = "Free", monthly_credits = 1000 },
    { code = "pro",  name = "Pro",  monthly_credits = 40000, settings = { seats = 5 } },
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
  enabled = feature.vat             # gated like any element; disabled = rows left alone
  rows    = file("data/capabilities.csv")   # or .json; path relative to this .hcl file
}
```

- ruin owns the rows with declared keys and only the columns each row names: missing rows are
  inserted, changed columns updated, other rows and columns left alone (unless `prune`). One data
  block per table.
- Plan lines: `+ row plans[team]`, `~ row plans[pro]` with `monthly_credits: 30000 -> 40000`,
  `- row plans[legacy]` with a DATA LOSS hazard (approve with `--allow-destructive`; never covered
  by `--allow-destructive=<feature>`; deferred by `--apply-non-destructive`).
- `ref(table.P, "key")` (or `["a", 1]` for a composite key) fills a foreign key from the row of P
  with that data-block key: the column needs a `foreign_key` to P, P needs a data block declaring
  that row. Use it when parents have identity ids, which differ per environment.
- Rows must give every `NOT NULL` column without a default. Keys can't be NULL or json.
- CSV: header row of column names; an empty unquoted field is NULL, `""` is the empty string.
  JSON: an array of objects. Objects/lists in HCL rows go to `json` columns.
- Values compare canonically per type (`9.90` = `9.9`, `t`/`1` = true, timestamptz in UTC,
  JSON key order), so a plan after apply says "No changes". Decimals with more places than the
  column's scale are refused (they would round). `bytes` columns are not supported.
- A data block on a table a lifecycle feature adds (`from`) or removes (`until`) follows the
  table: absent with it (e.g. at `off`), written in the plan that creates it. So a feature can
  introduce a seeded lookup table; don't put `enabled`/`from` on the data block.
- A data block using a column that doesn't exist at the environment's lifecycle stage (its table
  does) is refused, naming the feature and stage: leave the column out of the rows until then.
- Rows a lifecycle transform reads (`using = sql("(SELECT s.id FROM statuses s WHERE s.code =
  orders.status)")`) are written before the transform is checked and backfilled, which wait for
  the tables they read. Names resolve as in SQL: inside the subquery an unqualified name is the
  lookup table's if it has that column, else the row's; `orders.status` is always the row's.
  Qualify where a lookup reads a table ruin doesn't manage (else refused as ambiguous). A lookup
  must match at most one row: one table in its `FROM`, and `WHERE` equalities (ANDed) covering a
  primary key, unique constraint or unique index of it (or an aggregate with no `GROUP BY` and
  no `OVER`), checked against the table's declaration even when it comes at a later stage; else
  the feature may not leave off, on every engine, with no override (one already past off keeps
  moving, with a warning). `reverse` writes the one row column it reads (lookup columns don't
  count). Changes to the lookup table itself are not synced (the plan notes it). Full enum → lookup table migration: `examples/enum-to-lookup` (SQLite/MySQL as written;
  Postgres needs `CAST(orders.status AS TEXT)` / `CAST(s.code AS order_status)`). The expand check
  only proves the lookup evaluates: seed every enum value, or a missing one shows as NULL only
  at contract. A table a transform reads that doesn't exist at its stage is noted in the plan.
- `ruin dump` never writes data blocks; `ruin dump --data plans` prints one from the live rows.
- MySQL compares keys by collation (case-insensitive by default): keep declared keys distinct
  regardless of case.

## One-off data changes (`step` blocks)

A step is a data change that runs **once per database**, at a point ruin controls, and is
recorded in `_ruin_meta` (`step:<name>`). Use one for backfills, normalisations and retiring
rows that today live in an app `seed` command. Design: `docs/design/data-steps.md`.

```hcl
step "retire_payments_request" {          # no feature: runs on the next apply
  description = "Retire payments.request (D-021)"
  sql = <<-SQL
    UPDATE capabilities SET status = 'retired' WHERE slug = 'payments.request'
  SQL
}

step "backfill_owners" {                  # batched in-place update at a lifecycle stage
  feature    = owner_split.migrate        # lifecycle: <feature>.<stage>; on/off: <feature>
  table      = table.accounts
  set        = { owner_id = sql("(SELECT id FROM users WHERE users.account_id = accounts.id LIMIT 1)") }
  where      = sql("owner_id IS NULL")
  batch_size = 500                        # default 1000
  verify     = sql("SELECT count(*) = 0 FROM accounts WHERE owner_id IS NULL")
  after      = [step.retire_payments_request]   # otherwise steps run by name
}

step "dedupe_emails" {                    # ahead of the schema changes that add the key
  sql    = "UPDATE users SET email = NULL WHERE id NOT IN (SELECT keep FROM (SELECT min(id) AS keep FROM users GROUP BY email) k)"
  before = [unique.users_email_key]       # or index.x, check.x, foreign_key.x
}

step "receipts_reissued" {                # verify only: the app does the work
  feature     = receipts_v2.migrate
  verify      = sql("SELECT NOT EXISTS (SELECT 1 FROM receipts WHERE version = 1)")
  description = "Run `tessera-api reissue-receipts` in each env first"
}
```

- **When:** no `feature` = next apply; `feature = flag` = once it's on; `feature = f.S` = when the
  apply targets S (entering it, or later while at it), **after** that apply's DDL, backfills and
  data-block rows, so expand's new columns exist. Before that the step is "waiting" (not a
  change). Pending steps are changes: `plan --detailed-exitcode` exits 2.
- **before = [unique.x]:** when the plan adds that constraint (or `index.`, `check.`,
  `foreign_key.`) to an existing table, the step runs just before the operation adding it:
  clean-up and constraint in one apply (a short window remains: the step commits on its own),
  the pre-check reports it as "Checked when applied". Otherwise (new table, constraint already
  there) it runs after the DDL, as usual. **It waits** while the database lacks all its
  constraints and the plan adds none (key gated off by a flag or a later stage). Only what the
  constraint needs runs before it (that part commits first); the rest goes after, with the
  constraint. If its own constraint then fails, the step is **reopened** and runs again next
  apply (`! runs again`), over rows it already changed: make before-steps safe to run twice.
  A `set` step's columns must exist before the constraint (SQLite: add the column in an earlier
  apply).
- **Once:** a recorded step never runs again (except a reopened before-step, above). Editing it afterwards prints a warning ("changed
  after it ran ... give it a new name to run the new SQL"); to run new SQL, add a new step.
- **verify** (one boolean; on Postgres a real boolean): checked after a `sql`/`set` step runs (false
  = apply fails, step not recorded; a `sql` step is rolled back). For a step at a lifecycle stage
  it is also a **gate**: the feature can't leave that stage until it holds (`? verify step ...`
  first in the plan; `feature advance --plan-only` shows it failing, with the description).
  A verify-only step is done the first time its gate passes.
  **Trap:** at expand the old app version is still writing, so a verify on an expand step that
  says "every row is done" can go false again before the move to migrate (new rows arrive after
  the step ran) and block it. Put the copy at expand without a verify, repeat it as a catch-up
  step at migrate, and put the verify there (on the migrate step it gates leaving migrate, when
  only the new app writes).
- **Leaving a stage** with a `sql`/`set` step attached to it that hasn't run is refused: apply at
  that stage first. Skipping a stage (`--allow-skip`, empty database) skips its steps.
- **set** batches by primary key (SQLite: rowid if none), each batch committed with its progress:
  an interrupted apply resumes after the last batch. No key on Postgres/MySQL: leave out
  `batch_size` and it runs as one UPDATE. A `sql` step runs in one transaction with its record
  (MySQL: DDL inside it commits on its own).
- **Safety:** plans show `> run step x` with `! writes data`; plain `apply` runs steps. SQL using
  `DELETE`/`TRUNCATE`/`DROP` is DATA LOSS: refused by plain apply, deferred by
  `--apply-non-destructive`, approvable with `--allow-destructive=<its lifecycle feature>`.
  Steps at contract wait (deferred) while `--apply-non-destructive` holds the feature at migrate.
- `ruin features` lists steps per env (`due`/`waiting`/`gate`); `--live` reads each database:
  `pending`, `interrupted after batch N`, `done <time>`, `skipped`, `verify holds` / `blocked by
  verify`. `feature finish f` deletes f's steps (records stay). `dump`/`init` never write steps.

**Step, data block, or app?**

- Rows the app needs, kept in a declared state (plans, capabilities, link tables): a `data`
  block. It converges on every apply; a step runs once.
- A one-off change to existing rows, expressible in SQL, that must happen at a known point
  (before/after a stage, once per environment): a `step` with `sql` or `set` (prefer `set` for
  large tables: batched and resumable).
- Anything with side effects (events, emails, external calls, re-keying) or business logic:
  the app. Add a verify-only step so ruin won't move the feature on until the app has done it.
- Filling a new column from an old one during expand/migrate/contract: `from { backfill = ... }`
  or `replaces`, not a step.

## Feature values for applications (`_ruin_features`)

Design: `docs/design/feature-flags.md`. Apps read their flags and lifecycle stages from the
database ruin applied, instead of env vars set per service:

```sql
SELECT value FROM _ruin_features WHERE name = 'continuity';   -- 'on' / 'off'
SELECT name, kind, value, updated_at FROM _ruin_features;      -- kind: 'flag' | 'lifecycle'
```

- One row per declared feature: flags `on`/`off`, lifecycle features their stage
  (`off`/`expand`/`migrate`/`contract`); `updated_at` is ISO 8601 UTC text, changed only with the
  value. Written by every `ruin apply`, in one transaction with ruin's stage record, after the
  schema changes and data steps; **a flag turning off or a lifecycle feature moving back is written first**, before the DDL. Stable
  contract: columns only added, spellings kept; select columns by name.
- **App-only flags:** declare `feature "continuity" { default = false }` (a `description` helps
  `ruin features --json`) and reference it nowhere (or also gate schema with `enabled = feature.continuity`: one switch
  for both). Flip it per environment in `[env.X.features]` (`continuity = true`) and apply, or
  `ruin feature set continuity on -e staging`. No DDL; the plan says `No schema changes.` and
  lists `~ continuity (flag): off -> on` under "Feature values for applications"; it counts as a
  change for `--detailed-exitcode` and the apply asks for confirmation. No targeting or
  percentages: per environment only.
- `ruin.local.toml`/`--local` and `-F` change the row of that database only (a personal
  database's app sees the local value). A row changed by hand shows in the next plan and is put
  back; saved plans go stale.
- In app code, test lifecycle features with "reached" (`stage >= migrate` in the order off <
  expand < migrate < contract), not equality. Decide that a missing row (or table) means off.
- Removing a declaration leaves its row (a finished lifecycle feature stays at `contract`), so
  running apps don't flip: **remove the check from the app first**, then the declaration.
- Deploy scripts / services without a DB connection:
  `eval "$(ruin features -e prod --env-exports --live --prefix TESSERA_)"` (flags `true`/`false`,
  stages by name; `-e` required; frozen until the next deploy). `ruin features --json [--live]`:
  `{"format":1,"project":..,"environments":{"prod":{"features":{"continuity":{"kind":"flag",
  "value":"on","source":"ruin.toml","description":..,"database":{"value":"on","updated_at":..}}}}}}`
  (`database` only with `--live`, `null` without a row; `database_error` when unreachable).

## Everyday changes

Edit the HCL, then `ruin plan`, read it, then `ruin apply`. Plan markers: `+` add, `-` drop,
`~` change, `±` rebuild or replace, `?` check. Lines starting with `!` are hazards (DATA LOSS,
table rewrite, may fail).

- **Locks.** Each operation has a `lock:` line per lock it takes on existing tables: the
  engine's name (`ACCESS EXCLUSIVE`, `ALGORITHM=COPY, LOCK=SHARED`, SQLite's `write lock on the
  database`), what waits (`reads and writes wait` / `writes wait` / `reads and writes continue`)
  and for how long (`briefly`, or `while it scans / builds an index on / rewrites <table>`, which
  grows with the table). A `;` clause says where the engine may do otherwise. Under the summary,
  "Locks held until their transaction commits" (Postgres, SQLite) names brief locks held through
  a later long statement of the same transaction, and a note covers lock queues (Postgres),
  metadata locks (MySQL) or SQLite's single write lock. `ruin plan -v` (global `--verbose`) puts
  a `-- lock:` comment above each SQL statement. Saved plans carry them; `apply` works them out
  again. Before applying to a busy table, look for `reads and writes wait while ...` and
  `writes wait while ...`: on MySQL adding a foreign key or check, or changing a type, copies
  the table with writes blocked; on Postgres a type change that isn't binary coercible rewrites
  under `ACCESS EXCLUSIVE` (NOT NULL, unique constraints and primary keys on existing tables go
  through a validated check or a concurrent index instead, only briefly blocking). `ruin apply`
  also shows an `Apply lock:` line: what keeps two applies to the database apart.
- **Linked steps.** Operations that belong together are listed under the plan with their
  numbers and why: a rebuild with the views recreated around it, a drop and re-add (a check around
  a MySQL rename, a foreign key around a key or type change, a renamed MySQL foreign key), a
  lifecycle stage move, or one operation run as several statements (a Postgres check replaced
  via `NOT VALID` + `VALIDATE`, an enum recreated).

- **Destructive changes.** Plain `apply` refuses them. `--apply-non-destructive` applies
  everything else and lists what it deferred; `--allow-destructive` applies all;
  `--allow-destructive=email_rename` (repeatable, or comma-separated) approves only the changes
  labelled with that lifecycle feature, and still refuses any other data loss in the plan.
- **Instant rename:** `renamed_from = "old"` on a table or column, for when no running app
  depends on the old name. For a table old and new app versions both use, see **Renaming a
  table** under zero-downtime changes (a table-level `replaces`).
- **Renaming an enum value:** list the new name in `values` where the old one was and add
  `renamed_values = { active = "enabled" }` (old = "new"; quote keys that aren't identifiers).
  Rows move with it instead of failing the removal: Postgres `ALTER TYPE ... RENAME VALUE`
  (instant, no row touched, defaults follow); MySQL widens the generated check to admit both,
  rewrites the rows in batches, then narrows it; SQLite rewrites the rows and rebuilds with the new
  check. Hazard: app versions still writing the old value fail afterwards (use `replaces_values`
  below when old and new versions overlap). A hint, not state: once it ran, plans show no changes
  and print `Note: enum x: renamed_values { ... } has run on this database ... delete it once
  every environment has applied it`. Refused: renaming to a value that is still listed, a value
  both listed and renamed, chains/swaps (`a = "b", b = "c"`), two values to one (a merge: use a
  data step), and a database that already has both values.
- **On/off features:** `feature "x" { default = false }` plus `enabled = feature.x` on an
  element, for work in progress kept out of some environments. A feature nothing references is
  a flag only the app reads (see "Feature values for applications").
- **Changing a check** (same name, new `expr`) is one step. Widening a list of values
  (`kind IN ('a', 'b')` to `kind IN ('a', 'b', 'c')`, also `OR` chains of `=`) is
  `~ widen check` with no hazard; any other change is `± replace check` with "may fail".
  Postgres adds the new expression `NOT VALID` under `<name>__ruin_new`, validates it without
  blocking writes, then swaps it in, so the old check holds until the new one is proven; MySQL
  uses one `ALTER TABLE`; SQLite rebuilds. Write the list as plain literals against a bare
  column, or ruin can't tell it's a widening.
- **Postgres checks and foreign keys added to existing tables** are added `NOT VALID` and
  validated outside the plan's transaction (plan line: "existing rows validated afterwards,
  without blocking writes"). Such a plan, like one building indexes concurrently, is not one
  transaction: if validation fails, earlier steps stay applied and the constraint is not added.
- **Constraint pre-checks.** When a plan adds or tightens a constraint on a table with rows
  (unique, unique index, primary key, foreign key, new or narrowed check, NOT NULL including
  lifecycle contract, a new NOT NULL column without a default, a removed Postgres enum value, a
  type change on Postgres 16+), `plan` counts the rows that would violate it and, if any,
  refuses with a report (exit 1, also under `--detailed-exitcode`; `--out` not saved):
  `FAILS  users: unique users_email_key (email): 2 duplicated values across 5 rows`, then up to
  5 rows by primary key with the offending values (current column names). `ok` lines for those
  that hold. `apply` checks again before changing anything (saved plans too). Fix the rows (by
  hand, or a data step with `before = [unique.x]`, which runs ahead of the DDL in the same
  apply; for NOT NULL use `tighten { fill }`), or change the constraint. Constraints on rows the plan
  changes first (a column it adds, backfills or converts) are listed as "Checked when applied";
  type changes with no safe test (MySQL, Postgres < 16) as "Not pre-checked". Each check is a
  table scan: `--skip-prechecks` (plan, apply, feature set/advance) skips them; the engine still
  enforces the constraints. NULLs pass (unique: distinct; FK: no reference; check: unknown).
- **Foreign key names count:** renaming a `foreign_key` block renames the key (Postgres) or
  drops and re-adds it (MySQL, SQLite rebuild). A SQLite key declared without a name matches any.
- **Tables may reference each other** (`accounts.owner_user_id -> users`, `users.account_id ->
  accounts`): built from nothing, Postgres/MySQL create the tables without the key(s) closing
  the cycle and add them after (a `foreign key cycle` linked step); dropped together, those keys
  go first. SQLite keeps them inline. No workaround (schema without keys first) is needed.
- **Adopting an existing database:** see below.

## Adopting an existing database

Use `ruin init --from-db`. It reads the database (never writes to it or claims it), writes
`ruin.toml` and the schema files, and checks that they plan clean against it:

```bash
ruin init --from-db "postgres://app:secret@db/shop" --project shop     # -e prod, --dir app
ruin init --from-db sqlite://legacy.db --table 'billing_*' --exclude billing_tmp
```

- `ruin.toml` gets `[env.dev]` (or `-e <name>`) with the URL's password replaced by
  `${RUIN_DEV_DB_PASSWORD}`: nothing secret is written; export the variable to run ruin.
  `project` is set only with `--project` (or from the database's existing claim); otherwise a
  name is suggested in a comment. The first `ruin apply` claims the database, as usual.
- Files: `--split table` (default) is one `schema/<table>.hcl` per table (foreign keys stay
  with their table; unsafe names are sanitised, `Order Items` -> `Order_Items.hcl`), plus
  `enums.hcl`, `views.hcl` and `ignore.hcl`. `--split prefix` groups tables sharing a prefix
  before `_` (`billing_*` -> `billing.hcl`); `--split none` writes one `schema/schema.hcl`.
- `schema/ignore.hcl` holds everything left unmanaged, each with a `# reason`: objects ruin
  can't model (also listed on stderr), tables left out by `--table`/`--exclude` globs ("not
  adopted yet", so ruin never drops them; adopt them later with another run, or by moving them
  from the ignore block into the files), views reading anything not adopted, and other migration
  tools' tables (`alembic_version`, `flyway_schema_history`, `schema_migrations`,
  `_sqlx_migrations`, `__diesel_schema_migrations`, `seaql_migrations`, `knex_migrations`,
  `django_migrations`, `refinery_schema_history`, `goose_db_version`, Liquibase's
  `databasechangelog`, ...). `--table <exact name>` adopts a tool's table after all. Foreign keys
  from adopted tables to unadopted ones are fine (the target is ignored).
- The last step plans the written files against the database: exit 0 with "No changes", else
  exit 2 and the residual plan (the files stay written, to fix by hand).
- It refuses to write over an existing `ruin.toml` or non-empty `schema/` unless `--force`,
  which rewrites only the files init writes (others are kept and loaded with the rest; an
  existing `ruin.toml` only gets its `[env.<name>]` url/schema, and `project` if given).
- Then: export the variable, `ruin plan` ("No changes"), commit `ruin.toml` and `schema/`.

**Coexisting with another migration tool** while moving over: its bookkeeping table is ignored,
so both can run. Keep applying the tool's pending migrations; after each, `ruin plan` shows what
changed, which you copy into the schema files until "No changes". Once the schema files are the
source of truth, stop writing migrations in the old tool (leave its table, or drop it by hand).

The lower-level pieces: `ruin dump > schema/schema.hcl` writes the live schema as HCL;
`ruin dump --check` plans that dump against the database (exit 0 clean, 2 with the residual
plan). Both list on stderr what the dump left unmanaged.

Generated columns are adopted as such (`generated = sql(...)`, `virtual = true`).

Objects ruin does not model yet (partial, expression or non-btree indexes, partitioned tables,
per-column collations, deferrable or `MATCH FULL` keys, triggers on views, Postgres materialized
views, ...) are all reported at once, and plan/apply refuse until each is listed in an `ignore`
block. An ignored view or materialized view still stops plans from dropping what it reads.
`dump` writes that block, with a comment per entry saying why (example below).

Postgres extensions are not modelled (create them outside ruin, before the first apply). The
objects an extension owns (PostGIS's `spatial_ref_sys`, `pg_stat_statements`' views) are
skipped: they need no `ignore`, `dump` lists them on stderr, and schema files that still
declare one are refused ("table spatial_ref_sys is owned by extension postgis; remove it from
the schema files"). Their types appear on columns as `native("...")`.

An `ignore` block:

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

# fill can be SQL over the row, including a correlated subquery naming the table
column "owner_id" {
  type = bigint
  tighten {
    feature = owner_required
    fill    = sql("(SELECT min(u.id) FROM users u WHERE u.account_id = accounts.id)")
  }
}

# Retiring a column with no replacement: until alone
column "account_id" {
  type  = bigint                       # NOT NULL today
  until = account_members              # nullable at expand, dropped at contract
}
```

Backfills, copies across a table move and enum value rewrites walk their table by primary key
(SQLite: always the rowid; Postgres/MySQL without a usable key, or a MySQL ENUM key: a repeated
`UPDATE ... LIMIT`-style statement), `batch_size` rows at a time, each batch committed on its own
(SQLite: inside the plan's transaction). Rows still pending after a walk (written behind it) get a
final keyless pass, which stops if a trigger keeps undoing the change; later writes are copied by
`sync` triggers, or by the migrate catch-up without sync, and contract refuses while NULLs remain. `ruin apply
--batch-pause 200ms` (or `batch_pause = "200ms"` under `[env.prod]` in ruin.toml, or in
ruin.local.toml) sleeps between batches to spare replicas (no `max_lag` yet); long-running
batches print progress to stderr.

`tighten { fill }` runs as a batched backfill at expand and again as the catch-up at migrate
(also on a `replaces` column, whose own copy has no catch-up when synced);
rows it leaves NULL (the subquery found nothing) stay NULL, and contract refuses until they're
fixed. No separate data step is needed for the fill. A standalone `until` column (no
`replaces`/`from` partner) is relaxed to nullable at expand, so the new app version can stop
writing it, and dropped at contract with `--allow-destructive=<feature>`.

**Soft delete** (`examples/soft-delete`): add a nullable `deleted_at` with `from { feature = f }`,
put `until = f` on the full unique key and declare the partial one beside it (`unique = true`,
`where = sql("deleted_at IS NULL")`): it appears with `deleted_at` at expand, the full key goes
at contract. Partial indexes: Postgres and SQLite only. A foreign key cannot reference a partial
unique index (the database refuses it, and ruin doesn't check yet): reference the primary key.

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

Which app versions may run at each stage (the one definition; `feature advance --plan-only`
prints it):

| stage | app versions |
|---|---|
| off | only the old one |
| expand | old and new side by side (roll the new one out here) |
| migrate | only the new one (advance once the rollout is done); the old one can come back only through a rollback the sync allows |
| contract | only the new one, no longer touching the old structures (advance once no rollback is needed) |

`from` is three different things, told apart by where it appears:

- **`from { feature = f[.stage] }` block** on a column, table, constraint, view or enum: the
  stage the element appears at (the counterpart of `until = f`).
- **`backfill = column.x` / `sql(...)` inside that block**: where the new column's data comes
  from. (`replaces { column = ... }` and `tighten { fill = ... }` say the same without `from`.)
- **`ruin init --from-db URL`**: the database to adopt; nothing to do with lifecycles.

What each stage does:

- **expand:** adds the new structures. `NOT NULL` is relaxed on both columns, because old and
  new app instances are both writing. Other constraints stay enforced, and they follow their
  columns' stage. Backfills existing rows and installs sync triggers. A column filled by
  copying is added **without its default** (so the copy sees which rows it has not filled):
  with sync it gets the default at contract (the triggers fill inserts that leave it out
  meanwhile), without sync at migrate (a merge: at contract). Into a table the feature creates,
  it has it from the start. SQLite rebuilds the table to set it.
- **migrate:** without sync, a catch-up backfill (rows old instances wrote during the rollout)
  and the copy's default; with sync, nothing to catch up (the triggers copied every write).
  Columns stay relaxed and triggers stay, so the app can still be rolled back.
- Insert triggers, per column pair: a value in the new column wins (mirrored back with two-way
  sync), else the old column's value is copied; for a plain copy whose old column has no default
  and no unique key on either, an insert leaving both NULL gets the new column's default in
  both (existing rows are copied as they are). A trigger cannot tell an omitted column from NULL. Validate warns when the two
  columns' defaults differ; give them the same one where you can.
- **contract:** checks that tightened columns have no NULLs (refusing otherwise, listing the
  rows), drops the old structures, and switches views to the new columns, keeping the views'
  output names.
  Needs `--allow-destructive=email_rename` (approves only this feature's drops).

Views over a column a feature changes: write them in their final shape (reading the new
column); ruin derives them at earlier stages, keeping their output names, types and order.
Before expand they read the stand-in: the old column (`email AS email_address`) for a plain
copy, or `CAST((<using>) AS <new type>)` for `replaces { using }` / `from { backfill = sql() }`
(each engine casts where the cast provably gives what the column stores, so values look the
same before and after the switch, and otherwise reads the expression bare: Postgres casts to the
type, with the replaced column's `COLLATE` for strings; MySQL casts only `DECIMAL(p,s)`, `DOUBLE`,
`FLOAT`, `DATE`, `DATETIME` and `JSON` columns (integers, strings and `time` read bare); SQLite
reads through a `CASE` converting as the column's affinity does; a plain copy reads the bare other
column, never cast; in a project whose environments use different engines, MySQL and SQLite read
every derived column bare, as `feature finish` can only write it uncast). Upgrading from a ruin
before #76 replaces such views once on MySQL and SQLite. MySQL views keep a non-default
`ALGORITHM` and `SQL SECURITY` through any replace, and their `DEFINER` where ruin's user may set
it (`SET_ANY_DEFINER`, `SET_USER_ID` or `SUPER`) and the account exists; otherwise ruin's user
becomes the definer and the plan says so. They switch in place (`CREATE OR REPLACE VIEW`; SQLite drops and creates) after
expand's backfill. Views written against the old column are derived from contract with the old
column (plain copy) or `CAST((<reverse>) AS <old type>)`; without `reverse` that is an error
(write the view in final shape, or add `reverse`). A derived cast column can't be written
through the view: plans warn (Postgres and MySQL: that column; MySQL: the whole view when the
expression has a subquery). `SELECT *` (or `t.*`, `TABLE t`) over a table whose columns a feature
adds or removes warns, and stops the feature leaving off (moves of a feature already past off,
and rollbacks, go on); the message lists the final-shape columns to write instead. A view reading a table or view a stage leaves out is an
error at that stage. `feature finish` writes derived views as the environments' engine spells
the casts; with mixed or unknown engines (set `dialect` on environments whose URL is all
`${VAR}`) it writes them uncast (MySQL and SQLite read them uncast all along in such projects) and warns that Postgres will drop and create them once, with values losing the cast's form. `ruin validate` loads and
checks every stage of each feature (others held at the environment's stages), including views
reading other views' columns.

A column moving to another table (split or merge): a view reading it where its own copy is
absent reads the other table's copy by a correlated subquery on the one-to-one key (`(SELECT
_m.bio FROM user_profiles _m WHERE _m.user_id = u.id) AS bio`, read-only through the view; MySQL:
the whole view). For SQL ruin can't derive, or a hand-written join, give the view a `before`
block; `sql` stays the final shape:

```hcl
view "user_bios" {
  sql = "SELECT u.id, p.bio FROM users u LEFT JOIN user_profiles p ON p.user_id = u.id"
  before {
    feature = profile_split            # or profile_split.migrate; the stage defaults to contract
    sql     = "SELECT id, bio FROM users"
  }
}
```

`before.sql` is used while the feature is below the stage, `sql` from it on; neither is derived.
One `before` per view, and none on a view that also reads what another feature changes (declare
a new view for that one). `feature finish` deletes the block. Two view blocks under one name
(the old `until = f` / `from { feature = f.contract }` pattern) are an error whose message prints
the equivalent `before` block: paste it in, and the database plans no changes.

Rollbacks (`ruin feature set f off`, or `expand` from migrate) follow the sync mode, not the
stage: allowed when every pair of the feature (`replaces`/`from { backfill }` column whose source
the same feature removes, moved column) is `sync = "bidirectional"` (the default for plain-copy `replaces` and moves), refused
when one is `"forward"` or `"none"` (the new version's writes exist only in the new column; the
error names the pairs, `--allow-backward` forces it). An enum value rename may roll back to off from
expand or migrate (rows rewritten back), not migrate -> expand. Features without pairs (`tighten`,
standalone `until`) may roll back from expand or migrate. Never from contract (unless forced with
`--allow-backward`, which recreates the removed structures empty: the old column NULL in every
existing row, an enum's old value admitted again; going on to off then fails the pre-check if
the old column was NOT NULL, until the rows are filled). Dropping new
columns on the way back still needs `--allow-destructive=<feature>`.
`tighten { fill }` on a column a bidirectional `replaces` adds: the fill reaches the old column
through the reverse sync, and a rollback keeps it (old NULLs now read the fill value). Not
refused as lossy (nothing the old version wrote is lost); if the old version must keep its NULLs,
use `sync = "forward"`, or put the `tighten` under a second feature with `requires =
[feature.<first>.contract]` (the fill runs after the old column is gone). Not a data step: the
reverse sync carries its writes back at migrate, and at contract the NOT NULL pre-check runs first.

**Feature dependencies:** `requires = [feature.f.contract]` in `feature "g"` (next to
`lifecycle = true`; the stage defaults to contract): g may leave off only once f is there, in each environment. Load
A move breaking it is refused (plan/apply, `feature advance`/`set`), whatever the flags; files
already out of order still load, so moves that don't make it worse (advance f, set g off) put it
right, and `validate` reports it. `--walk` moves f first; `ruin features` shows `off (blocked:
requires f.contract)` or `expand (out of order: ...)`. Emergency rollback of both in one apply: `ruin feature set g off f migrate --allow-backward`
(more NAME VALUE pairs, checked together); f alone is refused while g is past off. Prefer it to
`apply -F`, which leaves ruin.toml saying otherwise. Two lifecycle features touching the same
column (a chained rename `b replaces a` under f then `c replaces b` under g, or a `tighten` under
g on f's column) are refused unless the later requires the earlier at **contract**. Cycles are
refused.

`tighten` can sit on a column `replaces` adds (same feature, or an ordered other one): its
`fill` runs after the copy, for rows whose old value is NULL, so the new column can be NOT NULL.
- **finish:** once every environment is at contract, `ruin feature finish email_rename`
  rewrites the files into the final shape (carried constraints and moved foreign keys written
  out). `ruin plan` then shows no changes.

`replaces` carries the old column's constraints over: each unique constraint, index, check
(expression rewritten) and foreign key on `email` gets an equivalent on `email_address`, present
from expand, named by swapping the column name inside the constraint's name
(`users_email_key` -> `users_email_address_key`, else `<name>_<new column>`; cut with a hash
past 63 bytes). The plan that moves the feature to expand lists each carried name
(`users (f): unique users_email_key -> users_email_address_key`). Keep declaring the old
column's constraints as they are: the old ones go at contract. Foreign keys in other tables
referencing `email` move to `email_address` at contract. One declared already on the new column
is not duplicated. `carry_constraints = false` opts out, and plans then warn about each
constraint that would vanish.

**Enum value renames as a lifecycle change** (design: `docs/design/enum-value-renames.md`):

```hcl
enum "account_status" {
  values = ["pending", "enabled", "closed"]     # final names; "enabled" where "active" was
  replaces_values {
    feature    = status_rename
    values     = { active = "enabled" }
    batch_size = 1000
  }
}
```

`replaces_values` (lifecycle, like `replaces`) pairs with the one-shot `renamed_values` (like
`renamed_from`). It was called `rename_values`; that name still works, with a deprecation warning.

- **off:** the old value only. Column defaults naming the new value use the old one until
  contract.
- **expand:** both values admitted (Postgres `ADD VALUE ... AFTER` the old one; elsewhere the
  check widened). No row changes. Then deploy the app version that reads both as the same
  (writing either is fine once nothing older runs).
- **migrate** (once only the new version, reading both, runs): a trigger on each column using the enum
  turns writes of the old value into the new one, then rows are rewritten in batches. Every row
  says the new value from here on; versions still writing the old value keep working.
- **contract** (once nothing writes the old value): rows rewritten again (stragglers), the old
  value removed, the trigger dropped. On Postgres removing a value recreates the type and
  converts the columns (a table rewrite under ACCESS EXCLUSIVE), the same as any removed value;
  the one-shot `renamed_values` is instant there, at the cost of the overlap.
- **expand -> off** and **migrate -> off** rewrite rows saying the new value back to the old one;
  migrate -> expand is refused (rows stay rewritten where the old version may run). `feature
  finish` removes the `replaces_values` block. Not destructive: no `--allow-destructive` needed.

**Column split and merge** (multi-column `replaces`, a "column group"; design:
`docs/design/multi-column-replaces.md`; example `examples/split-merge-columns`): one trigger per
group keeps both sides in step, one backfill fills the new side.

```hcl
# Split: one replaces per new column, each naming the old column (which stays declared).
column "name" { type = text }
column "first" {
  type = text
  replaces {
    column  = column.name
    feature = name_split
    using   = sql("split_part(name, ' ', 1)")        # reads the old column, no sibling
    reverse = sql("concat_ws(' ', first, last)")      # same on every block; reads new columns only
  }
}
column "last" { ... same feature/sync/reverse, its own using ... }

# Merge: `columns`, a `reverse` map with one entry per old column, the old columns in `before`
column "full_name" {
  type = text
  null = false
  replaces {
    columns = [column.first, column.last]
    feature = name_merge
    using   = sql("concat_ws(' ', first, last)")     # required; must not read full_name
    reverse = {                                       # leave out: sync = "forward"
      first = sql("split_part(full_name, ' ', 1)")
      last  = sql("split_part(full_name, ' ', 2)")
    }
    before {                                          # exactly the old columns; not declared elsewhere
      column "first" { type = text }
      column "last"  { type = text }
    }
  }
}
```

- Split blocks must agree on `feature`, `sync`, `reverse` (whitespace ignored) and `batch_size`
  (or give it once); every block needs `using`. A partial `reverse` map, primary key columns,
  `carry_constraints = true`, many-to-many and groups across tables are refused.
- Trigger insert rules per side: a value on the new side wins (old side from `reverse`); else
  the old side is copied forward; else the new columns' defaults (only when no old column has a
  default and no unique key covers either side). Updates carry a side that changed alone. Write
  `reverse` to tolerate NULLs (`concat_ws`, `coalesce`): the new app may write only some columns.
- Backfill: rows whose new columns are all NULL, in one `UPDATE`; a `tighten { fill }` on a new
  column runs after it. Each unique key over the new columns (one column, or several of a split)
  is checked for duplicates over existing rows first, comparing as the columns store values.
  MySQL refuses a `using` subquery on its own table (error 1093).
- A group reading a column another pair replaces needs `requires` ordering the two features (the
  other way round too); the same feature is refused (the triggers would run in no set order).
- Nothing is carried: plans warn about constraints on old columns; declare the new ones.
  Views over group columns switch as for single `replaces` (casts of `using`/`reverse`).
- `feature finish` removes the blocks (and `before`), the old columns and their constraints.

**Table split and merge** (moving columns between two tables keyed one to one; design:
`docs/design/table-split-merge.md`): `replaces` names a column of the other table. Files show
the final shape; the old column is derived when not declared (declare it, or keep its
constraints declared, as for a same-table `replaces`).

```hcl
# Split: users.bio moves to user_profiles (a merge is the same with the roles swapped:
# users.bio replaces table.user_profiles.column.bio, and user_profiles gets until = f).
table "user_profiles" {
  from { feature = profile_split }          # required for a split: the table appears at expand
  column "user_id" { type = bigint }
  column "bio" {
    type = text
    replaces {
      column  = table.users.column.bio
      feature = profile_split
      # sync = "forward" | "none"            (default "bidirectional"; MySQL: forward only)
      # batch_size = 1000
    }
  }
  primary_key { columns = [column.user_id] }
  foreign_key "user_profiles_user_id_fkey" {
    columns    = [column.user_id]            # the child's whole primary key...
    references = [table.users.column.id]     # ...referencing the parent's: required
    on_delete  = cascade                     # required while the columns move
  }
}
```

- The child must be a table the feature creates (`from { feature = ... }`). A split into a table
  that already exists is refused when the feature would leave off (no override; an empty
  database is fine): ruin's rows there would collide with the old version's own inserts, and a
  rollback would leave them. Split into a new table instead, or drop or rework the existing one
  first. Merges into an existing parent are fine. (A feature already past off under an older
  ruin carries on.)
- A missing child row reads as NULL in every moved column: rows are copied (and created by the
  triggers) only where some moved column has a value. So the new app version inserts the parent,
  then its own child row; it should upsert child rows (`ON CONFLICT` / `ON DUPLICATE KEY`) and
  read them with a LEFT JOIN, since an old version's write may have created the row already.
- expand: copy across in batches (`copy bio from users to user_profiles`), triggers on both
  tables (MySQL: on the old side only; it refuses triggers writing back, so `sync =
  "bidirectional"` is refused there with a message). Deleting a child row clears the parent's
  copies; deleting a parent cascades. migrate: catch-up copy without sync only. contract: triggers dropped, old
  columns (split) or the old table (merge, `until`) dropped: `--allow-destructive=<feature>`.
- Not supported (refused with a message): `using`/`reverse`/`carry_constraints` across tables,
  moving key columns, moving both ways at once, one pair of tables under two features. Views
  reading the moved column read the other table's copy (a subquery on the key) where theirs is
  absent; one reading a table absent at a stage (a new child before expand, a merged child at
  contract) needs a `before` block (see views above). Constraints on the old column don't follow it (plans warn). Moving rows to an
  archive table (a horizontal split) or merging two same-shaped tables is out of scope.
- `feature finish` removes the `replaces` blocks, the old columns (declared ones too) with their
  constraints, an `until` table and views' `before` blocks; an old-form view over the parent gets
  the subquery written (rewrite it as a `LEFT JOIN`, which engines plan better).

**Renaming a table** (design: `docs/design/table-replaces.md`): a table-level `replaces` on the
table under its new name. Files show the final shape: foreign keys, grants, data blocks and
views name the new table (before expand ruin maps them to the old name; a view reads
`FROM users AS accounts`). The old table must not be declared.

```hcl
feature "rename_users" { lifecycle = true }

table "accounts" {
  replaces {
    table   = table.users                   # the existing table; no `mode` (a rebuild is a
    feature = rename_users                  # separate `rebuild` block)
  }
  column "id" { type = bigint }
  ...
}
```

- expand: the table is renamed and a *compatibility view* under the old name (every column, in
  table order) serves the old app version, written through. Postgres and SQLite: one
  transaction. MySQL: a placeholder table swapped in with one `RENAME TABLE` (no gap), with a
  progress record in `_ruin_meta`; an apply stopped anywhere is finished (or, back at off,
  undone) by the next plan. migrate changes nothing. contract drops the view: no data lost, but
  `breaks readers of users`, so it needs `--allow-destructive=rename_users`. Every rollback
  (to off: the view goes, the table gets its old name back) loses nothing.
- Through the view (plans list these): TRUNCATE fails (all), Postgres `COPY users FROM` fails;
  SQLite writes go through INSTEAD OF triggers, so they report 0 changed rows, RETURNING and
  `last_insert_rowid()` don't work, UPSERT is refused, and an omitted nullable column with a
  default gets NULL. SQLite needs a primary key on the table; Postgres refuses a table with
  row-level security.
- Privileges: Postgres copies every privilege on the table (column ones too, any role's) onto
  the view; MySQL's stay on the old name, so they apply to the view, and the new name gets the
  declared ones (the plan names unmanaged roles that hold privileges on the old name only). The
  view's privileges are never revoked as undeclared. MySQL views reading the table are rewritten
  to the new name at expand (and back before a rollback); Postgres and SQLite views follow.
- Not with `renamed_from` on the same table, nor a column move (split/merge) of either table in
  flight at the same time (order them with `requires`). A user view named after the old table is
  refused. `feature finish` removes the `replaces` block and rewrites views still reading the
  old name (`FROM accounts AS users`).

**Rebuilding a table** (design: `docs/design/table-copy.md`): a `rebuild` block copies a table
into a new storage shape under the same name, for what can't change in place without a long
lock: a new primary key (and unique constraints or indexes that go with it), widening types
(`int` -> `bigint`, a longer `varchar`). Files show the final shape; `before` re-declares, in
full, what was different (`column` blocks differing only in type, which the new one must widen;
`primary_key`; `unique` and `index` by name).

```hcl
feature "widen_user_id" { lifecycle = true }

table "users" {
  rebuild {
    feature    = widen_user_id
    batch_size = 5000                       # default 1000
    before {
      column "id" { type = int }
    }
  }
  column "id"    { type = bigint }
  column "email" { type = text }
  primary_key { columns = [column.id] }
}
```

- expand (Postgres, MySQL): existing rows are checked against any key new to the shape (a data
  step with `before = [unique.<name>]` can fix them first), then a shadow table
  `_ruin_copy_users` in the new shape is created, kept in step by triggers on `users` (in the
  writer's transaction: a write breaking the new key fails, by design), and filled by a batched
  copy whose cursor is kept in `_ruin_meta`, so an interrupted apply resumes where it stopped.
  migrate re-copies anything the copy missed and checks the two tables match, both ways.
- contract swaps the shadow in under the table's name (Postgres: one transaction, every lock
  taken first; MySQL: foreign keys re-pointed first, then one atomic `RENAME TABLE`, resumable
  after a crash at any statement). Foreign keys from other tables, views (Postgres, recreated
  where their output changes type, privileges kept), sequences/`AUTO_INCREMENT`, and on Postgres
  privileges (column ones too), owner, comments, storage options, replica identity and statistics
  targets are carried over. The old table stays as `_ruin_old_users`, kept current by reverse
  triggers, until `feature finish`: rolling back from contract (`--allow-backward`) swaps back
  without losing writes. A write the old shape can't take (an id past `int`, a duplicate of the old
  key) is skipped and recorded, never failed; rolling back is then refused.
- MySQL: a child column referencing a widened key is widened too at contract (MySQL refuses a key
  between differing types), copying that table: declare it `bigint` in the files; the swap then
  needs `--allow-destructive=<feature>` and `--apply-non-destructive` holds it back. A check
  constraint on the table is refused (MySQL can't rename one, and adding one copies the table).
- SQLite: nothing until contract, which rebuilds the table in the plan's transaction keeping the
  old one; rolling back restores it as it was, losing the writes since (needs
  `--allow-destructive` as well as `--allow-backward`).
- Refused: no primary key; another lifecycle feature changing the table while the rebuild is in
  flight (until `feature finish`; order them with `requires`); a column group (multi-column
  `replaces`) in the rebuild's own feature; a table whose rename (table-level `replaces`) isn't
  finished yet, or created by a feature; a nullable column joining the new primary key (declare it
  `null = false`); objects depending on the table that ruin doesn't manage or can't read (ignored
  tables' foreign keys, ignored views, Postgres views whose SQL ruin can't parse), named by the
  gate before expand, before the swap and before a swap back; two tables referencing each other
  rebuilt at once (rebuild one, finish it, then the other); Postgres row-level security, triggers ruin doesn't manage, publication membership,
  views in other schemas; MySQL and SQLite triggers ruin doesn't manage (drop a table's own
  triggers for the rebuild and set them up again after `feature finish`). `before` can't declare
  an index the table doesn't have yet (add new indexes in a change of their own). `feature finish` removes
  the block; the next plan drops `_ruin_old_users` (DATA LOSS, `--allow-destructive`).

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
  - Data blocks in `from.hcl`/`to.hcl` are applied and converge too (`data_*` fixtures); files
    they name with `file()` sit next to them.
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
- **Lifecycle safety:** each stage stays compatible with the app versions that may run at it
  (old and new at expand; only new at migrate and contract), and allowed rollbacks lose no writes.
