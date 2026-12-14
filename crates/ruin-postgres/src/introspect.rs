//! Reads the connection's `current_schema()` from `pg_catalog`.
//!
//! What ruin does not model is recorded in [`Schema::unmanaged`], naming the object and the
//! property, rather than silently dropped or misread: domain-typed columns,
//! partitioned, inherited and unlogged tables, indexes using an access method from an extension
//! (`bloom`, `rum`, ...), unique constraints with `INCLUDE` or `NULLS NOT DISTINCT` (unique
//! indexes can have both), deferrable constraints, `MATCH FULL` foreign keys, foreign keys to
//! other schemas, exclusion constraints and materialized views. Planning refuses them unless an
//! `ignore` rule covers them.
//!
//! Extensions are not modelled: `CREATE EXTENSION` is the database's setup, not the schema's.
//! The objects an extension creates in the schema (PostGIS's `spatial_ref_sys`, a view of
//! `pg_stat_statements`) belong to it, so they are skipped rather than read as tables or views
//! the files would have to declare or ruin would drop. Types an extension provides (`citext`,
//! `vector`) appear on columns as `native(...)`.
//!
//! Column types that the neutral types can't hold exactly (arrays, `timestamp(3)`, `time with
//! time zone`, ...) are kept verbatim as `native(...)`.
//!
//! A `serial` column (a `nextval()` default on a sequence owned by the column) reads as
//! `identity = true`, so it plans clean and recreates on a fresh database. `GENERATED ALWAYS AS
//! IDENTITY` also reads as `identity = true`; ruin creates identity columns `BY DEFAULT`, so a
//! recreated column accepts explicit values the original would have refused.

use std::collections::BTreeMap;

use indexmap::IndexMap;
use postgres::Client;
use ruin_core::schema::{
    Check, Column, Enum, ForeignKey, Generated, Index, IndexKey, IndexMethod, NullsOrder, PrimaryKey,
    ReferentialAction, Schema, Table, Unique, View,
};
use ruin_core::sql::strip_wrapping_parens;
use ruin_core::{Dialect, Error, LogicalType, ObjectKind, Result, Unmanaged, Version};

use crate::catalog::qualify;
use crate::database::pg_err;
use crate::dialect::PostgresDialect;

const TABLES: &str = r"
SELECT c.oid,
       c.relname::text,
       c.relkind = 'p',
       c.relpersistence = 'u',
       (SELECT string_agg(p.relname, ', ' ORDER BY p.relname)
          FROM pg_inherits i JOIN pg_class p ON p.oid = i.inhparent WHERE i.inhrelid = c.oid),
       (SELECT string_agg(ch.relname, ', ' ORDER BY ch.relname)
          FROM pg_inherits i JOIN pg_class ch ON ch.oid = i.inhrelid WHERE i.inhparent = c.oid)
FROM pg_class c
JOIN pg_namespace n ON n.oid = c.relnamespace
WHERE n.nspname = current_schema()
  AND c.relkind IN ('r', 'p')
  AND NOT c.relispartition
  AND (c.relname::text NOT LIKE '\_ruin\_%' OR c.relname::text LIKE '\_ruin\_copy\_%' OR c.relname::text LIKE '\_ruin\_old\_%')
  AND NOT EXISTS (SELECT 1 FROM pg_depend d
                  WHERE d.classid = 'pg_class'::regclass::oid AND d.objid = c.oid AND d.deptype = 'e')
ORDER BY c.relname";

/// `{generated}` is `a.attgenerated` on 12+ (where generated columns exist: `s` stored, `v`
/// virtual on 18+), else `''`. A generated column's expression is in `pg_attrdef`, like a default.
/// `serial` is true for a `nextval()` default on the sequence the column owns.
const COLUMNS: &str = r"
SELECT a.attname::text,
       format_type(a.atttypid, a.atttypmod),
       a.attnotnull,
       pg_get_expr(d.adbin, d.adrelid),
       a.attidentity <> '',
       {generated},
       CASE WHEN t.typtype = 'd' THEN format_type(a.atttypid, NULL) END,
       a.attidentity = '' AND s.seq IS NOT NULL
         AND pg_get_expr(d.adbin, d.adrelid) = format('nextval(%L::regclass)', s.seq::text),
       CASE WHEN a.attcollation <> t.typcollation
         THEN (SELECT co.collname::text FROM pg_collation co WHERE co.oid = a.attcollation) END
