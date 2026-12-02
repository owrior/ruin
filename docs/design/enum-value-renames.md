# Enum value renames

Item 7 of the api-market backlog. Renaming an enum value used to be a removal plus an addition:
on Postgres a `RecreateEnum` (the type rebuilt, every column converted through text), elsewhere a
narrowed generated check. Rows still holding the old value made the conversion fail (the
constraint pre-checks now report them first), and there was no way to say "these rows move to the
new name".

## Syntax

Two forms, mirroring `renamed_from` (one-shot hint) and `replaces { feature = ... }` (lifecycle
shorthand). `values` always lists the final names, the new one where the old one was.

```hcl
# One-shot: the next apply renames.
enum "account_status" {
  values         = ["pending", "enabled", "closed"]
  renamed_values = { active = "enabled" }        # old = "new"; "in progress" = "running" quoted
}

# Lifecycle: old and new app versions run side by side.
enum "account_status" {
  values = ["pending", "enabled", "closed"]
  replaces_values {
    feature    = status_rename                   # a lifecycle feature, no stage
    values     = { active = "enabled" }
    batch_size = 1000                            # rows per rewrite batch (default 1000)
  }
}
```

The attribute and the block have different names so that each has one form (as with `from`
and `until`): `renamed_values { ... }` and `replaces_values = { ... }` are refused with a message
naming the other form, and both on one enum is refused. The names follow the column pair:
`renamed_values` is one-shot like `renamed_from`, `replaces_values` a lifecycle change like
`replaces`. The block was first called `rename_values`, one letter from the attribute; that name
is still read, with a deprecation warning, and `feature finish` removes either.

Refused when loading (against the values as written): a new name not in `values`; an old name
still in `values` (both kept and renamed); a value renamed to itself; a chain or swap (a new
name that is itself renamed: rename each value once, to its final name); two values renamed to
one (a merge: rewrite the rows with a data step, then remove the value). Refused when planning:
a one-shot rename against a database that already has both values (also a merge).

## A hint, not state

Like `renamed_from`, the rename lives only in the desired schema (`Enum::renamed_values`), is
never introspected and never dumped. What a plan does is read off the database every time
(`ruin_core::enum_renames`): for each column using the enum, the values its type (Postgres) or
generated check (SQLite, MySQL) admits now, against the values wanted. A rename that has run
plans nothing, so "No changes" holds afterwards. Since a leftover one-shot hint only matters to
databases that still have the old value, `ruin plan` prints a note when it has run on the
database it planned against:

```
Note: enum account_status: renamed_values { active = "enabled" } has run on this database. It
only matters to databases that still have the old value: delete it once every environment has
applied it.
```

The lifecycle form is cleaned up by `ruin feature finish`, which removes the `replaces_values`
block (the values already carry the final names).

## One-shot renames per engine

- **Postgres:** `ALTER TYPE ... RENAME VALUE 'active' TO 'enabled'` (`RenameEnumValue`, 10+).
  Instant and transactional: rows store the value's identity, so nothing is rewritten, and
  defaults, checks and views naming it follow. The planner applies the rename to its copy of the
  current schema (the type's values, and column defaults equal to the old literal) before
  diffing, like `renamed_from`, so the rest of the enum's diff (values added or removed in the
  same change) starts from the renamed type.
- **MySQL** (enums are a generated `CHECK (col IN (...))` on a text column in ruin, not MySQL's
  `ENUM` type, so value positions don't arise): the check the diff replaces is widened to admit
  old and new values (`~ widen check`, no hazard), the rows are rewritten (`RewriteValues`:
  `UPDATE ... SET col = 'enabled' WHERE col = 'active' LIMIT n`, repeated until no row changes),
  then the check is narrowed to the new values. The table is checked throughout; MySQL DDL is
  not transactional, so an interruption leaves the widened check, and the next apply finishes.
  For that, `apply` records the plan's one-shot renames in `_ruin_meta` (`value_renames`, as
  table, column, old and new value) before the first statement and clears them once the plan's
  statements have run: a database admitting both values is otherwise refused as a merge (below),
  and the record is what tells an interrupted rename from one. Only on engines whose DDL commits
  statement by statement; elsewhere an interrupted plan rolls back whole.
