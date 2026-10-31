use std::collections::BTreeMap;

use indexmap::IndexMap;
use ruin_core::schema::{
    Check, Column, ForeignKey, Index, PrimaryKey, ReferentialAction, Schema, Table, Unique, View,
};
use ruin_core::{Dialect, Error, Result, Version};
use rusqlite::{Connection, OptionalExtension};
use sqlparser::ast::{ColumnOption, Statement, TableConstraint};
use sqlparser::dialect::SQLiteDialect;
use sqlparser::parser::Parser;

use crate::dialect::SqliteDialect;

fn db_err(e: rusqlite::Error) -> Error {
    Error::Database(e.to_string())
}

pub fn introspect(conn: &Connection, dialect: &SqliteDialect) -> Result<Schema> {
    // Exact prefixes: in LIKE `_` is a wildcard (and LIKE ignores case), which would hide user
    // tables such as `bruins`. SQLite reserves `sqlite_` in any case; ruin's prefix is exact.
    let mut stmt = conn
        .prepare(
            "SELECT name, sql FROM sqlite_master
             WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' AND name NOT GLOB '_ruin_*'
             ORDER BY name",
        )
        .map_err(db_err)?;
    let tables: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get::<_, Option<String>>(1)?.unwrap_or_default())))
        .map_err(db_err)?
        .collect::<rusqlite::Result<_>>()
        .map_err(db_err)?;

    let mut schema = Schema::default();
    for (name, sql) in tables {
        let table = introspect_table(conn, dialect, &name, &sql)?;
        schema.tables.insert(name, table);
    }

    let mut stmt = conn
        .prepare(
            "SELECT name, tbl_name FROM sqlite_master WHERE type = 'trigger' AND name GLOB '_ruin_sync_*' ORDER BY name",
        )
        .map_err(db_err)?;
    let triggers: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(db_err)?
        .collect::<rusqlite::Result<_>>()
        .map_err(db_err)?;
    for (name, table) in triggers {
        // One sync trigger is up to three SQLite triggers (insert, forward, reverse).
        let base = crate::dialect::SYNC_SUFFIXES.iter().find_map(|s| name.strip_suffix(s)).unwrap_or(&name);
        schema.syncs.insert(base.to_string(), ruin_core::SyncTrigger::named(base, table));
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
        let query = parse_view_query(&name, &sql)?;
        schema.views.insert(name.clone(), View { name, sql: query, depends_on: Vec::new() });
    }
    Ok(schema)
}