FROM pg_attribute a
JOIN pg_type t ON t.oid = a.atttypid
LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
LEFT JOIN LATERAL (
  SELECT pg_get_serial_sequence(a.attrelid::regclass::text, a.attname)::regclass AS seq
) s ON true
WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped
ORDER BY a.attnum";

const PRIMARY_KEY: &str = r"
SELECT a.attname::text, c.conname::text
FROM pg_constraint c
CROSS JOIN LATERAL unnest(c.conkey) WITH ORDINALITY AS k(attnum, ord)
JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.attnum
WHERE c.conrelid = $1 AND c.contype = 'p'
ORDER BY k.ord";

/// Valid indexes not backing a constraint (those are reported through the constraint; an
/// INVALID index, left by a failed concurrent build, is treated as absent). Per key, in order:
/// the column (NULL for an expression), its definition text, `indoption` (1 = DESC,
/// 2 = NULLS FIRST), the operator class when not the type's default, and the collation when not
/// the column's (for an expression, not the database default). `{key_atts}` is
/// `ix.indnkeyatts` on 11+ (where `INCLUDE` exists).
const INDEXES: &str = r"
SELECT i.relname::text,
       ix.indisunique,
       am.amname::text,
       pg_get_expr(ix.indpred, ix.indrelid, true),
       {nulls_not_distinct},
       array(
         SELECT a.attname::text
         FROM unnest(ix.indkey::int2[]) WITH ORDINALITY AS k(attnum, ord)
         LEFT JOIN pg_attribute a ON a.attrelid = ix.indrelid AND a.attnum = k.attnum AND k.attnum <> 0
         WHERE k.ord <= {key_atts}
         ORDER BY k.ord
       ),
       array(
         SELECT pg_get_indexdef(ix.indexrelid, g::int, true)
         FROM generate_series(1, {key_atts}) AS g
         ORDER BY g
       ),
       array(
         SELECT coalesce(k.opt, 0)::int2
         FROM ROWS FROM (unnest(ix.indkey::int2[]), unnest(ix.indoption::int2[])) WITH ORDINALITY AS k(attnum, opt, ord)
         WHERE k.ord <= {key_atts}
         ORDER BY k.ord
       ),
       array(
         SELECT CASE WHEN o.opcdefault THEN NULL ELSE o.opcname::text END
         FROM ROWS FROM (unnest(ix.indkey::int2[]), unnest(ix.indclass::oid[])) WITH ORDINALITY AS k(attnum, opc, ord)
         LEFT JOIN pg_opclass o ON o.oid = k.opc
         WHERE k.ord <= {key_atts}
         ORDER BY k.ord
       ),
       array(
         SELECT CASE
                  WHEN coalesce(k.coll, 0::oid) = 0::oid THEN NULL
                  WHEN k.attnum <> 0 AND k.coll = a.attcollation THEN NULL
                  WHEN k.attnum = 0 AND c.collname = 'default' THEN NULL
                  ELSE c.collname::text
                END
         FROM ROWS FROM (unnest(ix.indkey::int2[]), unnest(ix.indcollation::oid[])) WITH ORDINALITY AS k(attnum, coll, ord)
         LEFT JOIN pg_attribute a ON a.attrelid = ix.indrelid AND a.attnum = k.attnum
         LEFT JOIN pg_collation c ON c.oid = k.coll
         WHERE k.ord <= {key_atts}
         ORDER BY k.ord
       ),
       array(
         SELECT a.attname::text
         FROM unnest(ix.indkey::int2[]) WITH ORDINALITY AS k(attnum, ord)
         JOIN pg_attribute a ON a.attrelid = ix.indrelid AND a.attnum = k.attnum
         WHERE k.ord > {key_atts}
         ORDER BY k.ord
       )
FROM pg_index ix
JOIN pg_class i ON i.oid = ix.indexrelid
JOIN pg_am am ON am.oid = i.relam
WHERE ix.indrelid = $1
  AND ix.indisvalid
  AND NOT ix.indisprimary
  AND NOT EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conindid = ix.indexrelid)
ORDER BY 1";

