//! Which of a table's columns an expression over one of its rows reads, scope by scope.
//!
//! A `replaces` transform (`using`, `reverse`) and #39's derived view expressions are written
//! over one row of a table, and may look values up in other tables with a scalar subquery:
//!
//! ```sql
//! (SELECT s.code FROM statuses s WHERE s.id = orders.status_id)
//! ```
//!
//! Only some of the names in such an expression are the row's. This module resolves them the way
//! SQL does (see `docs/design/multi-column-replaces.md`, "Reading the row"):
//!
//! - outside any subquery, an unqualified name, or one qualified with the table's own name, is a
//!   column of the row;
//! - inside a subquery, a name qualified with the outer table's name is the row's (a correlated
//!   reference), one qualified with a subquery's alias or table is not, and an unqualified name
//!   belongs to the innermost subquery whose tables have that column, else to the row. Where a
//!   subquery reads a table ruin does not know the columns of, an unqualified name the row also
//!   has is ambiguous and refused.
//!
//! The same resolution drives rewriting: [`qualify_row`] qualifies every reference to the row
//! (`NEW.col` in trigger bodies, `t.col` when a view reads the table as `t`), and
//! [`normalize_row`] puts an expression in the form stored in a sync trigger, which can be
//! resolved again without the schema (see [`RowScope::stored`]).
//!
//! The stored form: the row's columns are unqualified, except inside a subquery whose tables
//! also have that name, where they are `<table>.<column>`; and a subquery's own unqualified
//! names that the row also has are qualified with the subquery table's name or alias. So in
//! stored form an unqualified name that is a column of the row is the row's at every level, as
//! it is for SQL itself (sync triggers on SQLite run the stored text inside an `UPDATE` of the
//! table), and expressions that never needed qualifying are stored as they always were.

use std::collections::BTreeSet;
use std::ops::ControlFlow;

use sqlparser::ast::{
    BinaryOperator, Expr, Ident, Query, SetExpr, TableFactor, Visit, VisitMut, Visitor, VisitorMut,
};
use sqlparser::dialect::{Dialect as ParserDialect, GenericDialect, PostgreSqlDialect, SQLiteDialect};
use sqlparser::parser::Parser;

use crate::schema::{Schema, Table};

/// Columns of a table by its name, `None` for a table ruin does not manage.
pub type TableColumns<'a> = dyn Fn(&str) -> Option<Vec<String>> + 'a;

/// The row an expression is evaluated over, and how to resolve unqualified names in subqueries.
#[derive(Clone, Copy)]
pub struct RowScope<'a> {
    /// The row's table.
    pub table: &'a str,
    /// The row's columns.
    pub columns: &'a [String],
    /// Columns of the tables subqueries read, by table name (`None` for tables ruin does not
    /// manage). Without it the expression is taken to be in stored form ([`normalize_row`]),
    /// where an unqualified name that is a column of the row is the row's at every level.
    pub tables: Option<&'a TableColumns<'a>>,
}

impl<'a> RowScope<'a> {
    /// For an expression in stored form (as a sync trigger holds it), with no schema to hand.
    pub fn stored(table: &'a str, columns: &'a [String]) -> Self {
        RowScope { table, columns, tables: None }
    }

    /// The column of the row `written` stands for, in its declared spelling, or the column a
    /// quoted name matches only ignoring case (`Err`).
    fn column(&self, written: &Ident) -> Result<Option<&'a str>, &'a str> {
        let mut folded = None;
        for c in self.columns {
            match matches(written, c) {
                Match::Exact => return Ok(Some(c)),
                Match::Folded => folded = Some(c.as_str()),
                Match::No => {}
            }
        }
        folded.map_or(Ok(None), Err)
    }
}

/// How a written name compares with a declared one.
#[derive(PartialEq, Eq)]
enum Match {
    Exact,
    /// Equal ignoring case, but what it names depends on the engine: a quoted name of another
    /// case (Postgres compares quoted names case-sensitively), or a bare name for a declared
    /// name with capitals (Postgres folds bare names to lower case). SQLite and MySQL ignore case.
    Folded,
    No,
}

fn matches(written: &Ident, name: &str) -> Match {
    if !written.value.eq_ignore_ascii_case(name) {
        Match::No
    } else if written.quote_style.is_some() {
        // Case-sensitive on Postgres only.
        if written.value == name { Match::Exact } else { Match::Folded }
    } else if name.chars().all(|c| !c.is_uppercase()) {
        // Postgres folds a bare name to lower case; SQLite and MySQL ignore case.
        Match::Exact
    } else {
        // A bare name for a declared name with capitals: Postgres reads it lower-cased.
        Match::Folded
    }
}

