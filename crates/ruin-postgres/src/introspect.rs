//! Reads the connection's `current_schema()` from `pg_catalog`.
//!
//! What ruin does not model is recorded in [`Schema::unmanaged`], naming the object and the
//! property, rather than silently dropped or misread: generated columns, domain-typed columns,
//! partitioned, inherited and unlogged tables, indexes other than plain ascending b-trees on
//! columns (expressions, `WHERE`, `INCLUDE`, `DESC`/`NULLS`, operator classes, collations, other
//! access methods), `NULLS NOT DISTINCT`, deferrable constraints, `MATCH FULL` foreign keys,
//! foreign keys to other schemas, and exclusion constraints. Planning refuses them unless an
//! `ignore` rule covers them.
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
    Check, Column, Enum, ForeignKey, Index, PrimaryKey, ReferentialAction, Schema, Table, Unique, View,
};
use ruin_core::{Dialect, Error, LogicalType, ObjectKind, Result, Unmanaged, Version};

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
  AND c.relname NOT LIKE '\_ruin\_%'
ORDER BY c.relname";

/// `{generated}` is `a.attgenerated <> ''` on 12+ (where generated columns exist), else `false`.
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
         AND pg_get_expr(d.adbin, d.adrelid) = format('nextval(%L::regclass)', s.seq::text)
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

/// Plain, valid indexes only: those backing constraints are reported through the constraint,
/// and an INVALID index (left by a failed concurrent build) is treated as absent. Only key
/// columns are listed; `{key_atts}` is `ix.indnkeyatts` on 11+ (where `INCLUDE` exists).
const INDEXES: &str = r"
SELECT i.relname::text,
       ix.indisunique,
       array(
         SELECT a.attname::text
         FROM unnest(ix.indkey::int2[]) WITH ORDINALITY AS k(attnum, ord)
         JOIN pg_attribute a ON a.attrelid = ix.indrelid AND a.attnum = k.attnum
         WHERE k.ord <= {key_atts}
         ORDER BY k.ord
       ),
       ix.indexprs IS NOT NULL OR ix.indpred IS NOT NULL,
       am.amname::text,
       {key_atts} < ix.indnatts,
       EXISTS (SELECT 1 FROM unnest(ix.indoption::int2[]) o WHERE o <> 0),
       {index_quirks}
FROM pg_index ix
JOIN pg_class i ON i.oid = ix.indexrelid
JOIN pg_am am ON am.oid = i.relam
WHERE ix.indrelid = $1
  AND ix.indisvalid
  AND NOT ix.indisprimary
  AND NOT EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conindid = ix.indexrelid)
ORDER BY 1";

/// Index properties ruin can't represent beyond those `INDEXES` reports by name: a non-default
/// operator class or collation, or (15+) `NULLS NOT DISTINCT`. Text describing the first found.
const INDEX_QUIRKS: &str = r"
CASE
  WHEN EXISTS (
    SELECT 1 FROM unnest(ix.indclass::oid[]) WITH ORDINALITY AS k(opc, ord)
    JOIN pg_opclass o ON o.oid = k.opc
    WHERE k.ord <= {key_atts} AND NOT o.opcdefault
  ) THEN 'a non-default operator class'
  WHEN EXISTS (
    SELECT 1 FROM unnest(ix.indcollation::oid[], ix.indkey::int2[]) AS k(coll, attnum)
    JOIN pg_attribute a ON a.attrelid = ix.indrelid AND a.attnum = k.attnum
    WHERE k.coll <> 0 AND k.coll <> a.attcollation
  ) THEN 'a non-default collation'
  WHEN {nulls_not_distinct} THEN 'NULLS NOT DISTINCT'
END";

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

