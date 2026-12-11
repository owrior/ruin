//! Reads a live SQLite database into a [`Schema`].
//!
//! What ruin does not model is not read partially: a table rebuild recreates a table from the
//! schema, so anything missing from it (a collation, `WITHOUT ROWID`, a partial index's `WHERE`)
//! would be silently lost. Each such object is recorded in [`Schema::unmanaged`] with the reason,
//! and left out; planning refuses unless an `ignore` rule covers it, and refuses rebuilds of a
//! table with an unmanaged part. The user's own triggers are kept verbatim and re-created after a
//! rebuild.

use std::collections::BTreeMap;

use indexmap::IndexMap;
use ruin_core::schema::{
    Check, Column, ForeignKey, Generated, Index, IndexKey, PrimaryKey, ReferentialAction, Schema, Table,
    Unique, View,
};
use ruin_core::types::split_type_name;
use ruin_core::{Dialect, Error, ObjectKind, Result, Unmanaged, Version};
use rusqlite::Connection;
use sqlparser::ast::{ColumnOption, CreateTable, Expr, Statement, TableConstraint};
use sqlparser::dialect::SQLiteDialect;
use sqlparser::parser::Parser;

use crate::dialect::SqliteDialect;

fn db_err(e: rusqlite::Error) -> Error {
    Error::Database(e.to_string())
}

fn refuse(kind: ObjectKind, table: Option<&str>, name: &str, reason: impl Into<String>) -> Unmanaged {
    Unmanaged::refused(kind, table, name, reason)
}

pub fn introspect(conn: &Connection, dialect: &SqliteDialect) -> Result<Schema> {
    // Exact prefixes: in LIKE `_` is a wildcard (and LIKE ignores case), which would hide user
    // tables such as `bruins`. SQLite reserves `sqlite_` in any case; ruin's prefix is exact.
    let mut stmt = conn
        .prepare(
            "SELECT name, sql FROM sqlite_master
             WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' AND (name NOT GLOB '_ruin_*' OR name GLOB '_ruin_old_*')
             ORDER BY name",
        )
        .map_err(db_err)?;
    let tables: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get::<_, Option<String>>(1)?.unwrap_or_default())))
        .map_err(db_err)?
        .collect::<rusqlite::Result<_>>()
        .map_err(db_err)?;

    let mut schema = Schema::default();
    let mut refused = Vec::new();
    // Virtual tables (FTS5, R-tree) are modelled as such; their shadow tables are SQLite's
    // business, neither managed nor reported.
    let kinds = table_kinds(conn);
    // Without `table_list`: shadow tables by the names FTS3/4/5 and R-tree give them.
    let virtual_names: Vec<&String> =
        tables.iter().filter(|(_, sql)| is_virtual(sql)).map(|(n, _)| n).collect();
    let shadow_by_name = |name: &str| {
        const SUFFIXES: [&str; 11] = [
            "data", "idx", "content", "docsize", "config", "segments", "segdir", "stat", "node", "rowid",
            "parent",
        ];
        virtual_names.iter().any(|v| {
            name.strip_prefix(v.as_str())
                .and_then(|r| r.strip_prefix('_'))
                .is_some_and(|s| SUFFIXES.contains(&s))
        })
    };
    let shadows: Vec<String> = tables
        .iter()
        .filter(|(n, _)| match kinds.get(n) {
            Some(kind) => kind == "shadow",
            None => shadow_by_name(n),
        })
        .map(|(n, _)| n.clone())
        .collect();
    for (name, sql) in tables {
        let kind = kinds.get(&name).map(String::as_str);
        if shadows.contains(&name) {
            continue;
        }
        if kind == Some("virtual") || is_virtual(&sql) {
            match parse_virtual_table(&name, &sql) {
                Some(vt) => {
                    schema.virtual_tables.insert(name, vt);
                }
                None => refused.push(refuse(
                    ObjectKind::Table,
                    None,
                    &name,
                    "is a virtual table whose definition ruin could not read",
                )),
            }
            continue;
        }
        if let Some(table) = introspect_table(conn, dialect, &name, &sql, &mut refused)? {
            schema.tables.insert(name, table);
        }
    }
    resolve_implicit_references(&mut schema, &mut refused);

    let mut stmt = conn
        .prepare("SELECT name, tbl_name, sql FROM sqlite_master WHERE type = 'trigger' ORDER BY name")
        .map_err(db_err)?;
    let triggers: Vec<(String, String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, Option<String>>(2)?.unwrap_or_default())))
        .map_err(db_err)?
        .collect::<rusqlite::Result<_>>()
        .map_err(db_err)?;
    for (name, table, sql) in triggers {
        if name.starts_with("_ruin_sync_") {
            // One sync trigger is up to three SQLite triggers (insert, forward, reverse).
            let base =
                crate::dialect::SYNC_SUFFIXES.iter().find_map(|s| name.strip_suffix(s)).unwrap_or(&name);
            schema.syncs.insert(base.to_string(), ruin_core::SyncTrigger::named(base, table));
        } else if name.starts_with("_ruin_compat_") {
            // A compatibility view's write triggers (see `ruin_core::table_replaces`), which come
            // and go with it.
        } else if let Some(t) = schema.tables.get_mut(&table) {
            t.triggers.insert(name, sql);
        } else if !table.starts_with("_ruin_") {
            // On a view: views are dropped and recreated freely, which would lose it.
            refused.push(refuse(
                ObjectKind::Trigger,
                Some(&table),
                &name,
                "is a trigger on a view, which ruin does not model yet (views are dropped and recreated freely)",
            ));
        }
    }

    let mut stmt = conn
        .prepare("SELECT name, sql FROM sqlite_master WHERE type = 'view' ORDER BY name")
        .map_err(db_err)?;
    let views: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(db_err)?
        .collect::<rusqlite::Result<_>>()
        .map_err(db_err)?;
    for (name, sql) in views {
        match parse_view_query(&name, &sql) {
            Ok(query) => {
                schema.views.insert(name.clone(), View::new(name, query, Vec::new()));
            }
            Err(e) => refused.push(refuse(ObjectKind::View, None, &name, format!("cannot be read: {e}"))),
        }
    }
    schema.unmanaged = refused;
    schema.namespace = Some("main".into());
    Ok(schema)
}