fn folded_error(written: &Ident, declared: &str) -> String {
    format!(
        "{written} matches `{declared}` only ignoring case; Postgres reads quoted names case-sensitively and folds \
         bare names to lower case, SQLite and MySQL ignore case: write it as declared, quoted if it has capitals"
    )
}

/// Columns of each of `schema`'s tables, for [`RowScope::tables`].
pub fn schema_columns(schema: &Schema) -> impl Fn(&str) -> Option<Vec<String>> + '_ {
    |name: &str| find_table(schema, name).map(|t| t.columns.keys().cloned().collect())
}

fn find_table<'s>(schema: &'s Schema, name: &str) -> Option<&'s Table> {
    schema.tables.get(name).or_else(|| schema.tables.values().find(|t| t.name.eq_ignore_ascii_case(name)))
}

/// Which of `table`'s columns `expr` reads, resolving names in subqueries against `schema`.
/// An error names a reference that cannot be resolved, or says the expression cannot be parsed.
pub fn row_columns(expr: &str, table: &str, schema: &Schema) -> Result<BTreeSet<String>, String> {
    let columns: Vec<String> = find_table(schema, table)
        .map(|t| t.columns.keys().cloned().collect())
        .ok_or_else(|| format!("unknown table `{table}`"))?;
    let tables = schema_columns(schema);
    row_columns_in(expr, &RowScope { table, columns: &columns, tables: Some(&tables) })
}

/// Which of the row's columns `expr` reads.
pub fn row_columns_in(expr: &str, scope: &RowScope) -> Result<BTreeSet<String>, String> {
    let mut parsed = parse(expr)?;
    let mut walk = Walk::new(scope, Rewrite::None);
    let _ = VisitMut::visit(&mut parsed, &mut walk);
    walk.finish()?;
    Ok(walk.read)
}

/// Rewrites every reference to the row as `qualifier.column`: `NEW.status_id` in a trigger body,
/// `t.status_id` where a query reads the table as `t`. Names that belong to subqueries are left
/// alone.
pub fn qualify_row(expr: &str, scope: &RowScope, qualifier: &str) -> Result<String, String> {
    let mut parsed = parse(expr)?;
    let mut walk = Walk::new(scope, Rewrite::Qualify(qualifier));
    let _ = VisitMut::visit(&mut parsed, &mut walk);
    walk.finish()?;
    Ok(parsed.to_string())
}

/// The stored form of an expression over the row (see the module docs), which
/// [`RowScope::stored`] resolves again without the schema. An expression already in that form
/// comes back as written.
pub fn normalize_row(expr: &str, scope: &RowScope) -> Result<String, String> {
    let mut parsed = parse(expr)?;
    let mut walk = Walk::new(scope, Rewrite::Normalize);
    let _ = VisitMut::visit(&mut parsed, &mut walk);
    walk.finish()?;
    Ok(if walk.changed { parsed.to_string() } else { expr.to_string() })
}

/// Whether `expr` has a subquery (so it reads other tables, or other rows).
pub fn has_subquery(expr: &str) -> bool {
    struct Find(bool);
    impl Visitor for Find {
        type Break = ();
        fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.0 = true;
            ControlFlow::Break(())
        }
    }
    let Ok(parsed) = parse(expr) else { return false };
    let mut find = Find(false);
    let _ = Visit::visit(&parsed, &mut find);
    find.0
}

fn parse(expr: &str) -> Result<Expr, String> {
    // The order `unqualify_table` has always used, so stored forms render as they did.
    let dialects: [&dyn ParserDialect; 3] = [&PostgreSqlDialect {}, &GenericDialect {}, &SQLiteDialect {}];
    dialects
        .iter()
        .find_map(|d| Parser::new(*d).try_with_sql(expr).and_then(|mut p| p.parse_expr()).ok())
        .ok_or_else(|| format!("cannot parse `{expr}`"))
}

/// One subquery level: the names its `FROM` brings into scope.
#[derive(Debug, Default)]
struct Level {
    /// (name it is referred to by: alias or table name; the table, if a plain table of the
    /// default schema that is not a CTE).
    entries: Vec<(Ident, Option<String>)>,
    /// Reads something whose columns are unknown (a table function, an unnamed derived table).
    opaque: bool,
}

