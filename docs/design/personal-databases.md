# Personal databases: per-checkout stages, walking, `disposable`, "behind"

Status: **implemented** (`ruin.local.toml`, `--walk`, `disposable` / `allow_local_disposable`,
`feature set/advance --local`, the behind/ahead summary under `ruin plan`).

## Problem

The api-market team gave each engineer a personal database (`tessera_<who>`, picked by a
`${VAR}` in the committed `ruin.toml` URL), and all of them were environment `dev`. Lifecycle
targets are keyed by environment name, so:

- Committing `dev = "expand"` retargeted every engineer's database at once; trying a stage on
  one's own database meant editing the shared file.
- A database that missed two of a teammate's moves (`off` while `dev = "migrate"`) was refused
  ("cannot move from off to migrate in one apply"); the only way through was `--allow-skip`,
  which skips the data steps of the stages in between, or editing ruin.toml twice.
- After a teammate finished a feature, a personal database still at an earlier stage planned a
  `DATA LOSS` drop of the old column and needed `--allow-destructive` on a throwaway database.
- The most common interaction was "my database is behind main": 8 failing tests and 20 minutes
  before someone noticed `calls.duration_ms` was missing. The plan said what it would do, not
  what that meant.

The stage itself is already recorded per database (`_ruin_meta`), and plans already compare it
with the target. What was missing is a per-checkout target, a safe way to catch up more than one
stage, and a plain statement of where a database stands.

## Decisions

### 1. Targets: `ruin.local.toml` layered over `ruin.toml`

A checkout may have `ruin.local.toml` next to `ruin.toml` (`<stem>.local.toml` for `--config
<stem>.toml`), kept out of version control:

```toml
[env.dev.features]
latency_rename = "migrate"

[env.dev]
disposable = true      # only if ruin.toml allows it (below)
```