/// `None` when the table as a whole is refused (recorded in `refused`).
/// `PRAGMA table_list`'s type for each table (`table`, `virtual`, `shadow`), where the library
/// has it (3.37+) and it can be read (a virtual table whose module isn't loaded makes it fail).
fn table_kinds(conn: &Connection) -> BTreeMap<String, String> {
    let read = || -> rusqlite::Result<BTreeMap<String, String>> {
        let mut stmt = conn.prepare("SELECT name, type FROM pragma_table_list WHERE schema = 'main'")?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
    };
    read().unwrap_or_default()
}

fn is_virtual(sql: &str) -> bool {
    let words: Vec<String> = sql.split_whitespace().take(3).map(str::to_ascii_uppercase).collect();
    words == ["CREATE", "VIRTUAL", "TABLE"]
}

/// `CREATE VIRTUAL TABLE name USING module(args)`: the module and the text inside its
/// parentheses, as stored.
fn parse_virtual_table(name: &str, sql: &str) -> Option<ruin_core::VirtualTable> {
    let upper = sql.to_ascii_uppercase();
    let using = upper.find(" USING ")? + " USING ".len();
    let rest = &sql[using..];
    let (module, args) = match rest.find('(') {
        Some(open) => {
            let close = rest.rfind(')')?;
            (rest[..open].trim(), rest[open + 1..close].to_string())
        }
        None => (rest.trim(), String::new()),
    };
    if module.is_empty() {
        return None;
    }
    Some(ruin_core::VirtualTable { name: name.to_string(), module: module.to_string(), args })
}

