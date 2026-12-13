//! Checks on a desired schema beyond "references resolve": values that cannot work on any
//! engine (see [`neutral_problems`]), and each engine's naming and limit rules (see [`Rules`]).
//! Both run before planning, so the problem shows in `ruin validate` and `ruin plan` instead of
//! half-way through an apply.

use std::collections::{BTreeMap, BTreeSet};

use crate::schema::{Schema, Table};
use crate::types::LogicalType;

/// Prefix of the objects ruin creates for itself (`_ruin_meta`, rebuild tables, sync triggers).
pub const RESERVED_PREFIX: &str = "_ruin_";

/// The naming and size rules of one engine. Defaults are permissive: a dialect opts into each
/// rule it has.
#[derive(Debug, Clone, Copy)]
pub struct Rules {
    /// Longest identifier in bytes (Postgres truncates past 63, silently).
    pub max_identifier_bytes: Option<usize>,
    /// Longest identifier in characters (MySQL: 64).
    pub max_identifier_chars: Option<usize>,
    /// Index names are unique across the schema and share the namespace of tables and views
    /// (SQLite, Postgres), rather than being unique per table (MySQL).
    pub index_names_schema_wide: bool,
    /// Unique constraints are indexes under the constraint's name, in that same namespace
    /// (Postgres).
    pub unique_names_schema_wide: bool,
    /// Check and foreign key names are unique across the schema (MySQL), not per table.
    pub constraint_names_schema_wide: bool,
    /// Names that differ only in letter case are the same name (SQLite; MySQL for columns and
    /// indexes always, and for tables on case-insensitive file systems).
    pub case_insensitive_names: bool,
    /// `CREATE TABLE t ()` with no columns is allowed (Postgres).
    pub empty_tables: bool,
    /// `varchar` must have a length. MySQL has no unbounded varchar; use `text` or `varchar(n)`.
    pub varchar_needs_length: bool,
    /// Largest decimal precision and scale.
    pub max_decimal: Option<(u8, u8)>,
}

impl Default for Rules {
    fn default() -> Self {
        Rules {
            max_identifier_bytes: None,
            max_identifier_chars: None,
            index_names_schema_wide: false,
            unique_names_schema_wide: false,
            constraint_names_schema_wide: false,
            case_insensitive_names: false,
            empty_tables: true,
            varchar_needs_length: false,
            max_decimal: None,
        }
    }
}

/// Every check a desired schema gets before planning for `dialect`: references, values, the
/// engine's naming rules, and what the engine can represent.
pub fn validate_for(schema: &Schema, dialect: &dyn crate::Dialect) -> crate::Result<()> {
    schema.validate().map_err(crate::Error::Schema)?;
    if let Some(vt) = schema.virtual_tables.values().next()
        && !dialect.supports_virtual_tables()
    {
        return Err(crate::Error::Schema(format!(
            "virtual_table {}: {} has no virtual tables (they are SQLite's: FTS5, R-tree)",
            vt.name,
            dialect.name()
        )));
    }
    check_rules(schema, dialect)?;
    let mut normalized = schema.clone();
    crate::views::render_casts(&mut normalized, &Schema::default(), &|e, ty, c| dialect.view_cast(e, ty, c))
        .map_err(crate::Error::Schema)?;
    normalized.normalize();
    dialect.normalize_schema(&mut normalized);
    crate::indexes::validate(&normalized, dialect.name(), &dialect.index_support())?;
    dialect.validate_schema(&normalized)
}

/// The engine's naming and size rules alone (see [`Rules`]).
pub fn check_rules(schema: &Schema, dialect: &dyn crate::Dialect) -> crate::Result<()> {
    let problems = rule_problems(schema, &dialect.rules(), dialect.name());
    if problems.is_empty() { Ok(()) } else { Err(crate::Error::Schema(problems.join("\n"))) }
}