/// The names `query`'s `FROM` brings into scope. `ctes`: CTE names visible there, lowercased.
fn level_of(query: &Query, ctes: &BTreeSet<String>) -> Level {
    let mut level = Level::default();
    let mut selects = Vec::new();
    collect_selects(&query.body, &mut selects);
    for select in selects {
        let factors = select
            .from
            .iter()
            .flat_map(|twj| std::iter::once(&twj.relation).chain(twj.joins.iter().map(|j| &j.relation)));
        for factor in factors {
            match factor {
                TableFactor::Table { name, alias, args: None, .. } => {
                    if let Some(table) = name.0.last().and_then(|p| p.as_ident()) {
                        let key = alias.as_ref().map_or(table, |a| &a.name).clone();
                        // A CTE, or a table of another schema: columns unknown.
                        let plain = name.0.len() == 1 && !ctes.contains(&table.value.to_lowercase());
                        level.entries.push((key, plain.then(|| table.value.clone())));
                    }
                }
                TableFactor::Derived { alias: Some(alias), .. } => {
                    level.entries.push((alias.name.clone(), None));
                }
                _ => level.opaque = true,
            }
        }
    }
    level
}

fn cte_names(query: &Query) -> BTreeSet<String> {
    query.with.iter().flat_map(|w| &w.cte_tables).map(|c| c.alias.name.value.to_lowercase()).collect()
}

fn collect_selects<'q>(body: &'q SetExpr, out: &mut Vec<&'q sqlparser::ast::Select>) {
    match body {
        SetExpr::Select(select) => out.push(select),
        SetExpr::SetOperation { left, right, .. } => {
            collect_selects(left, out);
            collect_selects(right, out);
        }
        SetExpr::Query(q) => collect_selects(&q.body, out),
        _ => {}
    }
}

enum Rewrite<'a> {
    None,
    Qualify(&'a str),
    Normalize,
}

struct Walk<'s, 'a> {
    scope: &'s RowScope<'a>,
    rewrite: Rewrite<'s>,
    /// Subquery levels, outermost first. Empty: the row's own level.
    levels: Vec<Level>,
    /// CTE names each enclosing query defines, lowercased.
    ctes: Vec<BTreeSet<String>>,
    read: BTreeSet<String>,
    changed: bool,
    error: Option<String>,
}

/// What a name refers to.
enum Owner<'a> {
    /// A column of the row (declared spelling).
    Row(&'a str),
    /// A column of the table a subquery reads under this name (alias or table name).
    Subquery(String),
    /// Something else, or a name ruin does not know.
    Other,
}

/// Whether a subquery level's tables have `name` (or may: a table ruin does not know).
enum Has {
    Yes(String),
    Maybe(String),
    No,
}

impl<'s, 'a> Walk<'s, 'a> {
    fn new(scope: &'s RowScope<'a>, rewrite: Rewrite<'s>) -> Self {
        Walk {
            scope,
            rewrite,
            levels: Vec::new(),
            ctes: Vec::new(),
            read: BTreeSet::new(),
            changed: false,
            error: None,
        }
    }

    fn finish(&self) -> Result<(), String> {
        self.error.clone().map_or(Ok(()), Err)
    }

    /// The innermost subquery table that has column `name`, or else one that may have it.
    fn subquery_has(&self, name: &Ident) -> Has {
        let Some(tables) = self.scope.tables else { return Has::No };
        let mut maybe = None;
        for level in self.levels.iter().rev() {
            if level.opaque {
                maybe.get_or_insert_with(|| "a table function or derived table".to_string());
            }
            for (key, table) in &level.entries {
                match table.as_deref().and_then(tables) {
                    Some(cols) => {
                        let found: Vec<Match> = cols.iter().map(|c| matches(name, c)).collect();
                        if found.contains(&Match::Exact) {
                            return Has::Yes(key.value.clone());
                        }
                        if found.contains(&Match::Folded) {
                            maybe.get_or_insert_with(|| format!("`{}` (only ignoring case)", key.value));
                        }
                    }
                    None => {
                        let what = match table {
                            Some(t) => t.clone(),
                            None => key.value.clone(),
                        };
                        maybe.get_or_insert_with(|| format!("`{what}`"));
                    }
                }
            }
        }
        maybe.map_or(Has::No, Has::Maybe)
    }

