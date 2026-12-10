//! View dependency discovery.
//!
//! A view's dependencies are the tables and views its SQL reads from. They decide ordering
//! (create a view after what it reads; drop it before) and which views must be recreated when
//! something they read changes shape.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use sqlparser::ast::{
    Expr, Ident, ObjectName, Query, Select, SelectItem, SelectItemQualifiedWildcardKind, SetExpr,
    TableFactor, Visit, VisitMut, Visitor, VisitorMut, visit_expressions, visit_expressions_mut,
    visit_relations,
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

/// Tables an expression's subqueries read (`(SELECT s.id FROM statuses s ...)` reads `statuses`),
/// named without a schema (ruin manages one), other than its own CTEs and table functions.
/// Unparseable expressions yield none.
pub fn expression_tables(expr: &str) -> BTreeSet<String> {
    #[derive(Default)]
    struct Tables {
        named: BTreeSet<String>,
        ctes: BTreeSet<String>,
    }
    impl Visitor for Tables {
        type Break = ();
        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
            for cte in query.with.iter().flat_map(|w| &w.cte_tables) {
                self.ctes.insert(cte.alias.name.value.clone());
            }
            ControlFlow::Continue(())
        }
        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
            if let TableFactor::Table { name, args: None, .. } = factor
                && let [part] = name.0.as_slice()
                && let Some(ident) = part.as_ident()
            {
                self.named.insert(ident.value.clone());
            }
            ControlFlow::Continue(())
        }
    }
    let dialects: [&dyn ParserDialect; 4] =
        [&GenericDialect {}, &PostgreSqlDialect {}, &SQLiteDialect {}, &MySqlDialect {}];
    for dialect in dialects {
        let Ok(parsed) = Parser::new(dialect).try_with_sql(expr).and_then(|mut p| p.parse_expr()) else {
            continue;
        };
        let mut tables = Tables::default();
        let _ = parsed.visit(&mut tables);
        return tables.named.into_iter().filter(|t| !tables.ctes.contains(t)).collect();
    }
    BTreeSet::new()
}