/// `rt_other_schema` names the referenced table's schema when it isn't the referencing one's.
/// `{set_cols}` is whether `ON DELETE SET NULL (cols)` lists columns (15+), else `false`.
/// A `NOT VALID` key (left by a failed validation, see the dialect's `add_validated_separately`)
/// is treated as absent, like an INVALID index: the next plan drops and adds it again.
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
       c.confupdtype::text,
       CASE WHEN rt.relnamespace <> t.relnamespace THEN rn.nspname::text END,
       c.confmatchtype::text,
       c.condeferrable,
       {set_cols}
FROM pg_constraint c
JOIN pg_class t ON t.oid = c.conrelid
JOIN pg_class rt ON rt.oid = c.confrelid
JOIN pg_namespace rn ON rn.oid = rt.relnamespace
WHERE c.conrelid = $1 AND c.contype = 'f' AND c.convalidated
ORDER BY c.conname";

/// Primary key, unique and exclusion constraints with a property ruin can't represent: what it
/// is, and the constraint's name.
const CONSTRAINT_QUIRKS: &str = r"
SELECT c.conname::text,
       CASE
         WHEN c.contype = 'x' THEN 'is an exclusion constraint'
         WHEN c.condeferrable THEN 'is DEFERRABLE'
         WHEN {key_atts} < ix.indnatts THEN 'has INCLUDE columns'
         WHEN {nulls_not_distinct} THEN 'is NULLS NOT DISTINCT'
       END,
       array(
         SELECT a.attname::text
         FROM unnest(c.conkey) WITH ORDINALITY AS k(attnum, ord)
         JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.attnum
         ORDER BY k.ord
       )
FROM pg_constraint c
LEFT JOIN pg_index ix ON ix.indexrelid = c.conindid
WHERE c.conrelid = $1 AND c.contype IN ('p', 'u', 'x')
ORDER BY c.conname";

const SYNC_TRIGGERS: &str = r"
SELECT t.tgname::text, c.relname::text
FROM pg_trigger t
JOIN pg_class c ON c.oid = t.tgrelid
JOIN pg_namespace n ON n.oid = c.relnamespace
WHERE NOT t.tgisinternal AND n.nspname = current_schema() AND t.tgname::text LIKE '\_ruin\_sync\_%'
ORDER BY 1";

const ENUMS: &str = r"
SELECT t.typname::text, array_agg(e.enumlabel::text ORDER BY e.enumsortorder)
FROM pg_type t
JOIN pg_enum e ON e.enumtypid = t.oid
JOIN pg_namespace n ON n.oid = t.typnamespace
WHERE n.nspname = current_schema()
  AND NOT EXISTS (SELECT 1 FROM pg_depend d
                  WHERE d.classid = 'pg_type'::regclass::oid AND d.objid = t.oid AND d.deptype = 'e')
GROUP BY t.typname
ORDER BY 1";

/// Tables, views and enum types in the schema that an extension owns: skipped by the queries
/// above and below, and listed so schema files declaring one are refused.
const EXTENSION_OBJECTS: &str = r"
SELECT CASE WHEN c.oid IS NULL THEN 'type'
            WHEN c.relkind = 'v' THEN 'view'
            WHEN c.relkind = 'm' THEN 'materialized view'
            ELSE 'table' END,
       coalesce(c.relname, t.typname)::text,
       e.extname::text
FROM pg_depend d
JOIN pg_extension e ON e.oid = d.refobjid
LEFT JOIN pg_class c ON d.classid = 'pg_class'::regclass::oid AND c.oid = d.objid
     AND c.relnamespace = current_schema()::regnamespace::oid AND c.relkind IN ('r', 'p', 'v', 'm')
LEFT JOIN pg_type t ON d.classid = 'pg_type'::regclass::oid AND t.oid = d.objid
     AND t.typnamespace = current_schema()::regnamespace::oid AND t.typtype = 'e'
WHERE d.deptype = 'e' AND d.refclassid = 'pg_extension'::regclass::oid
  AND (c.oid IS NOT NULL OR t.oid IS NOT NULL)
ORDER BY 1, 2";

/// Views (`v`) and materialized views (`m`, refused: ruin does not model them), not an
/// extension's.
const VIEWS: &str = r"
SELECT c.relname::text, pg_get_viewdef(c.oid), c.relkind = 'm'
FROM pg_class c
JOIN pg_namespace n ON n.oid = c.relnamespace
WHERE n.nspname = current_schema() AND c.relkind IN ('v', 'm')
  AND NOT EXISTS (SELECT 1 FROM pg_depend d
                  WHERE d.classid = 'pg_class'::regclass::oid AND d.objid = c.oid AND d.deptype = 'e')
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