fn introspect_table(
    conn: &Connection,
    dialect: &SqliteDialect,
    name: &str,
    sql: &str,
    refused: &mut Vec<Unmanaged>,
) -> Result<Option<Table>> {
    let mut columns: IndexMap<String, Column> = IndexMap::new();
    let mut pk_cols: Vec<(i64, String)> = Vec::new();
    let mut declared_types = Vec::new();
    // Generated columns (3.31+) are hidden from pragma_table_info: table_xinfo lists them, with
    // hidden = 2 (virtual) or 3 (stored). Whether each is stored, by name; the expression comes
    // from the `CREATE TABLE` text below.
    let mut generated: Vec<(String, bool)> = Vec::new();

    let query = if dialect.version() >= Version::new(3, 31, 0) {
        "SELECT name, type, \"notnull\", dflt_value, pk, hidden FROM pragma_table_xinfo(?1) \
         WHERE hidden IN (0, 2, 3) ORDER BY cid"
    } else {
        "SELECT name, type, \"notnull\", dflt_value, pk, 0 FROM pragma_table_info(?1) ORDER BY cid"
    };
    let mut stmt = conn.prepare(query).map_err(db_err)?;
    let rows = stmt
        .query_map([name], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, bool>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })
        .map_err(db_err)?;
    for row in rows {
        let (col, ty, notnull, default, pk, hidden) = row.map_err(db_err)?;
        if pk > 0 {
            pk_cols.push((pk, col.clone()));
        }
        if hidden >= 2 {
            generated.push((col.clone(), hidden == 3));
        }
        let logical = dialect.parse_native_type(&ty);
        declared_types.push(ty);
        columns.insert(col.clone(), Column { nullable: !notnull, default, ..Column::new(col, logical) });
    }

    pk_cols.sort();
    let primary_key =
        (!pk_cols.is_empty()).then(|| PrimaryKey { columns: pk_cols.into_iter().map(|(_, c)| c).collect() });

    // AUTOINCREMENT is only legal on the rowid alias, i.e. a single INTEGER PRIMARY KEY.
    if sql.to_ascii_uppercase().contains("AUTOINCREMENT")
        && let Some(pk) = &primary_key
        && let [only] = pk.columns.as_slice()
        && let Some(col) = columns.get_mut(only)
    {
        col.identity = true;
    }

    let create = match parse_create_table(name, sql, &declared_types) {
        Ok(create) => create,
        Err(e) => {
            refused.push(refuse(ObjectKind::Table, None, name, format!("cannot be read: {e}")));
            return Ok(None);
        }
    };
    if let Some(reason) = unmodelled_table_option(&create) {
        refused.push(refuse(ObjectKind::Table, None, name, reason));
        return Ok(None);
    }
    for (col, stored) in generated {
        let Some(key) = columns.keys().find(|k| k.eq_ignore_ascii_case(&col)).cloned() else { continue };
        match generation_expr(&create, &col) {
            Some(expr) => columns[&key].generated = Some(Generated { expr, stored }),
            None => {
                columns.shift_remove(&key);
                refused.push(
                    refuse(
                        ObjectKind::Column,
                        Some(name),
                        &key,
                        "is a generated column whose expression ruin could not read",
                    )
                    .with_columns(vec![key.clone()]),
                );
            }
        }
    }
    for (col, collation) in column_collations(&create) {
        if let Some(key) = columns.keys().find(|k| k.eq_ignore_ascii_case(&col)).cloned() {
            columns.shift_remove(&key);
            refused.push(
                refuse(
                    ObjectKind::Column,
                    Some(name),
                    &key,
                    format!("uses COLLATE {collation}, which ruin does not model yet"),
                )
                .with_columns(vec![key.clone()]),
            );
        }
    }
    let mut foreign_keys = introspect_foreign_keys(conn, name)?;
    name_foreign_keys(&create, &mut foreign_keys);

    Ok(Some(Table {
        columns,
        primary_key,
        indexes: introspect_indexes(conn, name, refused)?,
        foreign_keys,
        checks: parse_checks(name, &create),
        uniques: parse_uniques(name, &create, refused),
        ..Table::new(name)
    }))
}

/// `WITHOUT ROWID` and `STRICT` live only in the `CREATE TABLE` text, and a rebuild would drop
/// them.
fn unmodelled_table_option(create: &CreateTable) -> Option<&'static str> {
    if create.without_rowid {
        Some("is a WITHOUT ROWID table, which ruin does not model yet")
    } else if create.strict {
        Some("is a STRICT table, which ruin does not model yet")
    } else {
        None
    }
}