    /// The row's column `written` names, recording a quoted name that matches only ignoring case.
    fn row_column(&mut self, written: &Ident) -> Option<&'a str> {
        match self.scope.column(written) {
            Ok(c) => c,
            Err(declared) => {
                self.error.get_or_insert_with(|| folded_error(written, declared));
                None
            }
        }
    }

    fn resolve_qualified(&mut self, qualifier: &Ident, column: &Ident) -> Owner<'a> {
        // The nearest scope that names the qualifier owns it.
        if self
            .levels
            .iter()
            .any(|l| l.entries.iter().any(|(k, _)| matches(qualifier, &k.value) != Match::No))
        {
            return Owner::Other;
        }
        match matches(qualifier, self.scope.table) {
            Match::Exact => self.row_column(column).map_or(Owner::Other, Owner::Row),
            Match::Folded => {
                self.error.get_or_insert_with(|| folded_error(qualifier, self.scope.table));
                Owner::Other
            }
            Match::No => Owner::Other,
        }
    }

    fn resolve_unqualified(&mut self, name: &Ident) -> Owner<'a> {
        if self.levels.is_empty() || self.scope.tables.is_none() {
            // The row's level, or stored form, where a subquery's own names that the row also
            // has are qualified.
            return self.row_column(name).map_or(Owner::Other, Owner::Row);
        }
        match self.subquery_has(name) {
            Has::Yes(key) => Owner::Subquery(key),
            Has::Maybe(what) => {
                // Ambiguous only if the row has it too.
                let Some(column) = self.row_column(name) else { return Owner::Other };
                self.error.get_or_insert_with(|| {
                    format!(
                        "{name} in a subquery could be a column of {what}, whose columns ruin does not know (not a \
                         managed table of the default schema), or of `{table}`: qualify it as `{table}.{column}` \
                         (or with the subquery table's name or alias)",
                        table = self.scope.table
                    )
                });
                Owner::Other
            }
            Has::No => self.row_column(name).map_or(Owner::Other, Owner::Row),
        }
    }
}

impl VisitorMut for Walk<'_, '_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        self.ctes.push(cte_names(query));
        let visible: BTreeSet<String> = self.ctes.iter().flatten().cloned().collect();
        self.levels.push(level_of(query, &visible));
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _query: &mut Query) -> ControlFlow<()> {
        self.levels.pop();
        self.ctes.pop();
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        let nested = !self.levels.is_empty();
        let (owner, written, qualified) = match expr {
            // A double-quoted name SQLite may take as a string literal: treated as a name.
            Expr::Identifier(id) => {
                let id = id.clone();
                (self.resolve_unqualified(&id), id, false)
            }
            Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
                let q = parts[parts.len() - 2].clone();
                let id = parts[parts.len() - 1].clone();
                (self.resolve_qualified(&q, &id), id, true)
            }
            _ => return ControlFlow::Continue(()),
        };
        let replacement = match (&owner, &self.rewrite) {
            (Owner::Row(_), Rewrite::Qualify(q)) => {
                Some(Expr::CompoundIdentifier(vec![Ident::new(*q), written]))
            }
            // Stored form: the row's columns unqualified, except inside a subquery whose tables
            // also have (or may have) that name; there `<table>.<column>`.
            (Owner::Row(_), Rewrite::Normalize) if qualified => {
                let shadowed = nested && !matches!(self.subquery_has(&written), Has::No);
                (!shadowed).then_some(Expr::Identifier(written))
            }
            // A subquery's own name that the row also has: qualified, so the stored form
            // resolves it without the schema.
            (Owner::Subquery(key), Rewrite::Normalize)
                if !qualified && matches!(self.scope.column(&written), Ok(Some(_))) =>
            {
                Some(Expr::CompoundIdentifier(vec![Ident::new(key.clone()), written]))
            }
            _ => None,
        };
        if let Owner::Row(column) = owner {
            self.read.insert(column.to_string());
        }
        if let Some(r) = replacement {
            *expr = r;
            self.changed = true;
        }
        ControlFlow::Continue(())
    }
}

