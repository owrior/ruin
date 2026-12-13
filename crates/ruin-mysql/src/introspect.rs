//! Reads the connection's current database from `information_schema`.
//!
//! Unique constraints and unique indexes are the same thing in MySQL; both come back as unique
//! constraints (the dialect normalises desired unique indexes the same way). Indexes MySQL
//! created implicitly for foreign keys are skipped.
//!
//! What ruin does not model is recorded in [`Schema::unmanaged`], naming the object, rather than
//! misread: `MODIFY COLUMN` restates a whole column, so anything left out here would be silently
//! dropped by the next alter. Planning refuses them unless an `ignore` rule covers them. That covers invisible columns, column comments and
//! collations, and fulltext, spatial, prefix, descending and invisible indexes. Column types the
//! neutral types cannot express exactly stay `native(...)`, and `ON UPDATE` is kept as part of
//! the default.

use std::collections::BTreeMap;

use indexmap::IndexMap;
use mysql::Conn;
use mysql::prelude::Queryable;
use ruin_core::schema::{
    Check, Column, ForeignKey, Generated, Index, IndexKey, IndexMethod, PrimaryKey, ReferentialAction,
    Schema, SyncTrigger, Table, Unique, View, ViewAttributes,
};
use ruin_core::sql::strip_wrapping_parens;
use ruin_core::{Dialect, Error, ObjectKind, Result, Unmanaged};

use crate::database::my_err;
use crate::dialect::MysqlDialect;

const NUMERIC_TYPES: &[&str] =
    &["tinyint", "smallint", "mediumint", "int", "bigint", "decimal", "float", "double", "bit", "year"];

fn unsupported(kind: ObjectKind, table: &str, name: &str, what: impl std::fmt::Display) -> Unmanaged {
    Unmanaged::refused(kind, Some(table), name, format!("{what}, which ruin does not model yet"))
}

pub fn introspect(conn: &mut Conn, dialect: &MysqlDialect) -> Result<Schema> {
    let database: Option<String> = conn.query_first("SELECT DATABASE()").map_err(my_err)?;
    let database = database.ok_or_else(|| Error::Database("the connection URL names no database".into()))?;
    let tables: Vec<(String, Option<String>)> = conn
        .query(
            "SELECT TABLE_NAME, TABLE_COLLATION FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE = 'BASE TABLE' \
             AND (TABLE_NAME NOT LIKE '\\_ruin\\_%' OR TABLE_NAME LIKE '\\_ruin\\_copy\\_%' \
                  OR TABLE_NAME LIKE '\\_ruin\\_old\\_%') \
             ORDER BY TABLE_NAME",
        )
        .map_err(my_err)?;

    let mut schema = Schema::default();
    let mut refused = Vec::new();
    for (name, collation) in tables {
        let table = introspect_table(conn, dialect, &name, collation.as_deref(), &mut refused)?;
        schema.tables.insert(name, table);
    }

    // The attributes `CREATE OR REPLACE VIEW` would reset, kept across changes where they aren't
    // its defaults (#73). The algorithm isn't in `information_schema.VIEWS`; `SHOW CREATE VIEW`
    // has it.
    let views: Vec<(String, String, String, String)> = conn
        .query(
            "SELECT TABLE_NAME, VIEW_DEFINITION, SECURITY_TYPE, DEFINER FROM information_schema.VIEWS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME NOT LIKE '\\_ruin\\_%' ORDER BY TABLE_NAME",
        )
        .map_err(my_err)?;
    let me: Option<String> =
        if views.is_empty() { None } else { conn.query_first("SELECT CURRENT_USER()").map_err(my_err)? };
    let mut may_set_definer = None;
    for (name, sql, security, definer) in views {
        let sql = strip_database_qualifier(&sql, &database);
        let mut view = View::new(name.clone(), sql, Vec::new());
        let definer = Some(definer).filter(|d| me.as_ref() != Some(d));
        let keep_definer = match &definer {
            Some(d) => {
                let (any_definer, system_user) = *may_set_definer.get_or_insert_with(|| definer_grants(conn));
                // A definer holding SYSTEM_USER may only be named by a user holding it too (1227).
                any_definer
                    && account_exists(conn, d)
                    && (system_user || !holds_system_user(conn, d).unwrap_or(true))
            }
            None => false,
        };
        let attributes = ViewAttributes {
            algorithm: view_algorithm(conn, &name).filter(|a| !a.eq_ignore_ascii_case("UNDEFINED")),
            security: Some(security).filter(|s| !s.eq_ignore_ascii_case("DEFINER")),
            definer,
            keep_definer,
        };
        view.attributes = (attributes != ViewAttributes::default()).then_some(attributes);
        schema.views.insert(name, view);
    }

    let triggers: Vec<(String, String)> = conn
        .query(
            "SELECT TRIGGER_NAME, EVENT_OBJECT_TABLE FROM information_schema.TRIGGERS \
             WHERE TRIGGER_SCHEMA = DATABASE() AND TRIGGER_NAME LIKE '\\_ruin\\_sync\\_%' ORDER BY TRIGGER_NAME",
        )
        .map_err(my_err)?;
    let mut inserts = std::collections::BTreeSet::new();
    for (name, table) in triggers {
        // One sync trigger is two MySQL triggers (update, insert), or three for a cross-table
        // sync writing a parent row (and delete). Each is its own statement, and the insert
        // trigger is made last: a sync without it was stopped part-way.
        let base = ["_ins", "_upd", "_del"].iter().find_map(|s| name.strip_suffix(s)).unwrap_or(&name);
        let sync = schema.syncs.entry(base.to_string()).or_insert_with(|| SyncTrigger::named(base, table));
        sync.on_delete |= name.ends_with("_del");
        if name.ends_with("_ins") {
            inserts.insert(base.to_string());
        }
    }
    for (base, sync) in schema.syncs.iter_mut() {
        sync.incomplete = !inserts.contains(base);
    }
    schema.unmanaged = refused;
    schema.namespace = Some(database);
    Ok(schema)
}