/// A `NOT VALID` check reads with [`ruin_core::checks::NOT_VALID`] after its expression, so it
/// differs from any check the schema files declare (#89): one they don't declare is dropped, one
/// they do is added again, and validated (ruin leaves none behind: a failed validation drops it).
/// Before, ruin treated them as absent, as it does `NOT VALID` foreign keys, so one another role
/// added went unseen, and ran as ruin's role on every row ruin wrote.
const CHECKS: &str = r"
SELECT c.conname::text, pg_get_constraintdef(c.oid), c.convalidated
FROM pg_constraint c
WHERE c.conrelid = $1 AND c.contype = 'c'
ORDER BY c.conname";

/// `CHECK ((x > 0)) NO INHERIT` → `(x > 0)`.
fn check_expr(def: &str) -> String {
    let def = def.strip_prefix("CHECK ").unwrap_or(def);
    let def = def.strip_suffix(" NOT VALID").unwrap_or(def);
    let def = def.strip_suffix(" NO INHERIT").unwrap_or(def);
    def.trim().to_string()
}

/// `"<object> <what>, which ruin does not model yet"`: the shared shape of refusals.
fn unmodelled(kind: ObjectKind, table: Option<&str>, name: &str, what: impl std::fmt::Display) -> Unmanaged {
    Unmanaged::refused(kind, table, name, format!("{what}, which ruin does not model yet"))
}

/// Version-dependent catalog expressions substituted into the queries above.
fn catalog_sql(sql: &str, version: Version) -> String {
    let since = |major, new: &'static str, old: &'static str| {
        if version >= Version::new(major, 0, 0) { new } else { old }
    };
    let sql = sql
        .replace("{generated}", since(12, "a.attgenerated::text", "''::text"))
        .replace("{key_atts}", since(11, "ix.indnkeyatts", "ix.indnatts"))
        .replace("{nulls_not_distinct}", since(15, "coalesce(ix.indnullsnotdistinct, false)", "false"))
        .replace("{set_cols}", since(15, "c.confdelsetcols IS NOT NULL", "false"));
    qualify(&sql)
}

