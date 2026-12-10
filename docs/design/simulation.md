# Simulation testing (`ruin-sim`)

Status: spike (SQLite). Modelled on TigerBeetle's VOPR and fuzzers.

## Why

Fixtures check cases someone thought of. The api-market simulation found what nobody thought
of, but needs a team of agents and days. `ruin-sim` searches the space between: thousands of
random but reproducible runs a minute, each a sequence of schema edits, application writes and
saved-plan checks against a live database, with ruin's invariants asserted after every round.

## One seed, one run

- `ruin-sim run <seed>` takes a number or a git commit hash (its first 16 hex digits). The seed
  feeds one generator (`prng.rs`, Xoshiro256++ seeded through SplitMix64, owned here so runs
  don't change with dependency versions, integer probabilities only) that decides everything:
  the run's shape, every edit, every row. A failure prints the seed and the commit (with
  `-dirty` for uncommitted changes); `run <seed> --events-max <round> --verbose` replays it.
- Nothing else is random: no wall clock or hash-map order reaches a run (ruin's schema types
  are ordered maps). `loop` draws its seeds from the clock, outside the runs.
- Exit codes: 0 passed, 127 ruin panicked, 129 an assertion failed.

## Swarm options

Each seed first draws the run's shape, printed before round 1: which round kinds and which edit
kinds are enabled at all (a random subset, the rest weighted 1-100), how many tables the run
tends towards, rows per write, edits per round. Uniform weights average away the combinations
bugs need (many renames and no drops; constant default changes on few tables); swarm runs reach
them.

Edit kinds are one enum matched exhaustively (`EditKind`), so a new kind can't be added without
generating it.

## The model

The model holds the desired schema and every row the database should hold (every table has an
`id bigint` primary key the simulator assigns). Edits change the model directly, by their own
rules, never through ruin's planner: renames move rows' values, dropped columns lose them, new
columns on existing tables take their default, `ON DELETE` actions clear references or cascade
(a delete a `RESTRICT`/`NO ACTION` key would refuse isn't made), type changes convert values as
the engine does (Postgres truncates a shortened varchar, MySQL refuses it, SQLite keeps it). The
workload writes rows that satisfy the model's constraints (distinct text values, integers within
checks, references to existing parents, now and then a bigint too big for an int).
A table holds at most 1,000 rows: workload rounds stop inserting into one that has them (updates
and deletes go on). Every round compares every row, so tables kept for hundreds of rounds made
long runs quadratic (seed 11700677915527074354 on SQLite took 288 s for 1,000 rounds, nearly
all of it reading rows back); the comparison stays whole, and 1,000 rows is far past the batch
sizes (1-3 rows) the lifecycle runs use.

## Rounds and assertions

