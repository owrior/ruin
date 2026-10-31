# Roadmap

Status of ruin's milestones. Deferred items are filed under the milestone where they fit, so
they are picked up with related work rather than forgotten.

## Done

- **M0**: workspace, CLI (`plan`, `apply`, `dump`, `validate`, `diff`), config with
  environments.
- **Feature flags**: `feature` blocks and `enabled = ...`. Plain `apply` refuses to delete data;
  `--apply-non-destructive` defers destructive changes, `--allow-destructive` applies everything.
- **Dialect refactor**: version-aware dialects, driver registry behind Cargo features, shared
  `SqlWriter`, a `Dialect::hazards` hook, and the server version recorded in plan files.
- **M1**: SQLite and Postgres introspection, plan/apply, SQLite table rebuilds, and a shared
  fixture test kit run against Postgres 14–18.
- **M2**: hazards, fingerprinted saved plans, `ruin drift`, and the `_ruin_meta` record of
  expressions as written vs. as stored.
- **M3**: renames (`renamed_from`), check constraints, views with dependency-aware recreation,
  enums.

## Done: hardening

- Generated columns are detected and refused with a clear error, instead of being misread
  (Postgres) or silently dropped by a rebuild (SQLite).
- Postgres TLS following libpq's `sslmode` (`disable` through `verify-full`, plus
  `sslrootcert`), via rustls. The live suite runs over TLS.
- Unique constraints, as distinct from unique indexes.
- Drop-and-recreate pairs count as "replace" in plan summaries.

## E1–E5, expand/migrate/contract

Design: [`design/expand-migrate-contract.md`](design/expand-migrate-contract.md).

- **E1** (done): lifecycle features with `from`/`until`, a stage per environment recorded in
  each database, the one-step rule, `NOT NULL` relaxed until contract with other constraints
  following their columns, `backfill` at expand and migrate, labelled plans, `ruin features`,
  and `ruin feature finish`. Example: `examples/rename-column`.
- **E2** (done): batched, resumable backfill (primary key or row id, skipping NULL sources,
  per-batch commits on Postgres), checks before contract tightens columns, and apply reporting
  rows backfilled.
- **E3** (done): dual-write sync triggers (`from { sync = "bidirectional" | "forward" }`) for
  Postgres and SQLite, plus views switched automatically between old and new columns (output
  names kept, written into the files by `feature finish`),
  closing E1's stale-copy gap; restored after SQLite rebuilds. `NOT NULL` stays relaxed, since
  SQLite triggers can't fill a row before the check. Early `NOT NULL` on Postgres is a possible
  refinement.
- **E4** (next): recipes (rename, change type, add `NOT NULL`, split table).
  - *Deferred here:* renaming a column used in a check expression can cause a harmless drop
    and re-add of the check on Postgres. Rewrite expression identifiers as part of the rename
    recipe.
- **E5** (optional, Postgres only): versioned view schemas.

## Then: M4, MySQL and Postgres extras

- MySQL dialect: alias table, `SqlWriter` overrides, feature table, a hazard for DDL that can't
  roll back, introspection, and a CI matrix.
- Postgres extras: functions, triggers, row-level security, `CREATE INDEX CONCURRENTLY`.
- *Deferred here:*
  - Enforce enums on SQLite with a generated `CHECK`. Do it alongside MySQL's inline `ENUM`,
    which touches the same code.
  - Standalone sequences.
  - Schemas other than `current_schema()` (Postgres), and databases (MySQL).
  - Per-dialect options and the `dialect "postgres" {}` HCL block.

## Known limitations

- Introspection ignores what ruin does not model yet: exclusion constraints, and partial or
  expression indexes (the latter are refused rather than misread).
- Foreign-key cycles between two tables created in the same plan are rejected.
- Widening a type is flagged "may fail", which is too cautious. It should come from a
  per-dialect table of safe casts.