/// Problems with `schema` under one engine's `rules` (`engine` names it in messages).
pub fn rule_problems(schema: &Schema, rules: &Rules, engine: &str) -> Vec<String> {
    let mut problems = Vec::new();
    let fold = |name: &str| if rules.case_insensitive_names { name.to_lowercase() } else { name.to_string() };

    // Identifier length.
    let too_long = |name: &str| {
        rules.max_identifier_bytes.is_some_and(|max| name.len() > max)
            || rules.max_identifier_chars.is_some_and(|max| name.chars().count() > max)
    };
    let limit = match (rules.max_identifier_bytes, rules.max_identifier_chars) {
        (Some(b), _) => format!("{b} bytes"),
        (_, Some(c)) => format!("{c} characters"),
        _ => String::new(),
    };
    for (what, name) in all_names(schema) {
        if too_long(&name) {
            problems.push(format!(
                "{what} `{name}`: name is longer than {engine}'s limit of {limit} (the engine would \
                 truncate or refuse it)"
            ));
        }
    }

    // Namespaces: (scope, folded name) -> first owner.
    let mut seen: BTreeMap<(String, String), String> = BTreeMap::new();
    let mut claim = |problems: &mut Vec<String>, scope: &str, name: &str, owner: String| {
        if let Some(first) = seen.get(&(scope.to_string(), fold(name))) {
            problems.push(format!("{owner}: name clashes with {first} on {engine}"));
        } else {
            seen.insert((scope.to_string(), fold(name)), owner);
        }
    };
    for name in schema.tables.keys() {
        claim(&mut problems, "relation", name, format!("table `{name}`"));
    }
    for name in schema.views.keys() {
        claim(&mut problems, "relation", name, format!("view `{name}`"));
    }
    for name in schema.enums.keys() {
        claim(&mut problems, "type", name, format!("enum `{name}`"));
    }
    for table in schema.tables.values() {
        let t = &table.name;
        let index_scope =
            if rules.index_names_schema_wide { "relation".to_string() } else { format!("index:{t}") };
        let unique_scope =
            if rules.unique_names_schema_wide { "relation".to_string() } else { format!("index:{t}") };
        let constraint_scope = if rules.constraint_names_schema_wide {
            "constraint".to_string()
        } else {
            format!("constraint:{t}")
        };
        for name in table.indexes.keys() {
            claim(&mut problems, &index_scope, name, format!("table {t}, index `{name}`"));
        }
        for name in table.uniques.keys() {
            claim(&mut problems, &unique_scope, name, format!("table {t}, unique `{name}`"));
        }
        for name in table.checks.keys() {
            claim(&mut problems, &constraint_scope, name, format!("table {t}, check `{name}`"));
        }
        for fk in &table.foreign_keys {
            let name = fk.display_name(t);
            claim(&mut problems, &constraint_scope, &name, format!("table {t}, foreign_key `{name}`"));
        }
        if rules.case_insensitive_names {
            let mut columns = BTreeMap::new();
            for name in table.columns.keys() {
                if let Some(first) = columns.insert(name.to_lowercase(), name) {
                    problems.push(format!(
                        "table {t}: columns `{first}` and `{name}` differ only in case, which {engine} \
                         treats as the same name"
                    ));
                }
            }
        }

        if table.columns.is_empty() && !rules.empty_tables {
            problems.push(format!("table {t}: has no columns ({engine} needs at least one)"));
        }
        for col in table.columns.values() {
            match col.ty {
                LogicalType::Varchar { len: None } if rules.varchar_needs_length => problems.push(format!(
                    "{t}.{}: varchar needs a length on {engine}; use varchar(n), or text for unbounded \
                     strings",
                    col.name
                )),
                LogicalType::Decimal { precision, scale } => {
                    if let Some((max_p, max_s)) = rules.max_decimal
                        && (precision.is_some_and(|p| p > max_p) || scale.is_some_and(|s| s > max_s))
                    {
                        problems.push(format!(
                            "{t}.{}: {} exceeds {engine}'s limits (precision {max_p}, scale {max_s})",
                            col.name, col.ty
                        ));
                    }
                }
                _ => {}
            }
        }
    }
    problems
}

