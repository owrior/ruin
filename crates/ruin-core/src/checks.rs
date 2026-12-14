//! Recognising check changes that only admit more rows ("widening"), so they need no approval and
//! cannot fail on existing data.
//!
//! Only one shape is understood: one plain column compared with a list of literals.
//!
//! - `kind IN ('a', 'b')`
//! - `kind = 'a' OR kind = 'b'` (any parenthesisation)
//! - Postgres' stored form, `kind = ANY (ARRAY['a'::text, 'b'::text])`, including the casts it
//!   adds around `varchar` columns (`(kind)::text`, `(ARRAY[...])::text[]`), as long as each cast
//!   is to unbounded `text` or `varchar` (a bounded cast could truncate, changing the value)
//! - MySQL's charset introducer, `_utf8mb4'a'`, and backticked names
//!
//! Anything else (NULL in the list, `NOT`, qualified or function-wrapped columns, other casts,
//! escapes, trailing tokens) is not recognised, and the change counts as one that may fail.
//! Errs towards "not a widening": the worst outcome is a hazard that was not needed.

use std::collections::BTreeSet;

use crate::dialect::Dialect;
use crate::logical::LogicalOp;

/// What introspection puts after the expression of a check the engine has not validated
/// (Postgres' `NOT VALID`), so it differs from every check the schema files can declare: plans
/// drop it, or add it again where the files declare it (see `docs/design/security.md`). A
/// dump leaves it to an `ignore` rule instead ([`crate::state::dump_state`]).
pub const NOT_VALID: &str = " NOT VALID";

/// The name suffix of the check ruin adds to make a column `NOT NULL` without a long lock
/// (Postgres), and drops once it has: one in the database was left by an apply stopped midway.
pub const NOT_NULL_SUFFIX: &str = "__ruin_not_null";

/// Whether every row `from` admits is admitted by `to`: both test the same column against
/// literal lists and `to`'s list contains `from`'s. Compared as written first; then, if the
/// dialect's normalised check form keeps literals' case (MySQL's lowercases everything, so
/// `'A'` and `'a'` would look alike), as normalised.
pub fn widens(dialect: &dyn Dialect, from: &str, to: &str) -> bool {
    widens_as_written(from, to)
        || (dialect.check_normalization_preserves_case()
            && widens_as_written(&dialect.normalize_check(from), &dialect.normalize_check(to)))
}

/// [`widens`], on the expressions exactly as given.
pub fn widens_as_written(from: &str, to: &str) -> bool {
    let (Some(a), Some(b)) = (membership(from), membership(to)) else { return false };
    a.column.same_as(&b.column) && a.kind == b.kind && a.values.is_subset(&b.values)
}

/// Recomputes a check replacement's `widening` flag, so a saved plan whose file was edited to
/// claim a widening still carries the hazard.
pub fn refresh_widening(op: &mut LogicalOp, dialect: &dyn Dialect) {
    if let LogicalOp::ReplaceCheck { from, to, widening, .. } = op {
        *widening = widens(dialect, &from.expr, &to.expr);
    }
}

/// `column ∈ values`, as recognised from an expression.
#[derive(Debug, PartialEq)]
struct Membership {
    column: ColumnRef,
    /// Whether the values are strings or numbers (never mixed: engines compare mixed lists by
    /// rules of their own).
    kind: LiteralKind,
    /// Each literal's source text (strings without their quotes); equal text, equal value.
    values: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq)]
struct ColumnRef {
    name: String,
    quoted: bool,
}