/// The expression of generated column `column`, as sqlparser renders it.
fn generation_expr(create: &CreateTable, column: &str) -> Option<String> {
    let col = create.columns.iter().find(|c| c.name.value.eq_ignore_ascii_case(column))?;
    col.options.iter().find_map(|opt| match &opt.option {
        ColumnOption::Generated { generation_expr: Some(expr), .. } => Some(expr.to_string()),
        _ => None,
    })
}

/// Columns with a collation other than `BINARY`, which lives only in the `CREATE TABLE` text.
fn column_collations(create: &CreateTable) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for col in &create.columns {
        for opt in &col.options {
            if let ColumnOption::Collation(collation) = &opt.option {
                let collation = collation.to_string();
                if !collation.trim_matches('"').eq_ignore_ascii_case("BINARY") {
                    found.push((col.name.value.clone(), collation));
                }
            }
        }
    }
    found
}

fn introspect_indexes(
    conn: &Connection,
    table: &str,
    refused: &mut Vec<Unmanaged>,
) -> Result<BTreeMap<String, Index>> {
    // origin 'c' = CREATE INDEX; 'pk' and 'u' are implied by table constraints.
    let mut stmt = conn
        .prepare(
            "SELECT name, \"unique\", partial FROM pragma_index_list(?1) WHERE origin = 'c' ORDER BY name",
        )
        .map_err(db_err)?;
    let list: Vec<(String, bool, bool)> = stmt
        .query_map([table], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map_err(db_err)?
        .collect::<rusqlite::Result<_>>()
        .map_err(db_err)?;

    // Key columns only; cid -2 is an expression (and has no name).
    let mut cols_stmt = conn
        .prepare("SELECT cid, name, \"desc\", coll FROM pragma_index_xinfo(?1) WHERE key = 1 ORDER BY seqno")
        .map_err(db_err)?;
    let mut sql_stmt =
        conn.prepare("SELECT sql FROM sqlite_master WHERE type = 'index' AND name = ?1").map_err(db_err)?;
    let mut indexes = BTreeMap::new();
    for (name, unique, partial) in list {
        let parts: Vec<(i64, Option<String>, bool, Option<String>)> = cols_stmt
            .query_map([&name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map_err(db_err)?
            .collect::<rusqlite::Result<_>>()
            .map_err(db_err)?;
        // Expression keys and the WHERE clause live only in the stored statement.
        let needs_sql = partial || parts.iter().any(|(cid, ..)| *cid < 0);
        let parsed = if needs_sql {
            let sql: Option<String> = sql_stmt.query_row([&name], |r| r.get(0)).map_err(db_err)?;
            match sql.as_deref().map(parse_create_index) {
                Some(Some(parsed)) => Some(parsed),
                _ => {
                    refused.push(refuse(
                        ObjectKind::Index,
                        Some(table),
                        &name,
                        "has a definition ruin cannot parse".to_string(),
                    ));
                    continue;
                }
            }
        } else {
            None
        };
        let mut keys = Vec::new();
        for (n, (cid, column, desc, coll)) in parts.into_iter().enumerate() {
            let mut key = match column.filter(|_| cid >= 0) {
                Some(column) => IndexKey::on_column(column),
                None => match parsed.as_ref().and_then(|p| p.exprs.get(n).cloned().flatten()) {
                    Some(expr) => IndexKey::on_expr(expr),
                    None => {
                        refused.push(refuse(
                            ObjectKind::Index,
                            Some(table),
                            &name,
                            "has an expression key ruin cannot read".to_string(),
                        ));
                        keys.clear();
                        break;
                    }
                },
            };
            key.desc = desc;
            key.collation = coll.filter(|c| !c.eq_ignore_ascii_case("BINARY"));
            keys.push(key);
        }
        if keys.is_empty() {
            continue;
        }
        let mut index = Index::on_columns(name.clone(), Vec::new(), unique);
        index.keys = keys;
        index.predicate = parsed.and_then(|p| p.predicate);
        indexes.insert(name, index);
    }
    Ok(indexes)
}

/// What only the stored `CREATE INDEX` holds: each key's expression (`None` for a plain
/// column), in order, and the `WHERE` clause, in sqlparser's canonical rendering.
struct ParsedIndex {
    exprs: Vec<Option<String>>,
    predicate: Option<String>,
}

fn parse_create_index(sql: &str) -> Option<ParsedIndex> {
    let statements = Parser::parse_sql(&SQLiteDialect {}, sql).ok()?;
    let Some(Statement::CreateIndex(create)) = statements.into_iter().next() else { return None };
    let exprs = create
        .columns
        .iter()
        .map(|c| {
            // The collation is read from pragma_index_xinfo.
            let expr = match &c.column.expr {
                Expr::Collate { expr, .. } => expr.as_ref(),
                other => other,
            };
            match expr {
                Expr::Identifier(_) | Expr::CompoundIdentifier(_) => None,
                Expr::Nested(inner) => Some(inner.to_string()),
                other => Some(other.to_string()),
            }
        })
        .collect();
    Some(ParsedIndex { exprs, predicate: create.predicate.map(|p| p.to_string()) })
}

fn introspect_foreign_keys(conn: &Connection, table: &str) -> Result<Vec<ForeignKey>> {
    let mut stmt = conn
        .prepare(
            "SELECT id, \"table\", \"from\", \"to\", on_update, on_delete
             FROM pragma_foreign_key_list(?1) ORDER BY id, seq",
        )
        .map_err(db_err)?;
    let rows = stmt
        .query_map([table], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })
        .map_err(db_err)?;

    let mut fks: Vec<(i64, ForeignKey)> = Vec::new();
    for row in rows {
        let (id, ref_table, from, to, on_update, on_delete) = row.map_err(db_err)?;
        if fks.last().is_none_or(|(last, _)| *last != id) {
            let action = |s: &str| {
                ReferentialAction::from_sql(s)
                    .ok_or_else(|| Error::Database(format!("unknown referential action {s}")))
            };
            fks.push((
                id,
                ForeignKey {
                    name: None,
                    columns: Vec::new(),
                    ref_table,
                    ref_columns: Vec::new(),
                    on_delete: action(&on_delete)?,
                    on_update: action(&on_update)?,
                },
            ));
        }
        let fk = &mut fks.last_mut().expect("pushed above").1;
        fk.columns.push(from);
        // `to` is NULL when the FK implicitly targets the parent's primary key; left empty here
        // and filled in by `resolve_implicit_references` once every table is known.
        if let Some(to) = to {
            fk.ref_columns.push(to);
        }
    }
    // SQLite numbers foreign keys from the last declared; restore declaration order.
    fks.reverse();
    Ok(fks.into_iter().map(|(_, fk)| fk).collect())
}

/// `REFERENCES users` without a column list targets the parent's primary key. SQLite reports no
/// columns for it, so take them from the parent. Also matches the parent's name exactly, since
/// SQLite reports it as written in the `REFERENCES` clause (identifiers ignore case).
fn resolve_implicit_references(schema: &mut Schema, refused: &mut Vec<Unmanaged>) {
    let keys: BTreeMap<String, (String, Option<Vec<String>>)> = schema
        .tables
        .values()
        .map(|t| {
            (t.name.to_lowercase(), (t.name.clone(), t.primary_key.as_ref().map(|pk| pk.columns.clone())))
        })
        .collect();
    for table in schema.tables.values_mut() {
        let mut kept = Vec::new();
        for mut fk in std::mem::take(&mut table.foreign_keys) {
            let parent = keys.get(&fk.ref_table.to_lowercase());
            if let Some((name, _)) = parent {
                fk.ref_table = name.clone();
            }
            if fk.ref_columns.is_empty() {
                match parent {
                    Some((_, Some(pk))) if pk.len() == fk.columns.len() => fk.ref_columns = pk.clone(),
                    _ => {
                        let reason = format!(
                            "(foreign key ({}) -> {}) references {} without naming columns, and {} has no \
                             primary key of matching width to stand in for them",
                            fk.columns.join(", "),
                            fk.ref_table,
                            fk.ref_table,
                            fk.ref_table
                        );
                        let name = fk.display_name(&table.name);
                        refused.push(
                            refuse(ObjectKind::Constraint, Some(&table.name), &name, reason)
                                .with_columns(fk.columns.clone())
                                .with_depends_on(vec![fk.ref_table.clone()]),
                        );
                        continue;
                    }
                }
            }
            kept.push(fk);
        }
        table.foreign_keys = kept;
    }
}

/// Constraint names (`CONSTRAINT x FOREIGN KEY ...`) are only in the stored `CREATE TABLE` text.
/// Matches each declared foreign key to an introspected one by columns and parent table.
fn name_foreign_keys(create: &CreateTable, fks: &mut [ForeignKey]) {
    let column_level = create.columns.iter().flat_map(|col| {
        col.options.iter().filter_map(move |opt| match &opt.option {
            ColumnOption::ForeignKey(fk) => Some((
                opt.name.as_ref().or(fk.name.as_ref()),
                vec![col.name.value.clone()],
                fk.foreign_table.0.last().map(|p| p.to_string()),
            )),
            _ => None,
        })
    });
    let table_level = create.constraints.iter().filter_map(|c| match c {
        TableConstraint::ForeignKey(fk) => Some((
            fk.name.as_ref(),
            fk.columns.iter().map(|c| c.value.clone()).collect(),
            fk.foreign_table.0.last().map(|p| p.to_string()),
        )),
        _ => None,
    });
    let mut declared: Vec<_> = column_level.chain(table_level).collect();
    let same = |a: &str, b: &str| unquote(a).eq_ignore_ascii_case(unquote(b));
    for fk in fks.iter_mut() {
        let found = declared.iter().position(|(_, cols, parent)| {
            cols.len() == fk.columns.len()
                && cols.iter().zip(&fk.columns).all(|(a, b)| same(a, b))
                && parent.as_deref().is_some_and(|p| same(p, &fk.ref_table))
        });
        if let Some(i) = found {
            fk.name = declared.remove(i).0.map(|n| n.value.clone());
        }
    }
}

fn unquote(s: &str) -> &str {
    s.trim_matches(|c| matches!(c, '"' | '`' | '[' | ']'))
}

/// SQLite keeps check constraints only in the stored `CREATE TABLE` text, so parse it. Unnamed
/// checks get `<table>_check<n>`. Expressions come back in sqlparser's canonical rendering, which
/// `_ruin_meta` maps to the source written in HCL.
fn parse_checks(table: &str, create: &CreateTable) -> BTreeMap<String, Check> {
    let column_checks = create.columns.iter().flat_map(|col| {
        col.options.iter().filter_map(|opt| match &opt.option {
            ColumnOption::Check(c) => Some((opt.name.as_ref().or(c.name.as_ref()), c.expr.to_string())),
            _ => None,
        })
    });
    let table_checks = create.constraints.iter().filter_map(|c| match c {
        TableConstraint::Check(c) => Some((c.name.as_ref(), c.expr.to_string())),
        _ => None,
    });

    let mut checks = BTreeMap::new();
    let mut unnamed = 0;
    for (name, expr) in column_checks.chain(table_checks).collect::<Vec<_>>() {
        let name = match name {
            Some(ident) => ident.value.clone(),
            None => {
                unnamed += 1;
                format!("{table}_check{unnamed}")
            }
        };
        checks.insert(name.clone(), Check { name, expr });
    }
    checks
}

/// The query part of a stored `CREATE VIEW`, in sqlparser's canonical rendering.
fn parse_view_query(view: &str, sql: &str) -> Result<String> {
    let statements = Parser::parse_sql(&SQLiteDialect {}, sql)
        .map_err(|e| Error::Database(format!("view {view}: cannot parse stored definition: {e}")))?;
    match statements.into_iter().next() {
        Some(Statement::CreateView(create)) => Ok(create.query.to_string()),
        _ => Err(Error::Database(format!("view {view}: stored definition is not CREATE VIEW"))),
    }
}

/// Parses the stored `CREATE TABLE`. SQLite accepts any sequence of words as a type name
/// (`UNSIGNED BIG INT`), which sqlparser does not; such names are swapped for a placeholder
/// first. Types come from `pragma_table_info`, not from this parse.
fn parse_create_table(table: &str, sql: &str, declared_types: &[String]) -> Result<CreateTable> {
    let mut sql = sql.to_string();
    for ty in declared_types {
        let (base, _) = split_type_name(ty);
        if base.split_whitespace().nth(1).is_some() {
            sql = replace_words(&sql, &base, "RUIN_TYPE");
        }
    }
    let statements = Parser::parse_sql(&SQLiteDialect {}, &sql)
        .map_err(|e| Error::Database(format!("{table}: cannot parse stored definition: {e}")))?;
    match statements.into_iter().next() {
        Some(Statement::CreateTable(create)) => Ok(create),
        _ => Err(Error::Database(format!("{table}: stored definition is not CREATE TABLE"))),
    }
}

/// Replaces each occurrence of the word sequence `words` (any whitespace between words, ASCII
/// case-insensitive, on word boundaries) in `sql` with `with`.
fn replace_words(sql: &str, words: &str, with: &str) -> String {
    let words: Vec<String> = words.split_whitespace().map(|w| w.to_ascii_uppercase()).collect();
    let upper = sql.to_ascii_uppercase();
    let bytes = upper.as_bytes();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let match_at = |start: usize| -> Option<usize> {
        if start > 0 && is_word(bytes[start - 1]) {
            return None;
        }
        let mut i = start;
        for (n, word) in words.iter().enumerate() {
            if n > 0 {
                let ws = i;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i == ws {
                    return None;
                }
            }
            if !upper[i..].starts_with(word.as_str()) {
                return None;
            }
            i += word.len();
        }
        (i == bytes.len() || !is_word(bytes[i])).then_some(i)
    };
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while i < sql.len() {
        if let Some(end) = match_at(i) {
            out.push_str(with);
            i = end;
        } else {
            let ch = sql[i..].chars().next().expect("in bounds");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Unique constraints, column- and table-level, from the stored `CREATE TABLE` text. Unnamed ones
/// get Postgres' convention, `<table>_<columns>_key`.
fn parse_uniques(
    table: &str,
    create: &CreateTable,
    refused: &mut Vec<Unmanaged>,
) -> BTreeMap<String, Unique> {
    let column_level = create.columns.iter().flat_map(|col| {
        col.options.iter().filter_map(move |opt| match &opt.option {
            ColumnOption::Unique(u) => Some(Ok::<_, (Option<String>, String)>((
                opt.name.as_ref().or(u.name.as_ref()).map(|i| i.value.clone()),
                vec![col.name.value.clone()],
            ))),
            _ => None,
        })
    });
    let table_level = create.constraints.iter().filter_map(|c| match c {
        TableConstraint::Unique(u) => {
            let name = u.name.as_ref().map(|i| i.value.clone());
            let columns = u
                .columns
                .iter()
                .map(|ic| match &ic.column.expr {
                    Expr::Identifier(ident) => Ok(ident.value.clone()),
                    other => Err(format!("is a unique constraint on {other}, which ruin does not model yet")),
                })
                .collect::<std::result::Result<Vec<_>, _>>();
            Some(match columns {
                Ok(columns) => Ok((name, columns)),
                Err(reason) => Err((name, reason)),
            })
        }
        _ => None,
    });

    let mut uniques = BTreeMap::new();
    let mut unnamed = 0;
    for item in column_level.chain(table_level).collect::<Vec<_>>() {
        match item {
            Ok((name, columns)) => {
                let name = name.unwrap_or_else(|| format!("{table}_{}_key", columns.join("_")));
                uniques.insert(name.clone(), Unique { name, columns });
            }
            Err((name, reason)) => {
                let name = name.unwrap_or_else(|| {
                    unnamed += 1;
                    format!("{table}_unique{unnamed}")
                });
                refused.push(refuse(ObjectKind::Constraint, Some(table), &name, reason));
            }
        }
    }
    uniques
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_multi_word_type_names() {
        assert_eq!(
            replace_words(
                "CREATE TABLE t (a unsigned  big INT, b UNSIGNED BIG INTEGER)",
                "UNSIGNED BIG INT",
                "X"
            ),
            "CREATE TABLE t (a X, b UNSIGNED BIG INTEGER)"
        );
    }
}