/// A view's `ALGORITHM`, from `SHOW CREATE VIEW` (`information_schema.VIEWS` doesn't have it);
/// `None` where it can't be read (`SHOW VIEW` not granted).
fn view_algorithm(conn: &mut Conn, name: &str) -> Option<String> {
    let quoted = format!("`{}`", name.replace('`', "``"));
    let row = conn.query_first::<mysql::Row, _>(format!("SHOW CREATE VIEW {quoted}")).ok()??;
    let create: String = row.get_opt(1)?.ok()?;
    let rest = create.strip_prefix("CREATE ALGORITHM=")?;
    Some(rest.split_whitespace().next()?.to_string())
}

/// Whether the connecting user may name a definer other than itself (`SET_ANY_DEFINER` (8.2+),
/// `SET_USER_ID` (before) or `SUPER`), and whether it holds `SYSTEM_USER`, which naming a definer
/// that holds it requires; granted globally (`SHOW GRANTS`: privileges that only a role gives
/// aren't seen).
fn definer_grants(conn: &mut Conn) -> (bool, bool) {
    let Ok(grants) = conn.query::<String, _>("SHOW GRANTS") else { return (false, false) };
    let global: Vec<String> = grants
        .iter()
        .filter_map(|g| {
            let g = g.to_ascii_uppercase();
            let (privileges, rest) = g.strip_prefix("GRANT ")?.split_once(" ON ")?;
            rest.trim_start().starts_with("*.*").then(|| privileges.to_string())
        })
        .flat_map(|p| p.split(',').map(|p| p.trim().to_string()).collect::<Vec<_>>())
        .collect();
    let has = |names: &[&str]| global.iter().any(|p| names.contains(&p.as_str()));
    (has(&["SET_ANY_DEFINER", "SET_USER_ID", "SUPER", "ALL", "ALL PRIVILEGES"]), has(&["SYSTEM_USER"]))
}

/// Whether the account `user@host` holds `SYSTEM_USER` (`mysql.global_grants`); `None` where
/// that can't be read.
fn holds_system_user(conn: &mut Conn, definer: &str) -> Option<bool> {
    let (user, host) = definer.rsplit_once('@')?;
    conn.exec_first::<i64, _, _>(
        "SELECT count(*) FROM mysql.global_grants WHERE USER = ? AND HOST = ? AND PRIV = 'SYSTEM_USER'",
        (user, host),
    )
    .ok()
    .flatten()
    .map(|n| n > 0)
}