/// Every name the schema gives the engine, with what it names.
fn all_names(schema: &Schema) -> Vec<(String, String)> {
    let mut names = Vec::new();
    for e in schema.enums.values() {
        names.push(("enum".to_string(), e.name.clone()));
    }
    for v in schema.views.values() {
        names.push(("view".to_string(), v.name.clone()));
    }
    for table in schema.tables.values() {
        let t = &table.name;
        names.push(("table".to_string(), t.clone()));
        for c in table.columns.keys() {
            names.push((format!("table {t}, column"), c.clone()));
        }
        for i in table.indexes.keys() {
            names.push((format!("table {t}, index"), i.clone()));
        }
        for u in table.uniques.keys() {
            names.push((format!("table {t}, unique"), u.clone()));
        }
        for c in table.checks.keys() {
            names.push((format!("table {t}, check"), c.clone()));
        }
        for fk in table.foreign_keys.iter().filter_map(|fk| fk.name.as_ref()) {
            names.push((format!("table {t}, foreign_key"), fk.clone()));
        }
    }
    names
}

/// Problems no engine would accept, found without knowing the engine.
pub fn neutral_problems(schema: &Schema) -> Vec<String> {
    let mut problems = Vec::new();
    let reserved = |name: &str| name.starts_with(RESERVED_PREFIX);
    for (what, name) in all_names(schema).into_iter().filter(|(what, _)| !what.ends_with("column")) {
        if reserved(&name) {
            problems.push(format!(
                "{what} `{name}`: names starting with `{RESERVED_PREFIX}` are reserved for ruin"
            ));
        }
    }
    let mut table_renames = BTreeMap::new();
    for table in schema.tables.values() {
        for old in &table.renamed_from {
            if let Some(first) = table_renames.insert(old.clone(), &table.name) {
                problems.push(format!("tables `{first}` and `{}` are both renamed_from `{old}`", table.name));
            }
        }
        table_problems(schema, table, &mut problems);
    }
    problems
}

fn table_problems(schema: &Schema, table: &Table, problems: &mut Vec<String>) {
    let t = &table.name;
    let mut column_renames = BTreeMap::new();
    for col in table.columns.values() {
        for old in &col.renamed_from {
            if let Some(first) = column_renames.insert(old.clone(), &col.name) {
                problems.push(format!(
                    "table {t}: columns `{first}` and `{}` are both renamed_from `{old}`",
                    col.name
                ));
            }
        }
        match col.ty {
            LogicalType::Varchar { len: Some(0) } | LogicalType::Char { len: Some(0) } => {
                problems.push(format!("{t}.{}: {} has length 0", col.name, col.ty));
            }
            LogicalType::Decimal { precision: Some(0), .. } => {
                problems.push(format!("{t}.{}: {} has precision 0", col.name, col.ty));
            }
            LogicalType::Decimal { precision: Some(p), scale: Some(s) } if s > p => {
                problems.push(format!(
                    "{t}.{}: {}: the scale ({s}) is larger than the precision ({p}); decimal(p, s) has p \
                     digits in all, s of them after the point",
                    col.name, col.ty
                ));
            }
            _ => {}
        }
        if let Some(default) = &col.default
            && let Some(why) = default_problem(schema, &col.ty, default)
        {
            problems.push(format!("{t}.{}: default {default} {why}", col.name));
        }
        if let Some(g) = &col.generated {
            generated_problems(table, col, g, problems);
        }
    }

    if table.primary_key.as_ref().is_some_and(|pk| pk.columns.is_empty()) {
        problems.push(format!("table {t}, primary_key: no columns"));
    }
    for (kind, name, empty) in table
        .indexes
        .values()
        .map(|i| ("index", &i.name, i.keys.is_empty()))
        .chain(table.uniques.values().map(|u| ("unique", &u.name, u.columns.is_empty())))
    {
        if empty {
            problems.push(format!("table {t}, {kind} {name}: no columns"));
        }
    }
    for fk in &table.foreign_keys {
        if fk.columns.is_empty() {
            problems.push(format!("table {t}, foreign_key {}: no columns", fk.display_name(t)));
        }
    }

    // Unique constraints are indexes on most engines, and constraint names share a namespace.
    for name in table.uniques.keys().filter(|u| table.indexes.contains_key(*u)) {
        problems.push(format!("table {t}: index and unique are both named `{name}`"));
    }
    let mut constraints = BTreeSet::new();
    let names = table
        .uniques
        .keys()
        .cloned()
        .chain(table.checks.keys().cloned())
        .chain(table.foreign_keys.iter().map(|fk| fk.display_name(t)));
    for name in names {
        if !constraints.insert(name.clone()) {
            problems.push(format!("table {t}: more than one constraint is named `{name}`"));
        }
    }
}

