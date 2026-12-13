//! View dependency discovery.
//!
//! A view's dependencies are the tables and views its SQL reads from. They decide ordering
//! (create a view after what it reads; drop it before) and which views must be recreated when
//! something they read changes shape.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use sqlparser::ast::{
    DataType, Expr, Ident, ObjectName, Query, Select, SelectItem, SelectItemQualifiedWildcardKind, SetExpr,
    TableFactor, Visit, VisitMut, Visitor, VisitorMut, visit_expressions, visit_expressions_mut,
    visit_relations,
};
use sqlparser::dialect::{
    Dialect as ParserDialect, GenericDialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect,
};
use sqlparser::parser::Parser;

use crate::schema::Schema;
use crate::types::LogicalType;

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

/// Whether SQL (a view's query, or an expression) names the type `name` where a type goes: a
/// `CAST(... AS name)`, a `...::name` or a typed literal `name '...'` (arrays of it too). A
/// column or alias that happens to share the name doesn't count. Unparseable SQL counts when
/// it mentions the name at all, erring towards yes.
pub fn names_type(sql: &str, name: &str) -> bool {
    let mut found = false;
    let mut check = |e: &Expr| {
        let ty = match e {
            Expr::Cast { data_type, .. } => data_type,
            Expr::TypedString(t) => &t.data_type,
            _ => return ControlFlow::<()>::Continue(()),
        };
        if crate::optimizer::mentions_identifier(&ty.to_string(), name) {
            found = true;
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    };
    let dialects: [&dyn ParserDialect; 3] = [&PostgreSqlDialect {}, &GenericDialect {}, &MySqlDialect {}];
    for dialect in dialects {
        if let Ok(statements) = Parser::parse_sql(dialect, sql) {
            let _ = visit_expressions(&statements, &mut check);
            return found;
        }
        // The whole text: an expression followed by anything else isn't one.
        let whole = Parser::new(dialect).try_with_sql(sql).and_then(|mut p| {
            let expr = p.parse_expr()?;
            p.expect_token(&sqlparser::tokenizer::Token::EOF)?;
            Ok(expr)
        });
        if let Ok(expr) = whole {
            let _ = visit_expressions(&expr, &mut check);
            return found;
        }
    }
    crate::optimizer::mentions_identifier(sql, name)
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

/// Prefixes the row's references in an expression over a row of `table` with `qualifier`
/// (`email` -> `NEW.email`), for use inside trigger bodies. The expression is in stored form
/// (see [`crate::row_scope`]): inside a subquery a name qualified with `table` is the row's
/// (`orders.code` -> `NEW.code`), and one qualified with the subquery's own alias is left alone.
/// `None` if the expression cannot be parsed.
pub fn qualify_columns(expr: &str, table: &str, qualifier: &str, columns: &[String]) -> Option<String> {
    crate::row_scope::qualify_row(expr, &crate::row_scope::RowScope::stored(table, columns), qualifier).ok()
}

/// Strips `table.` from column references qualified with `table` (`p.price` -> `price`), so an
/// expression over one row can be used where the table name is not in scope (trigger bodies).
/// A name qualified with a subquery's alias or table is left alone. Without the schema this
/// cannot tell whether a subquery's table shadows a name; [`crate::row_scope::normalize_row`]
/// can. Expressions without such references come back unchanged. `None` if unparseable.
pub fn unqualify_table(expr: &str, table: &str) -> Option<String> {
    // Any name may be a column here: unqualified ones are left as they are either way.
    let columns: Vec<String> = referenced_columns(expr).into_iter().collect();
    crate::row_scope::normalize_row(expr, &crate::row_scope::RowScope::stored(table, &columns)).ok()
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
    /// Columns a `JOIN ... USING (...)` names: read from each side, unqualified.
    using: Vec<String>,
    /// A `NATURAL JOIN`: it reads whichever columns its tables share, so any of them.
    natural: bool,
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
        for join in select.from.iter().flat_map(|twj| &twj.joins) {
            use sqlparser::ast::{JoinConstraint, JoinOperator as J};
            let constraint = match &join.join_operator {
                J::Join(c)
                | J::Inner(c)
                | J::Left(c)
                | J::LeftOuter(c)
                | J::Right(c)
                | J::RightOuter(c)
                | J::FullOuter(c)
                | J::CrossJoin(c)
                | J::Semi(c)
                | J::LeftSemi(c)
                | J::RightSemi(c)
                | J::Anti(c)
                | J::LeftAnti(c)
                | J::RightAnti(c)
                | J::StraightJoin(c)
                | J::AsOf { constraint: c, .. } => c,
                _ => continue,
            };
            match constraint {
                JoinConstraint::Using(names) => self.using.extend(
                    names
                        .iter()
                        .filter_map(|n| n.0.last().and_then(|p| p.as_ident()).map(|i| i.value.clone())),
                ),
                JoinConstraint::Natural => self.natural = true,
                _ => {}
            }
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

/// Tables whose every column a view outputs: read with `*` or `t.*` in its output list (also
/// through derived tables and CTEs the `*` covers), or `TABLE t` (lowercased). Unlike
/// [`wildcard_tables`], a `*` inside a subquery of `WHERE` (`EXISTS (SELECT * ...)`) doesn't
/// count: only what decides the view's output columns does. `None` where the SQL doesn't parse.
pub fn output_wildcard_tables(sql: &str) -> Option<BTreeSet<String>> {
    let dialects: [&dyn ParserDialect; 4] =
        [&PostgreSqlDialect {}, &GenericDialect {}, &SQLiteDialect {}, &MySqlDialect {}];
    let statements = dialects.iter().find_map(|d| Parser::parse_sql(*d, sql).ok())?;
    let mut out = BTreeSet::new();
    for statement in &statements {
        if let sqlparser::ast::Statement::Query(query) = statement {
            query_wildcards(query, &BTreeMap::new(), &mut out, 0);
        }
    }
    Some(out)
}

/// The tables and views `sql` reads by an unqualified name, lowercased: not CTEs it defines, nor
/// names qualified with a schema (another schema's, which ruin doesn't manage). `None` where it
/// doesn't parse.
pub fn unqualified_relations(sql: &str) -> Option<BTreeSet<String>> {
    let dialects: [&dyn ParserDialect; 4] =
        [&PostgreSqlDialect {}, &GenericDialect {}, &SQLiteDialect {}, &MySqlDialect {}];
    let statements = dialects.iter().find_map(|d| Parser::parse_sql(*d, sql).ok())?;
    let mut names = BTreeSet::new();
    let _ = visit_relations(&statements, |relation: &ObjectName| {
        if let [part] = relation.0.as_slice()
            && let Some(ident) = part.as_ident()
        {
            names.insert(ident.value.to_lowercase());
        }
        ControlFlow::<()>::Continue(())
    });
    struct Ctes(BTreeSet<String>);
    impl Visitor for Ctes {
        type Break = ();
        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
            for cte in query.with.iter().flat_map(|w| &w.cte_tables) {
                self.0.insert(cte.alias.name.value.to_lowercase());
            }
            ControlFlow::Continue(())
        }
    }
    let mut ctes = Ctes(BTreeSet::new());
    let _ = Visit::visit(&statements, &mut ctes);
    Some(names.difference(&ctes.0).cloned().collect())
}

/// Whether `sql` has `name` as a word (any case, quoted or not, maybe schema-qualified): for
/// SQL the parser doesn't take, where a conservative answer is wanted.
pub fn names_word(sql: &str, name: &str) -> bool {
    sql.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$')).any(|w| w.eq_ignore_ascii_case(name))
}

fn query_wildcards<'q>(
    query: &'q Query,
    outer_ctes: &BTreeMap<String, &'q Query>,
    out: &mut BTreeSet<String>,
    depth: usize,
) {
    if depth > 16 {
        return;
    }
    let mut ctes = outer_ctes.clone();
    if let Some(with) = &query.with {
        for cte in &with.cte_tables {
            ctes.insert(cte.alias.name.value.to_lowercase(), &cte.query);
        }
    }
    body_wildcards(&query.body, &ctes, out, depth);
}

fn body_wildcards<'q>(
    body: &'q SetExpr,
    ctes: &BTreeMap<String, &'q Query>,
    out: &mut BTreeSet<String>,
    depth: usize,
) {
    // A relation the `*` covers: a table, or a CTE / derived table whose output it repeats.
    let covered = |name: &str, out: &mut BTreeSet<String>| match ctes.get(&name.to_lowercase()) {
        Some(cte) => query_wildcards(cte, ctes, out, depth + 1),
        None => {
            out.insert(name.to_lowercase());
        }
    };
    match body {
        SetExpr::Select(select) => {
            let factors: Vec<&TableFactor> = select
                .from
                .iter()
                .flat_map(|twj| std::iter::once(&twj.relation).chain(twj.joins.iter().map(|j| &j.relation)))
                .collect();
            let key = |f: &TableFactor| -> Option<String> {
                match f {
                    TableFactor::Table { name, alias, .. } => Some(
                        alias
                            .as_ref()
                            .map(|a| a.name.value.clone())
                            .or_else(|| name.0.last().and_then(|p| p.as_ident()).map(|i| i.value.clone()))?
                            .to_lowercase(),
                    ),
                    TableFactor::Derived { alias, .. } => alias.as_ref().map(|a| a.name.value.to_lowercase()),
                    _ => None,
                }
            };
            let expand = |f: &TableFactor, out: &mut BTreeSet<String>| match f {
                TableFactor::Table { name, .. } => {
                    if let Some(t) = name.0.last().and_then(|p| p.as_ident()) {
                        covered(&t.value, out);
                    }
                }
                TableFactor::Derived { subquery, .. } => query_wildcards(subquery, ctes, out, depth + 1),
                _ => {}
            };
            for item in &select.projection {
                match item {
                    SelectItem::Wildcard(_) => {
                        for f in &factors {
                            expand(f, out);
                        }
                    }
                    SelectItem::QualifiedWildcard(SelectItemQualifiedWildcardKind::ObjectName(name), _) => {
                        let Some(q) = name.0.last().and_then(|p| p.as_ident()) else { continue };
                        let q = q.value.to_lowercase();
                        for f in factors.iter().filter(|f| key(f).as_deref() == Some(q.as_str())) {
                            expand(f, out);
                        }
                    }
                    _ => {}
                }
            }
        }
        SetExpr::SetOperation { left, right, .. } => {
            body_wildcards(left, ctes, out, depth);
            body_wildcards(right, ctes, out, depth);
        }
        SetExpr::Query(q) => query_wildcards(q, ctes, out, depth + 1),
        SetExpr::Table(t) => {
            if let Some(name) = &t.table_name {
                covered(name, out);
            }
        }
        _ => {}
    }
}

/// Whether a view may read `column` (of any table): it names it, selects `*`, or cannot be
/// parsed. False only when it certainly does not.
pub fn may_read_column(sql: &str, column: &str) -> bool {
    let Some(refs) = view_refs(sql) else { return true };
    !refs.wildcards.is_empty()
        || refs.natural
        || refs.using.iter().any(|c| c.eq_ignore_ascii_case(column))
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
        || refs.natural
        || refs.using.iter().any(|c| c.eq_ignore_ascii_case(column))
        || refs.unqualified.iter().chain(&refs.quoted).any(|c| c.eq_ignore_ascii_case(column))
        || refs.qualified.iter().any(|(q, c)| {
            c.eq_ignore_ascii_case(column) && refs.aliases.get(q).is_none_or(|tables| tables.contains(&table))
        })
}

/// Whether a view names `table`'s `column` outright (unqualified, qualified by `table` or an
/// alias of it, or in a `USING` list), or cannot be parsed. Unlike [`may_read_column_of`], a `*`
/// or a `NATURAL JOIN` doesn't count: those stand for the columns the table has when the view is
/// created, so they never read a column added after it (#85).
pub fn names_column_of(sql: &str, table: &str, column: &str) -> bool {
    let Some(refs) = view_refs(sql) else { return true };
    let table = table.to_lowercase();
    refs.using.iter().any(|c| c.eq_ignore_ascii_case(column))
        || refs.unqualified.iter().chain(&refs.quoted).any(|c| c.eq_ignore_ascii_case(column))
        || refs.qualified.iter().any(|(q, c)| {
            c.eq_ignore_ascii_case(column) && refs.aliases.get(q).is_none_or(|tables| tables.contains(&table))
        })
}

/// Column references in a view that no table or view it reads has, as `relation.column` (or the
/// bare name when unqualified). Conservative: only references that certainly resolve to tables
/// of `schema`, or to views of it whose output columns can be told ([`output_names`]), are
/// checked, so views over derived tables or functions are checked only where qualified.
/// Unparseable SQL yields none.
pub fn unknown_columns(sql: &str, schema: &Schema) -> Vec<String> {
    let Some(refs) = view_refs(sql) else { return Vec::new() };
    let relation = |name: &str| relation_columns(schema, name, 0);
    let has = |(_, cols): &(String, Vec<String>), c: &str| cols.iter().any(|k| k.eq_ignore_ascii_case(c));
    let mut unknown = BTreeSet::new();
    for (qualifier, column) in &refs.qualified {
        let Some(tables) = refs.aliases.get(qualifier) else { continue };
        let resolved: Option<Vec<_>> = tables.iter().map(|t| relation(t)).collect();
        if let Some(resolved) = resolved
            && !resolved.is_empty()
            && !resolved.iter().any(|t| has(t, column))
        {
            unknown.insert(format!("{}.{column}", resolved[0].0));
        }
    }
    let plain: Option<Vec<_>> = refs.relations.iter().map(|r| relation(r)).collect();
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
                [only] => format!("{}.{column}", only.0),
                _ => column.clone(),
            });
        }
    }
    unknown.into_iter().collect()
}