/// Whether the account `user@host` exists; false where `mysql.user` can't be read.
fn account_exists(conn: &mut Conn, definer: &str) -> bool {
    let Some((user, host)) = definer.rsplit_once('@') else { return false };
    conn.exec_first::<i64, _, _>("SELECT count(*) FROM mysql.user WHERE User = ? AND Host = ?", (user, host))
        .ok()
        .flatten()
        .is_some_and(|n| n > 0)
}

fn introspect_table(
    conn: &mut Conn,
    dialect: &MysqlDialect,
    name: &str,
    table_collation: Option<&str>,
    refused: &mut Vec<Unmanaged>,
) -> Result<Table> {
    let rows: Vec<mysql::Row> = conn
        .exec(
            "SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_DEFAULT, EXTRA, DATA_TYPE, COLLATION_NAME, \
                    COLUMN_COMMENT, GENERATION_EXPRESSION \
             FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? \
             ORDER BY ORDINAL_POSITION",
            (name,),
        )
        .map_err(my_err)?;
    let mut columns = IndexMap::new();
    for row in rows {
        let get = |i: usize| -> Option<String> {
            row.get_opt::<Option<String>, _>(i).and_then(|r| r.ok()).flatten()
        };
        let (col, ty, nullable, default, extra, data_type, collation, comment, generation) = (
            get(0).unwrap_or_default(),
            get(1).unwrap_or_default(),
            get(2).unwrap_or_default(),
            get(3),
            get(4).unwrap_or_default(),
            get(5).unwrap_or_default(),
            get(6),
            get(7).unwrap_or_default(),
            get(8).filter(|g| !g.is_empty()),
        );
        let extra_lower = extra.to_ascii_lowercase();
        // `VIRTUAL GENERATED` or `STORED GENERATED` (`DEFAULT_GENERATED` marks an expression
        // default).
        let generated =
            if extra_lower.contains("virtual generated") || extra_lower.contains("stored generated") {
                generation.as_deref().map(|expr| Generated {
                    expr: clean_check_clause(expr),
                    stored: extra_lower.contains("stored generated"),
                })
            } else {
                None
            };
        let quirk = if generated.is_none()
            && extra_lower.contains("generated")
            && !extra_lower.contains("default_generated")
        {
            Some("is a generated column whose expression ruin could not read".to_string())
        } else if extra_lower.contains("invisible") {
            Some("is an invisible column".to_string())
        } else if !comment.is_empty() {
            Some(format!("has a column comment ({comment:?})"))
        } else {
            match (&collation, table_collation) {
                (Some(collation), Some(table_collation)) if collation != table_collation => {
                    Some(format!("has collation {collation}, unlike its table ({table_collation})"))
                }
                _ => None,
            }
        };
        if let Some(what) = quirk {
            refused.push(unsupported(ObjectKind::Column, name, &col, what).with_columns(vec![col.clone()]));
            continue;
        }
        if generated.is_some() {
            columns.insert(
                col.clone(),
                Column {
                    nullable: nullable == "YES",
                    generated,
                    ..Column::new(col, dialect.parse_native_type(&ty))
                },
            );
            continue;
        }
        // String literals are reported unquoted; expression defaults are marked DEFAULT_GENERATED.
        let mut default = default.map(|d| {
            if extra_lower.contains("default_generated")
                || NUMERIC_TYPES.contains(&data_type.to_ascii_lowercase().as_str())
            {
                d
            } else {
                format!("'{}'", d.replace('\'', "''"))
            }
        });
        // `ON UPDATE CURRENT_TIMESTAMP` has no neutral form; it is kept, losslessly, as part of
        // the default (`sql("CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP")`), which is also
        // how the dialect writes it back.
        if let Some(i) = extra_lower.find("on update ") {
            let on_update = extra[i + "on update ".len()..].split_whitespace().next().unwrap_or_default();
            default = Some(format!("{} ON UPDATE {on_update}", default.as_deref().unwrap_or("NULL")));
        }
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
    type StatRow = (String, i64, Option<String>, Option<String>, String, Option<i64>, Option<String>, String);
    let stats: Vec<StatRow> = conn
        .exec(
            "SELECT INDEX_NAME, NON_UNIQUE, COLUMN_NAME, EXPRESSION, INDEX_TYPE, SUB_PART, COLLATION, IS_VISIBLE \
             FROM information_schema.STATISTICS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? ORDER BY INDEX_NAME, SEQ_IN_INDEX",
            (name,),
        )
        .map_err(my_err)?;
    struct Grouped {
        unique: bool,
        method: IndexMethod,
        keys: Vec<IndexKey>,
        quirk: Option<String>,
    }
    let mut grouped: IndexMap<String, Grouped> = IndexMap::new();
    for (index, non_unique, col, expression, index_type, sub_part, collation, visible) in stats {
        let method = match index_type.to_ascii_uppercase().as_str() {
            "FULLTEXT" => Some(IndexMethod::Fulltext),
            "SPATIAL" => Some(IndexMethod::Spatial),
            // InnoDB builds a b-tree for `USING HASH`, and reports BTREE.
            "BTREE" | "HASH" => Some(IndexMethod::BTree),
            _ => None,
        };
        let entry = grouped.entry(index).or_insert_with(|| Grouped {
            unique: non_unique == 0,
            method: method.unwrap_or_default(),
            keys: Vec::new(),
            quirk: None,
        });
        if method.is_none() {
            entry.quirk.get_or_insert_with(|| format!("is a {index_type} index"));
        }
        if visible.eq_ignore_ascii_case("NO") {
            entry.quirk.get_or_insert_with(|| "is invisible".to_string());
        }
        let mut key = match (col, expression) {
            (Some(col), _) => IndexKey::on_column(col),
            (None, Some(expr)) => IndexKey::on_expr(strip_wrapping_parens(&expr).to_string()),
            (None, None) => {
                entry.quirk.get_or_insert_with(|| "has a key ruin cannot read".to_string());
                continue;
            }
        };
        key.desc = collation.as_deref() == Some("D");
        key.prefix = sub_part.and_then(|n| u32::try_from(n).ok());
        entry.keys.push(key);
    }
    for (index, g) in grouped {
        let mut built = Index::on_columns(index.clone(), Vec::new(), g.unique);
        built.keys = g.keys;
        built.using = g.method;
        if let Some(what) = g.quirk {
            refused.push(
                unsupported(ObjectKind::Index, name, &index, what).with_columns(built.referenced_columns()),
            );
            continue;
        }
        let columns = built.columns();
        if index == "PRIMARY" {
            primary_key = Some(PrimaryKey { columns });
        } else if g.unique && built.is_plain() {
            uniques.insert(index.clone(), Unique { name: index, columns });
        } else if built.is_plain()
            && foreign_keys.iter().any(|fk| {
                fk.columns == columns
                    && (fk.name.as_deref() == Some(index.as_str()) || fk.columns.first() == Some(&index))
            })
        {
            // Created implicitly by MySQL to back a foreign key: named after the key, or, for a
            // key declared without a name, after its first column. MySQL drops such an index by
            // itself once another one covers the key, so it can't be managed as declared.
        } else {
            indexes.insert(index, built);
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
    let checks = check_rows
        .into_iter()
        .map(|(n, expr)| (n.clone(), Check { name: n, expr: clean_check_clause(&expr) }))
        .collect();

    Ok(Table { columns, primary_key, indexes, uniques, foreign_keys, checks, ..Table::new(name) })
}

/// Rebuilds `sql` piece by piece: `code` maps each stretch outside string literals, `literal`
/// each literal (quotes included). Literals may escape with a backslash or a doubled quote.
fn map_sql(
    sql: &str,
    mut code: impl FnMut(&str) -> String,
    mut literal: impl FnMut(&str) -> String,
) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut rest = sql;
    while let Some(start) = rest.find('\'') {
        out.push_str(&code(&rest[..start]));
        let bytes = rest.as_bytes();
        let mut i = start + 1;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' => i += 2,
                b'\'' if bytes.get(i + 1) == Some(&b'\'') => i += 2,
                b'\'' => break,
                _ => i += 1,
            }
        }
        let end = (i + 1).min(rest.len());
        out.push_str(&literal(&rest[start..end]));
        rest = &rest[end..];
    }
    out.push_str(&code(rest));
    out
}