/// Why a literal default can't be stored in a column of type `ty`, if it can't. Only plain
/// literals are judged; other SQL expressions are left to the engine.
fn default_problem(schema: &Schema, ty: &LogicalType, default: &str) -> Option<String> {
    let d = default.trim();
    let string = d
        .strip_prefix('\'')
        .and_then(|r| r.strip_suffix('\''))
        .filter(|inner| !inner.replace("''", "").contains('\''))
        .map(|inner| inner.replace("''", "'"));
    let boolean = d.eq_ignore_ascii_case("true") || d.eq_ignore_ascii_case("false");
    let number = is_number(d);
    match ty {
        LogicalType::Int { .. } | LogicalType::Float { .. } | LogicalType::Decimal { .. } => {
            if boolean || string.as_deref().is_some_and(|s| !is_number(s.trim())) {
                return Some(format!("is not a number, but the column is {ty}"));
            }
            // A quoted value is parsed as the column's type: '1.5' is not an int. A bare number is
            // cast, which only fails for a fraction.
            let not_whole = match &string {
                Some(s) => s.trim().parse::<i128>().is_err(),
                None => number && d.parse::<f64>().is_ok_and(|n| n.fract() != 0.0),
            };
            if matches!(ty, LogicalType::Int { .. }) && not_whole {
                return Some(format!("is not a whole number, but the column is {ty}"));
            }
        }
        LogicalType::Bool => {
            const WORDS: &[&str] = &["true", "false", "t", "f", "yes", "no", "y", "n", "on", "off", "1", "0"];
            let ok = match &string {
                Some(s) => WORDS.contains(&s.trim().to_ascii_lowercase().as_str()),
                None => !number || d == "0" || d == "1",
            };
            if !ok {
                return Some("is not a boolean; use true or false".to_string());
            }
        }
        LogicalType::Enum { name } => {
            let values = &schema.enums.get(name)?.values;
            if boolean || number {
                return Some(format!("is not one of enum {name}'s values"));
            }
            if let Some(s) = &string
                && !values.contains(s)
            {
                return Some(format!("is not one of enum {name}'s values ({})", values.join(", ")));
            }
        }
        LogicalType::Varchar { .. } | LogicalType::Char { .. } | LogicalType::Text if boolean => {
            return Some(format!(
                "is a boolean, which engines store differently in a {ty} column ('true', '1'); quote the \
                 text you mean"
            ));
        }
        LogicalType::Varchar { len: Some(len) } | LogicalType::Char { len: Some(len) }
            if string.as_ref().is_some_and(|s| s.chars().count() > *len as usize) =>
        {
            return Some(format!("is longer than {ty} allows"));
        }
        _ => {}
    }
    None
}

/// A plain decimal number, optionally signed, with optional fraction and exponent.
fn is_number(s: &str) -> bool {
    let s = s.strip_prefix(['-', '+']).unwrap_or(s);
    s.bytes().any(|b| b.is_ascii_digit())
        && s.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'-' | b'+'))
        && s.parse::<f64>().is_ok()
}

