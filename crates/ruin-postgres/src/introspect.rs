//! Reads the connection's `current_schema()` from `pg_catalog`.
//!
//! Not modelled yet, and therefore ignored: exclusion constraints and tables in other schemas. Generated columns are rejected: their
//! expression would otherwise read as a default. Expression and partial
//! indexes are rejected rather than mis-read.

use std::collections::BTreeMap;

use indexmap::IndexMap;
use postgres::Client;
use ruin_core::schema::{
    Check, Column, Enum, ForeignKey, Index, PrimaryKey, ReferentialAction, Schema, Table, Unique, View,
};
use ruin_core::{Dialect, Error, LogicalType, Result, Version};

use crate::database::pg_err;
use crate::dialect::PostgresDialect;

const TABLES: &str = r"
SELECT c.oid, c.relname::text
FROM pg_class c
JOIN pg_namespace n ON n.oid = c.relnamespace
WHERE n.nspname = current_schema()
  AND c.relkind IN ('r', 'p')
  AND NOT c.relispartition
  AND c.relname NOT LIKE '\_ruin\_%'
ORDER BY c.relname";

/// `{generated}` is `a.attgenerated <> ''` on 12+ (where generated columns exist), else `false`.
const COLUMNS: &str = r"
SELECT a.attname::text,
       format_type(a.atttypid, a.atttypmod),
       a.attnotnull,
       pg_get_expr(d.adbin, d.adrelid),
       a.attidentity <> '',
       {generated}
FROM pg_attribute a
LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped
ORDER BY a.attnum";

const PRIMARY_KEY: &str = r"
SELECT a.attname::text
FROM pg_constraint c
CROSS JOIN LATERAL unnest(c.conkey) WITH ORDINALITY AS k(attnum, ord)
JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.attnum
WHERE c.conrelid = $1 AND c.contype = 'p'
ORDER BY k.ord";

/// Plain, valid indexes only: those backing constraints are reported through the constraint,
/// and an INVALID index (left by a failed concurrent build) is treated as absent.
const INDEXES: &str = r"
SELECT i.relname::text,
       ix.indisunique,
       array(
         SELECT a.attname::text
         FROM unnest(ix.indkey::int2[]) WITH ORDINALITY AS k(attnum, ord)
         JOIN pg_attribute a ON a.attrelid = ix.indrelid AND a.attnum = k.attnum
         ORDER BY k.ord
       ),
       ix.indexprs IS NOT NULL OR ix.indpred IS NOT NULL
FROM pg_index ix
JOIN pg_class i ON i.oid = ix.indexrelid
WHERE ix.indrelid = $1
  AND ix.indisvalid
  AND NOT ix.indisprimary
  AND NOT EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conindid = ix.indexrelid)
ORDER BY 1";

const FOREIGN_KEYS: &str = r"
SELECT c.conname::text,
       rt.relname::text,
       array(
         SELECT a.attname::text
         FROM unnest(c.conkey) WITH ORDINALITY AS k(attnum, ord)
         JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.attnum
         ORDER BY k.ord
       ),
       array(
         SELECT a.attname::text
         FROM unnest(c.confkey) WITH ORDINALITY AS k(attnum, ord)
         JOIN pg_attribute a ON a.attrelid = c.confrelid AND a.attnum = k.attnum
         ORDER BY k.ord
       ),
       c.confdeltype::text,
       c.confupdtype::text
FROM pg_constraint c
JOIN pg_class rt ON rt.oid = c.confrelid
WHERE c.conrelid = $1 AND c.contype = 'f'
ORDER BY c.conname";

const SYNC_TRIGGERS: &str = r"
SELECT t.tgname::text, c.relname::text
FROM pg_trigger t
JOIN pg_class c ON c.oid = t.tgrelid
JOIN pg_namespace n ON n.oid = c.relnamespace
WHERE NOT t.tgisinternal AND n.nspname = current_schema() AND t.tgname LIKE '\_ruin\_sync\_%'
ORDER BY 1";

const ENUMS: &str = r"
SELECT t.typname::text, array_agg(e.enumlabel::text ORDER BY e.enumsortorder)
FROM pg_type t
JOIN pg_enum e ON e.enumtypid = t.oid
JOIN pg_namespace n ON n.oid = t.typnamespace
WHERE n.nspname = current_schema()
GROUP BY t.typname
ORDER BY 1";

const VIEWS: &str = r"
SELECT c.relname::text, pg_get_viewdef(c.oid)
FROM pg_class c
JOIN pg_namespace n ON n.oid = c.relnamespace
WHERE n.nspname = current_schema() AND c.relkind = 'v'
ORDER BY c.relname";

const UNIQUES: &str = r"
SELECT c.conname::text,
       array(
         SELECT a.attname::text
         FROM unnest(c.conkey) WITH ORDINALITY AS k(attnum, ord)
         JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.attnum
         ORDER BY k.ord
       )
FROM pg_constraint c
WHERE c.conrelid = $1 AND c.contype = 'u'
ORDER BY c.conname";

const CHECKS: &str = r"
SELECT c.conname::text, pg_get_constraintdef(c.oid)
FROM pg_constraint c
WHERE c.conrelid = $1 AND c.contype = 'c'
ORDER BY c.conname";