- **SQLite:** checks change by rebuilding the table, and a rebuild copies rows as they are. The
  rows are rewritten first with the old check suspended (`PRAGMA ignore_check_constraints` on
  around the batched UPDATE, inside the plan's single transaction), then the rebuild copies them
  into the table with the new check, which checks every row again.

Every one-shot rename carries a `may fail` hazard: app versions still writing the old value fail
once it runs (as with any rename). Rewrites carry `writes data`.

## The lifecycle form

The front end resolves the enum per stage (`values_at_stage`), and the planner decides the
rewrites from the database and the stage transition:

| stage | type / check admits | rows | trigger | column default |
|---|---|---|---|---|
| off | old | as written | none | old value |
| expand | old and new (new right after old) | unchanged | none | old value |
| migrate | old and new | rewritten old -> new on entering | old -> new on insert/update | old value (translated) |
| contract | new | rewritten again, then the old value removed | dropped | new value |

Why rows change at migrate rather than expand: an enum value lives in one column, so unlike a
column rename there is no second copy for the old app version to keep reading. The stages mean
what they mean for every feature (see "Which app versions run at each stage" in
[expand / migrate / contract](expand-migrate-contract.md)), with "new" being the version that
reads both values as the same thing:

- **expand:** the old version (reading only the old value) and the new one run side by side, so
  nothing is rewritten.
- **migrate:** only the new version runs, so every running version reads both: the trigger and
  the rewrite make every row say the new value, and code paths of the new version that still
  *write* the old one keep working through the trigger until contract.
- **contract:** nothing writes the old value any more; its rewrite catches anything that slipped
  past (rows written with the trigger disabled, say) and makes the removal safe.

Defaults keep the old value until contract, so an old version inserting with the default never
sees the new value before it can read it.

Rolling back to off (from expand or migrate) rewrites rows that say the new value back to the old
one before the value is removed, so the old version reads every row again. migrate -> expand is
refused: the rows stay rewritten at expand, where the old version may run and cannot read them
(see the rollback rules in [expand / migrate / contract](expand-migrate-contract.md)).

Engine details:

- **Postgres:** expand is `ADD VALUE 'enabled' AFTER 'active'` (outside a transaction, as
  before). The trigger is a `BEFORE INSERT OR UPDATE` plpgsql function comparing the column as
  text, with no `UPDATE OF` column list, so it never blocks the type recreation. Rewrites batch by
  primary key (`ctid` without one), each batch committing on its own. At contract the rewrite runs
  first (the trigger still translating), then the trigger is dropped and the type recreated in
  one transaction. **Cost:** Postgres cannot drop an enum value, so contract recreates the type and
  converts every column using it (a table rewrite under ACCESS EXCLUSIVE), exactly like removing
  any value. Decided to support it anyway: it is the only way to have old and new versions
  overlap, and the plan says so (`table rewrite` hazard). Where a short overlap is acceptable the
  one-shot form is instant.
- **MySQL:** the check is widened at expand and narrowed at contract (each one `ALTER TABLE ...
  DROP CHECK, ADD CONSTRAINT`); triggers are `BEFORE INSERT` and `BEFORE UPDATE` setting
  `NEW.col`.
- **SQLite:** each check change is a rebuild; the rebuild restores the trigger (as for column
  syncs). The trigger is `AFTER INSERT` / `AFTER UPDATE OF col` updating the row by key, as
  SQLite's `BEFORE` triggers cannot change the row.

Triggers are named `_ruin_sync_<table>_<column>_<hash>` (the hash covers the renamed values),
so they are introspected and dropped like column syncs. Plans label rewrites, triggers, the
enum's operations and the generated checks with the feature. The lifecycle form is supported on
every engine; nothing needed refusing.

## Ordering

`RewriteValues` goes first where nothing orders it (it commits batch by batch on Postgres and
MySQL, so the DDL around it should not be half done for that long). It runs after: the type
gaining the new value (`AddEnumValue`, `RenameEnumValue`), the check widened, the rename trigger
created. It runs before: the type recreated, the check narrowed or added, a SQLite rebuild whose
check no longer admits the old value. A rebuild whose check still admits it (a widening, or an
unrelated change at migrate) goes first instead, so the triggers it restores are in place.

## Locks and linked steps

Rewrites declare the locks of a batched UPDATE, like backfills: `ROW EXCLUSIVE` (Postgres), row
locks (MySQL), each batch committed on its own; SQLite's write lock for the plan's transaction.
`RENAME VALUE` and `ADD VALUE` change the type's catalog entries and lock no table. The triggers
lock as column syncs do. Plans group a MySQL one-shot rename's widen, rewrite and narrow as one
linked step ("rename values of t.c"), give a lifecycle rename's migrate, contract and rollback
groups their own reason (rows rewritten in place, not copied between structures), and explain
SQLite's suspended check on the rewrite.

## Constraint pre-checks

Rows the plan rewrites are not violations: a removed Postgres value that rows move off is not
checked, and the column's generated check is checked as `(check) OR col IN (<old values>)`. Other
removed values are still checked.

## Also changed

- A column change whose type the engine stores the same way (an enum column read back on MySQL
  as the `varchar(255)` it is stored as) keeps the stored type in `AlterColumn`, so a default
  change on such a column no longer shows as a type change with a `may fail` hazard.
- `apply` reports "Backfilled or rewrote N row(s)" when a plan rewrites values.

## Known gaps

- `data` blocks naming a renamed value are not translated per stage: at off the old value must be
  written, so keep such rows out of the data block until contract (or rename with the one-shot
  form).
- Check expressions written by hand that name the old value are not rewritten (Postgres renames
  the value inside them itself for the one-shot form).
- At Postgres contract the plan still shows `RecreateEnum`'s generic hazard "rows still using
  "active" fail to convert", although the rewrite runs first; and the column's default is set
  twice (restored by the recreation, then by the diff's own default change). Both are harmless.
