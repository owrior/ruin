# One flag story: feature values applications read

Status: **implemented** (`_ruin_features`, app-only flags, `ruin features --json` and
`--env-exports`, on SQLite, Postgres and MySQL).

## Problem

The api-market team gated behaviour with environment variables (`TESSERA_CONTINUITY`,
`TESSERA_CREDENTIALS_V2`, `TESSERA_ASYNC_VAT`, `TESSERA_VAT_CACHE_ENABLED`, a tracked map in
Terraform), next to ruin's own features. Three engineers named it in the retro: "three different
switch mechanisms", and a flag set on the api but missed on the web service (ticket 024). Nobody
used ruin's on/off features, because the thing to hide was behaviour, not schema; and the
lifecycle stage of `latency_rename` was something app code had to be told separately ("deploy the
version that writes both").

What apps want to ask is: *is feature X on, and what stage is lifecycle feature Y in, for the
database I am connected to?* ruin already knows: it applies the features per environment and
records the stages per database. It just didn't say so anywhere an app could read.

## Decisions

### 1. A table in the database: `_ruin_features`

```sql
CREATE TABLE _ruin_features (
  name       VARCHAR(255) NOT NULL PRIMARY KEY,
  kind       VARCHAR(16)  NOT NULL,  -- 'flag' | 'lifecycle'
  value      VARCHAR(16)  NOT NULL,  -- flag: 'on' | 'off'; lifecycle: 'off' | 'expand' | 'migrate' | 'contract'
  updated_at VARCHAR(32)  NOT NULL   -- ISO 8601 UTC, '2026-11-02T10:15:00Z': when value last changed
);
```

One row per feature the schema files declare, written by `ruin apply`. Apps read it with plain
SQL:

```sql
SELECT value FROM _ruin_features WHERE name = 'continuity';       -- 'on' / 'off'
SELECT name, kind, value FROM _ruin_features;                      -- everything, at start-up
```

- **The database is the right place.** It is per database, so personal databases, staging and
  prod each answer for themselves, and it is exactly as current as the schema it describes: an
  app connected to a database sees the flags that database was applied with. Every service with
  a connection (api and web alike) reads the same row; nothing to set twice.
- **A real table, not a view over `_ruin_meta`.** `_ruin_meta` is key/value with JSON values and
  internal keys (expressions, step records, identity); a view would need per-engine JSON
  functions, and would make ruin's internal record a public contract. The table is a projection
  with plain text columns that reads the same on every engine.
- **Text throughout**, including `updated_at`: one contract across SQLite, Postgres and MySQL,
  sortable, and no engine-specific timestamp types. Values keep ruin's spelling (`on`/`off`, the
  stage names).
- **The versioning promise:** columns are only ever added, never renamed, retyped or removed;
  `kind` and `value` keep their spellings. Read columns by name (`SELECT name, value`, not `*`).
  It is documented here and in the skill, and the format number of `--json` (below) moves with
  any break.
- **Created by any apply** (`CREATE TABLE IF NOT EXISTS`, outside the transaction because MySQL
  commits DDL on its own), even when nothing is declared, so an app's query doesn't depend on
  whether the schema happens to declare features. Like `_ruin_meta`, it is excluded from
  introspection (`_ruin_` prefix) and can't be declared in the schema files.
- No `description` column: it would make an edited description a database change; descriptions
  are in `ruin features --json`.

### 2. When rows are written

- With ruin's own record of the stages (`_ruin_meta` key `features`), **in one transaction**, at
  the end of the apply: after the DDL, backfills, reference rows and data steps. A lifecycle row
  therefore never says a stage the database hasn't completed (a failing data step leaves both the
  record and the row at the old stage).
- **Flags turning off and lifecycle features moving back are written first**, before the DDL:
  the DDL removes what the flag gates, or what the newer stage's code uses (a rollback from
  expand to `off` drops the new columns), so apps must stop using it first. Only the row moves
  early; ruin's own stage record still moves at the end, so if the apply then fails the row
  reads the older value while the structures may still be there (the safe direction, and what
  was asked), and the next apply makes the same move again. Everything else lags the schema
  change by the tail of the apply, also the safe direction for additions (the row says `on` only
  once the table exists).
- Lifecycle stages moving forward can't be written first (the new structures don't exist yet),
  and the expand/migrate/contract rules already require app code to work at both adjacent stages
  during a move, so the brief lag is harmless.
- `updated_at` changes only with the value; rows already right are not touched.
- Each step of a `--walk` is its own apply, so the rows follow the database stage by stage.
- Rows are read back for planning: a row changed by hand shows in the next plan
  (`~ continuity (flag): off -> on`) and applying puts it back; the rows are part of the current
  schema's fingerprint, so a saved plan goes stale when a flag is flipped in between.

### 3. App-only flags: yes, with no new syntax

A `feature "continuity" { default = false }` that nothing references with `enabled` is a flag only
the app reads. It already parsed; what was missing is that its value went anywhere. Now:

```hcl
feature "continuity" {
  default     = false
  description = "Continuity page (web + api)"
}
```

```toml
[env.staging.features]
continuity = true
```