/// Why a scalar subquery in `expr` may match more than one row, one message per subquery that
/// does not provably match at most one: it must read one table, with a `WHERE` that is a
/// conjunction of equalities covering every column of that table's primary key, a unique
/// constraint or a unique index. Postgres and MySQL fail the statement (here, the app's write
/// through a sync trigger) when such a subquery matches several rows, and SQLite picks one
/// silently. An aggregate with no `GROUP BY` (`SELECT max(...)`) is one row and passes.
/// `EXISTS` and `IN` subqueries can match any number of rows and are not checked.
///
/// `schema` holds the tables lookups may read, with their keys: callers add the declarations of
/// tables absent at this stage, so a lookup that cannot pass is caught before the stage that
/// creates its table.
pub fn multi_row_lookups(expr: &str, schema: &Schema) -> Vec<String> {
    #[derive(Default)]
    struct Scalars {
        queries: Vec<Query>,
        ctes: BTreeSet<String>,
    }
    impl Visitor for Scalars {
        type Break = ();
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            if let Expr::Subquery(q) = expr {
                self.queries.push((**q).clone());
            }
            ControlFlow::Continue(())
        }
        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
            self.ctes.extend(cte_names(query));
            ControlFlow::Continue(())
        }
    }
    let Ok(parsed) = parse(expr) else { return Vec::new() };
    let mut scalars = Scalars::default();
    let _ = Visit::visit(&parsed, &mut scalars);
    scalars.queries.iter().filter_map(|q| single_row_problem(q, schema, &scalars.ctes)).collect()
}

fn single_row_problem(query: &Query, schema: &Schema, ctes: &BTreeSet<String>) -> Option<String> {
    let shown = format!("({query})");
    let refuse = |why: &str| Some(format!("{shown} may match more than one row: {why}"));
    if query.with.is_some() {
        return refuse("it must read a table directly, without WITH");
    }
    let SetExpr::Select(select) = query.body.as_ref() else {
        return refuse("it must be a single SELECT from one table");
    };
    if aggregates_only(select) {
        return None;
    }
    let [from] = select.from.as_slice() else {
        return refuse("it must read exactly one table");
    };
    let (TableFactor::Table { name, alias, args: None, .. }, true) = (&from.relation, from.joins.is_empty())
    else {
        return refuse("it must read exactly one table, with no joins");
    };
    let (Some(table_ident), 1) = (name.0.last().and_then(|p| p.as_ident()), name.0.len()) else {
        return refuse(&format!(
            "it reads `{name}`; name a table ruin manages, without a schema, so its keys can be checked"
        ));
    };
    let table_name = table_ident.value.clone();
    if ctes.contains(&table_name.to_lowercase()) {
        return refuse(&format!("it reads the CTE `{table_name}`, not a table whose keys can be checked"));
    }
    let table = match exact_table(schema, table_ident) {
        Ok(t) => t,
        Err(why) => return refuse(&why),
    };
    let key = alias.as_ref().map_or(table_ident, |a| &a.name).clone();
    let own = |e: &Expr| own_column(e, &key, table);
    let mut matched = BTreeSet::new();
    let mut conjuncts = Vec::new();
    if let Some(selection) = &select.selection {
        split_and(selection, &mut conjuncts);
    }
    for c in conjuncts {
        if let Expr::BinaryOp { left, op: BinaryOperator::Eq, right } = c {
            match (own(left), own(right)) {
                (Some(col), None) if !mentions(right, &key, table) => {
                    matched.insert(col);
                }
                (None, Some(col)) if !mentions(left, &key, table) => {
                    matched.insert(col);
                }
                _ => {}
            }
        }
    }
    let covered = |cols: &[String]| !cols.is_empty() && cols.iter().all(|c| matched.contains(c));
    let keys = unique_keys(table);
    if keys.iter().any(|k| covered(k)) {
        return None;
    }
    let wanted = if keys.is_empty() {
        format!("`{}` has no primary key or unique key to match on", table.name)
    } else {
        let listed: Vec<String> = keys.iter().map(|k| format!("({})", k.join(", "))).collect();
        format!(
            "its WHERE must be equalities (joined with AND) covering every column of a primary or unique key of `{}`: {}",
            table.name,
            listed.join(" or ")
        )
    };
    refuse(&wanted)
}

