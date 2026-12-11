# Table-level `replaces`: renaming a table with both app versions live

Issue #28. Reviewed design; the owner's decisions are recorded under [Decisions](#decisions). Rename mode
(slice 1) is built (#66): see [Implementation notes](#implementation-notes) for where the build
differs in detail. This doc covers the **rename mode**, the first slice. Rebuilding a table
(key changes, `int` -> `bigint`, partitioning) is a separate `rebuild` block, specified in
[Table rebuild](table-copy.md), a later slice. The SQL was checked on Postgres 17, MySQL 8.4 and SQLite 3.53 (see
[Verification](#verification)).

## Problem

None of these can be done today with old and new app versions live:

- **Renaming a table.** Only the instant `renamed_from` exists, so whichever app version expects
  the other name breaks the moment it runs.
- **Changing a primary key.** `primary_key` takes no `from`/`until`, and `replaces` on a key
  column fails with "primary key references unknown column".
- **Widening an `int` key to `bigint`.** Done in place, it rewrites the table under an exclusive
  lock on Postgres and MySQL.
- **Converting a table to a partitioned one** (once partitions are modelled).

The README promises "compatibility views"; today that means only view switching. This doc
solves the first problem. [Table rebuild](table-copy.md) covers the others.

## Scope

**Rename mode:** at expand the table gets its new name, and a *compatibility view* under the old
name serves the old app version until contract. It is cheap and takes an instant lock.

Out of scope, by decision:

- **A rename and a rebuild in one feature.** Rename in one feature and copy in another. Doing
  both at once would need the compatibility view to sit over a shadow table that only appears at
  contract.
- **Moving a table to another schema or database.**

## Syntax

```hcl
feature "rename_users" { lifecycle = true }

table "accounts" {
  replaces {
    table   = table.users
    feature = rename_users
  }
  column "id"    { type = bigint }
  column "email" { type = text }
  primary_key { columns = [column.id] }
}
```

As everywhere else, the files show the final shape.

- **References.** The old name appears only in `replaces`. References elsewhere (foreign keys,
  grants, data blocks, views) name the new table. ruin maps them back to the old name for the
  stage before expand, as `renamed_from` already does (`renames.rs`, `rename_table`).
- **The old table** must not be declared. It must exist whenever the new one does not, or the plan
  stops: as with a derived old column, a missing one is almost certainly a typo.
- **A table-level `replaces` always renames.** There is no `mode`: rebuilding a table keeps
  its name and carries a different risk, so it is a separate block, `rebuild { feature = f, ...
  }` ([Table rebuild](table-copy.md)). The two blocks never mean the same thing, so a plan never
  has to guess between a cheap rename and a table copy.
- **One table-level `replaces` per table.** A table cannot be replaced twice, and an old name
  cannot be replaced by two tables. `renamed_from` and `replaces` on one table are refused, since
  they say the same thing two ways.

## Stages

| stage | table | old name | rows |
|---|---|---|---|
| off | under the old name | the table | |
| expand | renamed to the new name | compatibility view, written through | |
| migrate | as expand | as expand | |
| contract | as expand | gone (view dropped) | |

- **Migrate changes nothing,** since nothing is copied or backfilled. It is kept so every feature
  has the same stages and `feature advance` reads the same.
- **Rolling back expand -> off** drops the view and renames the table back.
- **Rollbacks follow #43's rules.** Every write, through either name, lands in the one table, so
  as for a bidirectional pair, rolling back from expand or migrate is allowed and loses nothing.
  Back from contract is refused unless `--allow-backward`, as for every feature, although here
  it loses nothing either: it recreates the view.
- **Contract drops only a view,** so it loses no data, but whatever still reads the old name
  stops working. It is gated by the existing mechanism, `--allow-destructive=<feature>` (plain
  `apply` refuses it, `--apply-non-destructive` defers it). The hazard reads **"breaks readers of
  the old name"** (`breaks readers of users`), not DATA LOSS. No new flag.

**The view's columns.** The view lists **every column the table has at the current stage**, in
table order: `SELECT id, email FROM accounts`. It is not `*`, because engines differ on what `*`
means later ([view switching](view-switching.md#select-)). Columns that other features add show
up in the view too, and the old app ignores them, as it would on the table.

## Per engine

### Postgres

Expand is one transaction, under the plan's `lock_timeout` and retries (#44, [lock
safety](lock-safety.md)):

```sql
ALTER TABLE users RENAME TO accounts;
CREATE VIEW users AS SELECT id, email, name FROM accounts;
GRANT SELECT, INSERT, UPDATE, DELETE ON users TO app_old;     -- copied table privileges
GRANT SELECT (email) ON users TO reporting;                   -- copied column privileges
COMMENT ON VIEW users IS 'ruin: compatibility view for accounts (feature rename_users)';
```

- **Writes.** A single-table view of plain columns is automatically updatable. Inserts get the
  base table's defaults and identity. `RETURNING`, row counts and `ON CONFLICT` behave as on the
  table.
- **No downtime.** A writer running server-side prepared `INSERT ... RETURNING` on four
  connections throughout the transaction saw no errors: its plans re-resolve `users` to the view
  after the commit.
- **Locks.** `AccessExclusiveLock` on the table, held for the instant the transaction takes.
  No statement here scans or rewrites, so none holds others up in #44's sense and no up-front
  `LOCK TABLE` is taken: each statement's wait is bounded by `lock_timeout` (`--lock-timeout`,
  2s by default), and a timeout rolls the transaction back and retries it (`--lock-retries`).
  The plan declares the locks, checked by `declared_locks_match_pg_locks`.
- **Contract** is `DROP VIEW users`, which takes `AccessExclusiveLock` on the view only.

### MySQL

**The problem.** DDL auto-commits, so `RENAME TABLE` followed by `CREATE VIEW` leaves a gap with
no `users`. Writers saw it: 4 to 5 `ERROR 1146 (Table 't.users' doesn't exist)` per run. `CREATE
VIEW` is also refused under `LOCK TABLES` (`ERROR 1192`).

**The fix.** `RENAME TABLE` is atomic across all its pairs, and it renames views too. So ruin
creates the view first, against an empty placeholder table that already has the new name, then
swaps the view and the table in with one statement:

```sql
CREATE TABLE accounts LIKE users;                                -- empty placeholder, metadata only
ALTER TABLE accounts COMMENT = 'ruin placeholder: rename_users';
CREATE ALGORITHM = MERGE SQL SECURITY DEFINER
  VIEW _ruin_compat_users AS SELECT id, email, name FROM accounts;
RENAME TABLE accounts TO _ruin_placeholder_accounts,
             users TO accounts,
             _ruin_compat_users TO users;
DROP TABLE _ruin_placeholder_accounts;
```

A view names its tables by name, so after the swap it reads the real `accounts`. With the same
writers running, this had zero errors.

- **Writes.** Through the view, `LAST_INSERT_ID()`, `ROW_COUNT()` and `INSERT ... ON DUPLICATE
  KEY UPDATE` behave as on the table. `ALGORITHM = MERGE` keeps it updatable.
- **Privileges.** `SQL SECURITY DEFINER` (the default) runs the view with the privileges of the
  user ruin connects as.
- **Locks.** The plan takes a metadata lock on both names. This design sets a short
  `lock_wait_timeout` for these statements to bound the wait; main's lock safety (#44) doesn't
  cover MySQL yet, so this is new for this sequence (each step is resumable, see below).
- **Contract** is `DROP VIEW users`.

**Rollback** is the same trick in reverse (verified):

```sql
CREATE OR REPLACE VIEW user_emails AS SELECT id, email FROM users;   -- 1. views rewritten at expand point back
RENAME TABLE users TO _ruin_drop_users, accounts TO users;            -- 2. the view out, the table in
DROP VIEW _ruin_drop_users;                                          -- 3.
```

Step 1 comes first: until the swap, `users` is the compatibility view, so those views keep
working. After it, `users` is the table again.

**Crash recovery.** Every statement auto-commits on its own. Before each step ruin writes the
step it is about to take to `_ruin_meta`, under the feature. The next plan recognises each
in-between state and finishes the move, or undoes it if the target stage is now off:

| Interrupted after | What introspection finds | Next plan |
|---|---|---|
| `CREATE TABLE accounts LIKE` (or its `COMMENT`) | an empty `accounts`, shaped like `users`, with the placeholder comment (or the progress record) | Carries on from the view. A non-empty `accounts`, or one without the marks, is never taken for a placeholder: the plan stops, naming it. |
| `CREATE VIEW _ruin_compat_users` | that view | Carries on with the `RENAME`. |
| the `RENAME` | `accounts` (the table), `users` (the view), `_ruin_placeholder_accounts` | Drops the placeholder, then rewrites dependent views. |
| some dependent views rewritten | the others still reading `users` (through the view, so still working) | Rewrites the rest (`CREATE OR REPLACE`, idempotent). |
| a rollback's `RENAME` | `users` (the table), `_ruin_drop_users` (a view) | Drops the leftover view. |

Recognition always needs both a name ruin reserves (`_ruin_compat_*`, `_ruin_placeholder_*`,
`_ruin_drop_*`) or the placeholder's marks, **and** the feature's progress record. Something that
matches only one of the two is reported, not touched.

### SQLite

Views are read-only ("cannot modify users because it is a view"), so writes go through `INSTEAD
OF` triggers. Expand runs in the plan's transaction:

```sql
ALTER TABLE users RENAME TO accounts;
CREATE VIEW users AS SELECT id, email, name FROM accounts;
CREATE TRIGGER _ruin_compat_users_ins INSTEAD OF INSERT ON users BEGIN
  INSERT INTO accounts (id, email, name) VALUES (NEW.id, NEW.email, coalesce(NEW.name, 'anon'));
END;
CREATE TRIGGER _ruin_compat_users_upd INSTEAD OF UPDATE ON users BEGIN
  UPDATE accounts SET id = NEW.id, email = NEW.email, name = NEW.name WHERE id = OLD.id;
END;
CREATE TRIGGER _ruin_compat_users_del INSTEAD OF DELETE ON users BEGIN
  DELETE FROM accounts WHERE id = OLD.id;
END;
```

A table without a primary key is refused on SQLite: a trigger on a view has no `OLD.rowid`, so
updates and deletes could not find their row.

**Why a view at all.** None of Postgres, MySQL or SQLite has table synonyms, so a view is the
closest stand-in for "one table, two names". On Postgres and MySQL a simple view is
automatically updatable, with correct row counts, so no triggers are needed there. SQLite needs
`INSTEAD OF` triggers, which don't report row counts (see the limits below). **Rename mode ships
on SQLite with plan warnings** for those limits. SQLite databases are usually embedded and deploy
with the app, so two app versions rarely share a file, and the instant `renamed_from` remains for
those that never do.

## Limits of the view

Writing through the view is not identical to writing to the table. The plan lists the limits
for the engine in the expand step:

| Through the view | Postgres | MySQL | SQLite |
|---|---|---|---|
| Insert defaults, generated ids | As on the table | As on the table | `NEW.col` is `NULL` for an omitted column, because a trigger cannot tell "omitted" from "explicit NULL". ruin writes `coalesce(NEW.col, <default>)` for `NOT NULL` columns with a default; that is exact, except that an explicit `NULL` gets the default instead of an error. A nullable column with a default gets `NULL`, and the plan names each one. |
| Row count after `INSERT`/`UPDATE`/`DELETE` | As on the table | As on the table | **0**: changes made by triggers don't count. ORMs that check row counts (optimistic locking) will report a stale row. |
| The inserted id | `RETURNING` works | `LAST_INSERT_ID()` works | `last_insert_rowid()` is not set; `RETURNING` gives `NULL` |
| Upsert | `ON CONFLICT DO UPDATE` works | `ON DUPLICATE KEY UPDATE` works | "cannot UPSERT a view"; `INSERT OR REPLACE` works |
| Bulk load | `COPY users FROM ...` fails: "cannot copy to view" (use `INSERT`, or `COPY accounts`) | `LOAD DATA` works | (no bulk load) |
| `TRUNCATE users` | Fails: "\"users\" is not a table" | Fails: `ERROR 1146` (no such table) | (no `TRUNCATE`) |
| Constraint errors | Name `accounts` | Name `accounts` | Name `accounts` |
| Row-level security | The view runs as its owner (below) | (none) | (none) |

All entries were verified. On SQLite these limits are warnings, not refusals (see
[Decisions](#decisions)).

## What the rename does to everything else

| | Postgres | MySQL 8.4 | SQLite |
|---|---|---|---|
| Foreign keys referencing the table | Follow it (they hold the table's OID). | Follow it: the data dictionary updates `REFERENCED_TABLE_NAME` (verified). | Follow it: `RENAME` rewrites the referencing `CREATE TABLE` text (verified; needs `legacy_alter_table` off, the default). |
| Views reading the table | Follow it (OID). The stored definition reads `FROM accounts`. | **Don't**: the text still says `users`, which now resolves to the compatibility view. They keep working but would break at contract, so the expand plan rewrites them against `accounts` (`CREATE OR REPLACE VIEW`: atomic on MySQL, keeps grants). | Follow it: the text is rewritten (verified). |
| Triggers on the table | Follow it. | Follow it. | Follow it (verified, text rewritten). |
| ruin's sync triggers | See [Sync triggers](#sync-triggers). | See below. | See below. |
| Table privileges | Follow it (OID). The view gets **a copy of all of them**, managed or not, table-level (`relacl`) and column-level (`attacl`), in the same transaction, so the old app's role keeps its access. | **Stay on the name** (`mysql.tables_priv`, `columns_priv`), so they now apply to the view, which is exactly what the old app needs (verified: a role granted only on `users` read and wrote through the view). The new name has none. The plan grants the declared ones, and warns about roles ruin doesn't manage that hold privileges on the old name only. | (none) |
| Index, constraint and sequence names | Unchanged (`users_pkey`, `users_id_seq`). | Unchanged. | Unchanged. |

- **Index and constraint names** are compared as declared. If the final-shape files name them
  after the new table (`accounts_pkey`), expand renames them too: Postgres `ALTER INDEX ...
  RENAME` / `RENAME CONSTRAINT` (instant), MySQL `RENAME INDEX` (instant), and on SQLite a drop
  and create of the index, inside the transaction. If the files don't name them, nothing changes.
  A serial sequence keeps its old name; ruin doesn't model sequence names.
- **The view runs with its owner's rights** (Postgres `security_invoker` off, MySQL `SQL SECURITY
  DEFINER`). Without that, the old app's role would also need privileges on `accounts`: with
  `security_invoker = true`, a role holding grants only on the view got `permission denied for
  table accounts` (verified).
- **Row-level security.** Because the view runs as its owner, row-level security policies on the
  table check the owner, not the caller. The plan refuses rename mode on a Postgres table with RLS
  enabled, and points at the policies.

### Sync triggers

**The problem.** ruin's sync triggers (column `replaces`, enum value renames, table moves) are
named `_ruin_sync_<table>_<column>_<hash>`, and the hash covers the table name too
(`lifecycle::sync_name`, `rewrite_sync_name`, `link_sync_name`). After a rename, every trigger on
the table differs from what the desired schema expects, and the plan would drop and recreate it.

- **On Postgres and SQLite** that happens in the expand transaction, so nothing is lost.
- **On MySQL** it is a gap: two auto-committed statements, with writes in between not synced.
  Before #46 the migrate catch-up refilled that gap for column copies. #46, as merged, removed
  the catch-up for synced copies, because it can only overwrite a `NULL` the new version wrote on
  purpose. Writes in the gap would therefore be **permanently missing** from the other column.

**Decision: keep the triggers through the rename.** Triggers follow a renamed table on every
engine, and a column sync's body names no tables: Postgres and MySQL set `NEW.<col>`, and
SQLite's `UPDATE <table>` is rewritten by `RENAME`. So:

- the table name leaves the sync hash: it hashes the column, source, reverse, rules version and
  default, and not the table;
- introspection matches sync triggers by the table they are on, plus the column and hash, and
  ignores the `<table>` part of the name, which keeps the old name after a rename until the
  definition next changes.

This is a prerequisite of slice 1, and landed in #64 (`lifecycle::adopt_sync_names`). It changes
the name a new sync trigger gets, but replaces none: a trigger made under the old naming, whose
hash covered the table, is recognised by that name (computed for the table and for each name in
its `renamed_from`) and kept until its definition next changes, so upgrading leaves no window
where writes go unsynced. Adoption matches on the table and the 8-hex hash alone (the hash
covers the column). With the table out of the hash, a stem cut at 40 bytes could name the same
sync on two tables alike, so a stem that would be cut is `<table>_<column>` cut to 31 bytes plus a
hash of the table and column; that form also names a sync whose plain name a trigger on another
table already holds (made there before that table was renamed).

Cross-table move triggers name the other table in their body. Moves are refused alongside a
rename anyway (see [Table splits and merges](#table-splits-and-merges)).

## The view in ruin's model

The compatibility view is **derived, not declared**. At expand and migrate, the desired schema
gains a view named after the old table, flagged as the compatibility view of `accounts` for
`rename_users`. On SQLite it also gains the three triggers. Normal diffing then creates, keeps,
changes and drops them, so:

- **`ruin plan` at migrate** shows no changes when the view matches.
- **When the table's columns change** under another feature, the view is replaced by the
  `ReplaceView` rule shared with [#39](view-switching.md#create-or-replace-view): existing
  columns unchanged in name, type, collation and order, with columns appended → `CREATE OR
  REPLACE VIEW`; anything else → drop and create, restoring the view's privileges, column
  privileges included. On MySQL every view change is `OR REPLACE`. `roles.rs` treats
  `ReplaceView` as a non-drop, so the view's privileges are left alone. A compatibility view
  has no dependents of its own: Postgres views follow the OID to `accounts`, and MySQL's are
  rewritten at expand. On SQLite it is always drop and create in the transaction, triggers
  included.
- **Introspection** recognises the view by its name plus its definition matching the desired
  one, so an undeclared view named `users` is never mistaken for it. Postgres also gets the
  `COMMENT`. MySQL views have no comments, so `_ruin_meta` records which compatibility views
  exist, next to the feature's stage.
- **`ignore`:** a rule matching the old name is refused while the feature is in flight.
- **Declared views stay declared.** A user view named after the old table is a conflict, refused
  when loading.

**Wording, shared with #39.** *Derived* means anything ruin generates: this compatibility view,
and #39's derived views. `before` means only a block the user writes. The compatibility view is
never in the files, so it is a derived view, with no `before` block. #39 uses the same wording.
#39's decision not to generate `INSTEAD OF` triggers is about derived columns of user views; it
doesn't cover this view, whose SQLite triggers are decision 3 below.

## Interactions

### Views (#36 / #39)

The [view switching](view-switching.md) design (#36, PR #39) is part of the same set of designs.
This design relies on it and adds one derivation to its table:

| The feature | A final-shape view reads the new table; before it exists, use |
|---|---|
| Table-level `replaces`, rename | the old table's name, keeping the reference's alias (`FROM users AS accounts` for an unaliased `FROM accounts`) |

- **On MySQL,** with #39's `CREATE OR REPLACE`, the expand-time rewrite of dependent views has no
  gap.
- **Old-form views** (written against `users`) work at every stage without help on Postgres and
  SQLite, since the engines rewrite them; on MySQL, ruin rewrites them at expand. `feature finish`
  rewrites the files (`FROM users` -> `FROM accounts`) by re-rendering the statement, as #39
  does for old-form views (#39's span splicing is deferred).

### Table splits and merges

[Table split and merge](table-split-merge.md) moves columns between two tables keyed one to one.
A move and a rename of either table, in flight at the same time, are refused in either order:

- the move's cross-table triggers name the other table in their bodies;
- the move finds its key through a foreign key whose target the rename changes underneath it.

Both could be made to work, but nobody needs both in one rollout. Rename first or after, ordered
with `requires` (#43), the later feature waiting for the earlier one's contract; the move's
`replaces` then names the new table. ("In flight" here means past off and short of contract.)

### Roles and grants

[Roles and grants](roles-and-grants.md) keeps `grant` blocks in final shape: `on =
[table.accounts]`. At stages before expand they map to the old name (`rename_table` already does
this for grants). On top of that:

- **The compatibility view's privileges are derived, not managed.**
  - On Postgres they are copied from the table at expand, table- and column-level. The roles
    diff treats them like the view itself: owned by the feature, never revoked as undeclared,
    dropped with the view.
  - On MySQL they are the old name's existing rows, which the diff must not revoke while the
    view exists. After contract they are ordinary leftovers on a name that is gone, which the
    existing logic revokes for managed roles.
- **MySQL's new name starts empty.** The expand plan grants the declared privileges on
  `accounts`, and warns, by name, about unmanaged roles holding privileges on `users` that
  `accounts` won't have: the new app version may connect as one of them.

### Other lifecycle features on the same table

- **Column-level features** combine with a rename, in this feature or in others. They act on the
  table under whichever name it has at the stage, and the compatibility view lists the columns
  at that stage. Sync triggers are kept through the rename ([Sync triggers](#sync-triggers)). A
  feature that drops a column at its contract first replaces the compatibility view without that
  column: Postgres refuses `DROP COLUMN` under a dependent view, and a MySQL view would fail on
  read (`ERROR 1356`).
- **A table copy** on the same table is refused while either is in flight.
- **Data blocks** name the final table and are mapped like grants.
- **Steps.** A `step` is SQL the user writes, so it must use whatever name the table has at the
  stage. Steps attached to this feature run at expand at the earliest, when the new name exists.
  A step with `before = [...]` (#42) runs ahead of its constraint, but after the rename, which
  that constraint needs, so it too sees the new name.

## `feature finish`

- Deletes the `replaces` block and rewrites old-form views. Nothing else in the files names the
  old table.
- Deletes the feature block, its `ruin.toml` entries and attached steps, as for every feature.
- Afterwards, `ruin plan` shows no changes.
- Refuses unless every environment is at contract. A compatibility view left in a database
  that never reached contract would no longer be derived, so it would look like an undeclared
  view to drop.

## E5: versioned view schemas

E5 (in [expand-migrate-contract.md](expand-migrate-contract.md)) gives each app version a schema
of views showing its own shape, chosen with `search_path`. Rename mode is **E5 for one table and
one version, placed in the app's own schema under the old name**. It needs no `search_path`, so it
works for apps that don't know about ruin.

What rename mode builds, and E5 reuses:

- generating a view of an earlier stage's shape of a table, kept in the desired schema and diffed
  like any view;
- writing through it (Postgres and MySQL natively, SQLite with `INSTEAD OF` triggers), with the
  limits listed above, which E5 inherits;
- copying privileges onto generated views, column-level included, and keeping the roles diff off
  them;
- recognising generated views on introspection, and recovering from a half-done MySQL sequence.

What E5 adds on top:

- a schema per version (`ruin_v_<feature>_<stage>`), with a view per table in it;
- column-level derivations inside those views (#39's derivations, applied to the version's table
  views rather than the user's views);
- apps connecting with a `search_path`. That is Postgres-only and changes how apps connect.
  MySQL could approximate it with a database of views, since views may read across databases.

The view generator should take the target schema as a parameter from the start, so E5 extends it
rather than rewriting it. #39 moves rename mode up as E5's first step (build order item 3).
This design agrees with that order and doesn't build E5 itself.

## Plan output

```
~ rename table users -> accounts                         [rename_users]  lock: users (ACCESS EXCLUSIVE, instant)
+ compatibility view users -> accounts (written through) [rename_users]
  ! through users: TRUNCATE fails, and on postgres COPY FROM too (use accounts)
  ! sqlite: writes through users report 0 changed rows; RETURNING and last_insert_rowid() don't work; UPSERT is refused
```

At contract:

```
- drop compatibility view users                          [rename_users]  breaks readers of users (needs --allow-destructive=rename_users)
```

## Implementation (slice 1)

1. **Sync trigger naming:** the table name leaves the hash, and introspection matches by table,
   column and hash. This lands with or after #46.
2. **HCL:** table-level `replaces`, validation, and mapping the old name back for stages before
   expand (reusing `renames.rs`).
3. **Desired schema:** the derived compatibility view (plus SQLite `INSTEAD OF` triggers), and
   recognising it on introspection (`_ruin_meta` on MySQL).
4. **MySQL lowering:**
   - the placeholder swap for expand, and the reverse for rollback, with views pointed back first;
   - the `_ruin_meta` progress record, and resuming from each state in the crash-recovery table.
5. **Privileges:** copy them onto the view on Postgres (`relacl` and `attacl`), and exempt
   derived privileges from the roles diff on both engines.
6. **Plan output:** the limits warnings for each engine.
7. **`feature finish`.**
8. **Tests:**
   - fixtures on all three engines;
   - the declared-locks test;
   - a `ruin-sim` scenario with writers through both names;
   - a MySQL test that kills the apply after each step and checks the next plan resumes.

Once it ships, the README's "compatibility views" means what it says.

### Implementation notes

Built in #66 (`ruin_core::table_replaces`). Where it settles details this doc left open:

- **Recognising the view.** The schema files' `replaces` reaches planning at every stage
  (`Schema::table_replaces`), so the planner derives the view, recognises a view under the old
  name next to the renamed table as the compatibility view, and knows a view it drops at
  contract is one (for the hazard and the roles diff), on every engine alike. Postgres still
  gets the `COMMENT`; `_ruin_meta` holds only MySQL's progress record, cleared when the sequence
  ends.
- **MySQL recovery** keys on the progress record plus what introspection sees (the old and new
  names as table or view). Reserved names (`_ruin_compat_*`, `_ruin_placeholder_*`,
  `_ruin_drop_*`) are invisible to introspection, so the steps creating and dropping them are
  idempotent (`CREATE OR REPLACE VIEW`, `DROP ... IF EXISTS`); a placeholder under the new name
  must be shaped like the old table and, checked as the resumed apply runs, empty. Each
  statement waits at most 10 s for its metadata lock (`lock_wait_timeout`).
- **The enum check** (MySQL, SQLite) keeps the name it was made under after a rename (and a
  `renamed_from` one), so the table is not copied or rebuilt to rename it. Its name keeps
  showing the old table name. Check names are database-wide on MySQL, so when a new table takes
  the old name and wants that check name, the renamed table's check gives way to its generated
  name: dropped, then added under the new name after the new table is created (an
  `ALGORITHM=COPY` on MySQL), leaving the renamed table briefly without its enum check.
- **Views written against the old name** read the table under its new name (the old one as
  alias) from expand on (mapped before columns are switched, so a column another `replaces`
  retires is switched too; a CTE of the old name is left alone), so contract's drop of the compatibility view leaves them intact, and
  MySQL's are rewritten at expand. They are bound to the feature, and `feature finish` writes
  the rewritten query into the files. A view that may name the table but whose SQL ruin can't
  parse is refused at loading, at the stage where its name would change under it.
- **Postgres view owner.** The view is made the table's owner's (where ruin's role may), so a role
  that owns the table, and so holds no grant to copy, keeps its access through the old name;
  where it may not, that role is granted everything on the view.
- **Back from contract** (`--allow-backward`), the view is created again with the table's
  privileges: Postgres copies them as at expand; MySQL grants the view what roles
  hold on the table (the old name's own privileges went at contract).
- **A stranded view is refused at planning.** A plan that takes a name away (contract's drop of
  the view, a rollback renaming the table back) refuses while any view it leaves or creates still
  reads that name, by parsed reference or, for SQL ruin can't parse, by word: a missed rewrite
  fails safe instead of losing the view. View references qualified with the managed schema
  (`public.users`, `<db>.users`; introspection reports which, `Schema::namespace`) are rewritten
  by the planner, keeping the qualifier, while loading rewrites unqualified ones; a table of the
  same name in another schema or database is left alone. `feature finish` rewrites the
  qualified ones too, with the schema every environment's database is in (SQLite `main`, the
  MySQL database its url names, Postgres's `current_schema()`, read by connecting; `--url`'s
  when given), and refuses, naming the views, where it can't tell (an environment's url comes
  from the environment, a server can't be reached, or the environments' schemas differ). The
  qualifier is compared as the engine folds identifiers: Postgres lower-cases an unquoted one,
  MySQL compares exactly (as with `lower_case_table_names = 0`; elsewhere a reference it misses is
  refused by the check above), SQLite ignores case.
- **Refused: a column feature's contract under the old table name.** An old-form view reading a
  column another feature retires, where that feature reaches contract while the rename is still
  at off, fails to load (`reads users.name, which does not exist`): the view is mapped to the new
  name only from the rename's expand. Order the features with `requires` (the column's after the
  rename's contract), or write the view against the new name.
- **A known limit:** a user view whose query changes with the rename (written against the new
  name, read under the old one before expand) is replaced at expand and at a rollback. Where the
  engine can't keep its output columns (Postgres reading it in the old schema, SQLite always) it
  is dropped and created in the plan's transaction, so readers never see it missing, but
  privileges on it that ruin doesn't manage are lost, as with `renamed_from` today.
- **Plan warnings** are lines under the expand step; MySQL's note about unmanaged roles holding
  privileges on the old name only is a plan note.

## Verification

Run in Docker against `postgres:17` and `mysql:8.4`, and on SQLite 3.53 through Python. The
scripts were throwaway and are not committed. The concurrency checks used four writer
connections looping on `INSERT` throughout the DDL.

| Check | Postgres 17 | MySQL 8.4 | SQLite 3.53 |
|---|---|---|---|
| Foreign keys referencing a renamed table | Follow it | Follow it | Follow it (text rewritten) |
| Views reading a renamed table | Follow it (definition shows the new name) | Keep the old name in their text | Text rewritten |
| Privileges after a rename | Follow the table | Stay on the old name, and apply to a view created under it | (n/a) |
| A column-level grant | In `pg_attribute.attacl`; `relacl` stays NULL | Stays on the old name and applies to the view | (n/a) |
| Rename and view under the old name, with writers running | 0 errors in one transaction, with server-side prepared statements | Two statements: 4–5 `ERROR 1146` per run. Placeholder swap: 0 errors. | One transaction |
| `CREATE VIEW` under `LOCK TABLES` | (n/a) | `ERROR 1192` | (n/a) |
| Rollback swap (`RENAME TABLE view TO x, table TO name`) | (n/a) | Works | (n/a) |
| Writing through the view: insert defaults, `RETURNING`/`LAST_INSERT_ID`, row counts | All as on the table | All as on the table | Row count 0, last row id stale, `RETURNING` gives `NULL` |
| Upsert through the view | `ON CONFLICT DO UPDATE` works | `ON DUPLICATE KEY UPDATE` works | "cannot UPSERT a view"; `INSERT OR REPLACE` works |
| Bulk load into the view | `COPY ... FROM`: "cannot copy to view" | `LOAD DATA`: works | (n/a) |
| `TRUNCATE` the view | "is not a table" | `ERROR 1146` | (n/a) |
| The view owner's rights | Grants on the view suffice; with `security_invoker` the base table needs them too | Grants on the view suffice (`SQL SECURITY DEFINER`) | (n/a) |
| Locks for rename and view | `AccessExclusiveLock` on the table, both names | (metadata locks) | (transaction) |

## Decisions

Decided by the owner in review:

1. **Rebuilding is spelled `rebuild { feature = f, ... }`**, a separate block, not `replaces {
   mode = "copy" }`. The table keeps its name, and the risk differs from a rename. A table-level
   `replaces` therefore always renames and takes no `mode`.
2. **The rename contract is gated by `--allow-destructive=<feature>`**, the existing mechanism,
   with the hazard wording "breaks readers of the old name". No new flag.
3. **SQLite rename mode ships with plan warnings.** `INSTEAD OF` triggers don't report row
   counts, and the other limits are in the table above. None of the three engines has table
   synonyms, so a view is the closest stand-in. Postgres and MySQL views are auto-updatable with
   correct row counts. SQLite databases are usually embedded and rarely shared by two app
   versions.
4. **`_ruin_old_<table>` is kept after a rebuild's swap until `feature finish`.** It is the
   rollback path ([Table rebuild](table-copy.md)).
5. **Reverse sync after a rebuild's swap is kept.** Reverse triggers keep `_ruin_old_<table>`
   current after contract, so a rollback from contract to migrate swaps back without losing
   writes. A write the old shape can't take is skipped and marks it diverged, after which
   rollback is refused. SQLite keeps no reverse triggers, so a rollback on SQLite loses writes and
   needs `--allow-destructive` ([After the swap](table-copy.md#after-the-swap-the-rollback-path)).
   The alternative, a stale copy only, was not chosen.
6. **MySQL foreign keys between differing types** warn and require `--allow-destructive`. The
   same plan widens the referencing columns: it drops and re-adds those foreign keys and copies
   each child table ([Table rebuild](table-copy.md)).
7. **Wording:** *derived* is anything ruin generates (#39's derived views, this compatibility
   view); `before` is only a block the user writes. #38 and #39 use the same.

## Build order

Across the three lifecycle designs (#38 [multi-column `replaces`](multi-column-replaces.md), #39
[view switching](view-switching.md), this one):

1. #38's scope-aware column resolver plus the single-row lookup rule
2. #39 slice 1: switch after backfill, `ReplaceView` with the shared rule, `CAST`/`COLLATE`
   derivation, `validate`, the `SELECT *` error
3. **#41 rename mode** (this doc)
4. #38 groups
5. #39 phase 2: `before`, cross-table derivation, the two-blocks pattern removed
6. **#41 `rebuild`** ([Table rebuild](table-copy.md)), built in #69