pub fn introspect(client: &mut Client, dialect: &PostgresDialect) -> Result<Schema> {
    let mut schema = Schema::default();
    let mut refused = Vec::new();
    for row in client.query(&qualify(TABLES), &[]).map_err(pg_err)? {
        let (oid, name): (u32, String) = (row.get(0), row.get(1));
        let refusal = if row.get::<_, bool>(2) {
            Some("is partitioned (PARTITION BY)".to_string())
        } else if row.get::<_, bool>(3) {
            Some("is UNLOGGED".to_string())
        } else if let Some(parents) = row.get::<_, Option<String>>(4) {
            Some(format!("inherits from {parents} (INHERITS)"))
        } else {
            row.get::<_, Option<String>>(5).map(|children| format!("is inherited by {children} (INHERITS)"))
        };
        if let Some(what) = refusal {
            refused.push(unmodelled(ObjectKind::Table, None, &name, what));
            continue;
        }
        let mut collations = BTreeMap::new();
        let table = introspect_table(client, dialect, oid, &name, &mut refused, &mut collations)?;
        if !collations.is_empty() {
            schema.collations.insert(name.clone(), collations);
        }
        schema.tables.insert(name, table);
    }
    for row in client.query(&qualify(ENUMS), &[]).map_err(pg_err)? {
        let name: String = row.get(0);
        schema.enums.insert(name.clone(), Enum::new(name, row.get(1)));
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
    for row in client.query(&qualify(SYNC_TRIGGERS), &[]).map_err(pg_err)? {
        let name: String = row.get(0);
        schema.syncs.insert(name.clone(), ruin_core::SyncTrigger::named(name, row.get::<_, String>(1)));
    }
    let mut materialized = Vec::new();
    for row in client.query(&qualify(VIEWS), &[]).map_err(pg_err)? {
        let name: String = row.get(0);
        let sql: String = row.get(1);
        if row.get::<_, bool>(2) {
            materialized.push((name, sql));
        } else {
            schema.views.insert(name.clone(), View::new(name, sql, Vec::new()));
        }
    }
    // Once every relation is read, so the tables and views each reads are known: an ignored
    // materialized view keeps plans from dropping what it reads.
    for (name, sql) in materialized {
        let read = ruin_core::views::referenced_relations(&sql);
        let reads = schema
            .tables
            .keys()
            .chain(schema.views.keys())
            .filter(|r| read.iter().any(|x| x.eq_ignore_ascii_case(r)))
            .cloned()
            .collect();
        refused
            .push(unmodelled(ObjectKind::View, None, &name, "is a materialized view").with_depends_on(reads));
    }
    schema.unmanaged = refused;
    for row in client.query(&qualify(EXTENSION_OBJECTS), &[]).map_err(pg_err)? {
        schema.extension_objects.push(ruin_core::schema::ExtensionObject {
            kind: row.get(0),
            name: row.get(1),
            extension: row.get(2),
        });
    }
    schema.namespace = client.query_one("SELECT pg_catalog.current_schema()", &[]).map_err(pg_err)?.get(0);
    Ok(schema)
}

fn introspect_table(
    client: &mut Client,
    dialect: &PostgresDialect,
    oid: u32,
    name: &str,
    refused: &mut Vec<Unmanaged>,
    collations: &mut BTreeMap<String, String>,
) -> Result<Table> {
    let sql = |q: &str| catalog_sql(q, dialect.version());
    let mut columns = IndexMap::new();
    for row in client.query(&sql(COLUMNS), &[&oid]).map_err(pg_err)? {
        let col: String = row.get(0);
        let column = |what: String| {
            unmodelled(ObjectKind::Column, Some(name), &col, what).with_columns(vec![col.clone()])
        };
        let generated: String = row.get(5);
        if let Some(domain) = row.get::<_, Option<String>>(6) {
            refused.push(column(format!("has the domain type {domain}")));
            continue;
        }
        let ty: String = row.get(1);
        if let Some(collation) = row.get::<_, Option<String>>(8) {
            collations.insert(col.clone(), collation);
        }
        let not_null: bool = row.get(2);
        let serial: bool = row.get(7);
        let expr: Option<String> = row.get(3);
        let generated = match (generated.as_str(), expr.as_deref()) {
            ("", _) => None,
            (kind, Some(expr)) => {
                Some(Generated { expr: strip_wrapping_parens(expr).to_string(), stored: kind == "s" })
            }
            (_, None) => {
                refused.push(column("is a generated column whose expression ruin could not read".into()));
                continue;
            }
        };
        columns.insert(
            col.clone(),
            Column {
                nullable: !not_null,
                default: if serial || generated.is_some() { None } else { expr },
                identity: row.get::<_, bool>(4) || serial,
                generated,
                ..Column::new(col, dialect.parse_native_type(&ty))
            },
        );
    }

    // Constraints with a property ruin can't represent are left out below, by name.
    let mut quirky = std::collections::BTreeSet::new();
    for row in client.query(&sql(CONSTRAINT_QUIRKS), &[&oid]).map_err(pg_err)? {
        if let Some(quirk) = row.get::<_, Option<String>>(1) {
            let constraint: String = row.get(0);
            refused.push(
                unmodelled(ObjectKind::Constraint, Some(name), &constraint, quirk).with_columns(row.get(2)),
            );
            quirky.insert(constraint);
        }
    }

    let pk: Vec<(String, String)> = client
        .query(&qualify(PRIMARY_KEY), &[&oid])
        .map_err(pg_err)?
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    let primary_key = (!pk.is_empty() && !pk.iter().any(|(_, c)| quirky.contains(c)))
        .then(|| PrimaryKey { columns: pk.into_iter().map(|(col, _)| col).collect() });

    let mut indexes = BTreeMap::new();
    for row in client.query(&sql(INDEXES), &[&oid]).map_err(pg_err)? {
        let index_name: String = row.get(0);
        let method: String = row.get(2);
        let Some(using) =
            IndexMethod::from_keyword(&method).filter(|m| dialect.index_support().methods.contains(m))
        else {
            let cols: Vec<Option<String>> = row.get(5);
            refused.push(
                unmodelled(
                    ObjectKind::Index,
                    Some(name),
                    &index_name,
                    format!("uses the {method} access method"),
                )
                .with_columns(cols.into_iter().flatten().collect()),
            );
            continue;
        };
        let columns: Vec<Option<String>> = row.get(5);
        let defs: Vec<String> = row.get(6);
        let options: Vec<i16> = row.get(7);
        let opclasses: Vec<Option<String>> = row.get(8);
        let collations: Vec<Option<String>> = row.get(9);
        let keys = columns
            .into_iter()
            .enumerate()
            .map(|(n, column)| {
                let mut key = match column {
                    Some(c) => IndexKey::on_column(c),
                    None => IndexKey::on_expr(
                        strip_wrapping_parens(defs.get(n).map(String::as_str).unwrap_or_default())
                            .to_string(),
                    ),
                };
                let opt = options.get(n).copied().unwrap_or(0);
                key.desc = opt & 1 != 0;
                let nulls_first = opt & 2 != 0;
                key.nulls = Some(if nulls_first { NullsOrder::First } else { NullsOrder::Last });
                key.normalize_nulls();
                key.opclass = opclasses.get(n).cloned().flatten();
                key.collation = collations.get(n).cloned().flatten();
                key
            })
            .collect();
        let mut index = Index::on_columns(index_name.clone(), Vec::new(), row.get(1));
        index.keys = keys;
        index.using = using;
        index.predicate = row.get(3);
        index.nulls_distinct = !row.get::<_, bool>(4);
        index.include = row.get(10);
        indexes.insert(index_name, index);
    }

    let mut foreign_keys = Vec::new();
    for row in client.query(&sql(FOREIGN_KEYS), &[&oid]).map_err(pg_err)? {
        let fk_name: String = row.get(0);
        let ref_table: String = row.get(1);
        let quirk = if let Some(schema) = row.get::<_, Option<String>>(6) {
            Some(format!("references {schema}.{ref_table}, a table in another schema"))
        } else if row.get::<_, String>(7) == "f" {
            Some("is MATCH FULL".to_string())
        } else if row.get::<_, String>(7) != "s" {
            Some("is MATCH PARTIAL".to_string())
        } else if row.get::<_, bool>(8) {
            Some("is DEFERRABLE".to_string())
        } else if row.get::<_, bool>(9) {
            Some("sets only some columns ON DELETE SET NULL/DEFAULT (...)".to_string())
        } else {
            None
        };
        if let Some(what) = quirk {
            let local_target = row.get::<_, Option<String>>(6).is_none();
            refused.push(
                unmodelled(ObjectKind::Constraint, Some(name), &fk_name, format!("(a foreign key) {what}"))
                    .with_columns(row.get(2))
                    .with_depends_on(if local_target { vec![ref_table] } else { Vec::new() }),
            );
            continue;
        }
        let action = |code: String| match code.as_str() {
            "a" => Ok(ReferentialAction::NoAction),
            "r" => Ok(ReferentialAction::Restrict),
            "c" => Ok(ReferentialAction::Cascade),
            "n" => Ok(ReferentialAction::SetNull),
            "d" => Ok(ReferentialAction::SetDefault),
            other => Err(Error::Database(format!("unknown referential action code `{other}`"))),
        };
        foreign_keys.push(ForeignKey {
            name: Some(fk_name.clone()),
            ref_table,
            columns: row.get(2),
            ref_columns: row.get(3),
            on_delete: action(row.get(4))?,
            on_update: action(row.get(5))?,
        });
    }

    let mut checks = BTreeMap::new();
    for row in client.query(&qualify(CHECKS), &[&oid]).map_err(pg_err)? {
        let check_name: String = row.get(0);
        let def: String = row.get(1);
        let mut expr = check_expr(&def);
        if !row.get::<_, bool>(2) {
            expr.push_str(ruin_core::checks::NOT_VALID);
        }
        checks.insert(check_name.clone(), Check { name: check_name, expr });
    }

    let mut uniques = BTreeMap::new();
    for row in client.query(&qualify(UNIQUES), &[&oid]).map_err(pg_err)? {
        let unique_name: String = row.get(0);
        if quirky.contains(&unique_name) {
            continue;
        }
        uniques.insert(unique_name.clone(), Unique { name: unique_name, columns: row.get(1) });
    }

    Ok(Table { columns, primary_key, indexes, foreign_keys, checks, uniques, ..Table::new(name) })
}

/// Every role but the built-in `pg_*` ones: login, and why ruin must never alter or drop it.
const ROLES: &str = "SELECT rolname, rolcanlogin, rolsuper, rolname = current_user FROM pg_roles \
     WHERE rolname::text !~ '^pg_' ORDER BY rolname";

/// Privileges on the current schema's tables and views, of every role but the owner (`PUBLIC`,
/// grantee 0, has no role row).
const GRANTS: &str = "SELECT r.rolname, c.relname, lower(a.privilege_type) \
     FROM pg_class c CROSS JOIN LATERAL aclexplode(c.relacl) a JOIN pg_roles r ON r.oid = a.grantee \
     WHERE c.relnamespace = current_schema()::regnamespace::oid AND c.relkind IN ('r', 'v', 'p', 'm') \
       AND a.grantee <> c.relowner \
     ORDER BY 1, 2, 3";

/// What depends on each role in `$1` beyond its privileges on the current schema's tables and
/// views: what it owns anywhere, and its privileges elsewhere (other databases, this database's
/// schemas and sequences, the database itself), one line per kind of object and database.
const ROLE_DEPENDENCIES: &str = "WITH here AS (SELECT oid FROM pg_database WHERE datname = current_database()) \
     SELECT DISTINCT r.rolname, \
       CASE s.deptype WHEN 'o' THEN 'owns' WHEN 'a' THEN 'has privileges on' ELSE 'is used by' END || ' ' || \
       CASE \
         WHEN s.classid = 'pg_database'::regclass::oid \
           THEN 'database ' || coalesce((SELECT datname::text FROM pg_database WHERE oid = s.objid), '?') \
         WHEN s.classid = 'pg_tablespace'::regclass::oid THEN 'a tablespace' \
         WHEN s.dbid = (SELECT oid FROM here) THEN \
           CASE \
             WHEN s.classid = 'pg_namespace'::regclass::oid \
               THEN 'schema ' || coalesce((SELECT nspname::text FROM pg_namespace WHERE oid = s.objid), '?') \
             WHEN s.classid = 'pg_class'::regclass::oid \
               THEN coalesce((SELECT relname::text FROM pg_class WHERE oid = s.objid), '?') \
             ELSE 'other objects' \
           END || ' in this database' \
         ELSE 'objects in database ' || coalesce(d.datname::text, '?') \
       END \
     FROM pg_shdepend s \
     JOIN pg_roles r ON r.oid = s.refobjid \
     LEFT JOIN pg_database d ON d.oid = s.dbid \
     WHERE s.refclassid = 'pg_authid'::regclass::oid AND r.rolname = ANY($1) \
       AND NOT (s.deptype = 'a' AND s.dbid = (SELECT oid FROM here) AND s.classid = 'pg_class'::regclass::oid \
         AND EXISTS (SELECT 1 FROM pg_class c WHERE c.oid = s.objid \
           AND c.relnamespace = current_schema()::regnamespace::oid AND c.relkind IN ('r', 'v', 'p', 'm'))) \
     ORDER BY 1, 2";

/// The server's roles and the privileges on this schema's tables and views (see
/// `ruin_core::roles`).
pub fn read_roles(client: &mut Client, managed: &[String]) -> Result<ruin_core::roles::RoleState> {
    let mut state = ruin_core::roles::RoleState::default();
    let mut held: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    if !managed.is_empty() {
        for row in client.query(&qualify(ROLE_DEPENDENCIES), &[&managed]).map_err(pg_err)? {
            held.entry(row.get(0)).or_default().push(row.get(1));
        }
    }
    for row in client.query(&qualify(ROLES), &[]).map_err(pg_err)? {
        let name: String = row.get(0);
        let mut role = ruin_core::Role::new(name.clone(), row.get(1));
        role.protected = if row.get::<_, bool>(2) {
            Some("is a superuser".into())
        } else if row.get::<_, bool>(3) {
            Some("is the user ruin connects as".into())
        } else {
            None
        };
        role.held_by = held.remove(&name).unwrap_or_default();
        state.roles.push(role);
    }
    for row in client.query(&qualify(GRANTS), &[]).map_err(pg_err)? {
        state.grants.push(ruin_core::Grant { role: row.get(0), object: row.get(1), privilege: row.get(2) });
    }
    Ok(state)
}