/// MySQL reports view queries with every table qualified by its database
/// (`` `shop`.`orders` ``). Qualification by the current database is dropped, so a dumped view
/// reads the tables of whichever database it is applied to.
pub(crate) fn strip_database_qualifier(sql: &str, database: &str) -> String {
    let qualifier = format!("`{}`.", database.replace('`', "``"));
    map_sql(sql, |code| code.replace(&qualifier, ""), str::to_string)
}

/// `CHECK_CLAUSE` is the expression escaped once more as if inside a string (`'` → `\'`,
/// `\` → `\\`), with charset introducers added: `(a <> 'it''s')` comes back as
/// `` (`a` <> _latin1\'it\\\'s\') ``. Rewrites it as one would write it, `` (`a` <> 'it''s') ``,
/// which MySQL reads back as the same check.
pub(crate) fn clean_check_clause(expr: &str) -> String {
    let mut unescaped = String::with_capacity(expr.len());
    let mut chars = expr.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, chars.peek()) {
            ('\\', Some(&next @ ('\'' | '\\'))) => {
                unescaped.push(next);
                chars.next();
            }
            _ => unescaped.push(c),
        }
    }
    // Inside literals, `\'` becomes `''`; other backslash escapes are valid MySQL and stay.
    let literal = |lit: &str| {
        let mut s = String::with_capacity(lit.len());
        let mut chars = lit.chars();
        while let Some(c) = chars.next() {
            match (c, c == '\\') {
                (_, true) => match chars.next() {
                    Some('\'') => s.push_str("''"),
                    Some(other) => {
                        s.push('\\');
                        s.push(other);
                    }
                    None => s.push('\\'),
                },
                (c, false) => s.push(c),
            }
        }
        s
    };
    map_sql(&unescaped, strip_introducers, literal)
}

