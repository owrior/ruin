# Plans that explain linked steps and locks

From the api-market backlog (item 4). A reviewer reading `ruin plan` had to infer two things
from the SQL: which statements belong together (a check widening showed up as a drop at #0 and
an add at #17, "it is one transaction, so it was safe, but nothing in the plan says so"), and
what each statement locks, for how long ("the ADD scans the table under an exclusive lock").
Backend-2's retro asked for "per-step explanations that tie dependent steps together and a
clear statement of what locks are taken, so reviewers do not have to infer safety".

## What a plan shows now

```
#2 ± replace check orders_status_known on orders
      status IN ('open', 'paid') -> status IN ('open', 'paid', 'void')
      existing rows validated afterwards, without blocking writes (outside the plan's transaction)
      lock: ACCESS EXCLUSIVE on orders: reads and writes wait, briefly
      lock: SHARE UPDATE EXCLUSIVE on orders: reads and writes continue while it scans orders (time grows with the table)
...

Linked steps:
  recreate view active_users (#1, #2, #4)
      a view is dropped before the columns or tables it reads change, and created again after
  replace check orders_status_known on orders (#2)
      the new expression is added NOT VALID under a temporary name (new writes are checked at once),
      validated without blocking writes, then the old check is dropped and the new one renamed in one
      transaction: the table is always covered by a validated check
  lifecycle email_rename: off -> expand (#0, #3, #5)
      the new structures are added beside the old ones and kept in step with them, so old and new
      app versions can run side by side

Plan: 1 to add, 2 to change, 1 to replace, 0 to destroy.

Locks held until their transaction commits:
  #0-#4 share a transaction: ACCESS EXCLUSIVE on active_users (from #1; reads and writes wait) is
  held while #2 scans users

Note: A lock that makes reads or writes wait first waits for the transactions already using the
table, and the table's other queries queue behind it meanwhile: ...

SQL (postgres 18.0.0; `-v` shows each statement's locks):
```

- **Per operation, one `lock:` line per lock** its statements take on objects that exist before
  the plan: the engine's name for it, what waits (`reads and writes wait` / `writes wait` /
  `reads and writes continue`), and for how long: `briefly` (a catalog change, constant time)
  or `while it scans / builds an index on / rewrites / changes rows of <table>` (grows with the
  table). Where the engine may do otherwise, a `;` clause says so ("may rebuild the table
  instead ... after 64 instant changes", "rewrites the table instead if the default is
  volatile"). Locks that say nothing another line doesn't (a weaker lock on the same object held
  no longer) are left out.
- **Linked steps**: named groups of operations with a one-line reason (see below).
- **Locks held until their transaction commits**: on engines with transactional DDL, a lock is
  held until its transaction commits, not until its statement ends. When an earlier operation's
  blocking lock is held through a later long operation that doesn't take that lock itself, the
  plan says so. This was the least visible cost: a brief `ACCESS EXCLUSIVE` on a view, held while
  another statement scans a large table.
- **A dialect note** (once, when the plan takes any lock): lock queues on Postgres, metadata
  locks on MySQL, SQLite's single write lock.
- **`-v` / `--verbose`** (global): the SQL section gets a `-- lock:` comment above each
  statement, per lock. The default stays short.

## Model

Locks and groups are data, not text processing of the output:

- `ruin_core::locks::Lock { table, database, mode, blocks, duration, note, during }` on each
  physical `Step` (`locks`, empty when none). `Blocks` is `Nothing | Writes | ReadsAndWrites`;
  `Duration` is `Brief | Rows | Scan | Build | Rewrite` (ordered; all but `Brief` grow with the
  table). `database` marks SQLite's database-wide write lock; `during` names the table whose
  size the statement's time grows with when it isn't the locked one (a foreign key's referenced
  table while the referencing table is scanned).