- **Edit round** (1-8 edits): add/drop/rename tables and columns, widen, narrow and convert
  types (bigint to int, text to a short varchar, integer to text and back), set/drop
  `NOT NULL` (NULLs filled first), defaults, indexes (plain, unique, expression, descending,
  partial, as the engine supports), unique constraints, primary keys (`(id)` to `(id, c)` and
  back), checks, foreign keys with `SET NULL`, `CASCADE`, `RESTRICT` or `NO ACTION`, and
  changes of a key's action; views (`SELECT id, <columns> FROM <table or view> [WHERE c IS
  NOT NULL]`) added, dropped and changed, over columns the other edits rename, retype and
  drop (a renamed column is renamed in every view over it, a dropped one leaves them, a
  dropped source takes its views); enum columns (a new enum or one another column uses, with
  or without a default), enum values added (anywhere in the list), removed (rows still
  holding one must be reported by the pre-checks) and renamed one-shot with `renamed_values`
  (rows and defaults move to the new name; the hint is dropped after the apply, as a user
  would). An enum no column uses is dropped, since SQLite and MySQL have nothing to keep it
  by. Then:
  - the schema prints as HCL and parses back to the same schema;
  - the pre-checks report a violation exactly when the model has one (a unique index over
    duplicates, a check existing rows break), naming it; the edit is then not applied. Where
    they defer to apply time (a constraint on a column the plan adds, a conversion the engine
    can't test), the apply must fail and leave the database and its rows as they were;
  - the plan is destructive exactly when the model loses a table, a column, or values (a
    truncating varchar on Postgres);
  - the statements executed are the plan's statements (a recording `Database`);
  - re-planning after apply shows no changes;
  - the live database dumps (as `ruin init --from-db` and `ruin dump` read it) with nothing
    ignored, and the dump parses, validates and plans no changes against it;
  - every row equals the model's, and every view shows the rows the model says it should.
- **Workload round**: inserts, updates and deletes; rows equal the model's after.
- **During an apply** (servers): application writes valid under both schemas at each commit
  point of the plan; all succeed, and rows equal the model's after. An insert leaves out the
  columns only one schema has, so their defaults must pass that column's checks in both (the
  schema allows `DEFAULT 5` with `CHECK (c < 1)`; only such inserts find out, #56).
- **Crashed apply** (`crash_percent` of edit rounds): see Next, item 3.
- **Saved plan round**: a saved plan is accepted by an unchanged database and refused
  ("stale") once a table appears behind it.
- **Lifecycle round** (`sim/lifecycle.rs`): starts a lifecycle feature, or moves the one in
  progress a stage. The feature is written as a user would, into the HCL the model prints:
  `replaces` (a column renamed, its old column declared or derived, any constraints on it
  carried; columns with a default too, except unique ones, where two new-version inserts
  writing NULL would both get the old default copied), `replaces` naming another table (a split:
  the column moves to a new table keyed by the parent's `id`, `ON DELETE CASCADE`, or now and
  then into such a table an earlier split left, with rows of its own; forward sync on MySQL,
  which refuses two-way), `tighten`
  (NOT NULL with a `fill`) or `replaces_values` (an enum value), with a
  `batch_size` now and then; `ruin_hcl::parse_str_with` resolves each stage, and planning
  follows the CLI (the one-step rule against the recorded stage, the backfills and NOT NULL
  verifications the move triggers). Moves are what `ruin feature advance` and `set` do (off
  -> expand -> migrate -> contract, and the rollbacks from expand or migrate), `--walk` (expand or off
  to contract, each stage applied in turn), and `ruin feature finish` at contract. Then:
  - declaring the feature at off plans nothing;
  - skips are refused; a rollback is applied where the change's sync keeps the new version's
    writes (two-way `replaces` and splits, `tighten`, an enum rename going to off) and refused
    otherwise (a forward split, an enum rename from migrate to expand), the migration then going
    on forward;
  - the old app version writes at off and expand, the new one from expand on (see "Which app
    versions run at each stage");
  - the plan is destructive exactly when a column goes (`replaces` at contract or on
    rollback); the executed statements are the plan's; the stage reached is recorded, and a
    crashed apply leaves the previous one, then planning again recovers;
  - a column the move makes NOT NULL that still holds NULLs (at contract, one `tighten` makes
    NOT NULL that the old version wrote NULL into during migrate; on rollback, a split's old
    column for rows the new version inserted without it) is reported by the pre-checks, naming
    it, and the apply fails and changes nothing; the user fills the NULLs (the triggers acting
    on that write too) and applies again;
  - re-planning shows no changes and the rows equal the model's, which moves them as the
    stage says: copied into the new column at expand (synced copies have no catch-up at
    migrate), into a split's new child table (a split into an existing table must be
    refused on leaving off, #54), NULLs filled,
    values renamed on entering migrate and contract (back on rollback), dropped columns'
    values gone;
  - the finished files (`finish_feature`) no longer name the feature and plan no changes.

  While a feature is in progress, edit rounds wait for it, and workload rounds write each row
  of the table it changes as one application version: the old version (the schema at off,
  until contract) or the new one (the schema at contract, from expand). The model applies the
  triggers to what they write: the replaced column copied both ways (on insert, by the per-pair
  rules: the new column's value, else the old one's, its default included), an old enum value written
  from migrate on stored as the new one, a split's child row updated (or inserted, when there is
  a value) from a parent write. The new version also writes a split's child rows directly
  (insert, update, delete), copied back to the parent (cleared on delete), or with forward sync
  writes the parent's copy itself. Dumps aren't checked meanwhile: sync triggers have no
  HCL of their own, so a dump taken mid-feature plans dropping them.

## Running

- `ruin-sim smoke`: 12 fixed seeds × 60 rounds, a few seconds; CI runs it, and one seed from
  the commit hash with 1000 rounds.
- `ruin-sim loop --runs N [--jobs J]`: random seeds in parallel with a progress bar; failures
  print with their replay command and are appended to `ruin-sim-failures.log`.
  `--seeds-from <log>` reruns a log's seeds; `--stop-on-failure` stops at the first.
  A seed that finishes no round for `--stall-timeout` seconds (default 120) is a failure too (a
  hang, such as a batched step that never finishes): reported with its replay command, and the
  loop exits without waiting for it. Watching rounds rather than the whole seed tells slow from
  hung: a server seed can take 20 minutes and be fine. A total `--seed-timeout` stays as a
  backstop: 600 s on SQLite and 1,800 s on a server for 300 rounds, in proportion above that.
- `--minutes N`: no seed starts after N minutes, and seeds running then stop after the round
  they are in, passing with the rounds they finished (counted as "stopped part-way" in the
  summary). The loop overruns by at most one round per seed (seconds on SQLite, rarely more
  than a minute on a server) plus, for a hung seed, the stall timeout.
- `--url <admin url>` (or `RUIN_SIM_URL`) runs on Postgres or MySQL: each seed creates its own
  database, dropped unless the seed fails (then kept, and named in the report).
  `scripts/sim-server.sh postgres 17 -- loop --runs 100` starts the server in Docker and runs
  the simulator against it.

## Scheduled runs

`.github/workflows/sim-scheduled.yml` runs `ruin-sim loop --minutes N --report <file>` on
SQLite, Postgres 17 and MySQL 8.4 (service containers), N minutes each (the `SIM_MINUTES`
repository variable, default 5, or the run's inputs). For now it runs only by hand (Actions →
"Simulation (scheduled)" → Run workflow): a daily schedule used ~600 of the private
repository's 2,000 free minutes a month. Its `schedule` goes back on once the repository is
public. `scripts/sim-file-issues.py` groups
the failures by engine and check (crashes by their message, with generated names and numbers
taken out), replays the first seed of each group once to say whether it reproduces alone, and
opens one issue per group, labelled `sim-failure` (at most 5 a run), or comments on the open
issue with the same signature (kept in a hidden marker in the body). Closing an issue means
fixed: if it comes back, a new one is opened. The job fails when any seed failed, and the logs
are kept as an artifact for 30 days.

Cost: on a private repository the free plan has 2,000 Linux minutes a month; a run with the
defaults uses about 20. On a public repository Actions minutes are free, so the schedule and budget can
grow (GitHub disables schedules on a public repository after 60 days without activity).

## Found so far

The full ledger, with how hard each was to find without the simulator, is
[`../sim-findings.md`](../sim-findings.md).

- **Pre-checks skip constraints on columns the plan adds.** A new column with a constant
  default, on a table with rows, under a unique index (every row gets the same value) or a
  foreign key (the default is no parent's id): the pre-checks say "checked when applied", the
  plan says "may fail", and the apply fails and rolls back cleanly. They could predict it: the
  rows the column will hold are known. The simulator asserts the deferred case (the apply must
  fail and leave the database as it was) and, for foreign keys, avoids defaults until the
  pre-checks handle it.

- **MySQL refuses checks on columns a foreign key's action writes** (ERROR 3823: ON UPDATE
  CASCADE, SET NULL or SET DEFAULT; ON DELETE SET NULL or SET DEFAULT), when the statement
  runs, after earlier DDL has committed. ruin now refuses the schema up front.
- **MySQL can't drop the index a foreign key uses** (ERROR 1553) when no other index covers
  its columns. The optimizer now drops the foreign key before the index and re-adds it after
  the new one.
- **InnoDB keys hold at most 3072 bytes** (ERROR 1071; utf8mb4 counts 4 bytes a character).
  ruin now computes a key's size and refuses an oversized index or unique constraint.

## Next

Postgres and MySQL run now (`--url`); the seed fixes everything ruin is given, though the
servers themselves aren't deterministic.

1. Concurrent application transactions during apply. Two levels:
   - *Interleaved at commit points* (deterministic, **done**): on servers the recorder runs a
     plan one commit unit at a time (each statement on MySQL; each run of transactional
     statements, and each non-transactional statement, on Postgres) and the application writes
     in between: seeded inserts, updates and deletes valid under both the old and the new schema
     (shared columns only; values within both schemas' checks and foreign keys; no inserts where
     a column only one schema has needs a value). Asserts: every such write succeeds whatever
     intermediate state the plan is in, and afterwards the rows equal the model's (a write lost
     or altered by a copy, or a default set after its column was added, fails). Swarm option
     `concurrent_writes_max` (0 turns it off for a run). Next at this level: writes between a
     batched backfill's batches.
   - *Truly concurrent* (`--threads N`, **done**, not deterministic): N writer threads, each on
     its own connection, write continuously during every apply, so writes land during statements,
     not only between them. Each thread owns the rows with `id % N == k`, so the outcome doesn't
     depend on how they interleave; afterwards their rows go into the model and must equal the
     database's. Deadlocks and lock timeouts are retried, and any other rejection of a valid write
     fails the run. A failure may need a few reruns of its seed. Next at this level: asserting the
     lock claims (writes the plan says can proceed don't block).
2. Lifecycle features (**done** for `replaces`, table splits, `tighten` and `replaces_values`;
   see Lifecycle round above; splits into an existing table and columns with defaults since
   #24/#27). Next: merges (a column moving back into the parent, the child going at contract),
   `replaces` with `using`, sync modes other than bidirectional, application writes at the
   commit points of a stage's plan (with triggers in the model), and old and new columns with
   different defaults.
3. Crash injection (**done**): swarm option `crash_percent` (0 for a quarter of runs) stops an
   apply after a random commit unit, as if ruin or its connection died (a crash inside a unit
   rolls it back, so stopping between units covers every outcome). A plan that is one unit
   (SQLite; Postgres without concurrent index builds) must leave the database and rows as they
   were; whatever the state, planning again must apply cleanly and reach the round's schema and
   rows. First runs: 120+ server seeds, hundreds of MySQL partial applies, all recovered.
4. More edits: views over changing columns, enums and value renames (**done**); next composite
   foreign keys, data blocks, data steps, roles and grants, table splits and merges.
5. Shrinking: replay a failing seed's op list with ops removed until it still fails.
6. Coverage marks: assert the simulator reaches rare paths (SQLite rebuilds with foreign keys
   on, foreign key cycles, rename-then-drop in one plan).