`ruin apply -e staging` (or `ruin feature set continuity on -e staging`) writes the row; the plan
shows it (`No schema changes.` then `~ continuity (flag): off -> on` under "Feature values for
applications"), `plan --detailed-exitcode` exits 2, and the apply is confirmed like a schema change
(previously a record-only apply wasn't: no app could see it). The same flag can also gate schema
(`enabled = feature.continuity`), which is the point: one switch for both.

*Why this is the stated goal, not scope creep:* without it, ruin covers only the flags that gate
schema, and the team's actual flags (all behaviour) stay env vars: still two mechanisms. With it,
ruin.toml is the one place flags live per environment, reviewed like the schema, visible in `ruin
features`, applied by the same pipeline. It costs no new syntax and no new concepts.

**Deliberately not a flag service:** no per-user targeting, percentages, segments, or runtime
toggling outside an apply. A flip is a ruin.toml change and an apply (seconds, no DDL); teams
needing gradual rollouts keep a flag service for those and use ruin for the per-environment ones.

### 4. Rows of features no longer declared stay

Removing a declaration (or `ruin feature finish` on a lifecycle feature) leaves its row as it was:
a finished lifecycle feature stays at `contract`, a removed flag keeps its last value. Deleting the
row would flip what running app instances see at the moment the pipeline applies (a removed flag
that was `on` would read as missing, i.e. off, until the new app version is out). So: **remove the
check from the app first, then the declaration.** A database created after the declaration is
gone has no row, so app code must not depend on a feature the schema no longer declares. Stale
rows are harmless and can be deleted by hand.

### 5. Reading it from an app

Read at start-up or with a short cache (seconds to a minute) per process; per request is fine for
small services (a primary-key lookup). Decide once what a missing row means (normally: off, or
"stage not reached"), and treat a missing table (a database ruin hasn't applied with this version
yet) the same way.

```rust
use std::collections::HashMap;

/// Feature values applied to this database (ruin's `_ruin_features`).
pub struct Features(HashMap<String, String>);

impl Features {
    pub async fn load(pool: &sqlx::PgPool) -> sqlx::Result<Self> {
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT name, value FROM _ruin_features").fetch_all(pool).await?;
        Ok(Features(rows.into_iter().collect()))
    }

    /// An on/off feature (false without a row).
    pub fn on(&self, name: &str) -> bool {
        self.0.get(name).is_some_and(|v| v == "on")
    }

    /// Whether a lifecycle feature has reached `stage` (off < expand < migrate < contract).
    pub fn reached(&self, name: &str, stage: &str) -> bool {
        const ORDER: [&str; 4] = ["off", "expand", "migrate", "contract"];
        let rank = |s: &str| ORDER.iter().position(|o| *o == s);
        let have = self.0.get(name).and_then(|v| rank(v.as_str()));
        matches!((have, rank(stage)), (Some(have), Some(want)) if have >= want)
    }
}
```

For lifecycle features, test "reached" rather than equality: `reached("latency_rename",
"migrate")` stays true at contract, and the expand/migrate/contract rules mean the code behind it
must work at the stage before and after any move anyway.

### 6. Personal databases and overrides

`ruin.local.toml` and `-F` change the values ruin applies, so they change the rows **of that
database only**, which is exactly what a developer's locally running app reads:
`ruin feature set continuity on --local` turns the flag on for this checkout's database and app,
and no one else's. Staging and prod keep what ruin.toml says. `-F` lasts one apply: the next
plain apply puts the committed value back (and the plan says so), which is the visible behaviour
`-F` already has for schema.

### 7. `ruin features --json` and `--env-exports`

For deploy scripts and CI, and services without a database connection. (The `//` comments are
annotations for this note, not part of the output.)

```console
$ ruin features --json [-e prod] [--live]
{
  "format": 1,
  "project": "tessera",
  "environments": {
    "prod": {
      "features": {
        "continuity": {
          "kind": "flag",
          "value": "on",                    // what this environment is set to (applying writes it)
          "source": "ruin.toml",            // or "schema" (the default), or "ruin.local.toml"
          "description": "Continuity page",
          "database": {                     // --live only: the row, or null without one
            "kind": "flag", "value": "on", "updated_at": "2026-11-02T10:15:00Z"
          }
        }
      },
      "database_error": "..."             // --live only, when the database can't be read
    }
  }
}
```

`format` is 1; fields are only added, and a breaking change bumps it. Environments are in
ruin.toml's order, `-e` limits the output to one (as it does the plain `ruin features` table).

`ruin features -e prod --env-exports [--prefix TESSERA_] [--live]` prints
`export TESSERA_CONTINUITY=true` per feature (flags as `true`/`false`, lifecycle features as the
stage name; names upper-cased, other characters as `_`), for
`eval "$(ruin features -e prod --env-exports --live --prefix TESSERA_)"` in a deploy script.

- *Worth it?* Yes, but as the second-best path, and documented so. It fixes the incident the
  retro describes (web and api get their values from the same place, generated, not typed), and
  covers services that don't connect to the database. But an exported variable is frozen at
  deploy time: flipping a flag reaches such a service only with its next deploy, while apps
  reading the table see it at their next read.
- **`-e` is required** (no default): a deploy script must never export dev's values into prod by
  omission. With `--live` the values come from the database rows (every declared feature must have
  one: apply first), i.e. what was actually applied; without it, what ruin.toml says.

## Rejected

- **A view over `_ruin_meta`**: see 1.
- **Only `ruin features --json`, no table**: every consumer would need the ruin binary, ruin.toml
  and credentials at start-up, and personal databases would read the committed values instead of
  their own.
- **Targeting, percentages, per-tenant values**: a flag service's job (3).
- **Deleting rows when a declaration is removed**: flips running apps (4).
- **Environment variables as ruin's input** (`RUIN_FEATURE_X`): rejected for personal databases
  already (invisible, follow you to `-e prod`); the same reasons hold.

## Upgrading

The first plan against an existing database after upgrading lists every declared feature as a row
to add (`+ continuity (flag) = off`) and exits 2 under `--detailed-exitcode`; one apply publishes
them. The stage record in `_ruin_meta` is unchanged, so older ruin versions still read it.

## Gaps

- No push: apps poll (or read at start-up). A `LISTEN/NOTIFY` hook could come later on Postgres.
- Rows of removed features stay until deleted by hand; `ruin features --live` doesn't list them.
