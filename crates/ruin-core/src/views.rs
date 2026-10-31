//! View dependency discovery.
//!
//! A view's dependencies are the tables and views its SQL reads from. They decide ordering
//! (create a view after what it reads; drop it before) and which views must be recreated when
//! something they read changes shape.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use sqlparser::ast::{
    Expr, Ident, ObjectName, Query, Select, SelectItem, SetExpr, TableFactor, VisitMut, VisitorMut,
    visit_expressions, visit_expressions_mut, visit_relations,
};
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

/// A column a view may reference that is absent at the current stage, and what to read instead
/// (`None`: nothing can stand in for it).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ColumnSwap {
    pub table: String,
    pub old: String,
    pub new: Option<String>,
}

/// Rewrites a view so it reads replacement columns instead of absent ones, keeping its output
/// names: a bare `email` in a select list becomes `email_address AS email`, so readers of the
/// view are unaffected. `columns` lists each table's columns, to tell whether an unqualified
/// name is ambiguous. Returns the new SQL and the references that could not be switched, or
/// `None` if the SQL cannot be parsed.
pub fn swap_columns(
    sql: &str,
    swaps: &[ColumnSwap],
    columns: &BTreeMap<String, Vec<String>>,
) -> Option<Swapped> {
    let dialects: [&dyn ParserDialect; 3] = [&PostgreSqlDialect {}, &GenericDialect {}, &SQLiteDialect {}];
    let mut statements = dialects.iter().find_map(|d| Parser::parse_sql(*d, sql).ok())?;
    let mut swapper = Swapper { swaps, columns, unresolved: Vec::new(), used: BTreeSet::new() };
    let _ = statements.visit(&mut swapper);
    let mut unresolved = swapper.unresolved;
    unresolved.sort();
    unresolved.dedup();
    let used: Vec<ColumnSwap> = swapper.used.into_iter().collect();
    // Untouched views keep their original text (re-rendering would reformat them).
    let sql = if used.is_empty() {
        sql.to_string()
    } else {
        statements.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ")
    };
    Some(Swapped { sql, unresolved, used })
}

/// The outcome of [`swap_columns`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Swapped {
    pub sql: String,
    /// `table.column` references with nothing to switch to.
    pub unresolved: Vec<String>,
    /// Swaps that were applied.
    pub used: Vec<ColumnSwap>,
}

struct Swapper<'a> {
    swaps: &'a [ColumnSwap],
    columns: &'a BTreeMap<String, Vec<String>>,
    unresolved: Vec<String>,
    used: BTreeSet<ColumnSwap>,
}

/// Tables a select reads, by the name it refers to them with (alias, or table name).
fn scope(select: &Select) -> BTreeMap<String, String> {
    let mut scope = BTreeMap::new();
    let factors = select
        .from
        .iter()
        .flat_map(|twj| std::iter::once(&twj.relation).chain(twj.joins.iter().map(|j| &j.relation)));
    for factor in factors {
        if let TableFactor::Table { name, alias, .. } = factor
            && let Some(table) = name.0.last().and_then(|p| p.as_ident())
        {
            let key = alias.as_ref().map_or(&table.value, |a| &a.name.value);
            scope.insert(key.to_lowercase(), table.value.clone());
        }
    }
    scope
}

fn selects_mut(body: &mut SetExpr, out: &mut Vec<*mut Select>) {
    match body {
        SetExpr::Select(select) => out.push(select.as_mut() as *mut Select),
        SetExpr::SetOperation { left, right, .. } => {
            selects_mut(left, out);
            selects_mut(right, out);
        }
        _ => {}
    }
}

