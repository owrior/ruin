//! Reads the connection's current database from `information_schema`.
//!
//! Unique constraints and unique indexes are the same thing in MySQL; both come back as unique
//! constraints (the dialect normalises desired unique indexes the same way). Indexes MySQL
//! created implicitly for foreign keys are skipped. Generated and functional-index columns are
//! rejected rather than misread.

use std::collections::BTreeMap;

use indexmap::IndexMap;
use mysql::Conn;
use mysql::prelude::Queryable;
use ruin_core::schema::{
    Check, Column, ForeignKey, Index, PrimaryKey, ReferentialAction, Schema, SyncTrigger, Table, Unique, View,
};
use ruin_core::{Dialect, Error, Result};

use crate::database::my_err;
use crate::dialect::MysqlDialect;

const NUMERIC_TYPES: &[&str] =
    &["tinyint", "smallint", "mediumint", "int", "bigint", "decimal", "float", "double", "bit", "year"];

pub fn introspect(conn: &mut Conn, dialect: &MysqlDialect) -> Result<Schema> {
    let tables: Vec<String> = conn
        .query(
            "SELECT TABLE_NAME FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE = 'BASE TABLE' AND TABLE_NAME NOT LIKE '\\_ruin\\_%' \
             ORDER BY TABLE_NAME",
        )
        .map_err(my_err)?;

    let mut schema = Schema::default();
    for name in tables {
        let table = introspect_table(conn, dialect, &name)?;
        schema.tables.insert(name, table);
    }

    let views: Vec<(String, String)> = conn
        .query("SELECT TABLE_NAME, VIEW_DEFINITION FROM information_schema.VIEWS WHERE TABLE_SCHEMA = DATABASE() ORDER BY TABLE_NAME")
        .map_err(my_err)?;
    for (name, sql) in views {
        schema.views.insert(name.clone(), View { name, sql, depends_on: Vec::new() });
    }

    let triggers: Vec<(String, String)> = conn
        .query(
            "SELECT TRIGGER_NAME, EVENT_OBJECT_TABLE FROM information_schema.TRIGGERS \
             WHERE TRIGGER_SCHEMA = DATABASE() AND TRIGGER_NAME LIKE '\\_ruin\\_sync\\_%' ORDER BY TRIGGER_NAME",
        )
        .map_err(my_err)?;
    for (name, table) in triggers {
        // One sync trigger is two MySQL triggers (insert, update).
        let base = ["_ins", "_upd"].iter().find_map(|s| name.strip_suffix(s)).unwrap_or(&name);
        schema.syncs.insert(base.to_string(), SyncTrigger::named(base, table));
    }
    Ok(schema)
}