/// Charset introducers directly before a literal: `_utf8mb4` at the end of a stretch of code.
fn strip_introducers(code: &str) -> String {
    let trimmed = code.trim_end_matches(|c: char| c.is_ascii_alphanumeric());
    match trimmed.strip_suffix('_') {
        Some(before)
            if trimmed.len() < code.len()
                && !before.ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '`') =>
        {
            before.to_string()
        }
        _ => code.to_string(),
    }
}

/// The server's `'name'@'%'` accounts and their privileges on this database's tables and views
/// (see `ruin_core::roles`). Reading them needs `SELECT` on the `mysql` schema; without it the
/// state says why, and roles are left alone unless the schema files declare some.
pub fn read_roles(conn: &mut Conn, managed: &[String]) -> Result<ruin_core::roles::RoleState> {
    let mut state = ruin_core::roles::RoleState::default();
    let accounts: Vec<(String, String, String, i64)> = match conn.query(
        "SELECT User, account_locked, Super_priv, CONCAT(User, '@', Host) = CURRENT_USER() \
         FROM mysql.user WHERE Host = '%' ORDER BY User",
    ) {
        Ok(rows) => rows,
        Err(e) => {
            state.unreadable = Some(format!(
                "reading mysql.user failed ({}); ruin's user needs SELECT on the mysql schema",
                my_err(e)
            ));
            return Ok(state);
        }
    };
    let quoted: Vec<String> = managed.iter().map(|m| literal(m)).collect();
    let mut held: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if !quoted.is_empty() {
        let names = quoted.join(", ");
        let definers = quoted.iter().map(|q| format!("CONCAT({q}, '@%')")).collect::<Vec<_>>().join(", ");
        let queries = [
            format!(
                "SELECT DISTINCT User, CASE WHEN Db = DATABASE() THEN 'has database-wide privileges on this database' \
                 ELSE CONCAT('has privileges on database ', Db) END FROM mysql.db WHERE Host = '%' AND User IN ({names})"
            ),
            format!(
                "SELECT DISTINCT User, CONCAT('has privileges in database ', Db) FROM mysql.tables_priv \
                 WHERE Host = '%' AND User IN ({names}) AND Db <> DATABASE()"
            ),
            format!(
                "SELECT DISTINCT User, CONCAT('has column privileges in database ', Db) FROM mysql.columns_priv \
                 WHERE Host = '%' AND User IN ({names})"
            ),
            format!(
                "SELECT DISTINCT User, CONCAT('has routine privileges in database ', Db) FROM mysql.procs_priv \
                 WHERE Host = '%' AND User IN ({names})"
            ),
            format!(
                "SELECT DISTINCT FROM_USER, CONCAT('is granted to ', TO_USER, '@', TO_HOST) FROM mysql.role_edges \
                 WHERE FROM_HOST = '%' AND FROM_USER IN ({names})"
            ),
            format!(
                "SELECT User, 'has global privileges' FROM mysql.user WHERE Host = '%' AND User IN ({names}) \
                 AND 'Y' IN (Select_priv, Insert_priv, Update_priv, Delete_priv, Create_priv, Drop_priv, Alter_priv, \
                 Index_priv, Execute_priv, Create_view_priv, Show_view_priv, Trigger_priv, Event_priv)"
            ),
            format!(
                "SELECT DISTINCT SUBSTRING_INDEX(DEFINER, '@', 1), CONCAT('is the definer of view ', TABLE_SCHEMA, \
                 '.', TABLE_NAME) FROM information_schema.VIEWS WHERE DEFINER IN ({definers})"
            ),
            format!(
                "SELECT DISTINCT SUBSTRING_INDEX(DEFINER, '@', 1), CONCAT('is the definer of routine ', \
                 ROUTINE_SCHEMA, '.', ROUTINE_NAME) FROM information_schema.ROUTINES WHERE DEFINER IN ({definers})"
            ),
            format!(
                "SELECT DISTINCT SUBSTRING_INDEX(DEFINER, '@', 1), CONCAT('is the definer of trigger ', \
                 TRIGGER_SCHEMA, '.', TRIGGER_NAME) FROM information_schema.TRIGGERS WHERE DEFINER IN ({definers})"
            ),
        ];
        for sql in &queries {
            let rows: Vec<(String, String)> = conn.query(sql).map_err(my_err)?;
            for (user, why) in rows {
                held.entry(user).or_default().push(why);
            }
        }
    }
    for (name, locked, superuser, current) in accounts {
        let mut role = ruin_core::Role::new(name.clone(), locked != "Y");
        role.protected = if name.starts_with("mysql.") || name == "root" {
            Some("is a system account".into())
        } else if superuser == "Y" {
            Some("has the SUPER privilege".into())
        } else if current == 1 {
            Some("is the user ruin connects as".into())
        } else {
            None
        };
        let mut why = held.remove(&name).unwrap_or_default();
        why.sort();
        why.dedup();
        role.held_by = why;
        state.roles.push(role);
    }
    let privileges: Vec<(String, String, String)> = conn
        .query(
            "SELECT User, Table_name, Table_priv FROM mysql.tables_priv \
             WHERE Host = '%' AND Db = DATABASE() ORDER BY User, Table_name",
        )
        .map_err(my_err)?;
    for (role, object, set) in privileges {
        for privilege in set.split(',').filter(|p| !p.is_empty()) {
            state.grants.push(ruin_core::Grant {
                role: role.clone(),
                object: object.clone(),
                privilege: privilege.to_ascii_lowercase(),
            });
        }
    }
    Ok(state)
}

