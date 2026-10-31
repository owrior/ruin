//! View dependency discovery.
//!
//! A view's dependencies are the tables and views its SQL reads from. They decide ordering
//! (create a view after what it reads; drop it before) and which views must be recreated when
//! something they read changes shape.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use sqlparser::ast::{Expr, Ident, ObjectName, visit_expressions, visit_expressions_mut, visit_relations};
use sqlparser::dialect::{
    Dialect as ParserDialect, GenericDialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect,
};
use sqlparser::parser::Parser;

use crate::schema::Schema;

/// Relation names referenced by `sql`, unqualified. Tries several parser dialects, since view SQL
/// may come from any engine (`pg_get_viewdef` output needs the Postgres one). Unparseable SQL
/// yields no names; explicit `depends_on` covers those cases.
pub fn referenced_relations(sql: &str) -> BTreeSet<String> {
    let dialects: [&dyn ParserDialect; 4] =
        [&GenericDialect {}, &PostgreSqlDialect {}, &SQLiteDialect {}, &MySqlDialect {}];
    for dialect in dialects {
        let Ok(statements) = Parser::parse_sql(dialect, sql) else { continue };
        let mut names = BTreeSet::new();
        let _ = visit_relations(&statements, |rel: &ObjectName| {
            if let Some(ident) = rel.0.last().and_then(|part| part.as_ident()) {
                names.insert(ident.value.clone());
            }
            ControlFlow::<()>::Continue(())
        });
        return names;
    }
    BTreeSet::new()
}

/// Column names an expression mentions (unqualified), e.g. for a check constraint. Unparseable
/// expressions yield none.
pub fn referenced_columns(expr: &str) -> BTreeSet<String> {
    let dialects: [&dyn ParserDialect; 3] = [&GenericDialect {}, &PostgreSqlDialect {}, &SQLiteDialect {}];
    for dialect in dialects {
        let Ok(parsed) = Parser::new(dialect).try_with_sql(expr).and_then(|mut p| p.parse_expr()) else {
            continue;
        };
        let mut names = BTreeSet::new();
        let _ = visit_expressions(&parsed, |e: &Expr| {
            match e {
                Expr::Identifier(ident) => {
                    names.insert(ident.value.clone());
                }
                Expr::CompoundIdentifier(parts) => {
                    if let Some(last) = parts.last() {
                        names.insert(last.value.clone());
                    }
                }
                _ => {}
            }
            ControlFlow::<()>::Continue(())
        });
        return names;
    }
    BTreeSet::new()
}

/// Prefixes references to `columns` in an expression with `qualifier` (`email` → `NEW.email`),
/// for use inside trigger bodies. `None` if the expression cannot be parsed.
pub fn qualify_columns(expr: &str, qualifier: &str, columns: &[String]) -> Option<String> {
    let dialects: [&dyn ParserDialect; 3] = [&PostgreSqlDialect {}, &GenericDialect {}, &SQLiteDialect {}];
    for dialect in dialects {
        let Ok(mut parsed) = Parser::new(dialect).try_with_sql(expr).and_then(|mut p| p.parse_expr()) else {
            continue;
        };
        let _ = visit_expressions_mut(&mut parsed, |e: &mut Expr| {
            if let Expr::Identifier(ident) = e
                && columns.iter().any(|c| c.eq_ignore_ascii_case(&ident.value))
            {
                let column = ident.clone();
                *e = Expr::CompoundIdentifier(vec![Ident::new(qualifier), column]);
            }
            ControlFlow::<()>::Continue(())
        });
        return Some(parsed.to_string());
    }
    None
}

/// Fills each view's `depends_on` with the tables and views it reads (plus any declared
/// explicitly), matching names case-insensitively and dropping names the schema does not define
/// (CTEs, functions, other schemas).
pub fn resolve_dependencies(schema: &mut Schema) {
    let known: BTreeMap<String, String> = schema
        .tables
        .keys()
        .chain(schema.views.keys())
        .map(|name| (name.to_lowercase(), name.clone()))
        .collect();
    for view in schema.views.values_mut() {
        let mut deps: BTreeSet<String> = view.depends_on.iter().cloned().collect();
        for name in referenced_relations(&view.sql) {
            if let Some(canonical) = known.get(&name.to_lowercase())
                && *canonical != view.name
            {
                deps.insert(canonical.clone());
            }
        }
        view.depends_on = deps.into_iter().collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_relations_in_joins_subqueries_and_ctes() {
        let sql = "WITH recent AS (SELECT * FROM posts) \
                   SELECT u.id FROM users u JOIN recent r ON r.user_id = u.id \
                   WHERE u.id IN (SELECT user_id FROM bans)";
        let names = referenced_relations(sql);
        assert!(["users", "posts", "bans"].iter().all(|n| names.contains(*n)), "{names:?}");
    }

    #[test]
    fn finds_columns_in_check_expressions() {
        let cols = referenced_columns("balance >= 0 AND kind IN ('a', 'b') AND t.limit_amount > balance");
        assert_eq!(cols.into_iter().collect::<Vec<_>>(), ["balance", "kind", "limit_amount"]);
    }

    #[test]
    fn qualifies_column_references() {
        let cols = vec!["email".to_string(), "id".to_string()];
        assert_eq!(qualify_columns("lower(email)", "NEW", &cols).unwrap(), "lower(NEW.email)");
        assert_eq!(
            qualify_columns("email || '-' || other", "NEW", &cols).unwrap(),
            "NEW.email || '-' || other"
        );
    }

    #[test]
    fn parses_postgres_rendered_views() {
        let sql = " SELECT users.id,\n    users.email::text AS email\n   FROM users\n  WHERE users.active;";
        assert!(referenced_relations(sql).contains("users"));
    }
}