/// An aggregate with no `GROUP BY` (`SELECT max(b.id) FROM b WHERE ...`): one row, whatever
/// it reads.
fn aggregates_only(select: &sqlparser::ast::Select) -> bool {
    use sqlparser::ast::{GroupByExpr, SelectItem};
    const AGGREGATES: &[&str] = &[
        "count",
        "sum",
        "min",
        "max",
        "avg",
        "total",
        "group_concat",
        "string_agg",
        "array_agg",
        "bool_and",
        "bool_or",
        "every",
        "json_agg",
        "jsonb_agg",
        "json_group_array",
        "json_arrayagg",
    ];
    let no_groups = matches!(&select.group_by, GroupByExpr::Expressions(e, _) if e.is_empty());
    let aggregate = |e: &Expr| match e {
        // `max(x) OVER ()` is one row per row read, not one row.
        Expr::Function(f) => {
            f.over.is_none()
                && f.name
                    .0
                    .last()
                    .and_then(|p| p.as_ident())
                    .is_some_and(|i| AGGREGATES.iter().any(|a| i.value.eq_ignore_ascii_case(a)))
        }
        _ => false,
    };
    no_groups
        && !select.projection.is_empty()
        && select.projection.iter().all(|item| match item {
            SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => aggregate(e),
            _ => false,
        })
}

/// The managed table `written` names: a quoted name that matches one only ignoring case, or
/// none, is refused.
fn exact_table<'s>(schema: &'s Schema, written: &Ident) -> Result<&'s Table, String> {
    let mut folded = None;
    for t in schema.tables.values() {
        match matches(written, &t.name) {
            Match::Exact => return Ok(t),
            Match::Folded => folded = Some(t),
            Match::No => {}
        }
    }
    Err(match folded {
        Some(t) => folded_error(written, &t.name),
        None => format!(
            "`{}` is not managed by ruin, so no unique key can show it matches at most one row",
            written.value
        ),
    })
}

/// The lookup table's column `e` is, if it is one (exactly, for quoted names).
fn own_column(e: &Expr, key: &Ident, table: &Table) -> Option<String> {
    let name = match e {
        Expr::Identifier(id) => id,
        Expr::CompoundIdentifier(parts)
            if parts.len() >= 2 && matches(&parts[parts.len() - 2], &key.value) == Match::Exact =>
        {
            &parts[parts.len() - 1]
        }
        Expr::Nested(inner) => return own_column(inner, key, table),
        _ => return None,
    };
    table.columns.keys().find(|c| matches(name, c) == Match::Exact).cloned()
}

/// Whether `e` reads a column of the lookup table (so `s.a = s.b` pins nothing).
fn mentions(e: &Expr, key: &Ident, table: &Table) -> bool {
    let mut found = false;
    let _ = sqlparser::ast::visit_expressions(e, |x: &Expr| {
        if own_column(x, key, table).is_some() {
            found = true;
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    });
    found
}

fn split_and<'e>(e: &'e Expr, out: &mut Vec<&'e Expr>) {
    match e {
        Expr::BinaryOp { left, op: BinaryOperator::And, right } => {
            split_and(left, out);
            split_and(right, out);
        }
        Expr::Nested(inner) => split_and(inner, out),
        other => out.push(other),
    }
}