/// Columns of `table` an expression mentions: unqualified, or qualified with the table's name
/// (`orders.status`), not with another table or alias (`s.code` in a lookup subquery).
/// Unparseable expressions yield none.
pub fn referenced_columns_of(expr: &str, table: &str) -> BTreeSet<String> {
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
                Expr::CompoundIdentifier(parts)
                    if parts.len() >= 2 && parts[parts.len() - 2].value.eq_ignore_ascii_case(table) =>
                {
                    names.insert(parts[parts.len() - 1].value.clone());
                }
                _ => {}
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

/// Strips `table.` from column references qualified with `table` (`p.price` → `price`), so an
/// expression over one row can be used where the table name is not in scope (trigger bodies).
/// Expressions without such references come back unchanged. `None` if unparseable.
pub fn unqualify_table(expr: &str, table: &str) -> Option<String> {
    let dialects: [&dyn ParserDialect; 3] = [&PostgreSqlDialect {}, &GenericDialect {}, &SQLiteDialect {}];
    let mut parsed = dialects
        .iter()
        .find_map(|d| Parser::new(*d).try_with_sql(expr).and_then(|mut p| p.parse_expr()).ok())?;
    let mut changed = false;
    let _ = visit_expressions_mut(&mut parsed, |e: &mut Expr| {
        if let Expr::CompoundIdentifier(parts) = e
            && parts.len() == 2
            && parts[0].value.eq_ignore_ascii_case(table)
        {
            *e = Expr::Identifier(parts[1].clone());
            changed = true;
        }
        ControlFlow::<()>::Continue(())
    });
    Some(if changed { parsed.to_string() } else { expr.to_string() })
}

/// What a view's query reads, for checking it against a schema.
#[derive(Debug, Default)]
struct ViewRefs {
    /// Every relation named, lowercased.
    relations: BTreeSet<String>,
    /// Alias (or table name) → tables it stands for, across every SELECT, lowercased.
    aliases: BTreeMap<String, BTreeSet<String>>,
    /// Names the query itself defines: output aliases, CTE and derived-table names and columns.
    defined: BTreeSet<String>,
    /// Reads something other than plain tables (a derived table or table function), so
    /// unqualified names cannot be checked.
    opaque: bool,
    qualified: Vec<(String, String)>,
    unqualified: Vec<String>,
    /// Double-quoted unqualified names (not checked, but they may be columns).
    quoted: Vec<String>,
    /// Tables read with `*` or `t.*`, lowercased.
    wildcards: BTreeSet<String>,
}

impl Visitor for ViewRefs {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        if let Some(with) = &query.with {
            for cte in &with.cte_tables {
                self.defined.insert(cte.alias.name.value.to_lowercase());
                self.defined.extend(cte.alias.columns.iter().map(|c| c.name.value.to_lowercase()));
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        let scope = scope(select);
        for (alias, table) in &scope {
            self.aliases.entry(alias.clone()).or_default().insert(table.to_lowercase());
        }
        for item in &select.projection {
            match item {
                SelectItem::ExprWithAlias { alias, .. } => {
                    self.defined.insert(alias.value.to_lowercase());
                }
                SelectItem::Wildcard(_) => self.wildcards.extend(scope.values().map(|t| t.to_lowercase())),
                SelectItem::QualifiedWildcard(SelectItemQualifiedWildcardKind::ObjectName(name), _) => {
                    if let Some(table) = name
                        .0
                        .last()
                        .and_then(|p| p.as_ident())
                        .and_then(|q| scope.get(&q.value.to_lowercase()))
                    {
                        self.wildcards.insert(table.to_lowercase());
                    }
                }
                _ => {}
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        match factor {
            TableFactor::Table { alias, args: None, .. } => {
                if let Some(alias) = alias {
                    self.defined.extend(alias.columns.iter().map(|c| c.name.value.to_lowercase()));
                }
            }
            _ => self.opaque = true,
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_relation(&mut self, relation: &ObjectName) -> ControlFlow<()> {
        if let Some(ident) = relation.0.last().and_then(|part| part.as_ident()) {
            self.relations.insert(ident.value.to_lowercase());
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        match expr {
            // A double-quoted name SQLite may take as a string literal: not checked.
            Expr::Identifier(id) if id.quote_style == Some('"') => self.quoted.push(id.value.clone()),
            Expr::Identifier(id) => self.unqualified.push(id.value.clone()),
            Expr::CompoundIdentifier(parts) if parts.len() >= 2 => self
                .qualified
                .push((parts[parts.len() - 2].value.to_lowercase(), parts[parts.len() - 1].value.clone())),
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

fn view_refs(sql: &str) -> Option<ViewRefs> {
    let dialects: [&dyn ParserDialect; 4] =
        [&PostgreSqlDialect {}, &GenericDialect {}, &SQLiteDialect {}, &MySqlDialect {}];
    let statements = dialects.iter().find_map(|d| Parser::parse_sql(*d, sql).ok())?;
    let mut refs = ViewRefs::default();
    let _ = Visit::visit(&statements, &mut refs);
    Some(refs)
}

/// Tables a view reads with `*` or `t.*` (lowercased), whose output columns follow the table's.
pub fn wildcard_tables(sql: &str) -> BTreeSet<String> {
    view_refs(sql).map(|r| r.wildcards).unwrap_or_default()
}

/// Whether a view may read `column` (of any table): it names it, selects `*`, or cannot be
/// parsed. False only when it certainly does not.
pub fn may_read_column(sql: &str, column: &str) -> bool {
    let Some(refs) = view_refs(sql) else { return true };
    !refs.wildcards.is_empty()
        || refs.unqualified.iter().chain(&refs.quoted).any(|c| c.eq_ignore_ascii_case(column))
        || refs.qualified.iter().any(|(_, c)| c.eq_ignore_ascii_case(column))
}

/// Whether a view may read `table`'s `column`: it names the column unqualified, or qualified by
/// `table` or an alias of it, or selects `*` from it, or cannot be parsed. False only when it
/// certainly does not (`o.email` is not `users.email`).
pub fn may_read_column_of(sql: &str, table: &str, column: &str) -> bool {
    let Some(refs) = view_refs(sql) else { return true };
    let table = table.to_lowercase();
    refs.wildcards.contains(&table)
        || refs.unqualified.iter().chain(&refs.quoted).any(|c| c.eq_ignore_ascii_case(column))
        || refs.qualified.iter().any(|(q, c)| {
            c.eq_ignore_ascii_case(column) && refs.aliases.get(q).is_none_or(|tables| tables.contains(&table))
        })
}

/// Column references in a view that no table it reads has, as `table.column` (or the bare name
/// when unqualified). Conservative: only references that certainly resolve to tables of
/// `schema` are checked, so views over other views, derived tables or functions are checked
/// only where qualified. Unparseable SQL yields none.
pub fn unknown_columns(sql: &str, schema: &Schema) -> Vec<String> {
    let Some(refs) = view_refs(sql) else { return Vec::new() };
    let table = |name: &str| schema.tables.values().find(|t| t.name.eq_ignore_ascii_case(name));
    let has = |t: &crate::schema::Table, c: &str| t.columns.keys().any(|k| k.eq_ignore_ascii_case(c));
    let mut unknown = BTreeSet::new();
    for (qualifier, column) in &refs.qualified {
        let Some(tables) = refs.aliases.get(qualifier) else { continue };
        let resolved: Option<Vec<_>> = tables.iter().map(|t| table(t)).collect();
        if let Some(resolved) = resolved
            && !resolved.is_empty()
            && !resolved.iter().any(|t| has(t, column))
        {
            unknown.insert(format!("{}.{column}", resolved[0].name));
        }
    }
    let plain: Option<Vec<_>> = refs.relations.iter().map(|r| table(r)).collect();
    if let Some(plain) = plain
        && !plain.is_empty()
        && !refs.opaque
    {
        const BUILTINS: &[&str] = &[
            "current_date",
            "current_time",
            "current_timestamp",
            "localtime",
            "localtimestamp",
            "current_user",
            "session_user",
            "user",
            "true",
            "false",
            "null",
        ];
        for column in &refs.unqualified {
            let lower = column.to_lowercase();
            if refs.defined.contains(&lower)
                || refs.aliases.contains_key(&lower)
                || BUILTINS.contains(&lower.as_str())
                || plain.iter().any(|t| has(t, column))
            {
                continue;
            }
            unknown.insert(match plain.as_slice() {
                [only] => format!("{}.{column}", only.name),
                _ => column.clone(),
            });
        }
    }
    unknown.into_iter().collect()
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
    let mut swapper =
        Swapper { swaps, columns, unresolved: Vec::new(), used: BTreeSet::new(), ambiguous: BTreeSet::new() };
    let _ = VisitMut::visit(&mut statements, &mut swapper);
    let mut unresolved = swapper.unresolved;
    unresolved.sort();
    unresolved.dedup();
    let ambiguous = swapper.ambiguous.into_iter().collect();
    let used: Vec<ColumnSwap> = swapper.used.into_iter().collect();
    // Untouched views keep their original text (re-rendering would reformat them).
    let sql = if used.is_empty() {
        sql.to_string()
    } else {
        statements.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ")
    };
    Some(Swapped { sql, unresolved, used, ambiguous })
}

/// The outcome of [`swap_columns`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Swapped {
    pub sql: String,
    /// `table.column` references with nothing to switch to.
    pub unresolved: Vec<String>,
    /// Swaps that were applied.
    pub used: Vec<ColumnSwap>,
    /// Unqualified references to a swapped column that another table in scope also has: left
    /// alone, they would silently read that other table's column.
    pub ambiguous: Vec<ColumnSwap>,
}

struct Swapper<'a> {
    swaps: &'a [ColumnSwap],
    columns: &'a BTreeMap<String, Vec<String>>,
    unresolved: Vec<String>,
    used: BTreeSet<ColumnSwap>,
    ambiguous: BTreeSet<ColumnSwap>,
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

    /// An unqualified reference to a swapped column that is ambiguous in `scope`.
    fn ambiguous_swap(&self, expr: &Expr, scope: &BTreeMap<String, String>) -> Option<ColumnSwap> {
        let Expr::Identifier(column) = expr else { return None };
        if self.resolve(expr, scope).is_some() {
            return None;
        }
        scope
            .values()
            .find_map(|t| {
                self.swaps.iter().find(|s| s.table == *t && s.old.eq_ignore_ascii_case(&column.value))
            })
            .cloned()
    }

    fn rewrite(&mut self, expr: &mut Expr, scope: &BTreeMap<String, String>) {
        if let Some(swap) = self.ambiguous_swap(expr, scope) {
            self.ambiguous.insert(swap);
            return;
        }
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

/// One output column of a view: its name as the engine stores it (unquoted names folded to
/// lower case), its expression, and the columns of `schema` its column references resolve to
/// (`None` if any does not resolve to exactly one table column).
struct OutputColumn<'s> {
    name: String,
    expr: String,
    /// The expression is a column reference.
    column: bool,
    reads: Option<Vec<(&'s str, &'s crate::schema::Column)>>,
}

/// A view's output columns, or `None` where they can't be told for certain: anything but one
/// plain `SELECT` with an explicit column list (no `*`, CTEs or set operations), or an
/// unnamed expression other than a column reference (the engine names those itself).
fn output_columns<'s>(sql: &str, schema: &'s Schema) -> Option<Vec<OutputColumn<'s>>> {
    let dialects: [&dyn ParserDialect; 4] =
        [&PostgreSqlDialect {}, &GenericDialect {}, &SQLiteDialect {}, &MySqlDialect {}];
    let statements = dialects.iter().find_map(|d| Parser::parse_sql(*d, sql).ok())?;
    let [sqlparser::ast::Statement::Query(query)] = statements.as_slice() else { return None };
    if query.with.is_some() {
        return None;
    }
    let SetExpr::Select(select) = query.body.as_ref() else { return None };
    let scope = scope(select);
    let table = |name: &str| schema.tables.values().find(|t| t.name.eq_ignore_ascii_case(name));
    let column_of = |t: &'s crate::schema::Table, c: &str| {
        t.columns.values().find(|k| k.name.eq_ignore_ascii_case(c)).map(|k| (t.name.as_str(), k))
    };
    let resolve = |expr: &Expr| -> Option<(&'s str, &'s crate::schema::Column)> {
        match expr {
            Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
                let t = scope.get(&parts[parts.len() - 2].value.to_lowercase())?;
                column_of(table(t)?, &parts[parts.len() - 1].value)
            }
            Expr::Identifier(id) => {
                let mut owners =
                    scope.values().filter_map(|t| table(t).and_then(|t| column_of(t, &id.value)));
                let only = owners.next()?;
                owners.next().is_none().then_some(only)
            }
            _ => None,
        }
    };
    let stored =
        |id: &Ident| if id.quote_style.is_some() { id.value.clone() } else { id.value.to_lowercase() };
    let mut out = Vec::new();
    for item in &select.projection {
        let (expr, name) = match item {
            SelectItem::ExprWithAlias { expr, alias } => (expr, stored(alias)),
            SelectItem::UnnamedExpr(expr @ Expr::Identifier(id)) => (expr, stored(id)),
            SelectItem::UnnamedExpr(expr @ Expr::CompoundIdentifier(parts)) => {
                (expr, stored(parts.last().expect("compound")))
            }
            _ => return None,
        };
        let mut reads = Some(Vec::new());
        let _ = visit_expressions(expr, |e: &Expr| {
            if matches!(e, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
                match (resolve(e), reads.as_mut()) {
                    (Some(column), Some(r)) => r.push(column),
                    _ => reads = None,
                }
            }
            ControlFlow::<()>::Continue(())
        });
        let column = matches!(expr, Expr::Identifier(_) | Expr::CompoundIdentifier(_));
        out.push(OutputColumn { name, expr: expr.to_string(), column, reads });
    }
    Some(out)
}

/// Whether a view changed from `old_sql` (over `old_schema`) to `new_sql` (over `new_schema`)
/// keeps its existing output columns in name, type and order, with any new ones appended: the
/// change Postgres's `CREATE OR REPLACE VIEW` accepts (see docs/design/view-switching.md).
/// Conservative: each kept column must be a column reference to a column of the same type
/// (`same_type`) and collation, or the same expression over columns of the same types and
/// collations, and both views plain `SELECT`s with explicit column lists over tables of the
/// schemas. Collations come from `old_schema` (the current state, [`Schema::collations`]): a
/// column it doesn't have is new, made with its type's default collation.
pub fn keeps_output_columns(
    old_sql: &str,
    old_schema: &Schema,
    new_sql: &str,
    new_schema: &Schema,
    same_type: impl Fn(&crate::schema::Column, &crate::schema::Column) -> bool,
) -> bool {
    let (Some(old), Some(new)) = (output_columns(old_sql, old_schema), output_columns(new_sql, new_schema))
    else {
        return false;
    };
    let collation = |table: &str, column: &str| {
        old_schema.collations.get(table).and_then(|cols| cols.get(column)).map(String::as_str)
    };
    old.len() <= new.len()
        && old.iter().zip(&new).all(|(o, n)| {
            let (Some(or), Some(nr)) = (&o.reads, &n.reads) else { return false };
            o.name == n.name
                && (o.column && n.column || o.expr == n.expr)
                && or.len() == nr.len()
                && or.iter().zip(nr).all(|((ta, a), (tb, b))| {
                    same_type(a, b) && collation(ta, &a.name) == collation(tb, &b.name)
                })
        })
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
    fn columns_of_a_table_skip_other_qualifiers() {
        let cols = |e: &str| referenced_columns_of(e, "orders").into_iter().collect::<Vec<_>>();
        assert_eq!(cols("(SELECT s.id FROM statuses s WHERE s.code = orders.status)"), ["status"]);
        assert_eq!(cols("price * 100"), ["price"]);
    }

    #[test]
    fn expressions_name_the_tables_they_read() {
        let tables = |e: &str| expression_tables(e).into_iter().collect::<Vec<_>>();
        assert_eq!(tables("(SELECT s.id FROM statuses s WHERE s.code = orders.status)"), ["statuses"]);
        assert_eq!(tables("ROUND(p.price * 100)"), Vec::<String>::new());
        assert_eq!(
            tables("(WITH c AS (SELECT code FROM codes) SELECT count(*) FROM c, generate_series(1, 2))"),
            ["codes"]
        );
    }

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
        let out = swap_columns(sql, &swaps, &columns()).unwrap();
        // contacts also has `email`, so only the qualified reference is switched, and the
        // unqualified one is reported: it would now read contacts.email.
        assert_eq!(
            out.sql,
            "SELECT u.email_address AS email, email FROM users u JOIN contacts c ON c.id = u.id"
        );
        assert_eq!(out.ambiguous, swaps);
    }

    fn schema() -> Schema {
        let mut schema = Schema::default();
        for (name, cols) in columns() {
            let mut table = crate::schema::Table::new(&name);
            for c in cols {
                table.columns.insert(
                    c.clone(),
                    crate::schema::Column::new(c, crate::types::LogicalType::Int { bits: 32 }),
                );
            }
            schema.tables.insert(name, table);
        }
        schema
    }

    #[test]
    fn finds_columns_no_table_has() {
        let s = schema();
        assert_eq!(unknown_columns("SELECT id, email FROM users", &s), ["users.email"]);
        assert_eq!(
            unknown_columns("SELECT u.id, u.nope FROM users u JOIN contacts c ON c.id = u.id", &s),
            ["users.nope"]
        );
        // Aliases, qualified names and anything not certainly a table column are fine.
        assert!(unknown_columns("SELECT id AS n FROM users ORDER BY n", &s).is_empty());
        assert!(unknown_columns("SELECT c.email FROM users u JOIN contacts c ON c.id = u.id", &s).is_empty());
        assert!(unknown_columns("WITH x AS (SELECT id FROM users) SELECT whatever FROM x", &s).is_empty());
        assert!(unknown_columns("SELECT CURRENT_TIMESTAMP AS now, id FROM users", &s).is_empty());
    }

    #[test]
    fn finds_wildcard_tables() {
        assert_eq!(wildcard_tables("SELECT * FROM users").into_iter().collect::<Vec<_>>(), ["users"]);
        assert_eq!(
            wildcard_tables("SELECT c.*, u.id FROM users u JOIN contacts c ON c.id = u.id")
                .into_iter()
                .collect::<Vec<_>>(),
            ["contacts"]
        );
        assert!(wildcard_tables("SELECT id FROM users").is_empty());
    }

    #[test]
    fn strips_own_table_qualifiers() {
        let cols = vec!["price".to_string(), "cents".to_string()];
        assert_eq!(
            qualify_columns(&unqualify_table("ROUND(p.price * 100)", "p").unwrap(), "NEW", &cols).unwrap(),
            "ROUND(NEW.price * 100)"
        );
        assert_eq!(unqualify_table("lower(email)", "p").unwrap(), "lower(email)");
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

    fn typed(table: &str, cols: &[(&str, crate::types::LogicalType)]) -> Schema {
        let mut schema = Schema::default();
        let mut t = crate::schema::Table::new(table);
        for (name, ty) in cols {
            t.columns.insert(name.to_string(), crate::schema::Column::new(*name, ty.clone()));
        }
        schema.tables.insert(table.to_string(), t);
        schema
    }

    #[test]
    fn output_columns_kept_for_in_place_replace() {
        use crate::types::LogicalType::{Int, Varchar};
        let int = Int { bits: 32 };
        let v255 = Varchar { len: Some(255) };
        let old = typed("users", &[("id", int.clone()), ("email", v255.clone())]);
        let new =
            typed("users", &[("id", int.clone()), ("email", v255.clone()), ("email_address", v255.clone())]);
        let keeps =
            |a: &str, b: &str, new: &Schema| keeps_output_columns(a, &old, b, new, |x, y| x.ty == y.ty);

        // A switch: same names, types and order.
        assert!(keeps(
            "SELECT id, email AS email_address FROM users",
            "SELECT id, email_address FROM users",
            &new
        ));
        assert!(keeps(
            "SELECT u.id, u.email FROM users u",
            "SELECT u.id, u.email_address AS email FROM users u",
            &new
        ));
        // A new column appended, a filter changed, the same expression kept.
        assert!(keeps("SELECT id FROM users", "SELECT id, email_address FROM users WHERE id > 0", &new));
        assert!(keeps("SELECT id + 1 AS n FROM users", "SELECT id + 1 AS n FROM users WHERE id > 0", &new));

        // Renamed, reordered, removed, retyped: dropped and created.
        assert!(!keeps("SELECT id, email FROM users", "SELECT id, email_address FROM users", &new));
        assert!(!keeps("SELECT id, email FROM users", "SELECT email, id FROM users", &new));
        assert!(!keeps("SELECT id, email FROM users", "SELECT id FROM users", &new));
        let wider = typed("users", &[("id", int.clone()), ("email_address", Varchar { len: Some(300) })]);
        assert!(!keeps(
            "SELECT id, email AS email_address FROM users",
            "SELECT id, email_address FROM users",
            &wider
        ));
        // What can't be told for certain: `*`, unnamed expressions, set operations, other relations.
        assert!(!keeps("SELECT * FROM users", "SELECT * FROM users WHERE id > 0", &new));
        assert!(!keeps("SELECT lower(email) FROM users", "SELECT lower(email_address) FROM users", &new));
        assert!(!keeps("SELECT id FROM users UNION SELECT id FROM users", "SELECT id FROM users", &new));
        assert!(!keeps("SELECT id FROM other", "SELECT id FROM other WHERE id > 0", &new));
        assert!(!keeps("SELECT id + 1 AS n FROM users", "SELECT id + 2 AS n FROM users", &new));

        // A column with a collation other than its type's default switched to one without:
        // Postgres refuses to change a view column's collation in place.
        let mut collated = old.clone();
        collated.collations.insert("users".into(), BTreeMap::from([("email".to_string(), "C".to_string())]));
        let switch = |from: &Schema| {
            keeps_output_columns(
                "SELECT id, email AS email_address FROM users",
                from,
                "SELECT id, email_address FROM users",
                &new,
                |x, y| x.ty == y.ty,
            )
        };
        assert!(!switch(&collated));
        assert!(switch(&old));
    }

    #[test]
    fn columns_read_resolve_per_table() {
        let sql = "SELECT u.id, o.email FROM users u JOIN orders o ON o.user_id = u.id";
        assert!(!may_read_column_of(sql, "users", "email"));
        assert!(may_read_column_of(sql, "orders", "email"));
        // Unqualified, starred or unparseable: maybe.
        assert!(may_read_column_of(
            "SELECT email FROM users u JOIN orders o ON o.id = u.id",
            "users",
            "email"
        ));
        assert!(may_read_column_of("SELECT o.* FROM orders o", "orders", "email"));
        assert!(!may_read_column_of("SELECT o.* FROM orders o", "users", "email"));
        assert!(may_read_column_of("not sql at all", "users", "email"));
    }

    #[test]
    fn parses_postgres_rendered_views() {
        let sql = " SELECT users.id,\n    users.email::text AS email\n   FROM users\n  WHERE users.active;";
        assert!(referenced_relations(sql).contains("users"));
    }
}