- Dialects fill them in while lowering: `Dialect::locks(op)` for what `lower_standard` emits
  (operations it lowers to several statements are asked about one change at a time: an
  `AlterColumn` changing only the type, the drop and the add of a `ReplaceCheck`), and
  dialect-specific lowerings attach their statements' locks directly. `Dialect::schema_locks(op,
  current)` adds what depends on the schema (Postgres: a foreign key re-checked when a column it
  uses changes type). `Dialect::lower` drops locks on tables and views from the point the plan
  creates them.
- `ruin_core::linked::Group { title, why, nodes }` in `LogicalPlan::groups`, computed by the
  planner from the finished logical plan (`linked::find`), so the optimizer rules that produce
  these shapes are untouched. A group refers to logical nodes; physical steps carry their node,
  so a group's statements are the steps of its nodes (no second id to keep in sync). A node may be
  in more than one group (a rebuild inside a lifecycle move).
- `Dialect::explain_lowering(op)` gives the reason for one operation run as several statements
  that need explaining; `Dialect::lock_note()` the per-engine note.
- **Saved plans**: `locks` and `groups` are written to the plan file, but like hazards they are
  derived data. `Plan::rederive` lowers the operations again, requires the same statements
  (`PhysicalPlan::same_statements`, ignoring locks, so plan files from before this change still
  apply), and replaces locks and groups with freshly derived ones; `apply` then adds the
  schema-dependent locks against the database the plan was made from. No format version bump.

## Groups

| Group | Members | Why |
|---|---|---|
| `rebuild table T` | the rebuild, views reading T (directly or through other views) dropped before it and created after, sync triggers on T's existing columns created after it | the engine can't make these changes in place: new table, copy, drop, rename, indexes and triggers again |
| `recreate view V` / `replace view V` | the drop and create, plus the column and table changes between them on tables V reads | a view is dropped before what it reads changes / its query changed |
| `recreate check C` | drop, add, and the renames between them on its table | MySQL refuses to rename a column a check uses |
| `replace check C` (two operations) | drop and add | the old expression reads a column the plan drops or retypes |
| `recreate foreign key F` | drop, add, and the key and type changes between them on either table | a key it relies on can't change while it exists / MySQL refuses to retype a column it uses |
| `rename foreign key` (MySQL) | drop and add | no `RENAME CONSTRAINT` |
| `replace index/unique` | drop and create | its definition changed |
| `lifecycle F: A -> B` | every operation labelled with F (two or more) | per stage: expand adds beside and syncs, migrate copies rows, contract removes and tightens, a backward move rolls back |
| one operation (dialect's reason) | Postgres: replaced check via `__ruin_new`, `NOT VALID` + `VALIDATE`, NOT NULL via a validated check, concurrent index (with leftover cleanup), unique constraint or primary key from a concurrent index, enum recreate, type change with a typed default; MySQL: one-statement check replacement, foreign key drop with its index | `Dialect::explain_lowering` |

## Locks per engine

### Postgres

Sources: [ALTER TABLE](https://www.postgresql.org/docs/current/sql-altertable.html) ("An ACCESS
EXCLUSIVE lock is acquired unless explicitly noted"; `ADD FOREIGN KEY` takes SHARE ROW EXCLUSIVE
on both tables; `VALIDATE CONSTRAINT` SHARE UPDATE EXCLUSIVE, plus ROW SHARE on a key's
referenced table; adding a column with a volatile default or changing a type rewrites the table
and its indexes, unless binary coercible), [explicit locking](https://www.postgresql.org/docs/current/explicit-locking.html)
(the conflict table: what each mode lets through), [CREATE INDEX](https://www.postgresql.org/docs/current/sql-createindex.html)
(SHARE; CONCURRENTLY SHARE UPDATE EXCLUSIVE, waits for running transactions, two scans),
[CREATE TRIGGER](https://www.postgresql.org/docs/current/sql-createtrigger.html) (SHARE ROW
EXCLUSIVE). Checked against `pg_locks` on 18 while writing this, and by the live test below.

| Statement | Lock | Duration |
|---|---|---|
| ADD COLUMN (no default, or a non-volatile one on 11+) | ACCESS EXCLUSIVE | brief |
| ADD COLUMN with a volatile default (`random()`, `gen_random_uuid()`, `nextval`, `clock_timestamp()`...), an identity, or any default before 11 | ACCESS EXCLUSIVE | rewrite |
| ADD COLUMN with a default calling an unknown function | ACCESS EXCLUSIVE | brief, "rewrites the table instead if the default is volatile" |
| DROP COLUMN, RENAME, SET/DROP DEFAULT, DROP NOT NULL, DROP CONSTRAINT, RENAME CONSTRAINT, DROP INDEX, DROP VIEW (on the view) | ACCESS EXCLUSIVE | brief |
| ALTER TYPE | ACCESS EXCLUSIVE | brief when binary coercible (longer varchar, varchar to text), else rewrite |
| SET NOT NULL | ACCESS EXCLUSIVE | scan; on 12+ (nothing else about the column changing) ruin adds `CHECK (c IS NOT NULL) NOT VALID`, validates it, and `SET NOT NULL` is brief (see [lock-safety.md](lock-safety.md)) |
| ADD PRIMARY KEY / UNIQUE | ACCESS EXCLUSIVE | index build (new tables); on existing tables `CREATE UNIQUE INDEX CONCURRENTLY`, then `ADD CONSTRAINT ... USING INDEX`, brief |
| ADD CHECK (new table or no NOT VALID) | ACCESS EXCLUSIVE | scan |
| ADD CHECK ... NOT VALID / VALIDATE | ACCESS EXCLUSIVE brief / SHARE UPDATE EXCLUSIVE scan (reads and writes continue) |
| ADD FOREIGN KEY ... NOT VALID / VALIDATE | SHARE ROW EXCLUSIVE on both, brief / SHARE UPDATE EXCLUSIVE scan, ROW SHARE on the parent |
| DROP FOREIGN KEY, DROP TABLE with keys | ACCESS EXCLUSIVE on both tables (the key's triggers on the parent go too), brief |
| CREATE TABLE with keys | SHARE ROW EXCLUSIVE on each parent, brief |
| CREATE INDEX / CONCURRENTLY | SHARE (writes wait) build / SHARE UPDATE EXCLUSIVE build ("first waits for transactions already using the table, then reads it twice") |
| type change of a column a foreign key uses | also ACCESS EXCLUSIVE on the other table while the key is checked again (scan) |
| CREATE TRIGGER / DROP TRIGGER (sync) | SHARE ROW EXCLUSIVE / ACCESS EXCLUSIVE, brief |
| backfill batch, `set` data step | ROW EXCLUSIVE, the rows it changes, each batch committed |
| verify queries | ACCESS SHARE, scan |

ruin already builds indexes on existing tables `CONCURRENTLY` (since M4), so `CREATE INDEX`'s
SHARE lock only shows for tables the plan rebuilds; nothing to add there. Unique constraints and
primary keys are built the same way since issue #31 (`CREATE UNIQUE INDEX CONCURRENTLY` then
`ADD CONSTRAINT ... USING INDEX`), as is NOT NULL (a validated check first); apply bounds each
wait for a blocking lock with `lock_timeout` and retries, and every plan names the apply lock
that keeps two applies apart. See [lock-safety.md](lock-safety.md).

### MySQL 8

Source: [Online DDL operations](https://dev.mysql.com/doc/refman/8.4/en/innodb-online-ddl-operations.html)
and [online DDL performance and concurrency](https://dev.mysql.com/doc/refman/8.4/en/innodb-online-ddl-performance.html)
(metadata locks). ruin names no algorithm, so MySQL picks the cheapest the change allows. Each
row below was checked on 8.0.46 and 8.4 by forcing the algorithm (`ALGORITHM=INSTANT`, then
`INPLACE, LOCK=NONE`, then `COPY, LOCK=SHARED`), and the live suite does the same for every
fixture statement.

| Statement | Algorithm | Waits |
|---|---|---|
| ADD COLUMN (literal default, or none) | INSTANT, "may rebuild the table instead (INPLACE, writes continue) after 64 instant changes" (8.0.29+) | brief |
| ADD COLUMN with an expression default (anything in parentheses, including any default on TEXT/BLOB/JSON) | COPY, LOCK=SHARED | writes, rewrite. Also a new `table rewrite` hazard. |
| ADD COLUMN AUTO_INCREMENT | INPLACE, LOCK=SHARED | writes, rewrite |
| DROP COLUMN | INSTANT (8.0.29+), else INPLACE LOCK=NONE rebuild | brief / none |
| RENAME COLUMN | INPLACE (metadata only), "INSTANT unless a foreign key uses the column" | brief |
| MODIFY: default only | INSTANT | brief |
| MODIFY: NULL / NOT NULL | INPLACE, LOCK=NONE, rebuild | none |
| MODIFY: longer VARCHAR with the same length prefix | INPLACE (metadata), "assuming utf8mb4" | brief. The `table rewrite` hazard is no longer shown for it. |
| MODIFY: any other type change, AUTO_INCREMENT | COPY, LOCK=SHARED | writes, rewrite |
| CREATE INDEX, ADD UNIQUE | INPLACE, LOCK=NONE | none, build |
| DROP INDEX, DROP FOREIGN KEY | INPLACE (metadata) | brief |
| ADD FOREIGN KEY | COPY, LOCK=SHARED (INPLACE needs `foreign_key_checks=OFF`) | writes, rewrite |
| ADD CHECK, replace check (one statement) | COPY, LOCK=SHARED (not in the docs table; INSTANT and INPLACE are refused) | writes, rewrite |
| DROP CHECK, RENAME TABLE | INSTANT | brief |
| DROP PRIMARY KEY alone | COPY | writes, rewrite |
| DROP PRIMARY KEY, ADD PRIMARY KEY in one statement | INPLACE, LOCK=NONE, rebuild | none |
| triggers, views, DROP TABLE | metadata lock | brief |

One SQL change came out of this: a changed primary key is now one `ALTER TABLE ... DROP PRIMARY
KEY, ADD PRIMARY KEY (...)`. As two statements the drop alone copied the table with writes
blocked; together they rebuild it in place with writes going on.

Every ALTER, even an INSTANT one, takes the table's metadata lock exclusively at its start and
end: it waits for open transactions that used the table, and the table's queries queue behind it.
That is the MySQL note under the plan. MySQL commits each DDL statement, so there is no
"held until commit" section.

### SQLite

Sources: [locking](https://www.sqlite.org/lockingv3.html), [WAL](https://www.sqlite.org/wal.html),
[ALTER TABLE](https://www.sqlite.org/lang_altertable.html) (`DROP COLUMN` rewrites every row;
the 12-step rebuild for everything else). ruin applies the whole plan in one transaction, so the
database-wide write lock is held from the first write to the commit: per operation the plan shows
only how long it takes (`write lock on the database: writes wait while it rewrites posts`), and
the note says writers wait for the whole apply while readers continue in WAL mode (in
rollback-journal mode, they wait once SQLite writes to the file: at commit, or earlier when a
large copy outgrows the page cache).

## Accuracy, and where it says "may"

- Postgres volatility is decided from the default's function names: known volatile functions
  rewrite, a default with only known non-volatile ones (`now()`, `lower()`, ...) or none doesn't,
  anything else says "may".
- MySQL's VARCHAR prefix assumes utf8mb4 (ruin doesn't model character sets) and says so.
- MySQL's INSTANT limit (64 row versions, 8.0.29+) depends on the table's history: "may".
- Version-dependent behaviour uses the dialect's version (Postgres 11 fast defaults; MySQL 8.0.28
  instant renames, 8.0.29 instant drops).
- What a data step's own SQL locks is not known; such steps carry no lock line.
- **Live checks.** `declared_locks_match_pg_locks` (Postgres 14–18) runs every fixture's plan a
  statement at a time and compares each statement's declared locks with `pg_locks`, both ways:
  every declared lock is held, and no lock stronger than ROW EXCLUSIVE is held on a pre-existing
  table without being declared (it found the foreign-key re-check on type changes).
  `declared_algorithms_are_accepted` (MySQL 8.0, 8.4) runs every fixture statement with its
  declared `ALGORITHM`/`LOCK` appended, which MySQL refuses if the change can't be done that way
  (it found that renaming a column a foreign key uses isn't INSTANT).

## Known gaps

- Schema-dependent locks (`Dialect::schema_locks`) for a saved plan are worked out against the
  database before the plan's renames; a column both renamed and retyped in one plan misses the
  foreign-key line there.
- MySQL's statement-level choices are not forced in the SQL ruin runs (no `ALGORITHM=` clause):
  a table that can't take the expected algorithm gets a slower one rather than an error. Forcing
  `LOCK=NONE` as an option is on the roadmap.
- Groups are derived by shape; an unusual plan can produce an unlisted pair. Nothing depends on
  them but the display.