fn introspect_table(conn: &mut Conn, dialect: &MysqlDialect, name: &str) -> Result<Table> {
    type ColumnRow = (String, String, String, Option<String>, String, String);
    let rows: Vec<ColumnRow> = conn
        .exec(
            "SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_DEFAULT, EXTRA, DATA_TYPE \
             FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? \
             ORDER BY ORDINAL_POSITION",
            (name,),
        )
        .map_err(my_err)?;
    let mut columns = IndexMap::new();
    for (col, ty, nullable, default, extra, data_type) in rows {
        let extra_lower = extra.to_ascii_lowercase();
        if extra_lower.contains("generated") && !extra_lower.contains("default_generated") {
            return Err(Error::Database(format!(
                "{name}.{col} is a generated column, which ruin does not model yet"
            )));
        }
        // String literals are reported unquoted; expression defaults are marked DEFAULT_GENERATED.
        let default = default.map(|d| {
            if extra_lower.contains("default_generated")
                || NUMERIC_TYPES.contains(&data_type.to_ascii_lowercase().as_str())
            {
                d
            } else {
                format!("'{}'", d.replace('\'', "''"))
            }
        });
        columns.insert(
            col.clone(),
            Column {
                nullable: nullable == "YES",
                default,
                identity: extra_lower.contains("auto_increment"),
                ..Column::new(col, dialect.parse_native_type(&ty))
            },
        );
    }

    let mut foreign_keys: Vec<ForeignKey> = Vec::new();
    type FkRow = (String, String, String, String, String, String);
    let fk_rows: Vec<FkRow> = conn
        .exec(
            "SELECT k.CONSTRAINT_NAME, k.COLUMN_NAME, k.REFERENCED_TABLE_NAME, k.REFERENCED_COLUMN_NAME, \
                    r.UPDATE_RULE, r.DELETE_RULE \
             FROM information_schema.KEY_COLUMN_USAGE k \
             JOIN information_schema.REFERENTIAL_CONSTRAINTS r \
               ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME \
              AND r.TABLE_NAME = k.TABLE_NAME \
             WHERE k.TABLE_SCHEMA = DATABASE() AND k.TABLE_NAME = ? AND k.REFERENCED_TABLE_NAME IS NOT NULL \
             ORDER BY k.CONSTRAINT_NAME, k.ORDINAL_POSITION",
            (name,),
        )
        .map_err(my_err)?;
    for (constraint, col, ref_table, ref_col, on_update, on_delete) in fk_rows {
        let action = |s: &str| {
            ReferentialAction::from_sql(s)
                .ok_or_else(|| Error::Database(format!("unknown referential action {s}")))
        };
        if foreign_keys.last().is_none_or(|fk| fk.name.as_deref() != Some(constraint.as_str())) {
            foreign_keys.push(ForeignKey {
                name: Some(constraint),
                columns: Vec::new(),
                ref_table,
                ref_columns: Vec::new(),
                on_delete: action(&on_delete)?,
                on_update: action(&on_update)?,
            });
        }
        let fk = foreign_keys.last_mut().expect("pushed above");
        fk.columns.push(col);
        fk.ref_columns.push(ref_col);
    }

    let mut primary_key = None;
    let mut indexes = BTreeMap::new();
    let mut uniques = BTreeMap::new();
    let stats: Vec<(String, i64, Option<String>)> = conn
        .exec(
            "SELECT INDEX_NAME, NON_UNIQUE, COLUMN_NAME FROM information_schema.STATISTICS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? ORDER BY INDEX_NAME, SEQ_IN_INDEX",
            (name,),
        )
        .map_err(my_err)?;
    let mut grouped: IndexMap<String, (bool, Vec<String>)> = IndexMap::new();
    for (index, non_unique, col) in stats {
        let Some(col) = col else {
            return Err(Error::Database(format!(
                "{name}: index {index} is on an expression, which ruin does not model yet"
            )));
        };
        grouped.entry(index).or_insert_with(|| (non_unique == 0, Vec::new())).1.push(col);
    }
    for (index, (unique, columns)) in grouped {
        if index == "PRIMARY" {
            primary_key = Some(PrimaryKey { columns });
        } else if unique {
            uniques.insert(index.clone(), Unique { name: index, columns });
        } else if foreign_keys
            .iter()
            .any(|fk| fk.name.as_deref() == Some(index.as_str()) && fk.columns == columns)
        {
            // Created implicitly by MySQL to back a foreign key.
        } else {
            indexes.insert(index.clone(), Index { name: index, columns, unique: false });
        }
    }

    let check_rows: Vec<(String, String)> = conn
        .exec(
            "SELECT tc.CONSTRAINT_NAME, cc.CHECK_CLAUSE FROM information_schema.TABLE_CONSTRAINTS tc \
             JOIN information_schema.CHECK_CONSTRAINTS cc \
               ON cc.CONSTRAINT_SCHEMA = tc.CONSTRAINT_SCHEMA AND cc.CONSTRAINT_NAME = tc.CONSTRAINT_NAME \
             WHERE tc.TABLE_SCHEMA = DATABASE() AND tc.TABLE_NAME = ? AND tc.CONSTRAINT_TYPE = 'CHECK' \
             ORDER BY tc.CONSTRAINT_NAME",
            (name,),
        )
        .map_err(my_err)?;
    let checks = check_rows.into_iter().map(|(n, expr)| (n.clone(), Check { name: n, expr })).collect();

    Ok(Table { columns, primary_key, indexes, uniques, foreign_keys, checks, ..Table::new(name) })
}