/// A table's columns, or a view's output columns where they can be told ([`output_names`]), by
/// the relation's name (any case), with the name as declared.
fn relation_columns(schema: &Schema, name: &str, depth: usize) -> Option<(String, Vec<String>)> {
    if let Some(t) = schema.tables.values().find(|t| t.name.eq_ignore_ascii_case(name)) {
        return Some((t.name.clone(), t.columns.keys().cloned().collect()));
    }
    let view = schema.views.values().find(|v| v.name.eq_ignore_ascii_case(name))?;
    // Views reading views: bounded, in case of a cycle.
    if depth > 16 {
        return None;
    }
    Some((view.name.clone(), output_names_at(&view.sql, schema, depth + 1)?))
}

/// The names of a view's output columns, where they can be told: a plain `SELECT` (or set
/// operation, named by its first `SELECT`) whose items are named (`AS`, or a column reference),
/// or `*` / `t.*` over tables and views whose columns can be told. `None` otherwise.
pub fn output_names(sql: &str, schema: &Schema) -> Option<Vec<String>> {
    output_names_at(sql, schema, 0)
}

fn output_names_at(sql: &str, schema: &Schema, depth: usize) -> Option<Vec<String>> {
    let dialects: [&dyn ParserDialect; 4] =
        [&PostgreSqlDialect {}, &GenericDialect {}, &SQLiteDialect {}, &MySqlDialect {}];
    let statements = dialects.iter().find_map(|d| Parser::parse_sql(*d, sql).ok())?;
    let [sqlparser::ast::Statement::Query(query)] = statements.as_slice() else { return None };
    if query.with.is_some() {
        return None;
    }
    let mut body = query.body.as_ref();
    while let SetExpr::SetOperation { left, .. } = body {
        body = left;
    }
    let SetExpr::Select(select) = body else { return None };
    let scope = scope(select);
    let mut names = Vec::new();
    for item in &select.projection {
        match item {
            SelectItem::ExprWithAlias { alias, .. } => names.push(alias.value.clone()),
            SelectItem::UnnamedExpr(expr) => names.push(reference_name(expr)?.value.clone()),
            SelectItem::Wildcard(_) => {
                // In FROM order.
                let factors = select.from.iter().flat_map(|twj| {
                    std::iter::once(&twj.relation).chain(twj.joins.iter().map(|j| &j.relation))
                });
                for factor in factors {
                    let TableFactor::Table { name, .. } = factor else { return None };
                    let table = name.0.last()?.as_ident()?;
                    names.extend(relation_columns(schema, &table.value, depth)?.1);
                }
            }
            SelectItem::QualifiedWildcard(SelectItemQualifiedWildcardKind::ObjectName(name), _) => {
                let q = name.0.last()?.as_ident()?;
                let table = scope.get(&q.value.to_lowercase())?;
                names.extend(relation_columns(schema, table, depth)?.1);
            }
            _ => return None,
        }
    }
    Some(names)
}