impl Swapper<'_> {
    /// The swap an expression refers to, if it is a reference to a swapped column.
    fn resolve(&self, expr: &Expr, scope: &BTreeMap<String, String>) -> Option<&ColumnSwap> {
        let (qualifier, column) = match expr {
            Expr::Identifier(id) => (None, id),
            Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
                (Some(&parts[parts.len() - 2]), &parts[parts.len() - 1])
            }
            _ => return None,
        };
        let matches = |swap: &&ColumnSwap, table: &str| {
            swap.table == table && swap.old.eq_ignore_ascii_case(&column.value)
        };
        match qualifier {
            Some(q) => {
                let table = scope.get(&q.value.to_lowercase())?;
                self.swaps.iter().find(|s| matches(s, table))
            }
            None => {
                // Unqualified: only when exactly one table in scope could own the name.
                let mut owners = scope.values().filter_map(|t| self.swaps.iter().find(|s| matches(s, t)));
                let swap = owners.next()?;
                let ambiguous = owners.next().is_some()
                    || scope.values().any(|t| {
                        *t != swap.table
                            && self.columns.get(t).is_some_and(|cols| {
                                cols.iter().any(|c| c.eq_ignore_ascii_case(&column.value))
                            })
                    });
                (!ambiguous).then_some(swap)
            }
        }
    }

    fn rewrite(&mut self, expr: &mut Expr, scope: &BTreeMap<String, String>) {
        let Some(swap) = self.resolve(expr, scope).cloned() else { return };
        match swap.new.clone() {
            Some(new) => match expr {
                Expr::Identifier(id) => id.value = new,
                Expr::CompoundIdentifier(parts) => parts.last_mut().expect("compound").value = new,
                _ => {}
            },
            None => {
                self.unresolved.push(format!("{}.{}", swap.table, swap.old));
                return;
            }
        }
        self.used.insert(swap);
    }
}

impl VisitorMut for Swapper<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        let mut selects = Vec::new();
        selects_mut(&mut query.body, &mut selects);
        let mut query_scope = BTreeMap::new();
        for ptr in selects {
            // SAFETY: the pointers come from distinct nodes of `query.body`, which is not
            // otherwise touched while they are used.
            let select = unsafe { &mut *ptr };
            let scope = scope(select);
            // Keep output names: `email` -> `email_address AS email`.
            for item in &mut select.projection {
                if let SelectItem::UnnamedExpr(expr) = item
                    && let Some(swap) = self.resolve(expr, &scope)
                    && swap.new.is_some()
                {
                    let name = match expr {
                        Expr::Identifier(id) => id.clone(),
                        Expr::CompoundIdentifier(parts) => parts.last().expect("compound").clone(),
                        _ => unreachable!("resolve only matches identifiers"),
                    };
                    *item = SelectItem::ExprWithAlias { expr: expr.clone(), alias: name };
                }
            }
            let _ = visit_expressions_mut(select, |e: &mut Expr| {
                self.rewrite(e, &scope);
                ControlFlow::<()>::Continue(())
            });
            query_scope.extend(scope);
        }
        if let Some(order_by) = &mut query.order_by {
            let _ = visit_expressions_mut(order_by, |e: &mut Expr| {
                self.rewrite(e, &query_scope);
                ControlFlow::<()>::Continue(())
            });
        }
        ControlFlow::Continue(())
    }
}

/// An expression in sqlparser's canonical rendering, so formatting differences don't count as
/// changes. `None` if it cannot be parsed.
pub fn canonical_expr(expr: &str) -> Option<String> {
    let dialects: [&dyn ParserDialect; 3] = [&PostgreSqlDialect {}, &GenericDialect {}, &SQLiteDialect {}];
    dialects
        .iter()
        .find_map(|d| Parser::new(*d).try_with_sql(expr).and_then(|mut p| p.parse_expr()).ok())
        .map(|e| e.to_string())
}

/// Whether `to` only admits more than `from`: both are `x IN (...)` on the same operand and
/// every value of `from` is in `to` (an enum gaining values). Rows passing `from` then pass `to`.
pub fn in_list_widens(from: &str, to: &str) -> bool {
    let parse = |s: &str| {
        let dialects: [&dyn ParserDialect; 3] =
            [&PostgreSqlDialect {}, &GenericDialect {}, &SQLiteDialect {}];
        dialects.iter().find_map(|d| Parser::new(*d).try_with_sql(s).and_then(|mut p| p.parse_expr()).ok())
    };
    match (parse(from), parse(to)) {
        (
            Some(Expr::InList { expr: a, list: from_list, negated: false }),
            Some(Expr::InList { expr: b, list: to_list, negated: false }),
        ) => {
            a.to_string() == b.to_string()
                && from_list.iter().all(|v| to_list.iter().any(|w| w.to_string() == v.to_string()))
        }
        _ => false,
    }
}