fn introspect_table(conn: &Connection, dialect: &SqliteDialect, name: &str, sql: &str) -> Result<Table> {
    // Generated columns (3.31+) are hidden from pragma_table_info, so a rebuild would silently
    // drop them. Refuse instead. hidden = 2 (virtual) or 3 (stored).
    if dialect.version() >= Version::new(3, 31, 0) {
        let generated: Option<String> = conn
            .query_row(
                "SELECT name FROM pragma_table_xinfo(?1) WHERE hidden IN (2, 3) LIMIT 1",
                [name],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?;
        if let Some(col) = generated {
            return Err(Error::Database(format!(
                "{name}.{col} is a generated column, which ruin does not model yet"
            )));
        }
    }

    let mut columns: IndexMap<String, Column> = IndexMap::new();
    let mut pk_cols: Vec<(i64, String)> = Vec::new();

    let mut stmt = conn
        .prepare("SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_info(?1) ORDER BY cid")
        .map_err(db_err)?;
    let rows = stmt
        .query_map([name], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, bool>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })
        .map_err(db_err)?;
    for row in rows {
        let (col, ty, notnull, default, pk) = row.map_err(db_err)?;
        if pk > 0 {
            pk_cols.push((pk, col.clone()));
        }
        columns.insert(
            col.clone(),
            Column { nullable: !notnull, default, ..Column::new(col, dialect.parse_native_type(&ty)) },
        );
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

    Ok(Table {
        columns,
        primary_key,
        indexes: introspect_indexes(conn, name)?,
        foreign_keys: introspect_foreign_keys(conn, name)?,
        checks: parse_checks(name, sql)?,
        uniques: parse_uniques(name, sql)?,
        ..Table::new(name)
    })
}

fn introspect_indexes(conn: &Connection, table: &str) -> Result<BTreeMap<String, Index>> {
    // origin 'c' = CREATE INDEX; 'pk' and 'u' are implied by table constraints.
    let mut stmt = conn
        .prepare("SELECT name, \"unique\" FROM pragma_index_list(?1) WHERE origin = 'c' ORDER BY name")
        .map_err(db_err)?;
    let list: Vec<(String, bool)> = stmt
        .query_map([table], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(db_err)?
        .collect::<rusqlite::Result<_>>()
        .map_err(db_err)?;

    let mut cols_stmt =
        conn.prepare("SELECT name FROM pragma_index_info(?1) ORDER BY seqno").map_err(db_err)?;
    let mut indexes = BTreeMap::new();
    for (name, unique) in list {
        let columns: Vec<String> = cols_stmt
            .query_map([&name], |r| r.get(0))
            .map_err(db_err)?
            .collect::<rusqlite::Result<_>>()
            .map_err(db_err)?;
        indexes.insert(name.clone(), Index { name, columns, unique });
    }
    Ok(indexes)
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
        // `to` is NULL when the FK implicitly targets the parent's primary key.
        fk.ref_columns.push(to.unwrap_or_default());
    }
    Ok(fks.into_iter().map(|(_, fk)| fk).collect())
}

/// SQLite keeps check constraints only in the stored `CREATE TABLE` text, so parse it. Unnamed
/// checks get `<table>_check<n>`. Expressions come back in sqlparser's canonical rendering, which
/// `_ruin_meta` maps to the source written in HCL.
fn parse_checks(table: &str, sql: &str) -> Result<BTreeMap<String, Check>> {
    let create = parse_create_table(table, sql)?;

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
    Ok(checks)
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

fn parse_create_table(table: &str, sql: &str) -> Result<sqlparser::ast::CreateTable> {
    let statements = Parser::parse_sql(&SQLiteDialect {}, sql)
        .map_err(|e| Error::Database(format!("{table}: cannot parse stored definition: {e}")))?;
    match statements.into_iter().next() {
        Some(Statement::CreateTable(create)) => Ok(create),
        _ => Err(Error::Database(format!("{table}: stored definition is not CREATE TABLE"))),
    }
}

/// Unique constraints, column- and table-level, from the stored `CREATE TABLE` text. Unnamed ones
/// get Postgres' convention, `<table>_<columns>_key`.
fn parse_uniques(table: &str, sql: &str) -> Result<BTreeMap<String, Unique>> {
    let create = parse_create_table(table, sql)?;
    let column_level = create.columns.iter().flat_map(|col| {
        col.options.iter().filter_map(move |opt| match &opt.option {
            ColumnOption::Unique(u) => Some((
                opt.name.as_ref().or(u.name.as_ref()).map(|i| i.value.clone()),
                vec![col.name.value.clone()],
            )),
            _ => None,
        })
    });
    let table_level = create.constraints.iter().filter_map(|c| match c {
        TableConstraint::Unique(u) => {
            let columns = u
                .columns
                .iter()
                .map(|ic| match &ic.column.expr {
                    sqlparser::ast::Expr::Identifier(ident) => ident.value.clone(),
                    other => other.to_string(),
                })
                .collect();
            Some((u.name.as_ref().map(|i| i.value.clone()), columns))
        }
        _ => None,
    });

    let mut uniques = BTreeMap::new();
    for (name, columns) in column_level.chain(table_level).collect::<Vec<_>>() {
        let name = name.unwrap_or_else(|| format!("{table}_{}_key", columns.join("_")));
        uniques.insert(name.clone(), Unique { name, columns });
    }
    Ok(uniques)
}