Precedence, highest first: `-F name=value` (one run) > `ruin.local.toml` > `ruin.toml`'s
`[env.X.features]` > the schema's default. Plans name the source (`f: ruin.local.toml says
expand; the database recorded off: ...`), `ruin features` marks local values `(local)`, and
`plan`/`apply` print a `Local overrides (ruin.local.toml, this checkout only): f = expand
(ruin.toml has off)` line whenever the file changes anything for the environment in use, so a
forgotten override is never silent.

- The file may set only `features` and `disposable`, per `[env.<name>]`, and only for
  environments `ruin.toml` defines (unknown keys and environments are errors: a typo must not be
  silently ignored, and URLs, schema paths and `project` are team decisions).
- **No environment variables** (`RUIN_FEATURE_<NAME>`). They were considered and rejected: a
  variable exported in a shell follows the engineer to `-e staging`, is invisible in review and
  in the checkout, and `-F` already covers the one-run case. The file is visible, scoped to the
  checkout, and printed on every plan.
- `ruin feature set/advance --local` writes into `ruin.local.toml` (creating it, with a note to
  keep it out of version control; removed again if the apply fails or is declined). Without
  `--local`, writing `ruin.toml` while the local file overrides the same feature is refused: the
  new committed value would be shadowed, and the apply would not do what was asked.
- `ruin feature finish` removes the feature from `ruin.local.toml` too.

*Rejected:* "ruin.toml as a ceiling" (a database moves only when advanced explicitly, up to the
committed stage). It would make plain `apply` stop converging a database to the files, which is
what pipelines rely on for staging and prod, and what made personal databases pleasant ("edit,
plan, apply"). Catching up is better served by walking (below).

### 2. Walking through stages

`ruin apply --walk` (and `plan --walk`) handles a feature more than one stage behind its target
by applying each stage in turn: `off -> expand -> migrate -> contract` as three plans in one
command. Each step is planned against the database as the step before left it, printed, gated
and confirmed like its own apply, and runs that stage's constraint pre-checks (against the rows as the step before left them), backfills, data steps, verify gates and
contract checks in order. A failing gate or check stops the walk at a stage the database can
stay at ("The walk stopped at step 3 of 3 ...; run `ruin apply --walk` again to go on").

- `lifecycle::walk(recorded, target, requires)` computes the targets: each step moves every
  lagging feature one stage; features within one step of their target move in the first step; a
  feature whose `requires` the step would not meet waits until it does; the last step is the
  target itself. Backward moves are not walked: they go in the first step, where the rollback
  rules decide whether they may, and an empty database needs no walk (nothing to migrate).
- `ruin plan --walk` shows the first step's plan and lists the rest ("Then step 2: f: expand ->
  migrate; step 3: ..."); later steps can't be planned before earlier ones run, so `plan --walk
  -o` is refused (save one stage at a time instead). `--walk` conflicts with `--allow-skip`.
- **Default only for disposable environments.** Walking is exactly as safe as running the
  applies one after another, minus the time between them, and that time is the point of the
  one-step rule on shared environments: roll out the app version that writes the new column
  and retire the old instances before migrate, and stop needing a rollback before contract. A walk on prod would make a mistaken
  commit (`prod = "contract"` while prod is at expand) run straight through; contract's drops
  still need `--allow-destructive=<feature>`, but a `tighten` contract (adding `NOT NULL`) is not
  destructive and would break old instances that still write NULLs. So shared environments keep
  the error, which now suggests `--walk` (explicit, per run) next to `--allow-skip`; disposable
  ones, where no old app versions run, walk by default.

### 3. `disposable = true`

Per environment, in `ruin.toml` (a reviewed team decision) or `ruin.local.toml` (see below):

- **Implies `--allow-destructive`**: plans say `This plan deletes data. [env.dev] is disposable
  (ruin.toml), so ruin apply applies it without --allow-destructive`, and apply prints a `Note:`
  line before applying. Hazards are still listed in full. `--apply-non-destructive` still defers
  when given; an explicit `--allow-destructive=f` still scopes.
- **Implies `--walk`.**
- **Not auto-approve.** The confirmation is the moment someone reads the plan ("is this the
  database I meant?"), which matters as much for a personal database whose URL comes from an
  environment variable; scripts pass `--auto-approve` as before.
- **Not when the database looks like someone else's.** If the plan carries the identity guard's
  other-checkout hazard (same project and env, last applied from another checkout, and the plan
  drops or rebuilds), `disposable` does not cover the data loss: a URL pointing at a teammate's
  database is exactly the case to stop.
- **Local opt-in needs a committed allowance.** `ruin.local.toml` may set `disposable = true`
  only for an environment whose `ruin.toml` section says `allow_local_disposable = true` (or is
  already `disposable = true`); otherwise loading the config fails with an error naming both
  options. A stray local file can never make staging or prod disposable. The local file may
  always set `disposable = false` (opting one checkout out).

### 4. Behind or ahead: one line under the plan

`ruin_core::divergence` reads the plan's operations into objects the files declare and the
database lacks (`missing`), objects in both that differ (`changed`, renames included), objects
only in the database (`extra`), and data steps to run. Operations a lifecycle feature's stage
move explains (labelled with the feature) are reported as stage moves instead; SQLite table
rebuilds are read element by element (columns, indexes, constraints, primary key), views
recreated unchanged around a table change don't count, and generated enum checks aren't objects.

- Only behind (no `extra`): `Your database is behind the schema files: 1 table, 2 columns to
  add; lifecycle f off -> contract. Run: ruin apply -e dev --walk --allow-destructive=f`. The
  command carries the flags this plan needs (`--walk`, scoped or full `--allow-destructive`),
  none of them in a disposable environment.
- With `extra`: `The database has objects the schema files don't declare: table experiments,
  column t.scratch. They may come from another branch (applying that branch's files keeps them)
  or have been made by hand; applying these files drops them.`, plus what is behind, and the
  command. When the database recorded a lifecycle feature the files no longer declare, the
  summary says so ("finished?"): the drops are then likely its old structures.
- "Changed" counts as behind: ruin treats the files as the truth, and a type that differs could
  be either side's doing. The line that matters for "can I just apply?" is `extra`.
- Printed by `ruin plan` (including `--detailed-exitcode`, the pre-flight check scripts run),
  not by `apply`, which shows the plan and asks.

## Gaps

- `ruin init` does not add `ruin.local.toml` to `.gitignore`; `feature set --local` says to.
- A walk can't be saved as one plan file.
- The summary is from the first step of a walk; later steps' objects are not counted (their stage
  moves are).
