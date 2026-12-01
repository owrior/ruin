# Table-level `replaces`

Issue #28. A proposal for review: nothing here is built yet. Where it describes current
behaviour, it says so. The SQL it relies on was checked on Postgres 17, MySQL 8.4 and SQLite
3.53 (see [Verification](#verification)).

## Problem

None of these can be done today with old and new app versions live:

- **Renaming a table.** Only the instant `renamed_from` exists: whichever app version expects the
  other name breaks the moment it runs.
- **Changing a primary key.** `primary_key` takes no `from`/`until`, and `replaces` on a key
  column fails with "primary key references unknown column".
- **Widening an `int` key to `bigint`.** In place, this rewrites the table under an exclusive
  lock on Postgres and MySQL.
- **Converting a table to a partitioned one** (once partitions are modelled).

The README promises "compatibility views"; today that means view switching only.

## Scope

Two modes of one block:

- **`rename`** (the default): the table gets its new name at expand, and a *compatibility view*
  under the old name serves the old app version until contract. This is cheap, takes an
  instant lock, and is the first slice to build.
- **`copy`**: a *shadow table* with the new storage shape, filled by a batched copy and kept in
  step by triggers. It is swapped in under the table's name at contract, in the style of gh-ost,
  pg-osc and pt-online-schema-change. It covers key changes, key type widening and (later)
  partitioning.

Out of scope, by decision:

- **A rename and a rebuild in one feature.** Rename in one feature and copy in another. Doing
  both at once would need the compatibility view to sit over a shadow that only appears at
  contract.
- **Column changes through `copy`.** Copy mode changes storage, not the columns the app sees:
  the same names, with types that may only widen. Adding, renaming or transforming columns stays
  with column-level `replaces`/`from`, which handle the app side (backfill, sync, verification).
- **Moving a table to another schema or database.**

## Syntax

```hcl
feature "rename_users" { lifecycle = true }

table "accounts" {
  replaces {
    table   = table.users
    feature = rename_users
    mode    = "rename"            # the default
  }
  column "id"    { type = bigint }
  column "email" { type = text }
  primary_key { columns = [column.id] }
}
```

```hcl
feature "widen_user_id" { lifecycle = true }

table "users" {
  replaces {
    table      = table.users      # copy mode: the table itself
    feature    = widen_user_id
    mode       = "copy"
    batch_size = 5000             # default 1000, as for backfills
    before {                      # what differs at the earlier stages
      column "id" { type = integer }
    }
  }
  column "id"    { type = bigint }
  column "email" { type = text }
  primary_key { columns = [column.id] }
}
```

As everywhere else, the files show the final shape.

- **Rename.** The old name only appears in `replaces`. References elsewhere (foreign keys,
  grants, data blocks, views) name the new table. ruin maps them back to the old name for the
  stage before expand, as `renamed_from` already does (`renames.rs`, `rename_table`). The old
  table must not be declared. It must exist whenever the new one does not, or the plan stops
  (as for a derived old column, a missing one is almost certainly a typo).
- **Copy.** `table` must name the table itself: copy keeps the name. Naming another table is
  refused ("rename in its own feature with mode = \"rename\""). `before` holds the earlier
  stages' version of whatever differs, as full re-declarations: `column` blocks (same names, a
  type the new one widens), `primary_key`, `unique`, `index` and, later, partitioning. A copy
  with no `before`, or one whose `before` changes nothing, is refused: there is nothing to copy
  for. `before` is the same word #36 proposes for views written differently before a feature
  ([view switching](view-switching.md)). In both places it means "this element as it was until
  the feature's contract".
- `mode` is explicit, not inferred from the names, so the plan never guesses between a cheap
  rename and a table copy.
- One table-level `replaces` per table. A table cannot be replaced twice. An old name cannot be
  replaced by two tables. `renamed_from` and `replaces` on one table are refused, since they say
  the same thing two ways.

## Rename mode

### Stages

| stage | table | old name | rows |
|---|---|---|---|
| off | under the old name | the table | |
| expand | renamed to the new name | compatibility view, written through | |
| migrate | as expand | as expand | |
| contract | as expand | gone (view dropped) | |

Nothing is copied or backfilled, so migrate changes nothing. It is kept for a uniform stage
model, and so that `feature advance` reads the same for every feature. Rolling back expand -> off
drops the view and renames the table back. Contract drops only a view, so it loses no data. It
still needs `--allow-destructive=<feature>`, because whatever still reads the old name stops
working.

The view lists **every column the table has at the current stage**, in table order:
`SELECT id, email FROM accounts`. It is not `*`, since engines differ on what `*` means later
([view switching](view-switching.md#select-)). Columns other features add show up in the view
too; the old app ignores them, as it would on the table. When another feature changes the
table's columns, the view changes with them (see [Other features](#other-lifecycle-features-on-the-same-table)).

### Per engine

**Postgres.** Expand is one transaction:

```sql
SET LOCAL lock_timeout = '2s';
ALTER TABLE users RENAME TO accounts;
CREATE VIEW users AS SELECT id, email, name FROM accounts;
GRANT SELECT, INSERT, UPDATE, DELETE ON users TO app_old;   -- one per privilege on the table
COMMENT ON VIEW users IS 'ruin: compatibility view for accounts (feature rename_users)';
```

A single-table view of plain columns is automatically updatable. Inserts get the base table's
defaults and identity. `RETURNING`, row counts and `ON CONFLICT` behave as on the table. A
writer running server-side prepared `INSERT ... RETURNING` on four connections throughout the
transaction saw no errors: plans re-resolve `users` to the view after the commit. Locks:
`AccessExclusiveLock` on the table, held for the instant the transaction takes. Contract is
`DROP VIEW users` (`AccessExclusiveLock` on the view only).

**MySQL.** DDL auto-commits, so `RENAME TABLE` followed by `CREATE VIEW` leaves a gap with no
`users`. Writers saw it: 4 to 5 `ERROR 1146 (Table 't.users' doesn't exist)` per run. `CREATE
VIEW` is also refused under `LOCK TABLES` (`ERROR 1192`). `RENAME TABLE` is atomic across all its
pairs and renames views too, so the view is created first, against an empty placeholder that
already carries the new name, and swapped in with the table in one statement:

```sql
CREATE TABLE accounts LIKE users;                                -- empty placeholder, metadata only
CREATE ALGORITHM = MERGE SQL SECURITY DEFINER
  VIEW _ruin_compat_users AS SELECT id, email, name FROM accounts;
RENAME TABLE accounts TO _ruin_placeholder_accounts,
             users TO accounts,
             _ruin_compat_users TO users;
DROP TABLE _ruin_placeholder_accounts;
```

A view names its tables by name, so after the swap it reads the real `accounts`. With the same
writers, this had zero errors. Through the view, `LAST_INSERT_ID()`, `ROW_COUNT()` and `INSERT
... ON DUPLICATE KEY UPDATE` behave as on the table. `ALGORITHM = MERGE` keeps it updatable.
`SQL SECURITY DEFINER` (the default) runs it with the privileges of the user ruin connects as.
Contract is `DROP VIEW users`. Rollback is the same trick in reverse: `RENAME TABLE users TO
_ruin_drop_users, accounts TO users; DROP VIEW _ruin_drop_users` (verified). The plan takes a
metadata lock on both names. `lock_wait_timeout` bounds the wait, as the swap below does.

**SQLite.** Views are read-only ("cannot modify users because it is a view"), so writes go
through `INSTEAD OF` triggers. Expand runs in the plan's transaction:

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

Writing through those triggers is noticeably weaker than writing to a table, and the plan says
so on SQLite:

| Through the view | Result (verified) |
|---|---|
| `changes()` / the driver's row count after `INSERT`, `UPDATE`, `DELETE` | **0**: changes made by triggers don't count. ORMs that check row counts (optimistic locking) will report a stale row. |
| `last_insert_rowid()` / `cursor.lastrowid` | Not set by the insert (stays at the connection's previous value). |
| `INSERT ... RETURNING id` | Returns `NULL`. |
| `INSERT ... ON CONFLICT DO UPDATE` | Refused: "cannot UPSERT a view". |
| `INSERT OR REPLACE` | Works: the outer statement's conflict policy applies inside the trigger. |
| An omitted column with a default | `NEW.col` is `NULL`. A trigger cannot tell "omitted" from "explicit NULL". ruin writes `coalesce(NEW.col, <default>)` for `NOT NULL` columns with a default, which is exact except that an explicit `NULL` gets the default instead of an error. A nullable column with a default gets `NULL`, and the plan warns about each one. |
| Constraint errors | Raised as on the table, naming `accounts`. |

A table without a primary key is refused on SQLite: `OLD.rowid` is not available in a trigger
on a view, so updates and deletes could not find their row. Because of these limits, rename
mode on SQLite is for apps that only read through the old name, or that tolerate the list
above. Most SQLite deployments run one app version per file anyway. The alternative, an instant
`renamed_from`, remains.

### What the rename does to everything else

| | Postgres | MySQL 8.4 | SQLite |
|---|---|---|---|
| Foreign keys referencing the table | Follow it (they hold the table's OID). | Follow it: the data dictionary updates `REFERENCED_TABLE_NAME` (verified). | Follow it: `RENAME` rewrites the referencing `CREATE TABLE` text (verified; `legacy_alter_table` must be off, the default). |
| Views reading the table | Follow it (OID). The stored definition reads `FROM accounts`. | **Don't**: the text still says `users`, which now resolves to the compatibility view. They keep working, but they would break at contract, so the expand plan rewrites them against `accounts` (`CREATE OR REPLACE VIEW`, atomic on MySQL, keeps grants). | Follow it: the text is rewritten (verified). |
| Triggers on the table | Follow it. | Follow it. | Follow it (verified, text rewritten). |
| Privileges on the table | Follow it (OID). The view gets **a copy of all of them**, managed or not, in the same transaction, so the old app's role keeps its access. | **Stay on the name** (`mysql.tables_priv`): they now apply to the view, which is exactly what the old app needs (verified: a role granted only on `users` read and wrote through the view). The new name has none. The plan grants the declared ones and warns about roles ruin doesn't manage that hold privileges on the old name only. | (none) |
| Index, constraint and sequence names | Unchanged (`users_pkey`, `users_id_seq`). | Unchanged. | Unchanged. |
| ruin's sync triggers (`_ruin_sync_users_...`) | Follow it, but their name and hash embed the table name, so ruin drops and recreates them in the same transaction. | Same, outside a transaction: drop, then create. The same gap exists today for any changed sync trigger. | Same, in the transaction. |

Index and constraint names are compared as declared. If the final-shape files name them after
the new table (`accounts_pkey`), expand renames them too: Postgres `ALTER INDEX ... RENAME` /
`RENAME CONSTRAINT` (instant), MySQL `RENAME INDEX` (instant), and on SQLite a drop and create of
the index, inside the transaction. If the files don't name them, nothing changes. A serial
sequence keeps its old name, which ruin doesn't model.

The view always runs with its owner's rights (Postgres `security_invoker` off, MySQL `SQL
SECURITY DEFINER`). Without that, the old app's role would need privileges on `accounts` as
well. With `security_invoker = true`, a role holding grants only on the view got `permission
denied for table accounts` (verified). The flip side is that row-level security policies on the
table apply to the view's owner, not the caller. The plan refuses rename mode on a Postgres
table with RLS enabled and points at the policies.

### The view in ruin's model

The compatibility view is **derived, not declared**. At expand and migrate, the desired schema
gains a view named after the old table, flagged as a compatibility view of `accounts` for
`rename_users`. On SQLite it also gains the three triggers. Normal diffing then creates, keeps,
changes and drops them, so:

- `ruin plan` at migrate shows no changes when the view matches.
- A column added to `accounts` by another feature changes the view (`CREATE OR REPLACE VIEW` on
  Postgres and MySQL when columns are only appended; a drop and create in the transaction on
  SQLite).
- Introspection recognises the view by name and definition against the desired one, so an
  undeclared view named `users` is never mistaken for it. Postgres also gets the `COMMENT`.
  MySQL views have no comments, so `_ruin_meta` records which compatibility views exist,
  next to the feature's stage.
- An `ignore` rule matching the old name is refused while the feature is in flight.
- Declared views stay declared: a user view named after the old table is a conflict, refused
  when loading.

## Copy mode

### What it covers

- The primary key changes (columns, order), and unique constraints and indexes change with it.
- Column types widen (`integer` -> `bigint`, `varchar(50)` -> `varchar(100)`), as classified by
  `casts.rs`. Narrowing or converting is refused: that is a column-level `replaces` with
  `using`.
- Later: the table becomes partitioned. Postgres allows foreign keys referencing a partitioned
  table from 12; MySQL partitioned tables cannot have foreign keys at all, so there it is refused
  while any foreign key involves the table.

Refused up front, with the reason:

- The old table has no primary key. Batches and trigger matching need one.
- Another lifecycle feature is in flight on the table (a column `replaces`, `tighten`, a split
  or merge). The shadow would have to follow their stages.
- On MySQL, a type change on a column that foreign keys reference, or that is a foreign key.
  MySQL requires both sides to have the same type and refuses `INT` referencing `BIGINT`
  (`ERROR 3780`), even with `foreign_key_checks = 0` (verified). A parent and its children
  cannot be widened one at a time with the key in place. (Postgres accepts `integer` referencing
  `bigint`, verified, so there the children can be widened later.)
- On Postgres, objects that a swap would not carry and ruin doesn't model: RLS policies,
  triggers ruin doesn't manage, publication membership. They are listed with the refusal.

### Stages

| stage | `users` | shadow `_ruin_copy_users` | triggers | rows |
|---|---|---|---|---|
| off | as `before` | absent | | |
| expand | as `before` | created in the new shape | forward triggers on `users` | copied in batches |
| migrate | as expand | as expand | in place | verified (`VerifyCopied`) |
| contract | swapped: the shadow becomes `users`, the old one is dropped | | dropped | |

The app sees the new shape only from contract, and only through types widening. Deploy the
app version that handles the new types (64-bit ids) before contract. Rolling back expand -> off
drops the triggers and the shadow. That loses nothing, since the shadow is derived, so it is not
gated as destructive. Contract drops the old table, which is gated like any drop
(`--allow-destructive=<feature>`), and `--apply-non-destructive` defers the whole swap: the
feature stays at migrate, with the triggers still running.

The plan shows the table's size (`pg_total_relation_size`, `data_length + index_length`). The
copy needs that much disk again, plus WAL or binlog for every row.

### The shadow

Created with the new shape and these differences:

- **Temporary names for anything named per schema.** On Postgres, index names and
  index-backed constraints (`_ruin_copy_users_pkey`). On MySQL, foreign key names. These are
  renamed at the swap. Postgres foreign key and check names are per table and keep their names.
- **No foreign keys that reference the table itself.** A self-reference (`manager_id ->
  users.id`) would make a trigger's write fail whenever it names a row the copy has not reached
  yet. It is added at the swap (Postgres `NOT VALID`, then validated).
- **Foreign keys to other tables, as declared.** They check what the old table already checked.
  On MySQL they also matter for correctness: cascaded actions do not fire triggers there, so the
  shadow needs its own `ON DELETE CASCADE` to follow a parent's delete.
- **A unique index on the old key**, when the key changes, unless the new shape already has one.
  The triggers find rows by the old key. It is dropped after the swap unless declared.

### Triggers

One forward trigger per event, `old -> shadow`. Nothing writes the shadow except ruin, so there
is no reverse direction. The triggers are named `_ruin_copy_<table>_<hash>`, so introspection
finds them by prefix, like sync triggers.

- **Postgres:** `AFTER INSERT OR UPDATE OR DELETE` running a plpgsql function. A delete
  deletes by the old key. An insert or update upserts (`INSERT ... ON CONFLICT (<old key>) DO
  UPDATE`), and an update that changes the key deletes the old key first (verified).
- **MySQL:** `AFTER INSERT`/`UPDATE`/`DELETE`, upserting with `INSERT ... ON DUPLICATE KEY
  UPDATE`. Not `REPLACE`: that is a delete and an insert, and once foreign keys point at the
  shadow (below), its delete would cascade to the children. Error 1442 does not apply, since the
  trigger writes another table.

### Batched copy

Batches walk the old key in order. Each locks the rows it reads in share mode, so a concurrent
delete cannot be undone by a copy that read the row before the delete committed. The deleting
transaction's trigger deletes from the shadow; a batch that had already read the row would
otherwise insert it again afterwards:

```sql
-- Postgres
WITH src AS (SELECT id, email FROM users WHERE id > $1 ORDER BY id LIMIT 1000 FOR SHARE)
INSERT INTO _ruin_copy_users (id, email) SELECT id, email FROM src ON CONFLICT DO NOTHING;
-- MySQL
INSERT INTO _ruin_copy_users (id, email)
SELECT id, email FROM users WHERE id > ? ORDER BY id LIMIT 1000 FOR SHARE
ON DUPLICATE KEY UPDATE id = _ruin_copy_users.id;
```

On both engines a batch blocked behind an uncommitted delete, then skipped the row once the
delete committed (verified). `DO NOTHING` / the no-op update keep whatever a trigger already
wrote, which is newer. MySQL's `INSERT IGNORE` (pt-osc's choice) is avoided, because it also
turns conversion errors into warnings. Each batch commits on its own, and an interrupted copy
resumes from the shadow's highest key, as backfills do.

`VerifyCopied` (migrate, and again at the start of contract outside the lock) compares the two
tables in key ranges of `batch_size`, both ways (`NOT EXISTS` on the key, and `IS DISTINCT FROM`
on each column). It must find nothing. The triggers write both tables in the writer's
transaction, so a single statement's snapshot sees them consistent.

### The swap and its lock

**Postgres**, one transaction (verified; held for 11 ms on a 5,000-row table with four writers
running):

```sql
SET LOCAL lock_timeout = '2s';
LOCK TABLE users, _ruin_copy_users IN ACCESS EXCLUSIVE MODE;
DROP TRIGGER _ruin_copy_users_... ON users;
ALTER TABLE users RENAME TO _ruin_old_users;
ALTER INDEX users_pkey RENAME TO _ruin_old_users_pkey;                    -- frees the names
ALTER TABLE _ruin_copy_users RENAME TO users;
ALTER INDEX _ruin_copy_users_pkey RENAME TO users_pkey;
SELECT setval(pg_get_serial_sequence('users', 'id'), (SELECT max(id) FROM users));
ALTER TABLE orders DROP CONSTRAINT orders_user_id_fkey;                  -- per referencing key
ALTER TABLE orders ADD CONSTRAINT orders_user_id_fkey FOREIGN KEY (user_id)
  REFERENCES users (id) ON DELETE CASCADE NOT VALID;
DROP VIEW user_emails; CREATE VIEW user_emails AS ...; GRANT ...;          -- per dependent view
GRANT ... ON users TO ...;                                                 -- the old table's ACL, copied
-- after commit:
ALTER TABLE orders VALIDATE CONSTRAINT orders_user_id_fkey;               -- SHARE UPDATE EXCLUSIVE
DROP TABLE _ruin_old_users;                                                -- destructive, gated
```

- **Locks:** `AccessExclusiveLock` on `users`, the shadow, each referencing table (for `DROP
  CONSTRAINT`) and each dependent view (observed in `pg_locks`). They are held only for the
  catalog changes. Nothing in the transaction scans rows: `max(id)` uses the key's index, and the
  foreign keys are `NOT VALID`. On `lock_timeout` the transaction rolls back and the swap is
  retried with backoff (default 5 tries), then the apply fails. The state is still consistent
  (triggers running), so the next apply tries again. The plan declares these locks, checked by
  `declared_locks_match_pg_locks`.
- **Dependent views** bind to the old table's OID, so they must be recreated. `CREATE OR
  REPLACE` refuses a changed column type ("cannot change data type of view column", verified),
  so a view exposing a widened column is dropped and created, with its grants, in the
  transaction. Other views use `CREATE OR REPLACE`.
- **Privileges** belong to the object, so the shadow has none. The old table's ACL is copied
  verbatim, unmanaged grantees included, and so is its owner if that is not ruin's user.
- **Identity and serial:** the shadow's sequence was never used (every row came with its id),
  so it is moved past the maximum under the lock. The shadow's sequence keeps its
  `_ruin_copy_...` name.
- **Prepared statements:** a server-side prepared statement whose *result* includes a column
  whose type changed fails once per connection after the swap: `cached plan must not change
  result type` (seen on every writer running `INSERT ... RETURNING id` through the int -> bigint
  swap). Most drivers re-prepare on that error, but not all. The plan warns when the swap
  changes a column type.
- `ANALYZE _ruin_copy_users` runs before the swap, so the first plans against the new table have
  statistics.

**MySQL** (verified):

```sql
SET SESSION lock_wait_timeout = 2;
SET SESSION foreign_key_checks = 0;
-- re-point each referencing key at the shadow first: metadata only with checks off
ALTER TABLE orders DROP FOREIGN KEY orders_user_fk, ALGORITHM = INPLACE, LOCK = NONE;
ALTER TABLE orders ADD CONSTRAINT orders_user_fk FOREIGN KEY (user_id)
  REFERENCES _ruin_copy_users (id) ON DELETE CASCADE, ALGORITHM = INPLACE, LOCK = NONE;
SET SESSION foreign_key_checks = 1;
RENAME TABLE users TO _ruin_old_users, _ruin_copy_users TO users;           -- atomic
DROP TRIGGER _ruin_copy_users_ins; ...
DROP TABLE _ruin_old_users;                                                -- destructive, gated
-- then rename the shadow's own foreign keys to their declared names (drop + add, checks off)
```

- **Re-pointing comes first** because foreign keys follow a renamed table on MySQL 8 whatever
  `foreign_key_checks` says (verified: after the swap they referenced `_ruin_old_users`, and an
  insert into `orders` for a row created after the swap failed with `ERROR 1452`). Pointing them
  at the shadow before the swap is safe: the triggers write the shadow in the same transaction
  as the old table, so the shadow already holds every row a child can name. A delete through
  the old table cascades through the shadow (verified). The `RENAME` then carries them to
  `users`.
- A drop and add of the same name in one `ALTER` is refused (`ERROR 1826: Duplicate foreign
  key constraint name`), so they are two statements. Between them the child is unchecked for a
  moment. That is a known gap; MySQL cannot rename a foreign key.
- **Lock:** `RENAME TABLE` takes exclusive metadata locks on both tables. A long transaction on
  `users` makes it wait, and everything queues behind it, so `lock_wait_timeout` is short and the
  swap is retried as on Postgres. If it gives up after re-pointing, the children reference the
  shadow, which the triggers keep current, so the next apply only retries the `RENAME`.
- **Views** name tables by name, so after the swap they read the new `users`. Nothing to do.
- **Privileges** stay on the name: nothing to do.
- **`AUTO_INCREMENT`** on the shadow has already moved past every id the triggers inserted
  (verified: the next insert after the swap continued from the old maximum).

**SQLite.** A copy here is the table rebuild ruin already does (create, copy, drop, rename,
with `PRAGMA foreign_keys` off around it), **at contract**. Expand and migrate do nothing.
SQLite has one writer and runs each plan in one transaction, so a shadow filled at expand would
hold the same write lock for the same copy, only earlier, and the triggers would buy nothing.
Foreign keys name tables by text, so they need no re-pointing. The stages stay, so the files and
`feature advance` read the same on every engine.

## Re-pointing foreign keys

| | rename | copy |
|---|---|---|
| Postgres | Nothing: keys follow the OID. | In the swap transaction: drop and add `NOT VALID`, validate after commit. |
| MySQL | Nothing: keys follow the rename. | Before the swap, with checks off: drop and add against the shadow. The rename carries them over. |
| SQLite | Nothing: `RENAME` rewrites them. | Nothing: the rebuild keeps the name. |

The files already say `references = [table.accounts.column.id]`. For the stages before expand,
ruin maps the reference back to the old name, as it maps any reference to a renamed table today.
The column-level carry-over (`retarget_foreign_key`) is not involved: keys keep their columns,
and only the table they point at changes underneath them. For copy mode, the keys on the
referencing side are declared already. ruin emits the re-pointing steps from the list of keys
that reference the table at contract, so a key added by a feature in the same apply is included.

## Interactions

### Views (#36)

The [view switching](view-switching.md) design is in progress separately. This design relies on
it and adds one derivation to its table:

| The feature | A final-shape view reads the new table; before it exists, use |
|---|---|
| Table-level `replaces`, rename | the old table's name, with the reference's alias kept (`FROM users AS accounts` for an unaliased `FROM accounts`) |
| Table-level `replaces`, copy | nothing: the name doesn't change. A widened column needs `CAST(... AS <old type>)` until contract, as with `using` |

- The compatibility view is a *derived view* in #36's sense: generated, never in the files, and
  written with `CREATE OR REPLACE` where its columns only grow.
- With #36's `CREATE OR REPLACE` on MySQL, the dependent-view rewrite at expand (above) has no
  gap.
- Old-form views (written against `users`) work at every stage without help on Postgres and
  SQLite, since the engines rewrite them. On MySQL, ruin rewrites them at expand. `feature
  finish` rewrites the files (`FROM users` -> `FROM accounts`) using #36's span-splicing.

### Table splits and merges

[Table split and merge](table-split-merge.md) moves columns between two tables keyed one to one.
A move and a table-level `replaces` on the same table in flight at once are refused, in either
order:

- Rename: the move's cross-table triggers name the other table, and the move's key is found by a
  foreign key whose target the rename changes underneath it. Both could be made to work, but
  nobody needs both in one rollout.
- Copy: the shadow would have to follow the moved columns' stages.

Rename first (or after); the move's `replaces` then names the new table.

### Roles and grants

[Roles and grants](roles-and-grants.md) keeps `grant` blocks in final shape:
`on = [table.accounts]`. At stages before expand they map to the old name (`rename_table` already
does this for grants). On top of that:

- **The compatibility view's privileges are derived, not managed.** On Postgres they are copied
  from the table at expand. The roles diff treats them like the view itself: owned by the
  feature, never revoked as undeclared, dropped with the view. On MySQL they are the old name's
  existing rows, which the diff must not revoke while the view exists. After contract they are
  ordinary leftovers on a name that is gone, which the existing logic revokes for managed roles.
- **MySQL's new name starts empty.** The expand plan grants declared privileges on `accounts`.
  It warns, by name, about unmanaged roles holding privileges on `users` that `accounts` won't
  have: the new app version may connect as one of them.
- **Copy mode on Postgres** copies the ACL at the swap (above), unmanaged grantees included, so a
  hand-made read-only role keeps reading. `Capabilities::grants_follow_objects` is the switch, as
  it is for renames today.

### Other lifecycle features on the same table

- **Rename mode** combines with column-level features (in this feature or others): they act on
  the table under whichever name it has at the stage, and the compatibility view lists the
  columns at the stage. A feature reaching contract that drops a column first recreates the view
  without it: Postgres refuses `DROP COLUMN` under a dependent view, and a MySQL view would fail
  on read (`ERROR 1356`).
- **Copy mode** refuses them while either is in flight (above).
- **Data blocks and steps:** data blocks name the final table and are mapped like grants. A
  `step` is SQL the user writes, so it must use whatever name the stage has. Steps attached to
  this feature run at expand at the earliest, when the new name exists.

## `feature finish`

- **Rename:** deletes the `replaces` block and rewrites old-form views. Nothing else names the
  old table.
- **Copy:** deletes the `replaces` block, `before` included.
- Both: the feature block, `ruin.toml` entries and attached steps, as for every feature. After
  finish, `ruin plan` shows no changes. A compatibility view left by a database that never
  reached contract is not "declared" any more, so it would appear as an undeclared view to drop.
  That is why finish refuses unless every environment is at contract.

## E5: versioned view schemas

E5 (in [expand-migrate-contract.md](expand-migrate-contract.md)) gives each app version a schema
of views showing its own shape, chosen with `search_path`. Rename mode is **E5 for one table and
one version, placed in the app's own schema under the old name**. It needs no `search_path`, so
it works for apps that don't know about ruin.

What rename mode builds, and E5 reuses:

- generating a view for an earlier stage's shape of a table, kept in the desired schema and
  diffed like any view;
- writing through it (Postgres and MySQL natively, SQLite with `INSTEAD OF` triggers), including
  the limits listed above, which E5 inherits;
- copying privileges onto generated views, and keeping the roles diff off them;
- recognising generated views on introspection.

What E5 adds on top: a schema per version (`ruin_v_<feature>_<stage>`), a view per table in it,
column-level derivations inside those views (#36's derivations, applied to the version's table
views instead of the user's views), and apps connecting with a `search_path`. That last step is
Postgres-only and changes how apps connect. MySQL could approximate it with a database of views,
since views may read across databases. The generator should take the target schema as a
parameter from the start, so E5 is an extension rather than a rewrite. #36 recommends ranking E5
higher with rename mode as its first step; this design agrees with that order and doesn't build
E5 itself.

## Plan output

```
~ rename table users -> accounts                         [rename_users]  lock: users (ACCESS EXCLUSIVE, instant)
+ compatibility view users -> accounts (written through) [rename_users]
  ! sqlite: writes through users report 0 changed rows; RETURNING and last_insert_rowid() don't work; UPSERT is refused
```

```
+ shadow table _ruin_copy_users (id bigint, ...)          [widen_user_id]  ~ 2.1 GB to copy
+ copy triggers on users -> _ruin_copy_users              [widen_user_id]
~ copy users -> _ruin_copy_users (batches of 5000)        [widen_user_id]
```

```
~ swap _ruin_copy_users in as users                       [widen_user_id]  lock: users, orders, user_emails (ACCESS EXCLUSIVE, catalog only, lock_timeout 2s)
  ! users.id changes type: server-side prepared statements returning it fail once per connection
- drop table _ruin_old_users                              [widen_user_id]  DATA LOSS (gated)
```

## Implementation slices

1. **Rename mode** (the issue's first deliverable):
   - HCL: table-level `replaces`, validation, mapping the old name back for stages before
     expand (reusing `renames.rs`).
   - Desired schema: the derived compatibility view, plus SQLite `INSTEAD OF` triggers, and their
     recognition on introspection (`_ruin_meta` on MySQL).
   - A MySQL lowering for the placeholder swap, for both expand and rollback.
   - Copying privileges onto the view on Postgres; a roles-diff exemption on both engines.
   - `feature finish`.
   - Fixtures on all three engines, the declared-locks test, and a `ruin-sim` scenario with
     writers through both names.
2. **Copy mode**, Postgres and MySQL: the shadow, triggers, `CopyTable` batches, `VerifyCopied`,
   the swap with retries, and re-pointing. SQLite: map to the existing rebuild at contract.
3. **Partitioning**, once partitions are modelled.

README: once slice 1 ships, "compatibility views" means what it says.

## Verification

Run in Docker against `postgres:17` and `mysql:8.4`, and SQLite 3.53 through Python. The
scripts were throwaway and are not committed. Concurrency checks used four writer connections
looping on `INSERT` throughout the DDL.

| Check | Postgres 17 | MySQL 8.4 | SQLite 3.53 |
|---|---|---|---|
| Foreign keys referencing a renamed table | Follow it | Follow it | Follow it (text rewritten) |
| Views reading a renamed table | Follow it (definition shows the new name) | Keep the old name in their text | Text rewritten |
| Privileges after a rename | Follow the table | Stay on the old name, and apply to a view created under it | (n/a) |
| Rename + view under the old name, with writers running | 0 errors in one transaction, with server-side prepared statements | Two statements: 4–5 `ERROR 1146` per run. Placeholder swap: 0 errors. | One transaction |
| `CREATE VIEW` under `LOCK TABLES` | (n/a) | `ERROR 1192` | (n/a) |
| Rollback swap (`RENAME TABLE view TO x, table TO name`) | (n/a) | Works | (n/a) |
| Writing through the view: insert defaults, `RETURNING`/`LAST_INSERT_ID`, row counts | All as on the table | All as on the table | Row count 0, last row id stale, `RETURNING` gives `NULL` |
| Upsert through the view | `ON CONFLICT DO UPDATE` works | `ON DUPLICATE KEY UPDATE` works | "cannot UPSERT a view"; `INSERT OR REPLACE` works |
| View owner's rights | Grants on the view suffice; with `security_invoker` the base table needs them too | Grants on the view suffice (`SQL SECURITY DEFINER`) | (n/a) |
| Locks for rename + view | `AccessExclusiveLock` on the table, both names | (metadata locks) | (transaction) |
| Batched copy with `FOR SHARE` vs an uncommitted delete | Blocks, then skips the row | Blocks, then skips the row | (n/a) |
| Foreign keys after a table swap (`RENAME TABLE a TO old, b TO a`) | (OID: stay on the old table) | Follow the old table, with checks on or off; inserts then fail with `ERROR 1452` | (n/a) |
| Re-pointing a key at the shadow before the swap | (n/a) | Works; delete cascades through the shadow; the swap carries the key to the new name | (n/a) |
| Same-named foreign key dropped and added in one `ALTER` | (works) | `ERROR 1826` | (n/a) |
| `INT` column referencing a `BIGINT` key | Allowed | `ERROR 3780`, even with checks off | (no types) |
| Postgres swap transaction | Held 11 ms; writers saw `cached plan must not change result type` for `RETURNING` the widened `id` | (n/a) | (n/a) |
| `CREATE OR REPLACE VIEW` after widening a column it exposes | "cannot change data type of view column" | (allowed, per #36) | (n/a) |
| `AUTO_INCREMENT` after the swap | (sequence moved by `setval`) | Continues past the copied maximum | (n/a) |

## Open questions

- **Spelling of copy mode.** `replaces { table = table.users, mode = "copy" }` inside `table
  "users"` names the table twice. An alternative is a separate `rebuild { feature, before }`
  block, with `replaces` kept for renames. This design follows the issue's spelling. Which reads
  better?
- **Contract for rename mode needs `--allow-destructive`** although no data is lost, only a name
  whose readers break. Should the gate say "breaks readers of `users`" instead of reusing DATA
  LOSS (as revokes carry a non-data-loss hazard)?
- **Should copy mode keep `_ruin_old_users`** for a while after the swap, as a manual escape
  hatch, instead of dropping it in the same apply? It would be stale (there is no reverse sync),
  so it is only good for forensics.
- **SQLite rename mode** has real limits on writes. Ship it with the warnings, or allow it only
  for tables the old app reads?
- **MySQL foreign keys with types that differ** (a key widened with children in place). Is it
  worth a coordinated multi-table copy (children's columns and the parent's key swapped in one
  `RENAME TABLE`), or is refusing enough?