/// A column a view may reference that is absent at the current stage, and what to read instead
/// (`None`: nothing can stand in for it).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ColumnSwap {
    pub table: String,
    pub old: String,
    pub new: Option<StandIn>,
}

/// What a view reads in place of a column absent at the current stage, giving the same value
/// row for row (see docs/design/view-switching.md, "Derived expressions").
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum StandIn {
    /// The other column of a plain copy (`email` for `email_address`).
    Column(String),
    /// An expression over one row of the table (`using`, `reverse`), cast to `ty`, the declared
    /// type of the column it stands in for: `CAST((cents / 100.0) AS numeric(10,2))`. Its
    /// references to the row are qualified with the name the view reads the table by.
    Expr { sql: String, ty: LogicalType },
}

impl StandIn {
    /// The column, for a plain copy.
    pub fn column(&self) -> Option<&str> {
        match self {
            StandIn::Column(c) => Some(c),
            StandIn::Expr { .. } => None,
        }
    }
}

/// The placeholder type of a derived expression's cast, `i` indexing [`View::casts`]
/// (`crate::schema::View`).
fn cast_placeholder(i: usize) -> String {
    format!("ruin_cast_{i}")
}

fn placeholder_index(data_type: &DataType) -> Option<usize> {
    let DataType::Custom(name, args) = data_type else { return None };
    let [part] = name.0.as_slice() else { return None };
    let ident = part.as_ident()?;
    if !args.is_empty() || ident.quote_style.is_some() {
        return None;
    }
    ident.value.strip_prefix("ruin_cast_")?.parse().ok()
}

/// Rewrites a view so it reads stand-ins instead of absent columns, keeping its output names: a
/// bare `email` in a select list becomes `email_address AS email`, so readers of the view are
/// unaffected. A stand-in expression goes in cast, with its cast recorded in
/// [`Swapped::casts`] (see [`crate::schema::View::casts`]). `columns` lists each table's columns,
/// to tell whether an unqualified name is ambiguous and to resolve a stand-in expression's names.
/// Returns the new SQL and the references that could not be switched, or `None` if the SQL
/// cannot be parsed.
pub fn swap_columns(
    sql: &str,
    swaps: &[ColumnSwap],
    columns: &BTreeMap<String, Vec<String>>,
) -> Option<Swapped> {
    let dialects: [&dyn ParserDialect; 3] = [&PostgreSqlDialect {}, &GenericDialect {}, &SQLiteDialect {}];
    let mut statements = dialects.iter().find_map(|d| Parser::parse_sql(*d, sql).ok())?;
    let mut swapper = Swapper {
        swaps,
        columns,
        unresolved: Vec::new(),
        used: BTreeSet::new(),
        ambiguous: BTreeSet::new(),
        casts: Vec::new(),
        errors: Vec::new(),
        projected: BTreeSet::new(),
    };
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
    let projected = swapper.projected.into_iter().collect();
    Some(Swapped {
        sql,
        unresolved,
        used,
        ambiguous,
        casts: swapper.casts,
        errors: swapper.errors,
        projected,
    })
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
    /// The casts of the stand-in expressions put in, by placeholder index.
    pub casts: Vec<crate::schema::ViewCast>,
    /// Stand-in expressions that could not be put in (their names don't resolve).
    pub errors: Vec<String>,
    /// Swaps read in a select list: what the view outputs (not only filters or sorts by).
    pub projected: Vec<ColumnSwap>,
}

struct Swapper<'a> {
    swaps: &'a [ColumnSwap],
    columns: &'a BTreeMap<String, Vec<String>>,
    unresolved: Vec<String>,
    used: BTreeSet<ColumnSwap>,
    ambiguous: BTreeSet<ColumnSwap>,
    casts: Vec<crate::schema::ViewCast>,
    errors: Vec<String>,
    projected: BTreeSet<ColumnSwap>,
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

/// Like [`scope`], with the name each table is referred to by as written.
fn written_scope(select: &Select) -> BTreeMap<String, Ident> {
    let mut scope = BTreeMap::new();
    let factors = select
        .from
        .iter()
        .flat_map(|twj| std::iter::once(&twj.relation).chain(twj.joins.iter().map(|j| &j.relation)));
    for factor in factors {
        if let TableFactor::Table { name, alias, .. } = factor
            && let Some(table) = name.0.last().and_then(|p| p.as_ident())
        {
            let key = alias.as_ref().map_or(table, |a| &a.name);
            scope.insert(key.value.to_lowercase(), key.clone());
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

/// The scope a reference is resolved in: the tables by the name the select refers to them with,
/// and that name as written.
struct Scope {
    tables: BTreeMap<String, String>,
    written: BTreeMap<String, Ident>,
}

impl Swapper<'_> {
    /// The swap an expression refers to, if it is a reference to a swapped column, and the key
    /// (alias or table name, lowercased) of the table it resolves through.
    fn resolve(&self, expr: &Expr, scope: &Scope) -> Option<(&ColumnSwap, String)> {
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
                let key = q.value.to_lowercase();
                let table = scope.tables.get(&key)?;
                self.swaps.iter().find(|s| matches(s, table)).map(|s| (s, key))
            }
            None => {
                // Unqualified: only when exactly one table in scope could own the name.
                let mut owners = scope
                    .tables
                    .iter()
                    .filter_map(|(k, t)| self.swaps.iter().find(|s| matches(s, t)).map(|s| (s, k.clone())));
                let (swap, key) = owners.next()?;
                let ambiguous = owners.next().is_some()
                    || scope.tables.values().any(|t| {
                        *t != swap.table
                            && self.columns.get(t).is_some_and(|cols| {
                                cols.iter().any(|c| c.eq_ignore_ascii_case(&column.value))
                            })
                    });
                (!ambiguous).then_some((swap, key))
            }
        }
    }

    /// An unqualified reference to a swapped column that is ambiguous in `scope`.
    fn ambiguous_swap(&self, expr: &Expr, scope: &Scope) -> Option<ColumnSwap> {
        let Expr::Identifier(column) = expr else { return None };
        if self.resolve(expr, scope).is_some() {
            return None;
        }
        scope
            .tables
            .values()
            .find_map(|t| {
                self.swaps.iter().find(|s| s.table == *t && s.old.eq_ignore_ascii_case(&column.value))
            })
            .cloned()
    }

    /// The expression standing in for `swap.old`, the table read through `key` in `scope`.
    fn stand_in(&mut self, swap: &ColumnSwap, key: &str, scope: &Scope) -> Option<Expr> {
        let StandIn::Expr { sql, ty } = swap.new.as_ref()? else { return None };
        let qualifier = scope.written.get(key).map_or_else(|| Ident::new(&swap.table), Clone::clone);
        let row: Vec<String> = self.columns.get(&swap.table).cloned().unwrap_or_default();
        let lookup = |name: &str| {
            self.columns
                .get(name)
                .or_else(|| self.columns.iter().find(|(t, _)| t.eq_ignore_ascii_case(name)).map(|(_, c)| c))
                .cloned()
        };
        let row_scope =
            crate::row_scope::RowScope { table: &swap.table, columns: &row, tables: Some(&lookup) };
        let built = crate::row_scope::row_columns_in(sql, &row_scope).and_then(|reads| {
            let freed = free_qualifier(sql, &qualifier.value, &swap.table)
                .ok_or_else(|| "cannot be parsed".to_string())?;
            let qualified = crate::row_scope::qualify_row(&freed, &row_scope, &qualifier.to_string())?;
            Ok((reads, qualified))
        });
        let (reads, qualified) = match built {
            Ok(built) => built,
            Err(e) => {
                self.errors.push(format!("{} (standing in for {}.{}): {e}", sql, swap.table, swap.old));
                return None;
            }
        };
        let text = format!("CAST(({qualified}) AS {})", cast_placeholder(self.casts.len()));
        let expr = parse_expr(&text)?;
        self.casts.push(crate::schema::ViewCast {
            ty: ty.clone(),
            table: swap.table.clone(),
            column: swap.old.clone(),
            reads: reads.into_iter().collect(),
        });
        Some(expr)
    }

    fn rewrite(&mut self, expr: &mut Expr, scope: &Scope) {
        if let Some(swap) = self.ambiguous_swap(expr, scope) {
            self.ambiguous.insert(swap);
            return;
        }
        let Some((swap, key)) = self.resolve(expr, scope).map(|(s, k)| (s.clone(), k)) else { return };
        match &swap.new {
            Some(StandIn::Column(new)) => match expr {
                Expr::Identifier(id) => id.value = new.clone(),
                Expr::CompoundIdentifier(parts) => parts.last_mut().expect("compound").value = new.clone(),
                _ => {}
            },
            Some(StandIn::Expr { .. }) => match self.stand_in(&swap, &key, scope) {
                Some(standin) => *expr = standin,
                None => return,
            },
            None => {
                self.unresolved.push(format!("{}.{}", swap.table, swap.old));
                return;
            }
        }
        self.used.insert(swap);
    }
}