/// A generated column computes its value: it has no default and no identity, is not part of the
/// primary key, and reads only columns of its own table (as far as its expression parses).
fn generated_problems(
    table: &Table,
    col: &crate::schema::Column,
    g: &crate::schema::Generated,
    problems: &mut Vec<String>,
) {
    let at = format!("{}.{}", table.name, col.name);
    if col.default.is_some() {
        problems.push(format!("{at}: a generated column has no default (its value is computed)"));
    }
    if col.identity {
        problems.push(format!("{at}: a generated column cannot be an identity column"));
    }
    if table.primary_key.as_ref().is_some_and(|pk| pk.columns.contains(&col.name)) {
        problems.push(format!(
            "{at}: a generated column cannot be part of the primary key (Postgres and SQLite refuse it)"
        ));
    }
    if g.expr.trim().is_empty() {
        problems.push(format!("{at}: `generated` is empty"));
        return;
    }
    for read in crate::views::referenced_columns(&g.expr) {
        if read.eq_ignore_ascii_case(&col.name) {
            problems.push(format!("{at}: a generated column cannot read itself"));
        } else if !table.columns.keys().any(|k| k.eq_ignore_ascii_case(&read)) {
            problems.push(format!("{at}: generated reads {read}, which is not a column of {}", table.name));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{Check, Column, Enum, Index};

    fn table(name: &str, cols: &[(&str, LogicalType)]) -> Table {
        let mut t = Table::new(name);
        for (c, ty) in cols {
            t.columns.insert(c.to_string(), Column::new(*c, ty.clone()));
        }
        t
    }

    fn schema(tables: Vec<Table>) -> Schema {
        let mut s = Schema::default();
        for t in tables {
            s.tables.insert(t.name.clone(), t);
        }
        s
    }

    fn with_default(ty: LogicalType, default: &str) -> Vec<String> {
        let mut t = table("t", &[("c", ty)]);
        t.columns["c"].default = Some(default.into());
        let mut s = schema(vec![t]);
        s.enums.insert("e".into(), Enum::new("e", vec!["a".into(), "it's".into()]));
        neutral_problems(&s)
    }

    #[test]
    fn literal_defaults_must_fit_the_type() {
        let int = LogicalType::Int { bits: 32 };
        assert_eq!(with_default(int.clone(), "'abc'").len(), 1);
        assert_eq!(with_default(int.clone(), "TRUE").len(), 1);
        assert_eq!(with_default(int.clone(), "1.5").len(), 1);
        assert!(with_default(int.clone(), "'42'").is_empty());
        assert!(with_default(int.clone(), "-7").is_empty());
        assert!(with_default(int, "nextval('s')").is_empty(), "expressions are left to the engine");
        let dec = LogicalType::Decimal { precision: Some(10), scale: Some(2) };
        assert!(with_default(dec.clone(), "1.50").is_empty());
        assert_eq!(with_default(dec, "'x'").len(), 1);

        let e = LogicalType::Enum { name: "e".into() };
        assert!(with_default(e.clone(), "'it''s'").is_empty());
        let p = with_default(e.clone(), "'zzz'");
        assert!(p[0].contains("is not one of enum e's values (a, it's)"), "{p:?}");
        assert_eq!(with_default(e, "1").len(), 1);

        assert!(with_default(LogicalType::Bool, "FALSE").is_empty());
        assert!(with_default(LogicalType::Bool, "0").is_empty());
        assert!(with_default(LogicalType::Bool, "'yes'").is_empty());
        assert_eq!(with_default(LogicalType::Bool, "'maybe'").len(), 1);
        assert_eq!(with_default(LogicalType::Bool, "2").len(), 1);

        assert_eq!(with_default(LogicalType::Varchar { len: Some(3) }, "'abcd'").len(), 1);
        assert_eq!(with_default(LogicalType::Varchar { len: None }, "TRUE").len(), 1);
        assert!(with_default(LogicalType::Text, "5").is_empty());
    }

    #[test]
    fn type_parameters_must_make_sense() {
        let p = with_default(LogicalType::Decimal { precision: Some(2), scale: Some(5) }, "NULL");
        assert!(p[0].contains("scale (5) is larger than the precision (2)"), "{p:?}");
        assert_eq!(with_default(LogicalType::Varchar { len: Some(0) }, "NULL").len(), 1);
    }

    #[test]
    fn shapes_and_reserved_names() {
        let mut t = table("_ruin_meta", &[("a", LogicalType::Text), ("b", LogicalType::Text)]);
        t.columns["a"].renamed_from = vec!["x".into()];
        t.columns["b"].renamed_from = vec!["x".into()];
        t.indexes.insert("i".into(), Index::on_columns("i", vec![], false));
        t.checks.insert("i".into(), Check { name: "i".into(), expr: "a > 0".into() });
        let p = neutral_problems(&schema(vec![t])).join("\n");
        assert!(p.contains("table `_ruin_meta`: names starting with `_ruin_` are reserved"), "{p}");
        assert!(p.contains("columns `a` and `b` are both renamed_from `x`"), "{p}");
        assert!(p.contains("index i: no columns"), "{p}");
    }

    fn indexed(names: &[(&str, &str)]) -> Schema {
        schema(
            names
                .iter()
                .map(|(t, i)| {
                    let mut t = table(t, &[("id", LogicalType::Int { bits: 32 })]);
                    t.indexes
                        .insert(i.to_string(), Index::on_columns(i.to_string(), vec!["id".into()], false));
                    t
                })
                .collect(),
        )
    }

    #[test]
    fn index_names_follow_the_engine_namespace() {
        let s = indexed(&[("a", "by_id"), ("b", "by_id")]);
        let global = Rules { index_names_schema_wide: true, ..Rules::default() };
        let p = rule_problems(&s, &global, "postgres");
        assert_eq!(p, ["table b, index `by_id`: name clashes with table a, index `by_id` on postgres"]);
        assert!(rule_problems(&s, &Rules::default(), "mysql").is_empty());
        // An index named like a table.
        let s = indexed(&[("a", "b"), ("b", "x")]);
        assert_eq!(rule_problems(&s, &global, "postgres").len(), 1);
    }

    #[test]
    fn checks_are_schema_wide_where_the_engine_says() {
        let mut a = table("a", &[("id", LogicalType::Int { bits: 32 })]);
        a.checks.insert("pos".into(), Check { name: "pos".into(), expr: "id > 0".into() });
        let mut b = a.clone();
        b.name = "b".into();
        let s = schema(vec![a, b]);
        assert!(rule_problems(&s, &Rules::default(), "postgres").is_empty());
        let mysql = Rules { constraint_names_schema_wide: true, ..Rules::default() };
        assert_eq!(rule_problems(&s, &mysql, "mysql").len(), 1);
    }

    #[test]
    fn case_and_length() {
        let s = schema(vec![
            table("Users", &[("id", LogicalType::Int { bits: 32 })]),
            table("users", &[("Name", LogicalType::Text), ("name", LogicalType::Text)]),
            table(&"x".repeat(64), &[("id", LogicalType::Int { bits: 32 })]),
        ]);
        let folding = Rules { case_insensitive_names: true, ..Rules::default() };
        let p = rule_problems(&s, &folding, "sqlite").join("\n");
        assert!(p.contains("table `users`: name clashes with table `Users`"), "{p}");
        assert!(p.contains("columns `Name` and `name` differ only in case"), "{p}");
        assert!(rule_problems(&s, &Rules::default(), "postgres").is_empty());

        let pg = Rules { max_identifier_bytes: Some(63), ..Rules::default() };
        let p = rule_problems(&s, &pg, "postgres");
        assert!(p.len() == 1 && p[0].contains("longer than postgres's limit of 63 bytes"), "{p:?}");
        let s = schema(vec![table(&"é".repeat(40), &[("id", LogicalType::Int { bits: 32 })])]);
        assert_eq!(rule_problems(&s, &pg, "postgres").len(), 1, "80 bytes");
        let my = Rules { max_identifier_chars: Some(64), ..Rules::default() };
        assert!(rule_problems(&s, &my, "mysql").is_empty(), "40 characters");
    }

    #[test]
    fn mysql_types() {
        let s = schema(vec![
            table(
                "t",
                &[
                    ("v", LogicalType::Varchar { len: None }),
                    ("d", LogicalType::Decimal { precision: Some(70), scale: Some(2) }),
                ],
            ),
            Table::new("empty"),
        ]);
        let mysql = Rules {
            varchar_needs_length: true,
            max_decimal: Some((65, 30)),
            empty_tables: false,
            ..Rules::default()
        };
        let p = rule_problems(&s, &mysql, "mysql").join("\n");
        assert!(p.contains("t.v: varchar needs a length on mysql"), "{p}");
        assert!(p.contains("t.d: decimal(70, 2) exceeds mysql's limits"), "{p}");
        assert!(p.contains("table empty: has no columns"), "{p}");
        assert!(rule_problems(&s, &Rules::default(), "postgres").is_empty());
    }
}