impl ColumnRef {
    /// Whether two references certainly name the same column on every engine: bare names fold
    /// case everywhere (Postgres to lower case; MySQL and SQLite ignore it), quoted names are
    /// exact.
    fn same_as(&self, other: &ColumnRef) -> bool {
        match (self.quoted, other.quoted) {
            (false, false) => self.name.eq_ignore_ascii_case(&other.name),
            (true, true) => self.name == other.name,
            (true, false) => self.name == other.name.to_ascii_lowercase(),
            (false, true) => other.name == self.name.to_ascii_lowercase(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiteralKind {
    Text,
    Number,
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    /// A bare word: identifier or keyword.
    Word(String),
    /// `"name"` or `` `name` ``.
    Quoted(String),
    /// A string literal's contents, as written between the quotes.
    Text(String),
    Number(String),
    Punct(&'static str),
}

fn tokenize(s: &str) -> Option<Vec<Token>> {
    let chars: Vec<char> = s.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    let text = |i: &mut usize| -> Option<String> {
        // At an opening quote. `''` is an escaped quote; a backslash may be an escape on MySQL
        // and not elsewhere, so a literal containing one is not interpreted.
        *i += 1;
        let mut out = String::new();
        loop {
            match chars.get(*i)? {
                '\'' if chars.get(*i + 1) == Some(&'\'') => {
                    out.push_str("''");
                    *i += 2;
                }
                '\'' => {
                    *i += 1;
                    return Some(out);
                }
                '\\' => return None,
                c => {
                    out.push(*c);
                    *i += 1;
                }
            }
        }
    };
    while i < chars.len() {
        let c = chars[i];
        match c {
            c if c.is_whitespace() => i += 1,
            '\'' => tokens.push(Token::Text(text(&mut i)?)),
            '"' | '`' => {
                let mut name = String::new();
                i += 1;
                loop {
                    let n = *chars.get(i)?;
                    i += 1;
                    if n == c {
                        if chars.get(i) == Some(&c) {
                            name.push(c);
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    name.push(n);
                }
                tokens.push(Token::Quoted(name));
            }
            c if c.is_ascii_digit() || (c == '-' && chars.get(i + 1).is_some_and(char::is_ascii_digit)) => {
                let start = i;
                i += 1;
                while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                    i += 1;
                }
                if chars.get(i).is_some_and(|n| n.is_alphanumeric() || *n == '_') {
                    return None;
                }
                tokens.push(Token::Number(chars[start..i].iter().collect()));
            }
            c if c.is_alphabetic() || c == '_' => {
                let start = i;
                while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '$') {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                // A charset introducer: `_utf8mb4'x'` is the literal 'x'.
                if chars.get(i) == Some(&'\'') && word.starts_with('_') {
                    if !word.eq_ignore_ascii_case("_utf8mb4") {
                        return None;
                    }
                    tokens.push(Token::Text(text(&mut i)?));
                } else {
                    tokens.push(Token::Word(word));
                }
            }
            _ => {
                let punct = ["::", "(", ")", ",", "=", "[", "]"]
                    .into_iter()
                    .find(|p| p.chars().enumerate().all(|(k, pc)| chars.get(i + k) == Some(&pc)))?;
                i += punct.len();
                tokens.push(Token::Punct(punct));
            }
        }
    }
    Some(tokens)
}

const KEYWORDS: &[&str] = &[
    "and", "any", "array", "between", "case", "false", "in", "is", "like", "not", "null", "or", "some",
    "true",
];

/// A literal: its kind and source text.
type Literal = (LiteralKind, String);

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn peek_at(&self, k: usize) -> Option<&Token> {
        self.tokens.get(self.pos + k)
    }

    fn eat_punct(&mut self, p: &str) -> bool {
        if matches!(self.peek(), Some(Token::Punct(q)) if *q == p) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn eat_word(&mut self, w: &str) -> bool {
        if matches!(self.peek(), Some(Token::Word(x)) if x.eq_ignore_ascii_case(w)) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    /// `disjunct (OR disjunct)*`, all over one column.
    fn disjunction(&mut self) -> Option<(ColumnRef, Vec<Literal>)> {
        let (column, mut values) = self.disjunct()?;
        while self.eat_word("or") {
            let (other, more) = self.disjunct()?;
            if !column.same_as(&other) {
                return None;
            }
            values.extend(more);
        }
        Some((column, values))
    }

    fn disjunct(&mut self) -> Option<(ColumnRef, Vec<Literal>)> {
        // A parenthesised disjunction, unless the parentheses wrap only the column (`(kind)::text`).
        if matches!(self.peek(), Some(Token::Punct("("))) && !self.wraps_column() {
            self.pos += 1;
            let inner = self.disjunction()?;
            return self.eat_punct(")").then_some(inner);
        }
        let column = self.column()?;
        if self.eat_word("in") {
            if !self.eat_punct("(") {
                return None;
            }
            let mut values = vec![self.literal()?];
            while self.eat_punct(",") {
                values.push(self.literal()?);
            }
            return self.eat_punct(")").then_some((column, values));
        }
        if !self.eat_punct("=") {
            return None;
        }
        if self.eat_word("any") {
            if !self.eat_punct("(") {
                return None;
            }
            let values = self.array()?;
            return self.eat_punct(")").then_some((column, values));
        }
        Some((column, vec![self.literal()?]))
    }

    /// Whether the `(` at the cursor wraps a lone column reference (`(kind)` then `::`).
    fn wraps_column(&self) -> bool {
        matches!(self.peek_at(1), Some(Token::Word(_) | Token::Quoted(_)))
            && matches!(self.peek_at(2), Some(Token::Punct(")")))
            && matches!(self.peek_at(3), Some(Token::Punct("::")))
    }

    fn column(&mut self) -> Option<ColumnRef> {
        let column = if self.eat_punct("(") {
            let c = self.column()?;
            if !self.eat_punct(")") {
                return None;
            }
            c
        } else {
            let column = match self.peek()? {
                Token::Word(w) if !KEYWORDS.contains(&w.to_ascii_lowercase().as_str()) => {
                    ColumnRef { name: w.clone(), quoted: false }
                }
                Token::Quoted(q) => ColumnRef { name: q.clone(), quoted: true },
                _ => return None,
            };
            self.pos += 1;
            // Qualified names and function calls are not plain columns.
            if matches!(self.peek(), Some(Token::Punct("("))) {
                return None;
            }
            column
        };
        self.casts(false)?;
        Some(column)
    }

    fn literal(&mut self) -> Option<Literal> {
        let literal = if self.eat_punct("(") {
            let l = self.literal()?;
            if !self.eat_punct(")") {
                return None;
            }
            l
        } else {
            let l = match self.peek()? {
                Token::Text(t) => (LiteralKind::Text, t.clone()),
                Token::Number(n) => (LiteralKind::Number, n.clone()),
                _ => return None,
            };
            self.pos += 1;
            l
        };
        self.casts(false)?;
        Some(literal)
    }

    /// `ARRAY[lit, ...]`, possibly parenthesised and cast to an array of text.
    fn array(&mut self) -> Option<Vec<Literal>> {
        let values = if self.eat_punct("(") {
            let v = self.array()?;
            if !self.eat_punct(")") {
                return None;
            }
            v
        } else {
            if !self.eat_word("array") || !self.eat_punct("[") {
                return None;
            }
            let mut values = vec![self.literal()?];
            while self.eat_punct(",") {
                values.push(self.literal()?);
            }
            if !self.eat_punct("]") {
                return None;
            }
            values
        };
        self.casts(true)?;
        Some(values)
    }

    /// Any number of `::type` casts, each to unbounded `text` or `varchar` (`[]` for arrays).
    fn casts(&mut self, array: bool) -> Option<()> {
        while self.eat_punct("::") {
            let ok = match self.peek() {
                Some(Token::Word(w))
                    if w.eq_ignore_ascii_case("text") || w.eq_ignore_ascii_case("varchar") =>
                {
                    self.pos += 1;
                    true
                }
                Some(Token::Word(w)) if w.eq_ignore_ascii_case("character") => {
                    self.pos += 1;
                    self.eat_word("varying")
                }
                _ => false,
            };
            if !ok {
                return None;
            }
            let is_array = self.eat_punct("[") && self.eat_punct("]");
            if is_array != array {
                return None;
            }
        }
        Some(())
    }
}

fn membership(expr: &str) -> Option<Membership> {
    let mut parser = Parser { tokens: tokenize(expr)?, pos: 0 };
    let (column, literals) = parser.disjunction()?;
    if parser.pos != parser.tokens.len() {
        return None;
    }
    let kind = literals.first()?.0;
    if literals.iter().any(|(k, _)| *k != kind) {
        return None;
    }
    Some(Membership { column, kind, values: literals.into_iter().map(|(_, v)| v).collect() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(expr: &str) -> Option<Vec<String>> {
        membership(expr).map(|m| m.values.into_iter().collect())
    }

    #[test]
    fn recognises_in_lists_and_or_chains() {
        assert_eq!(values("kind IN ('a', 'b')").unwrap(), ["a", "b"]);
        assert_eq!(values("((kind = 'a') OR (kind = 'b')) OR kind = 'c'").unwrap(), ["a", "b", "c"]);
        assert_eq!(values("n in (1, 2, -3)").unwrap(), ["-3", "1", "2"]);
        assert_eq!(values("\"Kind\" IN ('it''s')").unwrap(), ["it''s"]);
    }

    #[test]
    fn recognises_postgres_stored_forms() {
        assert_eq!(values("(kind = ANY (ARRAY['a'::text, 'b'::text]))").unwrap(), ["a", "b"]);
        assert_eq!(
            values("((kind)::text = ANY ((ARRAY['a'::character varying, 'b'::character varying])::text[]))")
                .unwrap(),
            ["a", "b"]
        );
        assert_eq!(values("(kind = 'a'::text)").unwrap(), ["a"]);
        assert_eq!(values("kind = 'a'::text OR kind = 'b'::character varying").unwrap(), ["a", "b"]);
        assert_eq!(values("(n = ANY (ARRAY[1, 2]))").unwrap(), ["1", "2"]);
    }

    #[test]
    fn recognises_mysql_stored_forms() {
        assert_eq!(values("(`kind` in (_utf8mb4'a',_utf8mb4'b'))").unwrap(), ["a", "b"]);
    }

    #[test]
    fn refuses_anything_else() {
        for expr in [
            "kind IN ('a', NULL)",
            "kind NOT IN ('a')",
            "t.kind IN ('a')",
            "lower(kind) IN ('a')",
            "kind IN ('a') AND n > 0",
            "kind IN ('a') x",
            "kind = 'a' OR other = 'b'",
            "kind IN ('a', 1)",
            "kind = ANY (ARRAY['a'::varchar(1)])",
            "kind = ANY (ARRAY['a'::mood])",
            "(kind)::char = 'a'",
            "kind IN ('a\\'b')",
            "kind IN (_latin1'a')",
            "kind > 'a'",
            "kind IN ()",
            "kind = other",
        ] {
            assert_eq!(membership(expr), None, "{expr}");
        }
    }

    #[test]
    fn widening_needs_a_superset_on_the_same_column() {
        assert!(widens_as_written("kind IN ('a', 'b')", "kind IN ('a', 'b', 'c')"));
        assert!(widens_as_written("kind = 'a' OR kind = 'b'", "kind IN ('b', 'a', 'c')"));
        assert!(widens_as_written("(kind = ANY (ARRAY['a'::text, 'b'::text]))", "KIND IN ('a', 'b', 'c')"));
        assert!(widens_as_written("(`kind` in (_utf8mb4'a'))", "`kind` IN ('a', 'b')"));
        // Narrowing, another column, case, mixed kinds.
        assert!(!widens_as_written("kind IN ('a', 'b')", "kind IN ('a')"));
        assert!(!widens_as_written("kind IN ('a')", "other IN ('a', 'b')"));
        assert!(!widens_as_written("kind IN ('a')", "kind IN ('A', 'b')"));
        assert!(!widens_as_written("n IN (1)", "n IN ('1', '2')"));
        assert!(!widens_as_written("kind IN ('a')", "kind IN ('a', NULL)"));
    }

    #[test]
    fn quoted_names_match_conservatively() {
        assert!(widens_as_written("\"kind\" IN ('a')", "kind IN ('a', 'b')"));
        assert!(widens_as_written("\"kind\" IN ('a')", "KIND IN ('a', 'b')"));
        // Postgres keeps "Kind" distinct from Kind (which folds to kind).
        assert!(!widens_as_written("\"Kind\" IN ('a')", "Kind IN ('a', 'b')"));
        assert!(!widens_as_written("\"Kind\" IN ('a')", "\"kind\" IN ('a', 'b')"));
    }
}