/// `expr` (over a row of `row_table`) with every table its subqueries read by the name
/// `qualifier` read by another name instead (`_ruin_s`): once the row's columns are qualified
/// with `qualifier` (`s.status` for a view reading the table as `s`), a lookup's own `s`
/// (`FROM statuses s`) would capture them. Unchanged where `qualifier` is the row's table name,
/// which a subquery's references already resolve to the row by (`row_scope`).
fn free_qualifier(expr: &str, qualifier: &str, row_table: &str) -> Option<String> {
    struct Rename<'a> {
        qualifier: &'a str,
        fresh: String,
        changed: bool,
    }
    impl VisitorMut for Rename<'_> {
        type Break = ();
        fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
            let mut selects = Vec::new();
            selects_mut(&mut query.body, &mut selects);
            let mut taken = false;
            for ptr in selects {
                // SAFETY: distinct nodes of `query.body`, not otherwise touched meanwhile.
                let select = unsafe { &mut *ptr };
                let factors = select.from.iter_mut().flat_map(|twj| {
                    std::iter::once(&mut twj.relation).chain(twj.joins.iter_mut().map(|j| &mut j.relation))
                });
                for factor in factors {
                    let TableFactor::Table { name, alias, .. } = factor else { continue };
                    let key = match alias {
                        Some(a) => a.name.value.clone(),
                        None => name
                            .0
                            .last()
                            .and_then(|p| p.as_ident())
                            .map(|i| i.value.clone())
                            .unwrap_or_default(),
                    };
                    if !key.eq_ignore_ascii_case(self.qualifier) {
                        continue;
                    }
                    let fresh = Ident::new(&self.fresh);
                    match alias {
                        Some(a) => a.name = fresh,
                        None => {
                            *alias = Some(sqlparser::ast::TableAlias {
                                explicit: false,
                                name: fresh,
                                columns: Vec::new(),
                                at: None,
                            })
                        }
                    }
                    taken = true;
                }
            }
            if taken {
                self.changed = true;
                let (qualifier, fresh) = (self.qualifier, self.fresh.clone());
                let _ = visit_expressions_mut(query, |e: &mut Expr| {
                    if let Expr::CompoundIdentifier(parts) = e
                        && parts.len() >= 2
                    {
                        let at = parts.len() - 2;
                        if parts[at].value.eq_ignore_ascii_case(qualifier) {
                            parts[at] = Ident::new(&fresh);
                        }
                    }
                    ControlFlow::<()>::Continue(())
                });
            }
            ControlFlow::Continue(())
        }
    }
    if qualifier.eq_ignore_ascii_case(row_table) {
        return Some(expr.to_string());
    }
    let mut parsed = parse_expr(expr)?;
    // A name the expression doesn't use anywhere.
    let base = format!("_ruin_{}", qualifier.to_lowercase());
    let fresh = std::iter::once(base.clone())
        .chain((1..).map(|n| format!("{base}_{n}")))
        .find(|name| !names_word(expr, name))
        .expect("an unused name");
    let mut rename = Rename { qualifier, fresh, changed: false };
    let _ = VisitMut::visit(&mut parsed, &mut rename);
    Some(if rename.changed { parsed.to_string() } else { expr.to_string() })
}

fn parse_expr(text: &str) -> Option<Expr> {
    let dialects: [&dyn ParserDialect; 3] = [&PostgreSqlDialect {}, &GenericDialect {}, &SQLiteDialect {}];
    dialects.iter().find_map(|d| Parser::new(*d).try_with_sql(text).and_then(|mut p| p.parse_expr()).ok())
}

/// The name a column reference shows under.
fn reference_name(expr: &Expr) -> Option<&Ident> {
    match expr {
        Expr::Identifier(id) => Some(id),
        Expr::CompoundIdentifier(parts) => parts.last(),
        _ => None,
    }
}

impl VisitorMut for Swapper<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        let mut selects = Vec::new();
        selects_mut(&mut query.body, &mut selects);
        let mut query_scope = Scope { tables: BTreeMap::new(), written: BTreeMap::new() };
        for ptr in selects {
            // SAFETY: the pointers come from distinct nodes of `query.body`, which is not
            // otherwise touched while they are used.
            let select = unsafe { &mut *ptr };
            let scope = Scope { tables: scope(select), written: written_scope(select) };
            // Keep output names: `email` -> `email_address AS email`. And `email AS email`, a
            // final-shape `email_address AS email` read at a stage before `email_address`
            // exists, goes back to plain `email`: the view as it was before the feature.
            let mut unalias = Vec::new();
            let mut projected = Vec::new();
            for item in &select.projection {
                if let SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } = item {
                    let _ = visit_expressions(expr, |e: &Expr| {
                        if let Some((swap, _)) = self.resolve(e, &scope) {
                            projected.push(swap.clone());
                        }
                        ControlFlow::<()>::Continue(())
                    });
                }
            }
            self.projected.extend(projected);
            for (i, item) in select.projection.iter_mut().enumerate() {
                match item {
                    SelectItem::UnnamedExpr(expr) => {
                        if let Some((swap, _)) = self.resolve(expr, &scope)
                            && swap.new.is_some()
                        {
                            let name =
                                reference_name(expr).expect("resolve only matches identifiers").clone();
                            *item = SelectItem::ExprWithAlias { expr: expr.clone(), alias: name };
                        }
                    }
                    SelectItem::ExprWithAlias { expr, .. } => {
                        if let Some((swap, _)) = self.resolve(expr, &scope)
                            && matches!(swap.new, Some(StandIn::Column(_)))
                        {
                            unalias.push(i);
                        }
                    }
                    _ => {}
                }
            }
            let _ = visit_expressions_mut(select, |e: &mut Expr| {
                self.rewrite(e, &scope);
                ControlFlow::<()>::Continue(())
            });
            for i in unalias {
                if let SelectItem::ExprWithAlias { expr, alias } = &select.projection[i]
                    && reference_name(expr)
                        .is_some_and(|n| n.value == alias.value && n.quote_style == alias.quote_style)
                {
                    select.projection[i] = SelectItem::UnnamedExpr(expr.clone());
                }
            }
            query_scope.tables.extend(scope.tables);
            query_scope.written.extend(scope.written);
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

/// How an engine spells a derived stand-in's cast: the stand-in (in parentheses), the declared
/// type of the column it stands in for and that column's collation (`None`: its type's default)
/// give the expression to read, or `None` to read the stand-in bare (`Dialect::view_cast`).
pub type CastStandIn<'a> = &'a dyn Fn(&str, &LogicalType, Option<&str>) -> Option<String>;