/// A string literal (`NO_BACKSLASH_ESCAPES` off, the default).
fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn views_lose_their_own_database_qualifier() {
        let sql =
            "select `o`.`id` AS `id` from (`shop`.`orders` `o` join `other`.`c` on(('`shop`.' = `o`.`x`)))";
        assert_eq!(
            strip_database_qualifier(sql, "shop"),
            "select `o`.`id` AS `id` from (`orders` `o` join `other`.`c` on(('`shop`.' = `o`.`x`)))"
        );
    }

    #[test]
    fn check_clauses_read_as_written() {
        // As reported by MySQL 8.4 for CHECK (status IN ('open','closed')), (a <> 'it''s') and
        // (a <> 'b\\s').
        assert_eq!(
            clean_check_clause(r"(`status` in (_latin1\'open\',_utf8mb4\'closed\'))"),
            "(`status` in ('open','closed'))"
        );
        assert_eq!(clean_check_clause(r"(`a` <> _latin1\'it\\\'s\')"), "(`a` <> 'it''s')");
        assert_eq!(clean_check_clause(r"(`a` <> _latin1\'b\\\\s\')"), r"(`a` <> 'b\\s')");
        assert_eq!(clean_check_clause("(`my_col` > 0)"), "(`my_col` > 0)");
    }
}