/// `NOT VALID` checks are treated as absent, as `NOT VALID` foreign keys are.
const CHECKS: &str = r"
SELECT c.conname::text, pg_get_constraintdef(c.oid)
FROM pg_constraint c
WHERE c.conrelid = $1 AND c.contype = 'c' AND c.convalidated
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
    sql.replace("{index_quirks}", INDEX_QUIRKS)
        .replace("{generated}", since(12, "a.attgenerated <> ''", "false"))
        .replace("{key_atts}", since(11, "ix.indnkeyatts", "ix.indnatts"))
        .replace("{nulls_not_distinct}", since(15, "coalesce(ix.indnullsnotdistinct, false)", "false"))
        .replace("{set_cols}", since(15, "c.confdelsetcols IS NOT NULL", "false"))
}

pub fn introspect(client: &mut Client, dialect: &PostgresDialect) -> Result<Schema> {
    let mut schema = Schema::default();
    let mut refused = Vec::new();
    for row in client.query(TABLES, &[]).map_err(pg_err)? {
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
        let table = introspect_table(client, dialect, oid, &name, &mut refused)?;
        schema.tables.insert(name, table);
    }
    for row in client.query(ENUMS, &[]).map_err(pg_err)? {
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
    for row in client.query(SYNC_TRIGGERS, &[]).map_err(pg_err)? {
        let name: String = row.get(0);
        schema.syncs.insert(name.clone(), ruin_core::SyncTrigger::named(name, row.get::<_, String>(1)));
    }
    for row in client.query(VIEWS, &[]).map_err(pg_err)? {
        let name: String = row.get(0);
        let sql: String = row.get(1);
        schema.views.insert(name.clone(), View { name, sql, depends_on: Vec::new() });
    }
    schema.unmanaged = refused;
    Ok(schema)
}

fn introspect_table(
    client: &mut Client,
    dialect: &PostgresDialect,
    oid: u32,
    name: &str,
    refused: &mut Vec<Unmanaged>,
) -> Result<Table> {
    let sql = |q: &str| catalog_sql(q, dialect.version());
    let mut columns = IndexMap::new();
    for row in client.query(&sql(COLUMNS), &[&oid]).map_err(pg_err)? {
        let col: String = row.get(0);
        let column = |what: String| {
            unmodelled(ObjectKind::Column, Some(name), &col, what).with_columns(vec![col.clone()])
        };
        if row.get::<_, bool>(5) {
            refused.push(column("is a generated column".into()));
            continue;
        }
        if let Some(domain) = row.get::<_, Option<String>>(6) {
            refused.push(column(format!("has the domain type {domain}")));
            continue;
        }
        let ty: String = row.get(1);
        let not_null: bool = row.get(2);
        let serial: bool = row.get(7);
        columns.insert(
            col.clone(),
            Column {
                nullable: !not_null,
                default: if serial { None } else { row.get(3) },
                identity: row.get::<_, bool>(4) || serial,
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

    let pk: Vec<(String, String)> =
        client.query(PRIMARY_KEY, &[&oid]).map_err(pg_err)?.iter().map(|r| (r.get(0), r.get(1))).collect();
    let primary_key = (!pk.is_empty() && !pk.iter().any(|(_, c)| quirky.contains(c)))
        .then(|| PrimaryKey { columns: pk.into_iter().map(|(col, _)| col).collect() });

    let mut indexes = BTreeMap::new();
    for row in client.query(&sql(INDEXES), &[&oid]).map_err(pg_err)? {
        let index_name: String = row.get(0);
        let method: String = row.get(4);
        let expressions = row.get::<_, bool>(3);
        let quirk = if expressions {
            Some("uses expressions or a WHERE clause".to_string())
        } else if method != "btree" {
            Some(format!("uses the {method} access method"))
        } else if row.get::<_, bool>(5) {
            Some("has INCLUDE columns".to_string())
        } else if row.get::<_, bool>(6) {
            Some("orders a column DESC or NULLS FIRST".to_string())
        } else {
            row.get::<_, Option<String>>(7).map(|q| format!("uses {q}"))
        };
        if let Some(what) = quirk {
            let refusal = unmodelled(ObjectKind::Index, Some(name), &index_name, what);
            // With expressions (or a WHERE clause) the columns it reads aren't all listed.
            refused.push(if expressions { refusal } else { refusal.with_columns(row.get(2)) });
            continue;
        }
        indexes
            .insert(index_name.clone(), Index { name: index_name, unique: row.get(1), columns: row.get(2) });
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
    for row in client.query(CHECKS, &[&oid]).map_err(pg_err)? {
        let check_name: String = row.get(0);
        let def: String = row.get(1);
        checks.insert(check_name.clone(), Check { name: check_name, expr: check_expr(&def) });
    }

    let mut uniques = BTreeMap::new();
    for row in client.query(UNIQUES, &[&oid]).map_err(pg_err)? {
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
     WHERE rolname !~ '^pg_' ORDER BY rolname";

/// Privileges on the current schema's tables and views, of every role but the owner (`PUBLIC`,
/// grantee 0, has no role row).
const GRANTS: &str = "SELECT r.rolname, c.relname, lower(a.privilege_type) \
     FROM pg_class c CROSS JOIN LATERAL aclexplode(c.relacl) a JOIN pg_roles r ON r.oid = a.grantee \
     WHERE c.relnamespace = current_schema()::regnamespace AND c.relkind IN ('r', 'v', 'p', 'm') \
       AND a.grantee <> c.relowner \
     ORDER BY 1, 2, 3";

/// What depends on each role in `$1` beyond its privileges on the current schema's tables and
/// views: what it owns anywhere, and its privileges elsewhere (other databases, this database's
/// schemas and sequences, the database itself), one line per kind of object and database.
const ROLE_DEPENDENCIES: &str = "WITH here AS (SELECT oid FROM pg_database WHERE datname = current_database()) \
     SELECT DISTINCT r.rolname, \
       CASE s.deptype WHEN 'o' THEN 'owns' WHEN 'a' THEN 'has privileges on' ELSE 'is used by' END || ' ' || \
       CASE \
         WHEN s.classid = 'pg_database'::regclass \
           THEN 'database ' || coalesce((SELECT datname FROM pg_database WHERE oid = s.objid), '?') \
         WHEN s.classid = 'pg_tablespace'::regclass THEN 'a tablespace' \
         WHEN s.dbid = (SELECT oid FROM here) THEN \
           CASE \
             WHEN s.classid = 'pg_namespace'::regclass \
               THEN 'schema ' || coalesce((SELECT nspname FROM pg_namespace WHERE oid = s.objid), '?') \
             WHEN s.classid = 'pg_class'::regclass \
               THEN coalesce((SELECT relname FROM pg_class WHERE oid = s.objid), '?') \
             ELSE 'other objects' \
           END || ' in this database' \
         ELSE 'objects in database ' || coalesce(d.datname, '?') \
       END \
     FROM pg_shdepend s \
     JOIN pg_roles r ON r.oid = s.refobjid \
     LEFT JOIN pg_database d ON d.oid = s.dbid \
     WHERE s.refclassid = 'pg_authid'::regclass AND r.rolname = ANY($1) \
       AND NOT (s.deptype = 'a' AND s.dbid = (SELECT oid FROM here) AND s.classid = 'pg_class'::regclass \
         AND EXISTS (SELECT 1 FROM pg_class c WHERE c.oid = s.objid \
           AND c.relnamespace = current_schema()::regnamespace AND c.relkind IN ('r', 'v', 'p', 'm'))) \
     ORDER BY 1, 2";

/// The server's roles and the privileges on this schema's tables and views (see
/// `ruin_core::roles`).
pub fn read_roles(client: &mut Client, managed: &[String]) -> Result<ruin_core::roles::RoleState> {
    let mut state = ruin_core::roles::RoleState::default();
    let mut held: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    if !managed.is_empty() {
        for row in client.query(ROLE_DEPENDENCIES, &[&managed]).map_err(pg_err)? {
            held.entry(row.get(0)).or_default().push(row.get(1));
        }
    }
    for row in client.query(ROLES, &[]).map_err(pg_err)? {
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
    for row in client.query(GRANTS, &[]).map_err(pg_err)? {
        state.grants.push(ruin_core::Grant { role: row.get(0), object: row.get(1), privilege: row.get(2) });
    }
    Ok(state)
}