/// Renders the casts of derived stand-ins ([`crate::schema::View::casts`]) for an engine and
/// empties them. `cast` spells each (see [`CastStandIn`]); where it gives `None`, the stand-in
/// goes in bare (in parentheses). Collations come from `current` ([`Schema::collations`]): a
/// column it doesn't have (one not made yet) has its type's default. An error names a view whose
/// casts can't be rendered.
pub fn render_casts(schema: &mut Schema, current: &Schema, cast: CastStandIn) -> Result<(), String> {
    let collation =
        |table: &str, column: &str| current.collations.get(table).and_then(|cols| cols.get(column)).cloned();
    for view in schema.views.values_mut().filter(|v| !v.casts.is_empty()) {
        let casts = std::mem::take(&mut view.casts);
        let dialects: [&dyn ParserDialect; 3] =
            [&PostgreSqlDialect {}, &GenericDialect {}, &SQLiteDialect {}];
        let failed = |why: &str| {
            format!("internal: view {}: cannot render its derived casts ({why}): {}", view.name, view.sql)
        };
        let Some(mut statements) = dialects.iter().find_map(|d| Parser::parse_sql(*d, &view.sql).ok()) else {
            return Err(failed("its SQL does not parse"));
        };
        let mut problem = None;
        let _ = visit_expressions_mut(&mut statements, |e: &mut Expr| {
            let Expr::Cast { expr: inner, data_type, .. } = e else { return ControlFlow::Continue(()) };
            let Some(i) = placeholder_index(data_type) else { return ControlFlow::Continue(()) };
            let Some(spec) = casts.get(i) else {
                problem = Some(format!("no cast {i}"));
                return ControlFlow::Break(());
            };
            let inner = match &**inner {
                nested @ Expr::Nested(_) => nested.clone(),
                other => Expr::Nested(Box::new(other.clone())),
            };
            let column_collation = collation(&spec.table, &spec.column);
            *e = match cast(&inner.to_string(), &spec.ty, column_collation.as_deref()) {
                None => inner,
                Some(text) => match parse_expr(&text) {
                    Some(e) => e,
                    None => {
                        problem = Some(format!("`{text}` does not parse"));
                        return ControlFlow::Break(());
                    }
                },
            };
            ControlFlow::Continue(())
        });
        if let Some(why) = problem {
            return Err(failed(&why));
        }
        view.sql = statements.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ");
    }
    Ok(())
}

/// `CAST(expr AS rendered)`, where `rendered` spells `ty`; a string type also gets an explicit
/// `COLLATE`, the collation of the column the stand-in stands in for (`None`: `"default"`): a
/// cast keeps its input's collation (which a lookup's columns can decide too), and Postgres
/// refuses to change a view column's collation in place. Postgres's [`CastStandIn`].
pub fn collated_cast(expr: &str, rendered: &str, ty: &LogicalType, collation: Option<&str>) -> String {
    let collatable = matches!(ty, LogicalType::Text | LogicalType::Varchar { .. } | LogicalType::Char { .. });
    let collate = match collation {
        _ if !collatable => String::new(),
        Some(c) => format!(" COLLATE \"{}\"", c.replace('"', "\"\"")),
        None => " COLLATE \"default\"".to_string(),
    };
    format!("CAST({expr} AS {rendered}){collate}")
}

/// A view's SQL with its derived casts rendered (see [`render_casts`]), collations taken as
/// their types' defaults.
pub fn rendered_sql(view: &crate::schema::View, cast: CastStandIn) -> Result<String, String> {
    let mut schema = Schema::default();
    schema.views.insert(view.name.clone(), view.clone());
    render_casts(&mut schema, &Schema::default(), cast)?;
    Ok(schema.views.remove(&view.name).map(|v| v.sql).unwrap_or_default())
}

/// Whether two view queries are the same once `x AS x` reads as `x` (the select item's name is
/// the same either way): an earlier ruin derived `email AS email` where it now derives `email`.
/// False when either doesn't parse, or neither has such an alias.
pub fn same_ignoring_trivial_aliases(a: &str, b: &str) -> bool {
    fn canonical(sql: &str) -> Option<(String, bool)> {
        let dialects: [&dyn ParserDialect; 4] =
            [&PostgreSqlDialect {}, &GenericDialect {}, &SQLiteDialect {}, &MySqlDialect {}];
        let mut statements = dialects.iter().find_map(|d| Parser::parse_sql(*d, sql).ok())?;
        struct Unalias(bool);
        impl VisitorMut for Unalias {
            type Break = ();
            fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
                let mut selects = Vec::new();
                selects_mut(&mut query.body, &mut selects);
                for ptr in selects {
                    // SAFETY: distinct nodes of `query.body`, not otherwise touched meanwhile.
                    let select = unsafe { &mut *ptr };
                    for item in &mut select.projection {
                        if let SelectItem::ExprWithAlias { expr, alias } = item
                            && reference_name(expr)
                                .is_some_and(|n| n.value == alias.value && n.quote_style == alias.quote_style)
                        {
                            *item = SelectItem::UnnamedExpr(expr.clone());
                            self.0 = true;
                        }
                    }
                }
                ControlFlow::Continue(())
            }
        }
        let mut unalias = Unalias(false);
        let _ = VisitMut::visit(&mut statements, &mut unalias);
        Some((statements.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "), unalias.0))
    }
    match (canonical(a), canonical(b)) {
        (Some((a, changed_a)), Some((b, changed_b))) => (changed_a || changed_b) && a == b,
        _ => false,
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
    /// The expression is a cast (a derived stand-in): the type's spelling, and its explicit
    /// collation if it has one (`Some(None)`: `COLLATE "default"`).
    cast: Option<(String, Option<Option<String>>)>,
    reads: Option<Vec<(&'s str, &'s crate::schema::Column)>>,
}

/// `CAST(e AS t)` or `CAST(e AS t) COLLATE c` (possibly in parentheses): `t` as written and
/// the collation.
fn cast_of(expr: &Expr) -> Option<(String, Option<Option<String>>)> {
    match expr {
        Expr::Nested(e) => cast_of(e),
        Expr::Cast { data_type, .. } => Some((data_type.to_string(), None)),
        Expr::Collate { expr, collation } => {
            let (ty, _) = cast_of(expr)?;
            let name = collation.0.last()?.as_ident()?.value.clone();
            Some((ty, Some((!name.eq_ignore_ascii_case("default")).then_some(name))))
        }
        _ => None,
    }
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
        let cast = cast_of(expr);
        // A stand-in's cast reads the row's columns only outside its lookups; only the row's
        // columns' collations count, and a lookup's names resolve against its own tables.
        let mut outer = expr.clone();
        let mut lookups = false;
        let _ = visit_expressions_mut(&mut outer, |e: &mut Expr| {
            if let Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } = e {
                lookups = true;
                *e = Expr::value(sqlparser::ast::Value::Null);
            }
            ControlFlow::<()>::Continue(())
        });
        let mut reads = (cast.is_some() || !lookups).then(Vec::new);
        let _ = visit_expressions(&outer, |e: &Expr| {
            if matches!(e, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
                match (resolve(e), reads.as_mut()) {
                    (Some(column), Some(r)) => r.push(column),
                    _ => reads = None,
                }
            }
            ControlFlow::<()>::Continue(())
        });
        let column = matches!(expr, Expr::Identifier(_) | Expr::CompoundIdentifier(_));
        out.push(OutputColumn { name, expr: expr.to_string(), column, cast, reads });
    }
    Some(out)
}