/// Column sets that are unique for every row: the primary key, unique constraints, and unique
/// indexes over plain columns with no predicate.
fn unique_keys(table: &Table) -> Vec<Vec<String>> {
    let mut keys = Vec::new();
    if let Some(pk) = &table.primary_key {
        keys.push(pk.columns.clone());
    }
    keys.extend(table.uniques.values().map(|u| u.columns.clone()));
    keys.extend(table.indexes.values().filter(|i| i.is_unique_key()).map(|i| i.columns()));
    keys
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{Column, Index, PrimaryKey, Unique};
    use crate::types::LogicalType;

    fn table(name: &str, cols: &[&str]) -> Table {
        let mut t = Table::new(name);
        for c in cols {
            t.columns.insert(c.to_string(), Column::new(*c, LogicalType::Text));
        }
        t
    }

    fn schema() -> Schema {
        let mut s = Schema::default();
        let mut orders = table("orders", &["id", "status_id", "status_code", "code"]);
        orders.primary_key = Some(PrimaryKey { columns: vec!["id".into()] });
        let mut statuses = table("statuses", &["id", "code", "label"]);
        statuses.primary_key = Some(PrimaryKey { columns: vec!["id".into()] });
        statuses.uniques.insert("u".into(), Unique { name: "u".into(), columns: vec!["code".into()] });
        let mut regions = table("regions", &["country", "code", "name"]);
        regions
            .indexes
            .insert("k".into(), Index::on_columns("k", vec!["country".into(), "code".into()], true));
        let tags = table("tags", &["id", "name"]);
        s.tables.insert("orders".into(), orders);
        s.tables.insert("statuses".into(), statuses);
        s.tables.insert("regions".into(), regions);
        s.tables.insert("tags".into(), tags);
        s
    }

    fn reads(expr: &str) -> Result<Vec<String>, String> {
        row_columns(expr, "orders", &schema()).map(|r| r.into_iter().collect())
    }

    #[test]
    fn lookups_read_only_the_correlated_columns() {
        assert_eq!(
            reads("(SELECT s.code FROM statuses s WHERE s.id = orders.status_id)").unwrap(),
            ["status_id"]
        );
        // `code` and `id` are the subquery's (statuses has them), `status_id` the row's.
        assert_eq!(reads("(SELECT code FROM statuses WHERE id = status_id)").unwrap(), ["status_id"]);
        assert_eq!(reads("status_code || '-' || orders.id").unwrap(), ["id", "status_code"]);
        // A self-lookup under an alias: `o2.code` is not the row's.
        assert_eq!(
            reads("(SELECT o2.code FROM orders o2 WHERE o2.id = orders.status_id)").unwrap(),
            ["status_id"]
        );
    }

    #[test]
    fn unqualified_names_next_to_an_unmanaged_table_are_ambiguous() {
        let err = reads("(SELECT x.label FROM elsewhere x WHERE x.id = status_id)").unwrap_err();
        assert!(err.contains("qualify it as `orders.status_id`"), "{err}");
        assert_eq!(
            reads("(SELECT x.label FROM elsewhere x WHERE x.id = orders.status_id)").unwrap(),
            ["status_id"]
        );
    }

    #[test]
    fn ctes_other_schemas_and_quoted_names_are_not_guessed() {
        // A CTE named like a managed table: its columns are unknown.
        let err =
            reads("(WITH statuses AS (SELECT 1 AS x) SELECT x FROM statuses WHERE code = 'a')").unwrap_err();
        assert!(err.contains("qualify it as `orders.code`"), "{err}");
        // A table of another schema, likewise.
        let err = reads("(SELECT s.label FROM other.statuses s WHERE s.id = status_id)").unwrap_err();
        assert!(err.contains("qualify it as `orders.status_id`"), "{err}");
        // Quoted names that match only ignoring case depend on the engine.
        let err = reads("\"Code\" || 'x'").unwrap_err();
        assert!(err.contains("only ignoring case"), "{err}");
        assert_eq!(reads("\"code\" || orders.\"id\"").unwrap(), ["code", "id"]);
        // A bare name for a declared name with capitals: Postgres folds it to lower case.
        let mut s = schema();
        let orders = s.tables.get_mut("orders").unwrap();
        orders.columns.insert("Total".into(), Column::new("Total", LogicalType::Text));
        assert!(row_columns("Total + 1", "orders", &s).unwrap_err().contains("only ignoring case"));
        assert_eq!(
            row_columns("\"Total\" + 1", "orders", &s).unwrap().into_iter().collect::<Vec<_>>(),
            ["Total"]
        );
        assert_eq!(reads("CODE").unwrap(), ["code"]);
        let err = reads("(SELECT s.label FROM statuses s WHERE s.id = \"ORDERS\".status_id)").unwrap_err();
        assert!(err.contains("only ignoring case"), "{err}");
    }

    #[test]
    fn qualifying_leaves_the_subquerys_names_alone() {
        let s = schema();
        let cols: Vec<String> = s.tables["orders"].columns.keys().cloned().collect();
        let tables = schema_columns(&s);
        let scope = RowScope { table: "orders", columns: &cols, tables: Some(&tables) };
        assert_eq!(
            qualify_row("(SELECT code FROM statuses WHERE id = status_id)", &scope, "NEW").unwrap(),
            "(SELECT code FROM statuses WHERE id = NEW.status_id)"
        );
        // Stored form round trip: normalize with the schema, qualify without it. The subquery's
        // `code` and `id` (which orders also has) get its table's name; `status_id` needs none.
        let stored =
            normalize_row("(SELECT code FROM statuses WHERE id = status_id) || orders.code", &scope).unwrap();
        assert_eq!(stored, "(SELECT statuses.code FROM statuses WHERE statuses.id = status_id) || code");
        let bare = RowScope::stored("orders", &cols);
        assert_eq!(
            qualify_row(&stored, &bare, "NEW").unwrap(),
            "(SELECT statuses.code FROM statuses WHERE statuses.id = NEW.status_id) || NEW.code"
        );
        assert_eq!(
            row_columns_in(&stored, &bare).unwrap().into_iter().collect::<Vec<_>>(),
            ["code", "status_id"]
        );
        // A correlated reference keeps the table's name only where the subquery's table shadows it.
        assert_eq!(
            normalize_row("(SELECT s.label FROM statuses s WHERE s.id = orders.status_id)", &scope).unwrap(),
            "(SELECT s.label FROM statuses s WHERE s.id = status_id)"
        );
        assert_eq!(
            normalize_row("(SELECT s.label FROM statuses s WHERE s.code = orders.code)", &scope).unwrap(),
            "(SELECT s.label FROM statuses s WHERE s.code = orders.code)"
        );
        assert_eq!(
            qualify_row("(SELECT s.label FROM statuses s WHERE s.code = orders.code)", &bare, "NEW").unwrap(),
            "(SELECT s.label FROM statuses s WHERE s.code = NEW.code)"
        );
        // Already stored: unchanged text.
        assert_eq!(normalize_row("lower(code)", &scope).unwrap(), "lower(code)");
        // Views qualify the row by the alias they read the table with.
        assert_eq!(qualify_row("orders.code || code", &scope, "t").unwrap(), "t.code || t.code");
    }

    #[test]
    fn lookups_must_match_on_a_unique_key() {
        let s = schema();
        let problems = |e: &str| multi_row_lookups(e, &s);
        assert!(problems("(SELECT s.code FROM statuses s WHERE s.id = orders.status_id)").is_empty());
        assert!(problems("(SELECT id FROM statuses WHERE code = orders.status_code)").is_empty());
        assert!(
            problems("(SELECT name FROM regions r WHERE r.code = orders.code AND r.country = 'NZ')")
                .is_empty()
        );
        assert!(
            problems("coalesce((SELECT s.code FROM statuses s WHERE orders.status_id = s.id), 'none')")
                .is_empty()
        );
        let one = |e: &str| {
            let p = problems(e);
            assert_eq!(p.len(), 1, "{e}: {p:?}");
            p[0].clone()
        };
        assert!(one("(SELECT name FROM regions r WHERE r.code = orders.code)").contains("(country, code)"));
        assert!(
            one("(SELECT s.code FROM statuses s WHERE s.label = orders.code)").contains("(id) or (code)")
        );
        assert!(
            one("(SELECT s.code FROM statuses s WHERE s.id = orders.status_id OR s.id = 1)")
                .contains("unique key")
        );
        assert!(
            one("(SELECT s.code FROM statuses s, tags t WHERE s.id = t.id)").contains("exactly one table")
        );
        assert!(one("(SELECT t.name FROM tags t WHERE t.id = orders.id)").contains("no primary key"));
        assert!(one("(SELECT x.v FROM elsewhere x WHERE x.id = orders.id)").contains("not managed"));
        // A window function is one row per row read.
        assert!(one("(SELECT max(s.label) OVER () FROM statuses s)").contains("unique key"));
        assert!(
            one("(WITH c AS (SELECT * FROM statuses) SELECT c.code FROM c WHERE c.id = orders.id)")
                .contains("WITH")
        );
        assert!(
            one("(SELECT s.code FROM other.statuses s WHERE s.id = orders.status_id)")
                .contains("without a schema")
        );
        assert!(
            one("(SELECT s.code FROM \"Statuses\" s WHERE s.id = orders.status_id)")
                .contains("only ignoring case")
        );
        // A quoted column name must match exactly to pin the key.
        assert!(
            one("(SELECT s.code FROM statuses s WHERE s.\"ID\" = orders.status_id)").contains("unique key")
        );
        assert!(problems("(SELECT s.code FROM statuses s WHERE s.\"id\" = orders.status_id)").is_empty());
        assert!(one("(SELECT s.code FROM statuses s WHERE s.id = s.id)").contains("unique key"));
        assert!(problems("EXISTS (SELECT 1 FROM tags t WHERE t.name = orders.code)").is_empty());
        // An aggregate without GROUP BY is one row, even over a table ruin does not manage.
        assert!(problems("(SELECT max(x.id) FROM elsewhere x WHERE x.v = orders.code)").is_empty());
        assert!(one("(SELECT max(t.id) FROM tags t GROUP BY t.name)").contains("no primary key"));
    }
}