/// `CHECK ((x > 0)) NOT VALID` → `(x > 0)`. Whether the constraint is validated is not modelled.
fn check_expr(def: &str) -> String {
    let def = def.strip_prefix("CHECK ").unwrap_or(def);
    let def = def.strip_suffix(" NOT VALID").unwrap_or(def);
    let def = def.strip_suffix(" NO INHERIT").unwrap_or(def);
    def.trim().to_string()
}

fn generated_column_error(table: &str, column: &str) -> Error {
    Error::Database(format!("{table}.{column} is a generated column, which ruin does not model yet"))
}

pub fn introspect(client: &mut Client, dialect: &PostgresDialect) -> Result<Schema> {
    let tables: Vec<(u32, String)> =
        client.query(TABLES, &[]).map_err(pg_err)?.iter().map(|r| (r.get(0), r.get(1))).collect();

    let mut schema = Schema::default();
    for (oid, name) in tables {
        let table = introspect_table(client, dialect, oid, &name)?;
        schema.tables.insert(name, table);
    }
    for row in client.query(ENUMS, &[]).map_err(pg_err)? {
        let name: String = row.get(0);
        schema.enums.insert(name.clone(), Enum { name, values: row.get(1) });
    }
    // format_type reports enum columns by type name, which the alias table does not know.
    for col in schema.tables.values_mut().flat_map(|t| t.columns.values_mut()) {
        if let LogicalType::Native(name) = &col.ty {
            let bare = name.trim_matches('"');
            if schema.enums.contains_key(bare) {
                col.ty = LogicalType::Enum { name: bare.to_string() };
            }
        }
    }
    for row in client.query(SYNC_TRIGGERS, &[]).map_err(pg_err)? {
        let name: String = row.get(0);
        schema.syncs.insert(name.clone(), ruin_core::SyncTrigger::named(name, row.get::<_, String>(1)));
    }
    for row in client.query(VIEWS, &[]).map_err(pg_err)? {
        let name: String = row.get(0);
        let sql: String = row.get(1);
        schema.views.insert(name.clone(), View { name, sql, depends_on: Vec::new() });
    }
    Ok(schema)
}

fn introspect_table(client: &mut Client, dialect: &PostgresDialect, oid: u32, name: &str) -> Result<Table> {
    let generated =
        if dialect.version() >= Version::new(12, 0, 0) { "a.attgenerated <> ''" } else { "false" };
    let mut columns = IndexMap::new();
    for row in client.query(&COLUMNS.replace("{generated}", generated), &[&oid]).map_err(pg_err)? {
        let col: String = row.get(0);
        if row.get::<_, bool>(5) {
            return Err(generated_column_error(name, &col));
        }
        let ty: String = row.get(1);
        let not_null: bool = row.get(2);
        columns.insert(
            col.clone(),
            Column {
                nullable: !not_null,
                default: row.get(3),
                identity: row.get(4),
                ..Column::new(col, dialect.parse_native_type(&ty))
            },
        );
    }

    let pk_columns: Vec<String> =
        client.query(PRIMARY_KEY, &[&oid]).map_err(pg_err)?.iter().map(|r| r.get(0)).collect();
    let primary_key = (!pk_columns.is_empty()).then_some(PrimaryKey { columns: pk_columns });

    let mut indexes = BTreeMap::new();
    for row in client.query(INDEXES, &[&oid]).map_err(pg_err)? {
        let index_name: String = row.get(0);
        if row.get::<_, bool>(3) {
            return Err(Error::Database(format!(
                "{name}: index {index_name} uses expressions or a WHERE clause, which ruin does not model yet"
            )));
        }
        indexes
            .insert(index_name.clone(), Index { name: index_name, unique: row.get(1), columns: row.get(2) });
    }

    let mut foreign_keys = Vec::new();
    for row in client.query(FOREIGN_KEYS, &[&oid]).map_err(pg_err)? {
        let action = |code: String| match code.as_str() {
            "a" => Ok(ReferentialAction::NoAction),
            "r" => Ok(ReferentialAction::Restrict),
            "c" => Ok(ReferentialAction::Cascade),
            "n" => Ok(ReferentialAction::SetNull),
            "d" => Ok(ReferentialAction::SetDefault),
            other => Err(Error::Database(format!("unknown referential action code `{other}`"))),
        };
        foreign_keys.push(ForeignKey {
            name: Some(row.get(0)),
            ref_table: row.get(1),
            columns: row.get(2),
            ref_columns: row.get(3),
            on_delete: action(row.get(4))?,
            on_update: action(row.get(5))?,
        });
    }

    let mut checks = BTreeMap::new();
    for row in client.query(CHECKS, &[&oid]).map_err(pg_err)? {
        let check_name: String = row.get(0);
        let def: String = row.get(1);
        checks.insert(check_name.clone(), Check { name: check_name, expr: check_expr(&def) });
    }

    let mut uniques = BTreeMap::new();
    for row in client.query(UNIQUES, &[&oid]).map_err(pg_err)? {
        let unique_name: String = row.get(0);
        uniques.insert(unique_name.clone(), Unique { name: unique_name, columns: row.get(1) });
    }

    Ok(Table { columns, primary_key, indexes, foreign_keys, checks, uniques, ..Table::new(name) })
}