/// Whether a view changed from `old_sql` (over `old_schema`) to `new_sql` (over `new_schema`)
/// keeps its existing output columns in name, type and order, with any new ones appended: the
/// change Postgres's `CREATE OR REPLACE VIEW` accepts (see docs/design/view-switching.md).
/// Conservative: each kept column must be a column reference or a cast (a derived stand-in)
/// of the same type (`same_type`; a cast's type spelled as `parse_type` reads it) and
/// collation, or the same expression over columns of the same types and collations, and both
/// views plain `SELECT`s with explicit column lists over tables of the schemas. Collations come
/// from `old_schema` (the current state, [`Schema::collations`]): a column it doesn't have is
/// new, made with its type's default collation. A cast without `COLLATE` has the collation of
/// the columns it reads, if they agree.
pub fn keeps_output_columns(
    old_sql: &str,
    old_schema: &Schema,
    new_sql: &str,
    new_schema: &Schema,
    same_type: impl Fn(&LogicalType, &LogicalType) -> bool,
    parse_type: impl Fn(&str) -> LogicalType,
) -> bool {
    let (Some(old), Some(new)) = (output_columns(old_sql, old_schema), output_columns(new_sql, new_schema))
    else {
        return false;
    };
    let collation = |table: &str, column: &str| {
        old_schema.collations.get(table).and_then(|cols| cols.get(column)).cloned()
    };
    // The output column's type and collation, where it is a column reference or a cast.
    let typed = |c: &OutputColumn| -> Option<(LogicalType, Option<String>)> {
        let reads = c.reads.as_ref()?;
        if c.column {
            let [(t, col)] = reads.as_slice() else { return None };
            return Some((col.ty.clone(), collation(t, &col.name)));
        }
        let (ty, explicit) = c.cast.as_ref()?;
        let coll = match explicit {
            Some(explicit) => explicit.clone(),
            None => {
                let mut colls = reads.iter().map(|(t, col)| collation(t, &col.name));
                let first = colls.next().unwrap_or(None);
                if !colls.all(|c| c == first) {
                    return None;
                }
                first
            }
        };
        Some((parse_type(ty), coll))
    };
    old.len() <= new.len()
        && old.iter().zip(&new).all(|(o, n)| {
            if o.name != n.name {
                return false;
            }
            if let (Some((ot, oc)), Some((nt, nc))) = (typed(o), typed(n)) {
                return same_type(&ot, &nt) && oc == nc;
            }
            let (Some(or), Some(nr)) = (&o.reads, &n.reads) else { return false };
            o.expr == n.expr
                && or.len() == nr.len()
                && or.iter().zip(nr).all(|((ta, a), (tb, b))| {
                    same_type(&a.ty, &b.ty) && collation(ta, &a.name) == collation(tb, &b.name)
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

/// Makes a view read table `to` where it reads `from`, keeping `from` as the reference's alias
/// (`FROM accounts` becomes `FROM users AS accounts`), so column references qualified with it
/// still resolve. For the stages before a table-level `replaces` renames a table (see
/// `table_replaces`). The SQL is returned as written where it names no `from`; `None` if it
/// can't be parsed.
/// Which qualified table names count as the managed schema's (see [`rename_table_in_view`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InSchema<'a> {
    /// None: the managed schema isn't known, so only unqualified names count.
    Unknown,
    /// Those qualified with this schema, an unquoted qualifier folded as `Fold` says.
    Named(&'a str, Fold),
    /// Any qualifier (to find qualified references at all).
    Any,
}

/// How an engine folds an unquoted identifier before comparing it (quoted ones are exact).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fold {
    /// To lower case (Postgres).
    Lower,
    /// Not at all (MySQL with `lower_case_table_names = 0`).
    Exact,
    /// Compared ignoring case (SQLite).
    AnyCase,
}

impl Fold {
    /// For the engine `dialect` names.
    pub fn of(dialect: &str) -> Fold {
        match dialect {
            "postgres" => Fold::Lower,
            "mysql" => Fold::Exact,
            _ => Fold::AnyCase,
        }
    }
}

pub fn rename_table_in_view(sql: &str, from: &str, to: &str, schema: InSchema<'_>) -> Option<String> {
    let mut statements = parse_view(sql)?;
    let mut renamer = TableRefs::new(from, Some(to), schema);
    let _ = VisitMut::visit(&mut statements, &mut renamer);
    if renamer.unknown > 0 {
        return None;
    }
    Some(if renamer.found > 0 {
        statements.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ")
    } else {
        sql.to_string()
    })
}

/// Whether a view's query reads table `name` (not a CTE of that name in scope; a quoted name
/// only as spelled). `None` if it can't be parsed.
pub fn reads_table(sql: &str, name: &str, schema: InSchema<'_>) -> Option<bool> {
    let mut statements = parse_view(sql)?;
    let mut refs = TableRefs::new(name, None, schema);
    let _ = VisitMut::visit(&mut statements, &mut refs);
    Some(refs.found + refs.unknown > 0)
}

/// A view's SQL, parsed by the first dialect that takes it (MySQL's last: its syntax is the most
/// lenient, and `FORCE INDEX`, `STRAIGHT_JOIN` and the like are its own).
fn parse_view(sql: &str) -> Option<Vec<sqlparser::ast::Statement>> {
    let dialects: [&dyn ParserDialect; 4] =
        [&PostgreSqlDialect {}, &GenericDialect {}, &SQLiteDialect {}, &MySqlDialect {}];
    dialects.iter().find_map(|d| Parser::parse_sql(*d, sql).ok())
}

/// References to table `name` in a query, renamed to `to` when given (keeping `name` as alias).
/// A CTE of that name shadows it in the query's body and the CTEs after it (in its own body
/// too, for `WITH RECURSIVE`). A reference qualified with `schema`, the one ruin manages
/// (`public.users`, `<db>.users`), counts too, the qualifier kept; one in another schema doesn't,
/// and one qualified further still (`catalog.schema.table`) can't be told apart: `unknown`.
struct TableRefs<'a> {
    name: &'a str,
    to: Option<&'a str>,
    schema: InSchema<'a>,
    /// The CTE names in scope, per enclosing query.
    ctes: Vec<Vec<String>>,
    /// Each enclosing query's `WITH`, taken out while its body is visited (its CTEs are visited
    /// first, each with its own scope).
    withs: Vec<Option<sqlparser::ast::With>>,
    found: usize,
    unknown: usize,
}

impl<'a> TableRefs<'a> {
    fn new(name: &'a str, to: Option<&'a str>, schema: InSchema<'a>) -> Self {
        TableRefs { name, to, schema, ctes: Vec::new(), withs: Vec::new(), found: 0, unknown: 0 }
    }
}

impl VisitorMut for TableRefs<'_> {
    type Break = ();
    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        let Some(mut with) = query.with.take() else {
            self.ctes.push(Vec::new());
            self.withs.push(None);
            return ControlFlow::Continue(());
        };
        let names: Vec<String> = with.cte_tables.iter().map(|c| c.alias.name.value.clone()).collect();
        for i in 0..with.cte_tables.len() {
            let visible = if with.recursive { names.clone() } else { names[..i].to_vec() };
            self.ctes.push(visible);
            let _ = with.cte_tables[i].query.as_mut().visit(self);
            self.ctes.pop();
        }
        self.ctes.push(names);
        self.withs.push(Some(with));
        ControlFlow::Continue(())
    }
    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        self.ctes.pop();
        query.with = self.withs.pop().flatten();
        ControlFlow::Continue(())
    }
    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
        let TableFactor::Table { name, alias, .. } = factor else { return ControlFlow::Continue(()) };
        let parts = name.0.len();
        let in_schema = |part: Option<&sqlparser::ast::ObjectNamePart>| {
            let Some(i) = part.and_then(|p| p.as_ident()) else { return false };
            match self.schema {
                InSchema::Unknown => false,
                InSchema::Any => true,
                InSchema::Named(want, _) if i.quote_style.is_some() => i.value == want,
                InSchema::Named(want, Fold::Lower) => i.value.to_lowercase() == want,
                InSchema::Named(want, Fold::Exact) => i.value == want,
                InSchema::Named(want, Fold::AnyCase) => i.value.eq_ignore_ascii_case(want),
            }
        };
        // Qualified: ours only in the managed schema.
        let in_schema = parts < 2 || in_schema(name.0.get(parts - 2));
        if !in_schema {
            return ControlFlow::Continue(());
        }
        let Some(sqlparser::ast::ObjectNamePart::Identifier(ident)) = name.0.last_mut() else {
            return ControlFlow::Continue(());
        };
        let matches = match ident.quote_style {
            Some(_) => ident.value == self.name,
            None => ident.value.eq_ignore_ascii_case(self.name),
        };
        let shadowed = parts == 1 && self.ctes.iter().flatten().any(|c| c.eq_ignore_ascii_case(&ident.value));
        if !matches || shadowed {
            return ControlFlow::Continue(());
        }
        if parts > 2 {
            self.unknown += 1;
            return ControlFlow::Continue(());
        }
        self.found += 1;
        if let Some(to) = self.to {
            if alias.is_none() {
                *alias = Some(sqlparser::ast::TableAlias {
                    explicit: true,
                    name: Ident {
                        value: ident.value.clone(),
                        quote_style: ident.quote_style,
                        ..Ident::new("")
                    },
                    columns: Vec::new(),
                    at: None,
                });
            }
            *ident = Ident { value: to.to_string(), ..ident.clone() };
        }
        ControlFlow::Continue(())
    }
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

    /// A cast's type, for the tests: the few spellings they use.
    fn parse_test_type(ty: &str) -> LogicalType {
        match ty.to_lowercase().as_str() {
            "text" => LogicalType::Text,
            "bigint" => LogicalType::Int { bits: 64 },
            "integer" | "int" => LogicalType::Int { bits: 32 },
            "numeric(10,2)" | "numeric(10, 2)" | "decimal(10,2)" | "decimal(10, 2)" => {
                LogicalType::Decimal { precision: Some(10), scale: Some(2) }
            }
            other => LogicalType::Native(other.to_string()),
        }
    }

    #[test]
    fn views_read_a_renamed_table_under_its_old_name() {
        let r = |sql: &str| {
            rename_table_in_view(sql, "accounts", "users", InSchema::Named("public", Fold::Lower)).unwrap()
        };
        assert_eq!(r("SELECT accounts.id FROM accounts"), "SELECT accounts.id FROM users AS accounts");
        assert_eq!(
            r("SELECT a.id FROM accounts a JOIN posts p ON p.uid = a.id"),
            "SELECT a.id FROM users a JOIN posts p ON p.uid = a.id"
        );
        assert_eq!(r("SELECT 1 FROM posts"), "SELECT 1 FROM posts");
        // A CTE of that name shadows the table; a quoted name matches only as spelled.
        let cte = "WITH accounts AS (SELECT id FROM users WHERE id > 1) SELECT accounts.id FROM accounts";
        assert_eq!(r(cte), cte);
        assert_eq!(
            rename_table_in_view(r#"SELECT 1 FROM "Accounts""#, "accounts", "users", InSchema::Unknown)
                .unwrap(),
            r#"SELECT 1 FROM "Accounts""#
        );
        // MySQL's own syntax.
        let forced = rename_table_in_view(
            "SELECT id FROM users FORCE INDEX (PRIMARY)",
            "users",
            "accounts",
            InSchema::Unknown,
        )
        .unwrap();
        assert!(forced.contains("accounts AS users"), "{forced}");
        assert_eq!(reads_table(&forced, "users", InSchema::Unknown), Some(false));
        assert_eq!(reads_table("SELECT 1 FROM users", "users", InSchema::Unknown), Some(true));
        // A non-recursive CTE's own body reads the real table; the main query reads the CTE.
        let own = "WITH accounts AS (SELECT id FROM accounts WHERE id > 1) SELECT accounts.id FROM accounts";
        assert_eq!(
            r(own),
            "WITH accounts AS (SELECT id FROM users AS accounts WHERE id > 1) SELECT accounts.id FROM accounts"
        );
        let recursive = "WITH RECURSIVE accounts AS (SELECT 1 AS id UNION ALL SELECT id + 1 FROM accounts WHERE id < 3) SELECT id FROM accounts";
        assert_eq!(r(recursive), recursive);
        // Qualified with a schema: renamed, the qualifier kept; qualified further: can't tell.
        assert_eq!(r("SELECT a.id FROM public.accounts a"), "SELECT a.id FROM public.users a");
        assert_eq!(
            rename_table_in_view(
                "SELECT 1 FROM c.public.accounts",
                "accounts",
                "users",
                InSchema::Named("public", Fold::Lower)
            ),
            None
        );
        assert_eq!(
            reads_table("SELECT 1 FROM db.users", "users", InSchema::Named("db", Fold::Exact)),
            Some(true)
        );
        // Another schema's table of that name is not this one.
        assert_eq!(r("SELECT a.id FROM archive.accounts a"), "SELECT a.id FROM archive.accounts a");
        assert_eq!(
            reads_table("SELECT 1 FROM archive.users", "users", InSchema::Named("db", Fold::Exact)),
            Some(false)
        );
        // Folding: unquoted Sales is sales on Postgres, not the schema "Sales".
        assert_eq!(
            reads_table("SELECT 1 FROM Sales.users", "users", InSchema::Named("Sales", Fold::Lower)),
            Some(false)
        );
        assert_eq!(
            reads_table(r#"SELECT 1 FROM "Sales".users"#, "users", InSchema::Named("Sales", Fold::Lower)),
            Some(true)
        );
        assert_eq!(
            reads_table("SELECT 1 FROM Sales.users", "users", InSchema::Named("Sales", Fold::Exact)),
            Some(true)
        );
        assert_eq!(
            reads_table("SELECT 1 FROM sales.users", "users", InSchema::Named("Sales", Fold::Exact)),
            Some(false)
        );
        assert_eq!(reads_table("SELECT 1 FROM x.users", "users", InSchema::Any), Some(true));
        assert_eq!(reads_table("SELECT 1 FROM db.users", "users", InSchema::Unknown), Some(false));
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
        assert_eq!(qualify_columns("lower(email)", "t", "NEW", &cols).unwrap(), "lower(NEW.email)");
        assert_eq!(
            qualify_columns("email || '-' || other", "t", "NEW", &cols).unwrap(),
            "NEW.email || '-' || other"
        );
        // Inside a lookup, names qualified with the subquery's alias are left alone.
        assert_eq!(
            qualify_columns("(SELECT s.id FROM s WHERE s.email = t.email AND s.id = 1)", "t", "NEW", &cols)
                .unwrap(),
            "(SELECT s.id FROM s WHERE s.email = NEW.email AND s.id = 1)"
        );
    }

    fn swap(table: &str, old: &str, new: Option<&str>) -> ColumnSwap {
        ColumnSwap { table: table.into(), old: old.into(), new: new.map(|n| StandIn::Column(n.to_string())) }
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
            qualify_columns(&unqualify_table("ROUND(p.price * 100)", "p").unwrap(), "p", "NEW", &cols)
                .unwrap(),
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
        let keeps = |a: &str, b: &str, new: &Schema| {
            keeps_output_columns(a, &old, b, new, |x, y| x == y, parse_test_type)
        };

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
                |x, y| x == y,
                parse_test_type,
            )
        };
        assert!(!switch(&collated));
        assert!(switch(&old));
    }

    #[test]
    fn derived_casts_are_replaced_in_place_when_their_type_and_collation_hold() {
        use crate::types::LogicalType::{Decimal, Int, Text};
        let dec = Decimal { precision: Some(10), scale: Some(2) };
        let mut old =
            typed("items", &[("id", Int { bits: 32 }), ("cents", Int { bits: 32 }), ("name", Text)]);
        let new = typed(
            "items",
            &[("id", Int { bits: 32 }), ("cents", Int { bits: 32 }), ("price", dec.clone()), ("label", Text)],
        );
        let keeps = |a: &str, b: &str, old: &Schema| {
            keeps_output_columns(a, old, b, &new, |x, y| x == y, parse_test_type)
        };
        // Derived (cast to the declared type) to final, and back.
        let derived = "SELECT id, CAST((items.cents / 100.0) AS NUMERIC(10,2)) AS price FROM items";
        assert!(keeps(derived, "SELECT id, price FROM items", &old));
        // (rolling back: the current state has the column)
        assert!(keeps("SELECT id, price FROM items", derived, &new));
        assert!(!keeps(
            "SELECT id, CAST((cents / 100.0) AS bigint) AS price FROM items",
            "SELECT id, price FROM items",
            &old
        ));
        // A lookup inside: only the row's columns count.
        assert!(keeps(
            "SELECT id, CAST(((SELECT s.code FROM s WHERE s.id = items.cents)) AS text) AS label FROM items",
            "SELECT id, label FROM items",
            &old
        ));
        // Collations: the cast's own `COLLATE`, else that of what it reads.
        let text_derived = "SELECT id, CAST((lower(items.name)) AS text) AS label FROM items";
        assert!(keeps(text_derived, "SELECT id, label FROM items", &old));
        old.collations.insert("items".into(), BTreeMap::from([("name".to_string(), "C".to_string())]));
        assert!(!keeps(text_derived, "SELECT id, label FROM items", &old));
        assert!(keeps(
            "SELECT id, CAST((lower(items.name)) AS text) COLLATE \"default\" AS label FROM items",
            "SELECT id, label FROM items",
            &old
        ));
    }

    #[test]
    fn casts_render_for_the_engine() {
        use crate::types::LogicalType::{Int, Text};
        let mut current = typed("items", &[("id", Int { bits: 32 }), ("name", Text), ("code", Text)]);
        let view = |sql: &str, casts: Vec<crate::schema::ViewCast>| {
            let mut schema = Schema::default();
            let mut v = crate::schema::View::new("v", sql, Vec::new());
            v.casts = casts;
            schema.views.insert("v".into(), v);
            schema
        };
        let cast = |column: &str, reads: &[&str]| crate::schema::ViewCast {
            ty: Text,
            table: "items".into(),
            column: column.into(),
            reads: reads.iter().map(|r| r.to_string()).collect(),
        };
        let sql = "SELECT id, CAST((lower(items.name)) AS ruin_cast_0) AS label FROM items";
        let render = |schema: &mut Schema, current: &Schema, engine: Option<&str>| {
            render_casts(schema, current, &|e, ty, c| engine.map(|r| collated_cast(e, r, ty, c))).unwrap();
            assert!(schema.views["v"].casts.is_empty());
            schema.views["v"].sql.clone()
        };
        let mut s = view(sql, vec![cast("label", &["name"])]);
        // A string cast always says its collation: that of the column it stands in for.
        assert_eq!(
            render(&mut s, &current, Some("text")),
            "SELECT id, CAST((lower(items.name)) AS TEXT) COLLATE \"default\" AS label FROM items"
        );
        let mut s = view(sql, vec![cast("label", &["name"])]);
        assert_eq!(render(&mut s, &current, None), "SELECT id, (lower(items.name)) AS label FROM items");
        let mut s =
            view(sql, vec![crate::schema::ViewCast { ty: Int { bits: 32 }, ..cast("label", &["name"]) }]);
        assert_eq!(
            render(&mut s, &current, Some("integer")),
            "SELECT id, CAST((lower(items.name)) AS INTEGER) AS label FROM items"
        );
        // What it reads has a collation the column it stands in for doesn't, and the other way.
        current.collations.insert("items".into(), BTreeMap::from([("name".to_string(), "C".to_string())]));
        let mut s = view(sql, vec![cast("label", &["name"])]);
        assert_eq!(
            render(&mut s, &current, Some("text")),
            "SELECT id, CAST((lower(items.name)) AS TEXT) COLLATE \"default\" AS label FROM items"
        );
        let mut s = view(sql.replace("items.name", "items.code").as_str(), vec![cast("name", &["code"])]);
        assert_eq!(
            render(&mut s, &current, Some("text")),
            "SELECT id, CAST((lower(items.code)) AS TEXT) COLLATE \"C\" AS label FROM items"
        );
        // Not a placeholder: left alone. A placeholder with no cast: an error, not left in.
        let mut s = view("SELECT CAST(id AS text) AS y FROM items", vec![cast("label", &[])]);
        assert_eq!(render(&mut s, &current, Some("text")), "SELECT CAST(id AS TEXT) AS y FROM items");
        let mut s = view("SELECT CAST(id AS ruin_cast_7) AS x FROM items", vec![cast("label", &[])]);
        let err = render_casts(&mut s, &current, &|e, _, _| Some(format!("CAST({e} AS text)"))).unwrap_err();
        assert!(err.contains("view v: cannot render its derived casts (no cast 7)"), "{err}");
    }

    #[test]
    fn views_over_views_read_their_output_columns() {
        use crate::types::LogicalType::{Int, Text};
        let mut schema = typed("users", &[("id", Int { bits: 32 }), ("email", Text)]);
        let mut view = |name: &str, sql: &str| {
            schema.views.insert(name.into(), crate::schema::View::new(name, sql, Vec::new()));
        };
        view("a", "SELECT id, email AS mail FROM users");
        view("s", "SELECT * FROM a");
        view("opaque", "SELECT lower(mail) FROM a");
        assert_eq!(output_names("SELECT * FROM a", &schema).unwrap(), ["id", "mail"]);
        assert_eq!(output_names("SELECT x.* FROM users x", &schema).unwrap(), ["id", "email"]);
        assert_eq!(output_names("SELECT id FROM a UNION SELECT id FROM users", &schema).unwrap(), ["id"]);
        assert_eq!(output_names("SELECT lower(mail) FROM a", &schema), None);
        assert_eq!(unknown_columns("SELECT id, email FROM a", &schema), ["a.email"]);
        assert_eq!(unknown_columns("SELECT x.email FROM s x", &schema), ["s.email"]);
        assert!(unknown_columns("SELECT x.mail FROM s x JOIN users u ON u.id = x.id", &schema).is_empty());
        // A view whose columns can't be told isn't checked.
        assert!(unknown_columns("SELECT anything FROM opaque", &schema).is_empty());
    }

    #[test]
    fn columns_read_resolve_per_table() {
        let sql = "SELECT u.id, o.email FROM users u JOIN orders o ON o.user_id = u.id";
        assert!(!may_read_column_of(sql, "users", "email"));
        // A join's USING columns and a NATURAL join read their tables' columns unqualified.
        let using = "SELECT o.id, o.total FROM users u JOIN orders o USING (email)";
        assert!(may_read_column_of(using, "users", "email") && may_read_column(using, "email"));
        assert!(!may_read_column_of(using, "users", "name"));
        let natural = "SELECT o.id FROM users u NATURAL JOIN orders o";
        assert!(may_read_column_of(natural, "users", "email"));
        assert!(may_read_column_of(sql, "orders", "email"));
        // Named outright: not through `*` or NATURAL, which stand for the columns there now (#85).
        assert!(!names_column_of(natural, "users", "email"));
        assert!(!names_column_of("SELECT * FROM users", "users", "email"));
        assert!(names_column_of(using, "users", "email"));
        assert!(names_column_of(sql, "orders", "email") && !names_column_of(sql, "users", "email"));
        assert!(names_column_of("SELECT u.id, u.email FROM users u NATURAL JOIN orders o", "users", "email"));
        assert!(names_column_of("not sql at all (", "users", "email"));
        // A type by its place: casts and typed literals, not a column or alias of that name (#83).
        assert!(names_type("SELECT id, CAST(label AS tier) AS k FROM t2", "tier"));
        assert!(names_type("SELECT CASE WHEN x THEN 'high'::tier END AS r FROM t", "tier"));
        assert!(names_type("SELECT 'a'::\"tier\"[] FROM t", "tier"));
        assert!(names_type("(CASE WHEN level > 5 THEN 'high' ELSE 'low' END)::tier", "tier"));
        assert!(names_type("CAST(level AS tier)", "TIER"));
        assert!(!names_type("SELECT id, tier FROM other", "tier"));
        assert!(!names_type("SELECT id, label AS tier FROM other", "tier"));
        assert!(!names_type("CASE WHEN tier = 'high' THEN 10 ELSE 1 END", "tier"));
        assert!(names_type("not sql at all ( tier", "tier"));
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