/// Renames column references in an expression (`email LIKE '%@%'` → `email_address LIKE ...`).
/// `None` if it cannot be parsed.
pub fn rename_column_in_expr(expr: &str, old: &str, new: &str) -> Option<String> {
    let dialects: [&dyn ParserDialect; 3] = [&PostgreSqlDialect {}, &GenericDialect {}, &SQLiteDialect {}];
    let mut parsed = dialects
        .iter()
        .find_map(|d| Parser::new(*d).try_with_sql(expr).and_then(|mut p| p.parse_expr()).ok())?;
    let _ = visit_expressions_mut(&mut parsed, |e: &mut Expr| {
        match e {
            Expr::Identifier(id) if id.value.eq_ignore_ascii_case(old) => id.value = new.to_string(),
            Expr::CompoundIdentifier(parts) => {
                if let Some(last) = parts.last_mut()
                    && last.value.eq_ignore_ascii_case(old)
                {
                    last.value = new.to_string();
                }
            }
            _ => {}
        }
        ControlFlow::<()>::Continue(())
    });
    Some(parsed.to_string())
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

    fn swap(table: &str, old: &str, new: Option<&str>) -> ColumnSwap {
        ColumnSwap { table: table.into(), old: old.into(), new: new.map(String::from) }
    }

    fn columns() -> BTreeMap<String, Vec<String>> {
        BTreeMap::from([
            ("users".to_string(), vec!["id".to_string(), "email_address".to_string()]),
            ("contacts".to_string(), vec!["id".to_string(), "email".to_string()]),
        ])
    }

    #[test]
    fn swaps_keep_output_names_and_follow_aliases() {
        let swaps = [swap("users", "email", Some("email_address"))];
        let out = swap_columns(
            "SELECT id, email FROM users WHERE email LIKE '%@x' ORDER BY email",
            &swaps,
            &columns(),
        )
        .unwrap();
        assert_eq!(
            out.sql,
            "SELECT id, email_address AS email FROM users WHERE email_address LIKE '%@x' ORDER BY email_address"
        );
        assert!(out.unresolved.is_empty());
        assert_eq!(out.used, swaps);

        let out = swap_columns("SELECT u.email AS addr FROM users u", &swaps, &columns()).unwrap();
        assert_eq!(out.sql, "SELECT u.email_address AS addr FROM users u");

        let untouched = "select   id from users";
        assert_eq!(swap_columns(untouched, &swaps, &columns()).unwrap().sql, untouched);
    }

    #[test]
    fn ambiguous_unqualified_names_are_left_alone() {
        let swaps = [swap("users", "email", Some("email_address"))];
        let sql = "SELECT u.email, email FROM users u JOIN contacts c ON c.id = u.id";
        let out = swap_columns(sql, &swaps, &columns()).unwrap().sql;
        // contacts also has `email`, so only the qualified reference is switched.
        assert_eq!(out, "SELECT u.email_address AS email, email FROM users u JOIN contacts c ON c.id = u.id");
    }

    #[test]
    fn reports_references_that_cannot_be_switched() {
        let swaps = [swap("users", "email", None)];
        let out = swap_columns("SELECT email FROM users", &swaps, &columns()).unwrap();
        assert_eq!(out.unresolved, ["users.email"]);
    }

    #[test]
    fn renames_columns_in_expressions() {
        assert_eq!(
            rename_column_in_expr("email LIKE '%@%'", "email", "email_address").unwrap(),
            "email_address LIKE '%@%'"
        );
        let stripped = crate::sql::strip_wrapping_parens("((balance>=0))");
        assert_eq!(canonical_expr(stripped).unwrap(), canonical_expr("balance >= 0").unwrap());
    }

    #[test]
    fn parses_postgres_rendered_views() {
        let sql = " SELECT users.id,\n    users.email::text AS email\n   FROM users\n  WHERE users.active;";
        assert!(referenced_relations(sql).contains("users"));
    }
}
