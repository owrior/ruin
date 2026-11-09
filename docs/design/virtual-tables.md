# Virtual tables (SQLite FTS5, R-tree, ...)

Status: done (2026-11-09), from real use (nible ships two FTS5 external-content indexes
in its SQLite database).

## The problem

`CREATE VIRTUAL TABLE` appears in `sqlite_master` as an ordinary table:
- its definition (`USING fts5(name, content=foods, content_rowid=fdc_id, tokenize='trigram')`)
  doesn't parse as `CREATE TABLE`;
- its shadow tables (`foods_fts_data`, `_idx`, `_docsize`, `_config`; R-tree's `_node`,
  `_rowid`, `_parent`) came out as tables of their own, some managed and some refused.

## The model

```hcl
virtual_table "foods_fts" {
  using = "fts5"
  args  = "name, display_name, display_uk, display_us, content=foods, content_rowid=fdc_id"
}
```

- `using` is the module and `args` the text inside the parentheses, passed through as written.
  Comments inside it are allowed, and comparison ignores comments and whitespace.
- ruin reads `content=` and `content_rowid=` from `args` (FTS5's external content) to know the
  **backing table**:
  - `validate` checks that the table exists and has the `content_rowid` column, and that the
    other arguments not of the form `key=value` (FTS5's columns, optionally `UNINDEXED`) are
    columns of it;
  - ordering creates the index after its backing table and drops it before the table goes;
  - a rebuild of the backing table keeps rowids (an earlier fix from the same feedback), so the
    index keeps pointing at the right rows and nothing needs flagging. A test checks it.
- Shadow tables are SQLite's business (`PRAGMA table_list` says `shadow`): they are neither
  managed nor reported.
- Other engines refuse `virtual_table` in `validate`.

## Plans

- **Create**: `CREATE VIRTUAL TABLE name USING module(args)`. An FTS5 external-content index
  is then filled from its table: `INSERT INTO name(name) VALUES('rebuild')`.
- **Change** (module or arguments): drop and create.
- **Drop**: `DROP TABLE name`. It is **DATA LOSS** unless the table is an FTS5 external-content
  index, which is rebuilt from its table. A virtual table holding its own rows (plain FTS5,
  R-tree) loses them.
- ruin doesn't keep an index in sync after writes. Applications do that with triggers or
  `'rebuild'` (nible's build scripts run `'rebuild'`).

## Not yet

Renaming a virtual table, and renaming its backing table: SQLite doesn't rewrite `content=`,
so a renamed backing table leaves the index pointing at the old name. `validate` catches that,
since the content table must exist.
