use ruin_core::casts::CastSafety;
use ruin_core::lifecycle::BackfillSource;
use ruin_core::locks::{Blocks, Duration, Lock};
use ruin_core::logical::{Hazard, LogicalOp};
use ruin_core::physical::{Statement, StepKind};
use ruin_core::schema::{Column, ForeignKey, Index, ReferentialAction, Role, Schema, SyncTrigger, Unique};
use ruin_core::sql::{SqlWriter, lower_standard, strip_wrapping_parens};
use ruin_core::types::{Family, LogicalType, lookup_alias, split_type_name};
use ruin_core::version::Version;
use ruin_core::views::{canonical_expr, qualify_columns};
use ruin_core::{Capabilities, Dialect, Error, Result};

/// Names as written by users and as reported in `information_schema.COLUMNS.COLUMN_TYPE`.
/// `tinyint(1)` is handled separately (it is MySQL's boolean).
const ALIASES: &[(&str, Family)] = &[
    ("tinyint", Family::SmallInt),
    ("smallint", Family::SmallInt),
    ("mediumint", Family::Int),
    ("int", Family::Int),
    ("integer", Family::Int),
    ("bigint", Family::BigInt),
    ("float", Family::Real),
    ("double", Family::Double),
    ("real", Family::Double),
    ("decimal", Family::Decimal),
    ("numeric", Family::Decimal),
    ("varchar", Family::Varchar),
    ("char", Family::Char),
    ("tinytext", Family::Text),
    ("text", Family::Text),
    ("mediumtext", Family::Text),
    ("longtext", Family::Text),
    ("tinyblob", Family::Bytes),
    ("blob", Family::Bytes),
    ("mediumblob", Family::Bytes),
    ("longblob", Family::Bytes),
    ("varbinary", Family::Bytes),
    ("binary", Family::Bytes),
    ("bool", Family::Bool),
    ("boolean", Family::Bool),
    ("date", Family::Date),
    ("time", Family::Time),
    ("datetime", Family::Timestamp),
    ("timestamp", Family::TimestampTz),
    ("json", Family::Json),
];

/// Check constraints are enforced from 8.0.16, `RENAME COLUMN` exists from 8.0, and
/// `ALTER TABLE ... DROP CHECK` from 8.0.19.
pub const MIN_VERSION: Version = Version::new(8, 0, 19);

/// Newest version this dialect has been checked against; the default for offline planning.
pub const LATEST_VERSION: Version = Version::new(8, 4, 0);

/// MySQL needs a length for `VARCHAR`; neutral `varchar` without one gets this.
const DEFAULT_VARCHAR: u32 = 255;

#[derive(Debug, Clone, Copy)]
pub struct MysqlDialect {
    version: Version,
}

impl MysqlDialect {
    pub fn new(version: Version) -> Result<Self> {
        if version < MIN_VERSION {
            return Err(Error::UnsupportedVersion {
                dialect: "mysql",
                version: version.to_string(),
                minimum: MIN_VERSION.to_string(),
            });
        }
        Ok(MysqlDialect { version })
    }
}

impl Default for MysqlDialect {
    fn default() -> Self {
        MysqlDialect { version: LATEST_VERSION }
    }
}

/// Types MySQL cannot index (without a prefix length, which would change what "unique" means).
/// InnoDB's limit on an index key (DYNAMIC and COMPRESSED row formats, the default).
const MAX_KEY_BYTES: u64 = 3072;

/// The most bytes `index`'s key can take, counting utf8mb4 characters as 4 bytes; `None` when a
/// key's size isn't known (an expression other than `lower`/`upper` of a column, a native type).
fn key_bytes(table: &ruin_core::Table, index: &ruin_core::Index) -> Option<u64> {
    let mut total = 0;
    for key in &index.keys {
        let col = match (key.column(), key.expr()) {
            (Some(c), _) => c.to_string(),
            (None, Some(e)) => {
                let lower = e.trim().to_ascii_lowercase();
                let inner = lower
                    .strip_prefix("lower(")
                    .or_else(|| lower.strip_prefix("upper("))
                    .and_then(|r| r.strip_suffix(')'))?;
                inner.trim().trim_matches('`').to_string()
            }
            _ => return None,
        };
        let ty = &table.columns.values().find(|c| c.name.eq_ignore_ascii_case(&col))?.ty;
        let chars = |n: u32| u64::from(key.prefix.map_or(n, |p| p.min(n))) * 4;
        total += match ty {
            LogicalType::Varchar { len: Some(n) } | LogicalType::Char { len: Some(n) } => chars(*n),
            LogicalType::Text | LogicalType::Bytes => u64::from(key.prefix?) * 4,
            LogicalType::Int { bits } => u64::from(*bits / 8),
            LogicalType::Bool => 1,
            LogicalType::Decimal { .. } | LogicalType::Float { .. } => 16,
            LogicalType::Date | LogicalType::Time | LogicalType::Timestamp { .. } => 8,
            LogicalType::Uuid => 36 * 4,
            _ => return None,
        };
    }
    Some(total)
}

fn unindexable(ty: &LogicalType) -> bool {
    match ty {
        LogicalType::Text | LogicalType::Bytes | LogicalType::Json => true,
        LogicalType::Native(s) => {
            let base = split_type_name(&s.to_ascii_lowercase()).0;
            base.ends_with("text") || base.ends_with("blob") || base == "json"
        }
        _ => false,
    }
}

fn is_literal(expr: &str) -> bool {
    let s = expr.trim();
    s.parse::<f64>().is_ok()
        || matches!(s.to_ascii_uppercase().as_str(), "NULL" | "TRUE" | "FALSE")
        || standard_string_literal(s).is_some()
}

/// Type text as MySQL reports it in `COLUMN_TYPE`: lower case, no space after commas.
fn canonical_type_text(ty: &str) -> String {
    ty.trim().to_ascii_lowercase().replace(", ", ",")
}

/// Splits `CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP` into its default and `ON UPDATE` parts.
pub(crate) fn split_on_update(expr: &str) -> Option<(&str, &str)> {
    let i = expr.to_ascii_uppercase().find(" ON UPDATE ")?;
    Some((expr[..i].trim(), expr[i + " ON UPDATE ".len()..].trim()))
}

/// A numeric literal in one spelling: `0.00` → `0`, `-12.500` → `-12.5`, `1e3` → `1000`.
fn canonical_number(s: &str) -> Option<String> {
    let body = s.strip_prefix(['-', '+']).unwrap_or(s);
    let numeric = !body.is_empty()
        && body.starts_with(|c: char| c.is_ascii_digit() || c == '.')
        && body.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '-' | '+'));
    if !numeric || s.parse::<f64>().is_err() {
        return None;
    }
    let negative = s.starts_with('-');
    let out = if body.contains(['e', 'E']) {
        s.parse::<f64>().ok()?.abs().to_string()
    } else {
        let (int, frac) = body.split_once('.').unwrap_or((body, ""));
        let int = int.trim_start_matches('0');
        let frac = frac.trim_end_matches('0');
        let int = if int.is_empty() { "0" } else { int };
        if frac.is_empty() { int.to_string() } else { format!("{int}.{frac}") }
    };
    Some(if negative && out != "0" { format!("-{out}") } else { out })
}

/// A plain string literal in standard SQL (`'it''s'`), unescaped; `None` for anything else.
fn standard_string_literal(expr: &str) -> Option<String> {
    let inner = expr.trim().strip_prefix('\'')?.strip_suffix('\'')?;
    (!inner.replace("''", "").contains('\'')).then(|| inner.replace("''", "'"))
}

/// Removes charset introducers (`_utf8mb4'x'` → `'x'`) and backticks, which MySQL adds when it
/// reports expressions.
fn strip_mysql_decoration(expr: &str) -> String {
    let mut out = String::with_capacity(expr.len());
    let mut rest = expr;
    while let Some(i) = rest.find('_') {
        let after = &rest[i + 1..];
        let charset: String = after.chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
        let starts_word = i == 0 || !rest[..i].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
        if starts_word && !charset.is_empty() && after[charset.len()..].starts_with('\'') {
            out.push_str(&rest[..i]);
            rest = &after[charset.len()..];
        } else {
            out.push_str(&rest[..=i]);
            rest = after;
        }
    }
    out.push_str(rest);
    out.replace('`', "")
}

impl SqlWriter for MysqlDialect {
    fn create_view(&self, view: &ruin_core::View) -> String {
        self.view_sql(view, false)
    }

    /// `CREATE OR REPLACE VIEW`, restating the view's `ALGORITHM`, `DEFINER` and `SQL SECURITY`
    /// as the database had them, which a bare replace resets (#73).
    fn replace_view(&self, view: &ruin_core::View) -> Vec<String> {
        vec![self.view_sql(view, true)]
    }

    fn null_safe_eq(&self, a: &str, b: &str) -> String {
        format!("{a} <=> {b}")
    }

    /// `key` is reserved in MySQL.
    fn meta_ddl(&self) -> String {
        "CREATE TABLE IF NOT EXISTS `_ruin_meta` (`key` VARCHAR(255) NOT NULL PRIMARY KEY, `value` LONGTEXT NOT NULL)"
            .to_string()
    }

    fn meta_upsert(&self, key: &str, value: &str) -> String {
        format!(
            "INSERT INTO `_ruin_meta` (`key`, `value`) VALUES ({key}, {value}) ON DUPLICATE KEY UPDATE `value` = \
             VALUES(`value`)"
        )
    }

    /// `MERGE` keeps it updatable; `SQL SECURITY DEFINER` runs it with the privileges of the user
    /// ruin connects as, so a role granted only on the old name reads and writes through it.
    fn create_compat_view(&self, view: &ruin_core::View) -> Vec<String> {
        vec![self.compat_view_sql(&view.name, view, false)]
    }

    fn replace_compat_view(&self, view: &ruin_core::View) -> Vec<String> {
        vec![self.compat_view_sql(&view.name, view, true)]
    }

    /// An integer column stores `'01'` and `' 1'` as 1: values that are integers, as numbers or
    /// text, are converted. Anything else is left as it is (`'1.5'` is rounded on assignment but
    /// truncated by a cast, so converting it could report a duplicate the column doesn't have).
    /// Text compares under the connection's collation, which is the server's default, as a new
    /// column's (the table's default) usually is.
    fn key_value(&self, expr: &str, target: &Column) -> String {
        match &target.ty {
            LogicalType::Int { .. } => format!(
                "(CASE WHEN ({expr}) REGEXP '^[[:space:]]*[+-]?[0-9]+[[:space:]]*$' THEN CAST(({expr}) AS SIGNED) \
                 ELSE ({expr}) END)"
            ),
            _ => format!("({expr})"),
        }
    }

    fn quote_ident(&self, ident: &str) -> String {
        format!("`{}`", ident.replace('`', "``"))
    }

    fn quote_literal(&self, value: &str) -> String {
        format!("'{}'", value.replace('\\', "\\\\").replace('\'', "''"))
    }

    /// Roles are accounts from any host: `'name'@'%'`.
    fn role_name(&self, name: &str) -> String {
        format!("{}@'%'", self.quote_literal(name))
    }

    /// A random password nobody learns, so an account that may log in can't with an empty one;
    /// one that may not is locked (as `CREATE ROLE` makes it).
    fn create_role(&self, role: &Role) -> String {
        let lock = if role.login { "" } else { " ACCOUNT LOCK" };
        format!("CREATE USER {} IDENTIFIED BY RANDOM PASSWORD{lock}", self.role_name(&role.name))
    }

    fn alter_role_login(&self, name: &str, login: bool) -> String {
        format!("ALTER USER {} ACCOUNT {}", self.role_name(name), if login { "UNLOCK" } else { "LOCK" })
    }

    fn drop_role(&self, name: &str) -> String {
        format!("DROP USER {}", self.role_name(name))
    }

    /// `TIMESTAMP` is reported in the session's time zone; epoch seconds are not.
    fn read_value(&self, expr: &str, ty: &LogicalType) -> String {
        match ty {
            LogicalType::Timestamp { tz: true } => format!("UNIX_TIMESTAMP({expr})"),
            _ => expr.to_string(),
        }
    }

    fn render_type(&self, ty: &LogicalType) -> String {
        match ty {
            LogicalType::Int { bits: 16 } => "SMALLINT".into(),
            LogicalType::Int { bits: 64 } => "BIGINT".into(),
            LogicalType::Int { .. } => "INT".into(),
            LogicalType::Float { bits: 32 } => "FLOAT".into(),
            LogicalType::Float { .. } => "DOUBLE".into(),
            LogicalType::Decimal { precision: Some(p), scale: Some(s) } => format!("DECIMAL({p}, {s})"),
            LogicalType::Decimal { precision: Some(p), scale: None } => format!("DECIMAL({p})"),
            LogicalType::Decimal { .. } => "DECIMAL".into(),
            LogicalType::Varchar { len } => format!("VARCHAR({})", len.unwrap_or(DEFAULT_VARCHAR)),
            LogicalType::Char { len: Some(n) } => format!("CHAR({n})"),
            LogicalType::Char { len: None } => "CHAR".into(),
            LogicalType::Text => "TEXT".into(),
            LogicalType::Bool => "TINYINT(1)".into(),
            LogicalType::Bytes => "BLOB".into(),
            LogicalType::Date => "DATE".into(),
            LogicalType::Time => "TIME".into(),
            LogicalType::Timestamp { tz: false } => "DATETIME".into(),
            LogicalType::Timestamp { tz: true } => "TIMESTAMP".into(),
            LogicalType::Uuid => "CHAR(36)".into(),
            LogicalType::Json => "JSON".into(),
            // No enum type is used (inline ENUM would put values on every column); a generated
            // check enforces the values instead.
            LogicalType::Enum { .. } => format!("VARCHAR({DEFAULT_VARCHAR})"),
            LogicalType::Native(s) => s.clone(),
        }
    }

    fn identity_clause(&self) -> &'static str {
        "AUTO_INCREMENT"
    }

    /// Literal defaults are written as-is, except on TEXT/BLOB/JSON columns, which (like any
    /// expression default) need parentheses. String literals are standard SQL in the schema
    /// (`'it''s'`), so backslashes are escaped for MySQL, which would otherwise read `\t` as a
    /// tab. A MySQL `ON UPDATE` clause is kept as part of the default (see `introspect`).
    fn column_def(&self, col: &Column) -> String {
        let mut def = format!("{} {}", self.quote_ident(&col.name), self.render_type(&col.ty));
        if let Some(generated) = &col.generated {
            def.push(' ');
            def.push_str(&self.generated_clause(generated));
        }
        if !col.nullable {
            def.push_str(" NOT NULL");
        }
        if let Some(d) = &col.default {
            let (value, on_update) = match split_on_update(d) {
                Some((value, on_update)) => (value, Some(on_update)),
                None => (d.as_str(), None),
            };
            let value =
                standard_string_literal(value).map_or_else(|| value.to_string(), |s| self.quote_literal(&s));
            if default_is_expression(col) {
                def.push_str(&format!(" DEFAULT ({value})"));
            } else {
                def.push_str(&format!(" DEFAULT {value}"));
            }
            if let Some(on_update) = on_update {
                def.push_str(&format!(" ON UPDATE {on_update}"));
            }
        }
        if col.identity {
            def.push_str(" AUTO_INCREMENT");
        }
        def
    }

    /// `CREATE [UNIQUE | FULLTEXT | SPATIAL] INDEX name ON t (keys)`: MySQL names the kind
    /// before `INDEX` rather than in `USING`. Expression keys are already parenthesised, as
    /// functional key parts must be.
    fn create_index(&self, table: &str, index: &Index) -> String {
        let kind = match index.using {
            ruin_core::IndexMethod::Fulltext => "FULLTEXT ",
            ruin_core::IndexMethod::Spatial => "SPATIAL ",
            _ if index.unique => "UNIQUE ",
            _ => "",
        };
        format!(
            "CREATE {kind}INDEX {} ON {} ({})",
            self.quote_ident(&index.name),
            self.quote_ident(table),
            self.index_keys(index)
        )
    }

    fn drop_index(&self, table: &str, index: &Index) -> String {
        format!("DROP INDEX {} ON {}", self.quote_ident(&index.name), self.quote_ident(table))
    }

    fn drop_primary_key(&self, table: &str) -> String {
        format!("ALTER TABLE {} DROP PRIMARY KEY", self.quote_ident(table))
    }

    fn drop_foreign_key(&self, table: &str, fk: &ForeignKey) -> String {
        format!(
            "ALTER TABLE {} DROP FOREIGN KEY {}",
            self.quote_ident(table),
            self.quote_ident(&fk.display_name(table))
        )
    }

    fn drop_unique(&self, table: &str, unique: &Unique) -> String {
        format!("ALTER TABLE {} DROP INDEX {}", self.quote_ident(table), self.quote_ident(&unique.name))
    }

    fn drop_check(&self, table: &str, check: &ruin_core::Check) -> String {
        format!("ALTER TABLE {} DROP CHECK {}", self.quote_ident(table), self.quote_ident(&check.name))
    }

    /// MySQL can't `UPDATE ... WHERE key IN (SELECT ... FROM same table LIMIT n)`, but it can
    /// limit a single-table update directly.
    fn batched_update_unkeyed(
        &self,
        label: String,
        table: &str,
        set: &str,
        pending: &str,
        batch_size: u32,
    ) -> Statement {
        let t = self.quote_ident(table);
        Statement {
            sql: format!("UPDATE {t} SET {set} WHERE {pending} LIMIT {batch_size}"),
            transactional: false,
            kind: StepKind::Batched {
                label,
                pending: Some(format!("SELECT count(*) FROM {t} WHERE {pending}")),
            },
            locks: Vec::new(),
        }
    }

    /// `BINARY`/`VARBINARY`/`BLOB` keys are walked as hex. `ENUM` and `SET` keys are not walked:
    /// MySQL orders them by their index but compares them with a string as text, so a walk would
    /// skip rows. Nor are `FLOAT`/`DOUBLE` keys: a value read back as text need not compare equal
    /// to the stored one, so the walk could stall on it.
    fn key_repr(&self, ty: &LogicalType) -> Option<ruin_core::steps::KeyRepr> {
        use ruin_core::steps::KeyRepr;
        match ty {
            LogicalType::Int { .. } => Some(KeyRepr::Number),
            LogicalType::Bytes => Some(KeyRepr::Hex),
            // An approximate value can read back as text MySQL does not compare equal to it.
            LogicalType::Enum { .. } | LogicalType::Float { .. } => None,
            LogicalType::Native(native) => {
                let base = split_type_name(&native.to_ascii_lowercase()).0;
                let base = base.split_whitespace().next().unwrap_or_default().to_string();
                match lookup_alias(ALIASES, &base) {
                    _ if base == "enum" || base == "set" => None,
                    Some(ruin_core::types::Family::Real | ruin_core::types::Family::Double) => None,
                    Some(ruin_core::types::Family::Bytes) => Some(KeyRepr::Hex),
                    Some(
                        ruin_core::types::Family::SmallInt
                        | ruin_core::types::Family::Int
                        | ruin_core::types::Family::BigInt,
                    ) => Some(KeyRepr::Number),
                    _ => Some(KeyRepr::Text),
                }
            }
            _ => Some(KeyRepr::Text),
        }
    }

    /// MySQL gets no range scan from a row value comparison: composite keys are spelled out.
    fn row_value_ranges(&self) -> bool {
        false
    }

    /// InnoDB's sampled row count.
    fn estimate_rows(&self, table: &str) -> Option<String> {
        Some(format!(
            "SELECT TABLE_ROWS FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = {}",
            self.quote_literal(table)
        ))
    }
}

impl Dialect for MysqlDialect {
    /// `CREATE OR REPLACE VIEW` accepts any change, atomically; a drop and create is two
    /// statements each committed on its own, and readers between them find no view (`ERROR 1146`).
    fn replaces_any_view(&self) -> bool {
        true
    }

    /// Cast to the target of `CAST` that converts every value as assigning it to the column
    /// does, so the stand-in shows as the column does once the view reads it (`2.5000` from
    /// `cents / 100.0` would show as `2.50` from a `DECIMAL(10, 2)` column). Only targets proven
    /// to match assignment for every value the column takes, from any source type (integers,
    /// decimals, doubles, strings, temporal values; `mysql_view_casts_match_assignment`):
    /// `DECIMAL(p,s)`, `DOUBLE`, `FLOAT`, `DATE`, `DATETIME` and `JSON`. Everything else is read
    /// bare, since no cast is exact: `SIGNED` truncates strings an integer column rounds (`'2.5'`
    /// is stored as 3, cast as 2; `'1e3'` as 1000, cast as 1); `CHAR` spells decimals with fewer
    /// digits than a string column stores (`7 / 2`: `3.5000` against `3.500000000`), takes the
    /// connection's collation and, with a length, truncates; `TIME` differs on edge strings;
    /// `TIMESTAMP` converts through the session time zone. See docs/design/view-switching.md.
    fn view_cast(&self, expr: &str, ty: &LogicalType, _collation: Option<&str>) -> Option<String> {
        let target = match ty {
            LogicalType::Float { bits: 32 } => "FLOAT".to_string(),
            LogicalType::Float { .. } => "DOUBLE".to_string(),
            LogicalType::Decimal { precision: Some(p), scale } => {
                format!("DECIMAL({p}, {})", scale.unwrap_or(0))
            }
            LogicalType::Decimal { precision: None, .. } => "DECIMAL".to_string(),
            LogicalType::Date => "DATE".to_string(),
            LogicalType::Timestamp { tz: false } => "DATETIME".to_string(),
            LogicalType::Json => "JSON".to_string(),
            _ => return None,
        };
        Some(format!("CAST({expr} AS {target})"))
    }

    fn name(&self) -> &'static str {
        "mysql"
    }

    fn version(&self) -> Version {
        self.version
    }

    /// MySQL commits DDL implicitly: a plan cannot roll back as a whole.
    /// Indexes are named per table, but check and foreign key names per database. Column and
    /// index names ignore case, and table names do on case-insensitive file systems
    /// (`lower_case_table_names`), so case-only differences are refused for portability. There is
    /// no unbounded varchar: a bare `varchar` would need a length chosen for it, so it is refused.
    fn rules(&self) -> ruin_core::validate::Rules {
        ruin_core::validate::Rules {
            max_identifier_chars: Some(64),
            constraint_names_schema_wide: true,
            case_insensitive_names: true,
            empty_tables: false,
            varchar_needs_length: true,
            max_decimal: Some((65, 30)),
            ..Default::default()
        }
    }

    /// Functional key parts (8.0.13+, below the minimum version), descending keys, prefix
    /// lengths, and fulltext and spatial indexes. `USING HASH` is refused: InnoDB accepts it and
    /// builds a b-tree, so the plan would never converge.
    fn index_support(&self) -> ruin_core::indexes::IndexSupport {
        use ruin_core::IndexMethod::*;
        ruin_core::indexes::IndexSupport {
            expressions: true,
            desc: true,
            methods: &[BTree, Fulltext, Spatial],
            unique_methods: &[BTree],
            prefix: true,
            ..ruin_core::indexes::IndexSupport::PLAIN
        }
    }

    fn foreign_keys_need_an_index(&self) -> bool {
        true
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            transactional_ddl: false,
            concurrent_index: false,
            native_enums: false,
            rename_rewrites_checks: false,
            rename_constraint: false,
            validate_constraints_separately: false,
            locks_up_front: false,
            roles: true,
            grants_follow_objects: false,
        }
    }

    /// Maps a `COLUMN_TYPE` to a neutral type only when that type renders back to the same
    /// column type. Anything the neutral type would lose (`tinyint`, `unsigned`, `zerofill`,
    /// `mediumtext`, `datetime(6)`, ...) stays `native(...)`: `MODIFY COLUMN` restates the
    /// whole type, so a lossy reading would silently change the column on the next alter.
    fn parse_native_type(&self, native: &str) -> LogicalType {
        let lower = canonical_type_text(native);
        let (name, args) = split_type_name(&lower);
        let neutral = if lower == "tinyint(1)" {
            Some(LogicalType::Bool)
        } else {
            lookup_alias(ALIASES, &name).map(|family| family.with_args(&args))
        };
        match neutral {
            Some(ty) if canonical_type_text(&self.render_type(&ty)) == lower => ty,
            _ => LogicalType::Native(lower),
        }
    }

    fn types_equivalent(&self, a: &LogicalType, b: &LogicalType) -> bool {
        let canon = |t: &LogicalType| match t {
            LogicalType::Uuid => LogicalType::Char { len: Some(36) },
            LogicalType::Varchar { len: None } | LogicalType::Enum { .. } => {
                LogicalType::Varchar { len: Some(DEFAULT_VARCHAR) }
            }
            // What MySQL stores when the length or precision is left out.
            LogicalType::Char { len: None } => LogicalType::Char { len: Some(1) },
            LogicalType::Decimal { precision: None, .. } => {
                LogicalType::Decimal { precision: Some(10), scale: Some(0) }
            }
            LogicalType::Decimal { precision: Some(p), scale: None } => {
                LogicalType::Decimal { precision: Some(*p), scale: Some(0) }
            }
            // `native("BIGINT")` is plain `bigint`.
            LogicalType::Native(s) => self.parse_native_type(s),
            other => other.clone(),
        };
        canon(a) == canon(b)
    }

    /// Also canonicalises numbers (`0.00`, `-12.500`, `1e3`), which MySQL reports with the
    /// column's scale, and keeps `ON UPDATE` (see `introspect`) as part of the default.
    fn normalize_default(&self, expr: &str) -> String {
        if let Some((value, on_update)) = split_on_update(expr) {
            return format!(
                "{} ON UPDATE {}",
                self.normalize_default(value),
                self.normalize_default(on_update)
            );
        }
        let s = strip_mysql_decoration(strip_wrapping_parens(expr.trim()));
        match s.to_ascii_uppercase().as_str() {
            "TRUE" => "1".into(),
            "FALSE" => "0".into(),
            "NOW()" | "CURRENT_TIMESTAMP()" => "CURRENT_TIMESTAMP".into(),
            _ => canonical_number(&s).unwrap_or(s),
        }
    }

    /// [`Dialect::normalize_check`] lowercases string literals too.
    fn check_normalization_preserves_case(&self) -> bool {
        false
    }

    fn normalize_check(&self, expr: &str) -> String {
        let stripped = strip_mysql_decoration(strip_wrapping_parens(expr.trim()));
        let stripped = strip_wrapping_parens(&stripped);
        canonical_expr(stripped).unwrap_or_else(|| stripped.to_string()).to_lowercase()
    }

    /// A unique constraint is a unique index in MySQL, and RESTRICT is NO ACTION in InnoDB.
    fn normalize_schema(&self, schema: &mut Schema) {
        for table in schema.tables.values_mut() {
            // Only a plain one: a unique index with expression, descending or prefix keys has no
            // constraint form, and stays an index.
            let unique_indexes: Vec<String> =
                table.indexes.values().filter(|i| i.unique && i.is_plain()).map(|i| i.name.clone()).collect();
            for name in unique_indexes {
                let index = table.indexes.remove(&name).expect("listed above");
                table.uniques.insert(name.clone(), Unique { name, columns: index.columns() });
            }
            for fk in &mut table.foreign_keys {
                for action in [&mut fk.on_delete, &mut fk.on_update] {
                    if *action == ReferentialAction::Restrict {
                        *action = ReferentialAction::NoAction;
                    }
                }
            }
        }
    }

    /// `MODIFY` turns a stored generated column plain, keeping its values; MySQL refuses it for a
    /// virtual one ("Changing the STORED status").
    fn keeps_values_turning_plain(&self, column: &Column) -> bool {
        column.is_stored_generated()
    }

    fn validate_schema(&self, schema: &Schema) -> Result<()> {
        if let Some(role) = schema.roles.values().find(|r| r.name.chars().count() > 32) {
            return Err(Error::Schema(format!(
                "role {}: MySQL account names have at most 32 characters",
                role.name
            )));
        }
        if let Some(g) = schema.grants.iter().find(|g| g.privilege == "truncate") {
            return Err(Error::Schema(format!(
                "grant on {} to {}: MySQL has no TRUNCATE privilege (TRUNCATE TABLE needs DROP, which ruin does \
                 not grant)",
                g.object, g.role
            )));
        }
        self.validate_moves(schema)?;
        self.validate_groups(schema)?;
        validate_generated_foreign_keys(schema)?;
        // "Generated column can refer only to generated columns defined prior to it."
        for table in schema.tables.values() {
            let cols: Vec<&Column> = table.columns.values().collect();
            for (i, col) in cols.iter().enumerate() {
                let Some(g) = &col.generated else { continue };
                let reads = ruin_core::views::referenced_columns(&g.expr);
                if let Some(later) = cols[i..]
                    .iter()
                    .find(|c| c.is_generated() && reads.iter().any(|r| r.eq_ignore_ascii_case(&c.name)))
                {
                    return Err(Error::Schema(format!(
                        "{}.{}: reads generated column {}, declared after it; MySQL needs a generated column \
                         declared before the generated columns reading it",
                        table.name, col.name, later.name
                    )));
                }
            }
        }
        for table in schema.tables.values() {
            // MySQL refuses a check on a column a foreign key's referential action writes
            // (ERROR 3823), and only when the statement runs: by then earlier DDL has committed.
            for fk in &table.foreign_keys {
                // ON DELETE CASCADE deletes the row rather than writing the column, so it's allowed.
                let writes = |a: &ReferentialAction| {
                    matches!(a, ReferentialAction::SetNull | ReferentialAction::SetDefault)
                };
                let action = [(fk.on_delete, "on_delete"), (fk.on_update, "on_update")]
                    .into_iter()
                    .find(|(a, side)| writes(a) || (*side == "on_update" && *a == ReferentialAction::Cascade))
                    .map(|(a, _)| a);
                let Some(action) = action else { continue };
                for check in table.checks.values() {
                    let reads = ruin_core::views::referenced_columns(&check.expr);
                    if let Some(col) =
                        fk.columns.iter().find(|c| reads.iter().any(|r| r.eq_ignore_ascii_case(c)))
                    {
                        return Err(Error::Schema(format!(
                            "table {}: check {} uses column {col}, which foreign key {} changes ({}); MySQL \
                             refuses checks on columns a foreign key's ON DELETE/ON UPDATE action writes: drop the \
                             check, or make the action no_action or restrict",
                            table.name,
                            check.name,
                            fk.display_name(&table.name),
                            action.as_sql().to_lowercase()
                        )));
                    }
                }
            }
            // InnoDB keys hold at most 3072 bytes; MySQL says so only when the index is built,
            // after earlier DDL has committed (ERROR 1071).
            let unique_keys: Vec<ruin_core::Index> = table
                .uniques
                .values()
                .map(|u| ruin_core::Index::on_columns(u.name.clone(), u.columns.clone(), true))
                .collect();
            for index in table.indexes.values().filter(|i| i.using.is_btree()).chain(&unique_keys) {
                if let Some(bytes) = key_bytes(table, index)
                    && bytes > MAX_KEY_BYTES
                {
                    return Err(Error::Schema(format!(
                        "table {}, index {}: its key can be {bytes} bytes, and InnoDB keys hold at most \
                         {MAX_KEY_BYTES} (utf8mb4 characters take up to 4 bytes): shorten the varchar columns, index \
                         a prefix of them, or use fewer keys",
                        table.name, index.name
                    )));
                }
            }
            // A b-tree key on a whole column (a prefix length, or a fulltext or spatial index, can
            // index TEXT and BLOB).
            let index_keys: Vec<(&String, Vec<String>)> = table
                .indexes
                .values()
                .filter(|i| i.using.is_btree())
                .map(|i| {
                    let whole: Vec<String> = i
                        .keys
                        .iter()
                        .filter(|k| k.prefix.is_none())
                        .filter_map(|k| k.column().map(str::to_string))
                        .collect();
                    (&i.name, whole)
                })
                .collect();
            let keyed = index_keys
                .iter()
                .map(|(n, c)| (*n, c))
                .chain(table.uniques.values().map(|u| (&u.name, &u.columns)))
                .chain(table.primary_key.iter().map(|pk| (&table.name, &pk.columns)))
                .chain(table.foreign_keys.iter().map(|fk| (&fk.ref_table, &fk.columns)));
            for (key, columns) in keyed {
                for name in columns {
                    if let Some(col) = table.columns.get(name)
                        && unindexable(&col.ty)
                    {
                        return Err(Error::Schema(format!(
                            "{}.{name} ({key}): MySQL cannot index a {} column without a prefix length, which \
                             would change what the key means; use varchar(n)",
                            table.name, col.ty
                        )));
                    }
                }
            }
            for fk in &table.foreign_keys {
                let Some(target) = schema.tables.get(&fk.ref_table) else { continue };
                let index_columns: Vec<Vec<String>> = target
                    .indexes
                    .values()
                    .filter(|i| i.using.is_btree() && i.keys.iter().all(|k| k.prefix.is_none()))
                    .map(|i| i.columns())
                    .collect();
                let keys: Vec<&Vec<String>> = target
                    .primary_key
                    .iter()
                    .map(|pk| &pk.columns)
                    .chain(target.uniques.values().map(|u| &u.columns))
                    .chain(index_columns.iter())
                    .collect();
                if !keys.iter().any(|cols| cols.starts_with(&fk.ref_columns)) {
                    return Err(Error::Schema(format!(
                        "{}: foreign key {} references {}({}), but MySQL needs a key on {} whose leading \
                         columns are exactly ({}), in that order; reorder the foreign key's columns to match \
                         a key, or add one",
                        table.name,
                        fk.display_name(&table.name),
                        fk.ref_table,
                        fk.ref_columns.join(", "),
                        fk.ref_table,
                        fk.ref_columns.join(", ")
                    )));
                }
            }
        }
        Ok(())
    }

    fn supports_in_place(&self, op: &LogicalOp, _current: &Schema) -> bool {
        !matches!(op, LogicalOp::RebuildTable { .. })
    }

    fn alter_type_keeps_foreign_keys(&self) -> bool {
        false
    }

    /// Strict mode (MySQL's default) refuses a value too long for a shorter column instead of
    /// truncating it (`ERROR 1406`), so that change may fail rather than lose data.
    fn classify_cast(&self, from: &LogicalType, to: &LogicalType) -> CastSafety {
        let safety = ruin_core::casts::classify_cast(from, to);
        match (to, &safety) {
            (
                LogicalType::Varchar { len: Some(n) } | LogicalType::Char { len: Some(n) },
                CastSafety::Lossy(_),
            ) => CastSafety::MayFail(format!(
                "fails if a value is longer than {n} characters (strict mode refuses to truncate)"
            )),
            _ => safety,
        }
    }

    /// A value longer than the new length: the test is the same whatever the old type, since
    /// MySQL compares a number's text length too.
    fn cast_fails(&self, column: &str, from: &LogicalType, to: &LogicalType) -> Option<String> {
        match (to, self.classify_cast(from, to)) {
            (
                LogicalType::Varchar { len: Some(n) } | LogicalType::Char { len: Some(n) },
                CastSafety::MayFail(_),
            ) => Some(format!("CHAR_LENGTH({column}) > {n}")),
            _ => None,
        }
    }

    fn hazards(&self, op: &LogicalOp) -> Vec<Hazard> {
        let mut hazards = op.hazards();
        // A view replaced (or created again) without its definer: ruin's user becomes it (#73).
        if let LogicalOp::CreateView { view } | LogicalOp::ReplaceView { to: view, .. } = op
            && let Some(a) = &view.attributes
            && let Some(definer) = a.definer.as_deref().filter(|_| !a.keep_definer)
        {
            let why = "ruin's user can't name it (that needs SET_ANY_DEFINER, SET_USER_ID or SUPER, and \
                       SYSTEM_USER where the definer holds it), or that account no longer exists";
            hazards.push(if a.security.is_some() {
                Hazard::Note(format!(
                    "view {}'s definer becomes ruin's user instead of {definer}: {why} (it is SQL SECURITY INVOKER, \
                     so its readers' privileges are unchanged)",
                    view.name
                ))
            } else {
                Hazard::RevokesAccess(format!(
                    "view {} runs as ruin's user instead of {definer} (SQL SECURITY DEFINER): {why}. Its readers \
                     get ruin's user's privileges on what it reads; recreate it as {definer} after the apply to \
                     keep them",
                    view.name
                ))
            });
        }
        if let LogicalOp::AlterColumn { table, from, to } = op
            && let CastSafety::MayFail(why) = self.classify_cast(&from.ty, &to.ty)
            && matches!(ruin_core::casts::classify_cast(&from.ty, &to.ty), CastSafety::Lossy(_))
        {
            hazards.retain(|h| !h.is_destructive());
            hazards.push(Hazard::MayFail(format!(
                "{table}.{}: changing {} to {}: {why}",
                to.name, from.ty, to.ty
            )));
        }
        // `ADD COLUMN ... NOT NULL` without a default does not fail on MySQL: existing rows get
        // the type's implicit default, except for dates and times, whose zero value strict mode
        // rejects.
        if let LogicalOp::AddColumn { table, column } = op
            && !column.nullable
            && column.default.is_none()
            && !column.is_generated()
        {
            hazards.retain(|h| !matches!(h, Hazard::MayFail(_)));
            let fill = match &column.ty {
                LogicalType::Int { .. } | LogicalType::Float { .. } | LogicalType::Decimal { .. } => {
                    Some("0")
                }
                LogicalType::Bool => Some("0 (false)"),
                LogicalType::Varchar { .. }
                | LogicalType::Char { .. }
                | LogicalType::Text
                | LogicalType::Bytes
                | LogicalType::Uuid => Some("''"),
                LogicalType::Json => Some("JSON null"),
                _ => None,
            };
            hazards.push(match fill {
                Some(fill) => Hazard::Fills(format!(
                    "{table}.{} is NOT NULL without a default; MySQL sets it to {fill} in existing rows",
                    column.name
                )),
                None => Hazard::MayFail(format!(
                    "{table}.{} is NOT NULL without a default; MySQL fills existing rows with the type's \
                     zero value ({}), which fails for dates and enum values",
                    column.name, column.ty
                )),
            });
        }
        if let LogicalOp::AddColumn { table, column } = op
            && default_is_expression(column)
        {
            hazards.push(Hazard::TableRewrite(format!(
                "{table}.{}: adding a column with an expression default copies the table",
                column.name
            )));
        }
        if let LogicalOp::AlterColumn { table, from, to } = op
            && from.is_generated()
            && !to.is_generated()
        {
            hazards.push(Hazard::TableRewrite(format!(
                "{table}.{}: turning a generated column plain copies the table",
                to.name
            )));
        }
        // A longer VARCHAR is often a metadata change (see `modify_lock`).
        if let LogicalOp::AlterColumn { table, from, to } = op
            && !self.types_equivalent(&from.ty, &to.ty)
            && self.modify_lock(table, from, to).duration == Duration::Rewrite
        {
            hazards.push(Hazard::TableRewrite(format!(
                "{table}.{}: changing {} to {} copies the table",
                to.name, from.ty, to.ty
            )));
        }
        hazards
    }

    /// The algorithm MySQL picks for each `ALTER TABLE` (ruin names none, so it takes the
    /// cheapest the change allows) and what that lets through, from
    /// <https://dev.mysql.com/doc/refman/8.4/en/innodb-online-ddl-operations.html>, checked on 8.0
    /// and 8.4 by forcing each statement's algorithm (`ALGORITHM=INSTANT`/`INPLACE`, `LOCK=NONE`):
    /// adding a foreign key copies the table while `foreign_key_checks` is on, as does adding a
    /// check (the table does not list checks).
    fn locks(&self, op: &LogicalOp) -> Vec<Lock> {
        use Duration::{Build, Rewrite, Rows, Scan};
        let instant_changes = self.version >= Version::new(8, 0, 29);
        match op {
            LogicalOp::DropTable { table } => vec![metadata(&table.name, "metadata lock")],
            LogicalOp::RenameTable { from, .. } => vec![metadata(from, INSTANT)],
            // INPLACE is what MySQL accepts whether or not a foreign key uses the column; it is
            // metadata only either way.
            LogicalOp::RenameColumn { table, .. } if self.version >= Version::new(8, 0, 28) => {
                vec![metadata(table, INPLACE).with_note("INSTANT unless a foreign key uses the column")]
            }
            LogicalOp::AddColumn { table, column } if column.identity => {
                vec![Lock::table(table, "ALGORITHM=INPLACE, LOCK=SHARED", Blocks::Writes, Rewrite)]
            }
            LogicalOp::AddColumn { table, column } if default_is_expression(column) => vec![copy(table)],
            // A stored generated column is computed into every row by copying the table; a
            // virtual one is metadata.
            LogicalOp::AddColumn { table, column } if column.is_stored_generated() => vec![copy(table)],
            LogicalOp::AddColumn { table, .. } => {
                let lock = metadata(table, INSTANT);
                vec![if instant_changes { lock.with_note(INSTANT_LIMIT) } else { lock }]
            }
            LogicalOp::DropColumn { table, .. } if instant_changes => {
                vec![metadata(table, INSTANT).with_note(INSTANT_LIMIT)]
            }
            LogicalOp::DropColumn { table, .. } => vec![online(table, Rewrite)],
            LogicalOp::AlterColumn { table, from, to } => vec![self.modify_lock(table, from, to)],
            // Alone, a primary key can only be dropped by copying the table.
            LogicalOp::SetPrimaryKey { table, to: None, .. } => vec![copy(table)],
            LogicalOp::SetPrimaryKey { table, .. } => vec![online(table, Rewrite)],
            // Functional key parts add (and dropping the index removes) a hidden virtual column
            // each: for a unique index MySQL does that only by copying the table. Fulltext and
            // spatial indexes can't be built online either.
            LogicalOp::CreateIndex { table, index, .. } | LogicalOp::DropIndex { table, index, .. }
                if index.has_expressions() && index.unique =>
            {
                vec![copy(table).with_note("a unique index with expression keys: MySQL copies the table")]
            }
            LogicalOp::CreateIndex { table, index, .. } if index.has_expressions() => {
                vec![shared(table, Build).with_note("adds a hidden virtual column for each expression key")]
            }
            LogicalOp::CreateIndex { table, index, .. }
                if index.using == ruin_core::IndexMethod::Fulltext =>
            {
                vec![shared(table, Build).with_note(
                    "the first FULLTEXT index on a table also rebuilds it, adding the hidden FTS_DOC_ID column",
                )]
            }
            LogicalOp::CreateIndex { table, index, .. } if index.using == ruin_core::IndexMethod::Spatial => {
                vec![shared(table, Build)]
            }
            LogicalOp::CreateIndex { table, .. } | LogicalOp::AddUnique { table, .. } => {
                vec![online(table, Build)]
            }
            LogicalOp::RenameColumn { table, .. }
            | LogicalOp::DropIndex { table, .. }
            | LogicalOp::DropUnique { table, .. }
            | LogicalOp::DropForeignKey { table, .. } => vec![metadata(table, INPLACE)],
            LogicalOp::AddForeignKey { table, .. } => {
                vec![
                    copy(table).with_note(
                        "MySQL copies the table to add a foreign key while foreign_key_checks is on",
                    ),
                ]
            }
            LogicalOp::AddCheck { table, .. } | LogicalOp::ReplaceCheck { table, .. } => vec![copy(table)],
            LogicalOp::DropCheck { table, .. } => vec![metadata(table, INSTANT)],
            LogicalOp::DropView { view } | LogicalOp::ReplaceView { to: view, .. } => {
                vec![metadata(&view.name, "metadata lock")]
            }
            LogicalOp::CreateSync { sync } | LogicalOp::DropSync { sync } => {
                vec![metadata(&sync.table, "metadata lock")]
            }
            LogicalOp::Backfill { table, .. } | LogicalOp::RewriteValues { table, .. } => vec![
                Lock::table(table, "row locks", Blocks::Writes, Rows)
                    .with_note("one batch at a time, each committed on its own"),
            ],
            LogicalOp::CopyAcross { link, .. } => vec![
                Lock::table(&link.to, "row locks", Blocks::Writes, Rows)
                    .with_note("one batch at a time, each committed on its own"),
                Lock::table(&link.from, "shared row locks", Blocks::Writes, Rows)
                    .during(&link.to)
                    .with_note("the rows it copies are read with shared locks under REPEATABLE READ"),
            ],
            LogicalOp::VerifyFilled { table, .. } | LogicalOp::VerifyEvaluates { table, .. } => {
                vec![Lock::table(table, "consistent read", Blocks::Nothing, Scan)]
            }
            LogicalOp::RunStep { step, .. } => match &step.action {
                ruin_core::steps::Action::Set { table, .. } => {
                    vec![Lock::table(table, "row locks", Blocks::Writes, Rows)]
                }
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    /// MySQL runs nothing online (`LOCK=NONE`) on a table with a spatial index: what would let
    /// writes through holds them instead.
    fn schema_locks(&self, op: &LogicalOp, current: &Schema) -> Vec<Lock> {
        let online_here = self.locks(op).into_iter().find(|l| l.mode.ends_with("LOCK=NONE"));
        let Some(lock) = online_here else { return Vec::new() };
        let spatial = current
            .tables
            .get(&lock.table)
            .is_some_and(|t| t.indexes.values().any(|i| i.using == ruin_core::IndexMethod::Spatial));
        if !spatial {
            return Vec::new();
        }
        vec![
            Lock::table(&lock.table, "LOCK=SHARED", Blocks::Writes, lock.duration)
                .with_note("the table has a spatial index, so MySQL runs no change on it online"),
        ]
    }

    fn apply_lock(&self) -> Option<ruin_core::dialect::ApplyLock> {
        Some(ruin_core::dialect::ApplyLock {
            mode: "GET_LOCK",
            on: "this database",
            whole_apply: true,
            blocks: Blocks::Nothing,
        })
    }

    fn lock_note(&self) -> Option<&'static str> {
        Some(
            "Every ALTER TABLE, even an INSTANT one, takes the table's metadata lock exclusively at its start and \
             end: it waits for transactions that have used the table to finish (up to lock_wait_timeout), and the \
             table's other queries queue behind it meanwhile.",
        )
    }

    fn explain_lowering(&self, op: &LogicalOp) -> Option<String> {
        match op {
            LogicalOp::ReplaceCheck { .. } => Some(
                "one ALTER TABLE drops the old check and adds the new one: MySQL commits each statement, so as two \
                 the table would run without the check in between"
                    .into(),
            ),
            LogicalOp::DropForeignKey { .. } => Some(
                "the index MySQL created for the key is dropped with it, if it exists (left behind, it would read as \
                 an index the schema doesn't declare)"
                    .into(),
            ),
            _ => None,
        }
    }

    fn lower_op(&self, op: &LogicalOp) -> Result<Vec<Statement>> {
        match op {
            LogicalOp::RenameToView { from, to, view, resume } => {
                Ok(self.rename_to_view(from, to, view, *resume))
            }
            LogicalOp::RenameFromView { from, to, view, .. } => Ok(self.rename_from_view(from, to, view)),
            LogicalOp::FinishSwap { started, drop_view, drop_table } => {
                Ok(self.finish_swap(started, drop_view.as_deref(), drop_table.as_deref()))
            }
            // Contract: the old name's readers hold metadata locks; wait for them only so long.
            LogicalOp::DropView { view } if view.compat.is_some() => Ok(vec![
                Statement::from("SET @ruin_lock_wait_timeout = @@SESSION.lock_wait_timeout".to_string()),
                Statement::from(format!("SET SESSION lock_wait_timeout = {SWAP_LOCK_WAIT_SECONDS}")),
                Statement::from(self.drop_view(view)).locks(self.locks(op)),
                Statement::from("SET SESSION lock_wait_timeout = @ruin_lock_wait_timeout".to_string()),
            ]),
            // One statement: dropping a primary key alone copies the table, while dropping it and
            // adding another together rebuilds it in place, letting writes through.
            LogicalOp::SetPrimaryKey { table, from: Some(_), to: Some(pk), .. } => Ok(vec![
                Statement::from(format!(
                    "ALTER TABLE {} DROP PRIMARY KEY, ADD PRIMARY KEY ({})",
                    self.quote_ident(table),
                    self.quote_list(&pk.columns)
                ))
                .locks(self.locks(op)),
            ]),
            // MODIFY restates the whole column, so one statement covers every change.
            LogicalOp::AlterColumn { table, to, .. } => Ok(vec![
                Statement::from(format!(
                    "ALTER TABLE {} MODIFY COLUMN {}",
                    self.quote_ident(table),
                    self.column_def(to)
                ))
                .locks(self.locks(op)),
            ]),
            // MySQL creates an index named after a foreign key when no existing index covers its
            // columns, and keeps it when the key is dropped. It is dropped too (if it exists), or
            // the next plan would find an undeclared index. (Introspection hides any index named
            // after its foreign key, so ruin cannot tell such an index from a declared one.)
            LogicalOp::DropForeignKey { table, fk } => {
                let name = fk.display_name(table);
                let drop_index =
                    format!("DROP INDEX {} ON {}", self.quote_ident(&name), self.quote_ident(table));
                let drop_index_op = LogicalOp::DropIndex {
                    table: table.clone(),
                    index: Index::on_columns(name.clone(), fk.columns.clone(), false),
                    concurrently: false,
                };
                Ok(vec![
                    Statement::from(self.drop_foreign_key(table, fk)).locks(self.locks(op)),
                    Statement::from(format!(
                        "SET @ruin_ddl = IF((SELECT COUNT(*) FROM information_schema.STATISTICS \
                         WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = {} AND INDEX_NAME = {}) > 0, {}, 'DO 0')",
                        self.quote_literal(table),
                        self.quote_literal(&name),
                        self.quote_literal(&drop_index)
                    )),
                    Statement::from("PREPARE ruin_ddl FROM @ruin_ddl".to_string()),
                    Statement::from("EXECUTE ruin_ddl".to_string()).locks(
                        self.locks(&drop_index_op)
                            .into_iter()
                            .map(|l| l.with_note("if the key's index exists")),
                    ),
                    Statement::from("DEALLOCATE PREPARE ruin_ddl".to_string()),
                ])
            }
            // One statement: MySQL commits each DDL statement, and between two the table would
            // run without the check.
            LogicalOp::ReplaceCheck { table, from, to, .. } => Ok(vec![
                Statement::from(format!(
                    "ALTER TABLE {} DROP CHECK {}, ADD {}",
                    self.quote_ident(table),
                    self.quote_ident(&from.name),
                    self.check_clause(to)
                ))
                .locks(self.locks(op)),
            ]),
            LogicalOp::CreateSync { sync } => Ok(self
                .create_sync(sync)?
                .into_iter()
                .map(|sql| Statement::from(sql).locks(self.locks(op)))
                .collect()),
            LogicalOp::SwapTables { swap } => Ok(self.swap_tables(swap)),
            LogicalOp::CheckRebuild {
                table,
                feature,
                check: ruin_core::table_copy::RebuildCheck::Carried { children, .. },
            } => Ok(vec![
                Statement {
                    sql: format!(
                        "SELECT COUNT(*) FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = DATABASE() AND \
                         EVENT_OBJECT_TABLE = {} AND TRIGGER_NAME NOT LIKE '\\_ruin\\_%'",
                        self.quote_literal(table)
                    ),
                    transactional: true,
                    kind: ruin_core::StepKind::Check {
                        expect: "0".into(),
                        message: format!(
                            "table {table} has triggers ruin doesn't manage, which would stay with the old table at \
                             the rebuild's swap (feature {feature}); drop them first, and create them again after \
                             the swap"
                        ),
                    },
                    locks: Vec::new(),
                },
                // Foreign keys the swap wouldn't re-point (MySQL moves them with the table it renames):
                // ones on tables ruin ignores, or in other databases. Views name tables by name.
                Statement {
                    sql: {
                        let known: Vec<String> = std::iter::once(String::new())
                            .chain(children.iter().map(|(t, k)| format!("{t}.{k}")))
                            .map(|k| self.quote_literal(&k))
                            .collect();
                        format!(
                            "SELECT COALESCE(GROUP_CONCAT(DISTINCT CONCAT('foreign key ', CONSTRAINT_NAME, ' on ', \
                         TABLE_SCHEMA, '.', TABLE_NAME) ORDER BY TABLE_SCHEMA, TABLE_NAME, CONSTRAINT_NAME SEPARATOR \
                         ', '), 'none') FROM information_schema.KEY_COLUMN_USAGE WHERE REFERENCED_TABLE_SCHEMA = DATABASE() \
                         AND REFERENCED_TABLE_NAME = {0} AND NOT (TABLE_SCHEMA = DATABASE() AND (TABLE_NAME = {0} OR \
                         CONCAT(TABLE_NAME, '.', CONSTRAINT_NAME) IN ({1})))",
                            self.quote_literal(table),
                            known.join(", ")
                        )
                    },
                    transactional: true,
                    kind: ruin_core::StepKind::Check {
                        expect: "none".into(),
                        message: format!(
                            "foreign keys ruin doesn't manage reference table {table}: the rebuild's swap (feature \
                         {feature}) would leave them on the old table. Drop them for the rebuild (and create them \
                         again after it)"
                        ),
                    },
                    locks: Vec::new(),
                },
            ]),
            LogicalOp::DropSync { sync } => Ok(["_ins", "_upd", "_del"]
                .iter()
                .filter(|suffix| {
                    **suffix != "_del"
                        || sync.on_delete
                        || sync.copy.is_some()
                        || sync.link.as_ref().is_some_and(|l| !l.to_child)
                })
                .map(|suffix| {
                    Statement::from(format!(
                        "DROP TRIGGER IF EXISTS {}",
                        self.quote_ident(&format!("{}{suffix}", sync.name))
                    ))
                    .locks(self.locks(op))
                })
                .collect()),
            _ => lower_standard(self, op),
        }
    }
}

const INSTANT: &str = "ALGORITHM=INSTANT";
const INPLACE: &str = "ALGORITHM=INPLACE";

/// Since 8.0.29 a table takes at most 64 instant column changes before it must be rebuilt.
const INSTANT_LIMIT: &str =
    "may rebuild the table instead (INPLACE, writes continue) after 64 instant changes";

/// A change to the table's definition only: brief, but under an exclusive metadata lock.
/// How long the swap's statements wait for a metadata lock before failing (each step resumes).
const SWAP_LOCK_WAIT_SECONDS: u32 = 10;

impl MysqlDialect {
    /// `CREATE [OR REPLACE] VIEW`, with the attributes the database's view has where they aren't
    /// the defaults ([`ruin_core::View::attributes`]). The `DEFINER` only where ruin may set it
    /// and the account exists (`keep_definer`): otherwise MySQL would refuse the statement (1227)
    /// or keep the view unreadable (1449), so the connecting user becomes the definer, as a plain
    /// replace makes it, and the plan says so (see `hazards`).
    fn view_sql(&self, view: &ruin_core::View, replace: bool) -> String {
        let keyword = |k: &str| !k.is_empty() && k.chars().all(|c| c.is_ascii_alphabetic());
        let mut attributes = String::new();
        if let Some(a) = &view.attributes {
            if let Some(algorithm) = a.algorithm.as_deref().filter(|k| keyword(k)) {
                attributes.push_str(&format!("ALGORITHM = {algorithm} "));
            }
            if let Some((user, host)) =
                a.definer.as_deref().filter(|_| a.keep_definer).and_then(|d| d.rsplit_once('@'))
            {
                attributes.push_str(&format!(
                    "DEFINER = {}@{} ",
                    self.quote_ident(user),
                    self.quote_ident(host)
                ));
            }
            if let Some(security) = a.security.as_deref().filter(|k| keyword(k)) {
                attributes.push_str(&format!("SQL SECURITY {security} "));
            }
        }
        format!(
            "CREATE {}{attributes}VIEW {} AS {}",
            if replace { "OR REPLACE " } else { "" },
            self.quote_ident(&view.name),
            view.sql.trim().trim_end_matches(';')
        )
    }

    fn compat_view_sql(&self, name: &str, view: &ruin_core::View, replace: bool) -> String {
        format!(
            "CREATE {}ALGORITHM = MERGE SQL SECURITY DEFINER VIEW {} AS {}",
            if replace { "OR REPLACE " } else { "" },
            self.quote_ident(name),
            view.sql.trim().trim_end_matches(';')
        )
    }

    /// Writes the progress record of a table rename (see `ruin_core::table_replaces`) before its
    /// first statement, so the next plan can tell where an interrupted apply stopped.
    fn record_swap(&self, started: &ruin_core::table_replaces::Started) -> Vec<Statement> {
        let json = started.to_json();
        vec![
            Statement::from(
                "CREATE TABLE IF NOT EXISTS `_ruin_meta` (`key` VARCHAR(255) NOT NULL PRIMARY KEY, `value` LONGTEXT NOT NULL)"
                    .to_string(),
            ),
            Statement::from(format!(
                "INSERT INTO `_ruin_meta` (`key`, `value`) VALUES ({}, {}) ON DUPLICATE KEY UPDATE `value` = VALUES(`value`)",
                self.quote_literal(&ruin_core::table_replaces::meta_key(&started.old)),
                self.quote_literal(&json)
            )),
            Statement::from("SET @ruin_lock_wait_timeout = @@SESSION.lock_wait_timeout".to_string()),
            Statement::from(format!("SET SESSION lock_wait_timeout = {SWAP_LOCK_WAIT_SECONDS}")),
        ]
    }

    fn forget_swap(&self, old: &str) -> Vec<Statement> {
        vec![
            // Back to what the session had (the default where an earlier apply set nothing).
            Statement::from(
                "SET SESSION lock_wait_timeout = COALESCE(@ruin_lock_wait_timeout, @@GLOBAL.lock_wait_timeout)"
                    .to_string(),
            ),
            Statement::from(format!(
                "DELETE FROM `_ruin_meta` WHERE `key` = {}",
                self.quote_literal(&ruin_core::table_replaces::meta_key(old))
            )),
        ]
    }

    /// A check that `table` has no rows: a placeholder ruin made, never a table with data.
    fn check_empty(&self, table: &str, old: &str) -> Statement {
        Statement {
            sql: format!(
                "SELECT CASE WHEN EXISTS (SELECT 1 FROM {}) THEN 'rows' ELSE 'empty' END",
                self.quote_ident(table)
            ),
            transactional: true,
            kind: ruin_core::StepKind::Check {
                expect: "empty".into(),
                message: format!(
                    "table {table} has rows, so it is not the empty placeholder an interrupted rename left; \
                     inspect it, and delete the progress record ({}) by hand",
                    ruin_core::table_replaces::meta_key(old)
                ),
            },
            locks: Vec::new(),
        }
    }

    /// A table-level `replaces` at expand. DDL commits statement by statement, so `RENAME TABLE`
    /// then `CREATE VIEW` would leave a moment with no old name. Instead the view is created
    /// first, over an empty placeholder that already has the new name, and one `RENAME TABLE`
    /// (atomic across its pairs, and renaming views too) swaps the view and the table in.
    fn rename_to_view(
        &self,
        from: &str,
        to: &str,
        view: &ruin_core::View,
        resume: ruin_core::table_replaces::SwapResume,
    ) -> Vec<Statement> {
        use ruin_core::table_replaces::{Started, SwapResume, compat_name, placeholder_name};
        let feature = view.compat.as_ref().map(|c| c.feature.clone()).unwrap_or_default();
        let started =
            Started { feature: feature.clone(), old: from.to_string(), new: to.to_string(), rollback: false };
        let (q_from, q_to) = (self.quote_ident(from), self.quote_ident(to));
        let (compat, placeholder) = (compat_name(from), placeholder_name(to));
        let rename = LogicalOp::RenameTable { from: from.to_string(), to: to.to_string() };
        let mut out = Vec::new();
        if resume == SwapResume::Placeholder {
            out.push(self.check_empty(to, from));
        }
        out.extend(self.record_swap(&started));
        if resume == SwapResume::Start {
            out.push(Statement::from(format!("CREATE TABLE {q_to} LIKE {q_from}")));
        }
        out.push(Statement::from(format!(
            "ALTER TABLE {q_to} COMMENT = {}",
            self.quote_literal(&format!("ruin placeholder: {feature}"))
        )));
        out.push(Statement::from(self.compat_view_sql(&compat, view, true)));
        out.push(
            Statement::from(format!(
                "RENAME TABLE {q_to} TO {}, {q_from} TO {q_to}, {} TO {q_from}",
                self.quote_ident(&placeholder),
                self.quote_ident(&compat)
            ))
            .locks(self.locks(&rename))
            .locks([metadata(to, "metadata lock").with_note("the placeholder")]),
        );
        out.push(Statement::from(format!("DROP TABLE IF EXISTS {}", self.quote_ident(&placeholder))));
        out.extend(self.forget_swap(from));
        out
    }

    /// The reverse: one `RENAME TABLE` swaps the view out and the table back in.
    fn rename_from_view(&self, from: &str, to: &str, view: &ruin_core::View) -> Vec<Statement> {
        use ruin_core::table_replaces::{Started, drop_name};
        let feature = view.compat.as_ref().map(|c| c.feature.clone()).unwrap_or_default();
        let started = Started { feature, old: to.to_string(), new: from.to_string(), rollback: true };
        let dropped = drop_name(to);
        let mut out = self.record_swap(&started);
        out.push(
            Statement::from(format!(
                "RENAME TABLE {} TO {}, {} TO {}",
                self.quote_ident(to),
                self.quote_ident(&dropped),
                self.quote_ident(from),
                self.quote_ident(to)
            ))
            .locks(self.locks(&LogicalOp::RenameTable { from: from.to_string(), to: to.to_string() }))
            .locks(self.locks(&LogicalOp::DropView { view: view.clone() })),
        );
        out.push(Statement::from(format!("DROP VIEW IF EXISTS {}", self.quote_ident(&dropped))));
        out.extend(self.forget_swap(to));
        out
    }

    fn finish_swap(
        &self,
        started: &ruin_core::table_replaces::Started,
        drop_view: Option<&str>,
        drop_table: Option<&str>,
    ) -> Vec<Statement> {
        let mut out = Vec::new();
        if let Some(v) = drop_view {
            out.push(Statement::from(format!("DROP VIEW IF EXISTS {}", self.quote_ident(v))));
        }
        if let Some(t) = drop_table {
            // The placeholder under the new name (not swapped in) is checked empty first; once
            // swapped out it has a reserved name nothing else uses.
            if !t.starts_with("_ruin_") {
                out.push(self.check_empty(t, &started.old));
            }
            out.push(Statement::from(format!("DROP TABLE IF EXISTS {}", self.quote_ident(t))));
        }
        out.extend(self.forget_swap(&started.old));
        out
    }
}

fn metadata(table: &str, mode: &str) -> Lock {
    Lock::table(table, mode, Blocks::ReadsAndWrites, Duration::Brief)
}

/// `ALGORITHM=INPLACE, LOCK=SHARED`: reads continue, writes wait while the work is done.
fn shared(table: &str, duration: Duration) -> Lock {
    Lock::table(table, "ALGORITHM=INPLACE, LOCK=SHARED", Blocks::Writes, duration)
}

/// `ALGORITHM=INPLACE, LOCK=NONE`: reads and writes continue while the work is done.
fn online(table: &str, duration: Duration) -> Lock {
    Lock::table(table, "ALGORITHM=INPLACE, LOCK=NONE", Blocks::Nothing, duration)
}

/// MySQL's limits on foreign keys around generated columns, refused when the statement runs
/// (ERROR 1215, 3104, 3733) and by then earlier DDL has committed:
/// - a key on a column a stored generated column reads can't `CASCADE`, `SET NULL` or
///   `SET DEFAULT`, on delete or on update;
/// - a key on a stored generated column can't `SET NULL`/`SET DEFAULT`, nor `CASCADE` on update;
/// - a key can't be on, or reference, a virtual generated column.
fn validate_generated_foreign_keys(schema: &Schema) -> Result<()> {
    use ReferentialAction::{Cascade, SetDefault, SetNull};
    let column = |table: &str, name: &str| -> Option<&Column> {
        schema.tables.get(table).and_then(|t| t.columns.values().find(|c| c.name.eq_ignore_ascii_case(name)))
    };
    let is_virtual = |c: Option<&Column>| c.is_some_and(|c| c.is_generated() && !c.is_stored_generated());
    for table in schema.tables.values() {
        let stored_reading = |col: &str| {
            table.columns.values().filter(|c| c.is_stored_generated()).find(|g| {
                let expr = &g.generated.as_ref().expect("generated").expr;
                ruin_core::views::referenced_columns(expr).iter().any(|r| r.eq_ignore_ascii_case(col))
            })
        };
        for fk in &table.foreign_keys {
            let name = fk.display_name(&table.name);
            let refuse =
                |why: String| Err(Error::Schema(format!("table {}: foreign key {name}: {why}", table.name)));
            let actions = [(fk.on_delete, "on_delete"), (fk.on_update, "on_update")];
            for col in &fk.columns {
                if is_virtual(column(&table.name, col)) {
                    return refuse(format!(
                        "{col} is a virtual generated column, which MySQL can't use in a foreign key"
                    ));
                }
                if let Some(g) = stored_reading(col)
                    && let Some((a, side)) =
                        actions.iter().find(|(a, _)| matches!(a, Cascade | SetNull | SetDefault))
                {
                    return refuse(format!(
                        "{side} = {} on {col}, which stored generated column {} reads; MySQL refuses that: use \
                         no_action or restrict, or make {} virtual",
                        a.as_sql().to_lowercase().replace(' ', "_"),
                        g.name,
                        g.name
                    ));
                }
                if column(&table.name, col).is_some_and(Column::is_stored_generated)
                    && let Some((a, side)) = actions.iter().find(|(a, side)| {
                        matches!(a, SetNull | SetDefault) || (*side == "on_update" && *a == Cascade)
                    })
                {
                    return refuse(format!(
                        "{side} = {} on generated column {col}; MySQL refuses that action on a generated column",
                        a.as_sql().to_lowercase().replace(' ', "_")
                    ));
                }
            }
            if let Some(col) = fk.ref_columns.iter().find(|c| is_virtual(column(&fk.ref_table, c))) {
                return refuse(format!(
                    "references {}.{col}, a virtual generated column, which MySQL can't use in a foreign key",
                    fk.ref_table
                ));
            }
        }
    }
    Ok(())
}

/// Whether `col`'s default is written as an expression, in parentheses: anything but a literal
/// (which TEXT/BLOB/JSON columns can't take bare), `NOW()`, `CURRENT_TIMESTAMP` or `NULL`.
/// MySQL adds a column with such a default only by copying the table.
fn default_is_expression(col: &Column) -> bool {
    let Some(d) = &col.default else { return false };
    let value = split_on_update(d).map_or(d.as_str(), |(value, _)| value);
    let upper = value.trim().to_ascii_uppercase();
    let keyword = upper == "NOW()" || upper.starts_with("CURRENT_TIMESTAMP") || upper == "NULL";
    !(keyword || (is_literal(value) && !unindexable(&col.ty)))
}

/// `ALGORITHM=COPY`: the table is copied while writes wait (`LOCK=SHARED`, its least).
fn copy(table: &str) -> Lock {
    Lock::table(table, "ALGORITHM=COPY, LOCK=SHARED", Blocks::Writes, Duration::Rewrite)
}

impl MysqlDialect {
    /// `MODIFY COLUMN` restates the column; MySQL works out what changed and does the cheapest
    /// thing the strongest change allows: a new default is instant, nullability rebuilds the table
    /// in place, a longer `VARCHAR` with the same length prefix is a metadata change, and any
    /// other type or `AUTO_INCREMENT` change copies the table.
    fn modify_lock(&self, table: &str, from: &Column, to: &Column) -> Lock {
        // A stored generated column turning plain (MySQL refuses INPLACE).
        if from.identity != to.identity || from.generated != to.generated {
            return copy(table);
        }
        if !self.types_equivalent(&from.ty, &to.ty) {
            let len = |ty: &LogicalType| match ty {
                LogicalType::Varchar { len } => Some(len.unwrap_or(DEFAULT_VARCHAR)),
                _ => None,
            };
            // A VARCHAR's length prefix is one byte up to 255 bytes, two beyond; utf8mb4 (the
            // default) takes up to 4 bytes a character.
            return match (len(&from.ty), len(&to.ty)) {
                (Some(a), Some(b)) if b >= a && (a * 4 <= 255) == (b * 4 <= 255) => metadata(table, INPLACE)
                    .with_note(
                        "assuming utf8mb4; copies the table if the length prefix grows in its character set",
                    ),
                _ => copy(table),
            };
        }
        if from.nullable != to.nullable {
            return online(table, Duration::Rewrite);
        }
        metadata(table, INSTANT)
    }
}

impl MysqlDialect {
    /// `BEFORE` triggers set the incoming row, as on Postgres; MySQL has no `IS DISTINCT FROM`,
    /// so changes are detected with the null-safe `<=>`.
    fn create_sync(&self, sync: &SyncTrigger) -> Result<Vec<String>> {
        let q = |c: &str| self.quote_ident(c);
        // An enum value rename's trigger (see `ruin_core::enum_renames`): a write of the old
        // value stores the new one.
        if let Some(rewrite) = &sync.rewrite {
            let new = format!("NEW.{}", q(&sync.column));
            let branches: Vec<String> = rewrite
                .values
                .iter()
                .enumerate()
                .map(|(i, (old, to))| {
                    format!(
                        "{} {new} = {} THEN SET {new} = {};",
                        if i == 0 { "IF" } else { "ELSEIF" },
                        self.quote_literal(old),
                        self.quote_literal(to)
                    )
                })
                .collect();
            let body = format!("BEGIN {} END IF; END", branches.join(" "));
            // The insert trigger last: introspection reads a sync without it as half made.
            return Ok(["_upd", "_ins"]
                .iter()
                .zip(["UPDATE", "INSERT"])
                .map(|(suffix, event)| {
                    format!(
                        "CREATE TRIGGER {} BEFORE {event} ON {} FOR EACH ROW {body}",
                        q(&format!("{}{suffix}", sync.name)),
                        q(&sync.table)
                    )
                })
                .collect());
        }
        if let Some(link) = &sync.link {
            return Ok(self.create_link_sync(sync, link));
        }
        if let Some(group) = &sync.group {
            return self.create_group_sync(sync, group);
        }
        if let Some(link) = &sync.copy {
            return Ok(self.create_copy_sync(sync, link));
        }
        let on_new = |source: &BackfillSource| -> Result<String> {
            match source {
                BackfillSource::Column(c) => Ok(format!("NEW.{}", q(c))),
                BackfillSource::Sql(s) => qualify_columns(s, &sync.table, "NEW", &sync.columns)
                    .map(|e| format!("({e})"))
                    .ok_or_else(|| {
                        Error::Schema(format!("{}: cannot parse backfill expression `{s}`", sync.name))
                    }),
            }
        };
        let Some(source) = &sync.source else {
            return Err(Error::Schema(format!("{}: sync trigger without a source", sync.name)));
        };
        let t = q(&sync.table);
        let new = format!("NEW.{}", q(&sync.column));
        let old_new = format!("OLD.{}", q(&sync.column));
        let value = on_new(source)?;
        let name = |suffix: &str| q(&format!("{}{suffix}", sync.name));

        // On insert, one rule per pair (#27): a value in the new column came from the new version
        // (it has no default until contract), so it is mirrored to the old one; otherwise the old
        // value is copied; if both are unset, the new column's declared default (`sync.default`) applies
        // to both.
        let rev = sync.reverse.as_ref().map(|rev| -> Result<String> {
            Ok(format!("SET NEW.{} = {};", q(&rev.column), on_new(&rev.value)?))
        });
        let rev = rev.transpose()?;
        let mut insert = vec![match &rev {
            Some(mirror) => format!("IF {new} IS NOT NULL THEN {mirror} ELSE"),
            None => format!("IF {new} IS NULL THEN"),
        }];
        insert.push(format!("SET {new} = {value};"));
        if let Some(default) = &sync.default {
            insert.push(format!(
                "IF {new} IS NULL THEN SET {new} = {default}; {}END IF;",
                rev.as_ref().map(|m| format!("{m} ")).unwrap_or_default()
            ));
        }
        insert.push("END IF;".into());
        let changed: Vec<String> =
            sync.source_columns().iter().map(|c| format!("NOT (NEW.{0} <=> OLD.{0})", q(c))).collect();
        let mut update = Vec::new();
        if !changed.is_empty() {
            update.push(format!(
                "IF ({}) AND {new} <=> {old_new} THEN SET {new} = {value};",
                changed.join(" OR ")
            ));
        }
        if let Some(rev) = &sync.reverse {
            let target = format!("NEW.{}", q(&rev.column));
            let old_target = format!("OLD.{}", q(&rev.column));
            let rev_value = on_new(&rev.value)?;
            // Only an independent change: the backfill's own writes match the source.
            let keyword = if update.is_empty() { "IF" } else { "ELSEIF" };
            update.push(format!(
                "{keyword} NOT ({new} <=> {old_new}) AND {target} <=> {old_target} AND NOT ({new} <=> {value}) \
                 THEN SET {target} = {rev_value};"
            ));
        }
        let mut sql = Vec::new();
        if !update.is_empty() {
            sql.push(format!(
                "CREATE TRIGGER {} BEFORE UPDATE ON {t} FOR EACH ROW BEGIN {} END IF; END",
                name("_upd"),
                update.join(" ")
            ));
        }
        // The insert trigger last: introspection reads a sync without it as half made.
        sql.push(format!(
            "CREATE TRIGGER {} BEFORE INSERT ON {t} FOR EACH ROW BEGIN {} END",
            name("_ins"),
            insert.join(" ")
        ));
        Ok(sql)
    }
}

impl MysqlDialect {
    /// A column group's triggers (a split or merge, see `ruin_core::schema::SyncGroup`): the
    /// same rules as Postgres' (`BEFORE INSERT` `_ins`, `BEFORE UPDATE` `_upd`), comparing with
    /// `<=>`. Setting `NEW` writes no table, so error 1442 doesn't arise and groups sync both ways.
    fn create_group_sync(
        &self,
        sync: &SyncTrigger,
        group: &ruin_core::schema::SyncGroup,
    ) -> Result<Vec<String>> {
        let q = |c: &str| self.quote_ident(c);
        let on_new = |source: &BackfillSource| -> Result<String> {
            match source {
                BackfillSource::Column(c) => Ok(format!("NEW.{}", q(c))),
                BackfillSource::Sql(s) => qualify_columns(s, &sync.table, "NEW", &sync.columns)
                    .map(|e| format!("({e})"))
                    .ok_or_else(|| Error::Schema(format!("{}: cannot parse transform `{s}`", sync.name))),
            }
        };
        let new = group.new_columns();
        let any_set = |cols: &[String]| {
            cols.iter().map(|c| format!("NEW.{} IS NOT NULL", q(c))).collect::<Vec<_>>().join(" OR ")
        };
        let none_set = |cols: &[String]| {
            cols.iter().map(|c| format!("NEW.{} IS NULL", q(c))).collect::<Vec<_>>().join(" AND ")
        };
        let changed = |cols: &[String]| {
            cols.iter().map(|c| format!("NOT (NEW.{0} <=> OLD.{0})", q(c))).collect::<Vec<_>>().join(" OR ")
        };
        let unchanged = |cols: &[String]| {
            cols.iter().map(|c| format!("NEW.{0} <=> OLD.{0}", q(c))).collect::<Vec<_>>().join(" AND ")
        };
        let assign = |pairs: &[(String, BackfillSource)]| -> Result<String> {
            Ok(pairs
                .iter()
                .map(|(c, v)| Ok(format!("SET NEW.{} = {};", q(c), on_new(v)?)))
                .collect::<Result<Vec<_>>>()?
                .join(" "))
        };
        let forward = assign(&group.forward)?;
        let reverse = assign(&group.reverse)?;
        let both = !group.reverse.is_empty();

        let mut insert = Vec::new();
        if both {
            insert.push(format!("IF {} THEN {reverse}", any_set(&new)));
            insert.push(format!("ELSEIF {} THEN {forward}", any_set(&group.old)));
        } else {
            insert.push(format!("IF ({}) AND ({}) THEN {forward}", none_set(&new), any_set(&group.old)));
        }
        if !group.defaults.is_empty() {
            let defaults: Vec<String> =
                group.defaults.iter().map(|(c, d)| format!("SET NEW.{} = {d};", q(c))).collect();
            let rest = if both { format!(" {reverse}") } else { String::new() };
            let cond = if both {
                "ELSE".to_string()
            } else {
                format!("ELSEIF ({}) AND ({}) THEN", none_set(&new), none_set(&group.old))
            };
            insert.push(format!("{cond} {}{rest}", defaults.join(" ")));
        }
        insert.push("END IF;".into());

        let sources = sync.group_sources();
        let mut update = vec![format!("IF ({}) AND {} THEN {forward}", changed(&sources), unchanged(&new))];
        if both {
            let computed: Vec<String> = group
                .forward
                .iter()
                .map(|(c, v)| Ok(format!("NOT (NEW.{} <=> {})", q(c), on_new(v)?)))
                .collect::<Result<Vec<_>>>()?;
            update.push(format!(
                "ELSEIF ({}) AND {} AND ({}) THEN {reverse}",
                changed(&new),
                unchanged(&group.old),
                computed.join(" OR ")
            ));
        }
        update.push("END IF;".into());
        let t = q(&sync.table);
        let name = |suffix: &str| q(&format!("{}{suffix}", sync.name));
        // The insert trigger last: introspection reads a sync without it as half made.
        Ok(vec![
            format!(
                "CREATE TRIGGER {} BEFORE UPDATE ON {t} FOR EACH ROW BEGIN {} END",
                name("_upd"),
                update.join(" ")
            ),
            format!(
                "CREATE TRIGGER {} BEFORE INSERT ON {t} FOR EACH ROW BEGIN {} END",
                name("_ins"),
                insert.join(" ")
            ),
        ])
    }

    /// A column group whose `using` reads its own table in a subquery: the batched backfill
    /// (`UPDATE t ... (SELECT ... FROM t)`) fails with error 1093. Lookups into other tables are
    /// fine.
    fn validate_groups(&self, schema: &Schema) -> Result<()> {
        for sync in schema.syncs.values() {
            let Some(group) = &sync.group else { continue };
            for (column, value) in &group.forward {
                let BackfillSource::Sql(expr) = value else { continue };
                if ruin_core::views::expression_tables(expr)
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case(&sync.table))
                {
                    return Err(Error::Schema(format!(
                        "feature {}: {}.{column}'s `using` reads {1} in a subquery, which MySQL refuses in the \
                         backfill's UPDATE of {1} (error 1093); look the value up in another table, or split the change",
                        group.feature, sync.table
                    )));
                }
            }
        }
        Ok(())
    }

    /// A table move whose triggers write both ways: MySQL refuses a trigger writing a table
    /// the statement that fired it uses (error 1442), which the trigger writing back is.
    fn validate_moves(&self, schema: &Schema) -> Result<()> {
        if let Some(link) = schema.syncs.values().find_map(|s| s.link.as_ref().filter(|l| l.both_ways)) {
            let (a, b) = if link.to_child { (&link.from, &link.to) } else { (&link.to, &link.from) };
            return Err(Error::Schema(format!(
                "{}: MySQL cannot keep {a} and {b} in step both ways: a trigger cannot write the table whose \
                 statement fired it, which the trigger writing back would. Set sync = \"forward\" on the moved \
                 columns' replaces blocks (writes to the old columns are copied to the new ones; the new app version \
                 must then write both) or sync = \"none\"",
                link.feature
            )));
        }
        Ok(())
    }

    /// A table move's triggers (see `ruin_core::table_moves`), one way only (see
    /// `validate_moves`): `AFTER` triggers writing the moved columns to the same row of the other
    /// table where they differ; into a child table a missing row is inserted when there is a
    /// value; deleting a child row clears the parent's copies (`_del`).
    /// A table rebuild's copy trigger (see `ruin_core::table_copy`): `AFTER` row triggers writing
    /// each change to the same row of the other table, matched by the old key (a delete, or an
    /// update moving the key, deletes the old key's row; then the row is updated, or inserted
    /// where missing). Not `REPLACE` or `ON DUPLICATE KEY UPDATE`, which would hide a conflict on
    /// a key new to the shape (that must fail the writer's statement) or, once foreign keys point
    /// at the table written, cascade a delete. A write to a table that doesn't exist (error 1146)
    /// is skipped: the swap creates the next direction's triggers before its `RENAME`, and drops
    /// the last direction's after it, so for a moment each writes a name that isn't there. In
    /// reverse (after the swap) any other error is skipped too and recorded in `_ruin_meta`.
    fn create_copy_sync(&self, sync: &SyncTrigger, link: &ruin_core::table_copy::CopyLink) -> Vec<String> {
        let q = |c: &str| self.quote_ident(c);
        let to = q(&link.to);
        let at = |rec: &str| {
            link.key.iter().map(|k| format!("{} = {rec}.{}", q(k), q(k))).collect::<Vec<_>>().join(" AND ")
        };
        let row = |rec: &str| {
            let cols: Vec<String> = link.key.iter().map(|k| format!("{rec}.{}", q(k))).collect();
            if cols.len() == 1 { cols[0].clone() } else { format!("({})", cols.join(", ")) }
        };
        let sets: Vec<String> = link.columns.iter().map(|c| format!("{} = NEW.{}", q(c), q(c))).collect();
        let values: Vec<String> = link.columns.iter().map(|c| format!("NEW.{}", q(c))).collect();
        let mut handlers = "DECLARE CONTINUE HANDLER FOR 1146 BEGIN END;".to_string();
        // In reverse, a write the old table can't take is recorded as a divergence, not failed;
        // a deadlock or lock wait timeout is raised (the writer retries, the reverse write with
        // it), not taken for one.
        if link.reverse {
            handlers.push_str(" DECLARE EXIT HANDLER FOR 1205, 1213 RESIGNAL;");
            handlers.push_str(&format!(
                " DECLARE CONTINUE HANDLER FOR SQLEXCEPTION INSERT INTO `_ruin_meta` (`key`, `value`) VALUES ({}, \
                 NOW(6)) ON DUPLICATE KEY UPDATE `value` = `value`;",
                self.quote_literal(&ruin_core::table_copy::diverged_key(&link.table))
            ));
        }
        // Insert first, falling back to an update by the old key on a duplicate: an insert takes
        // only an insert intention lock where the row is missing (an update or `NOT EXISTS` probe
        // of a missing row takes a gap lock, and concurrent inserts deadlock on those). A
        // duplicate of another key (a key new to the shape) is no row of this old key: raised as
        // the duplicate it is, never merged into the other row.
        let upsert = format!(
            "BEGIN DECLARE ruin_dup INT DEFAULT 0; DECLARE ruin_n INT DEFAULT 0; BEGIN DECLARE CONTINUE HANDLER FOR \
             1062 SET ruin_dup = 1; INSERT INTO {to} ({}) VALUES ({}); END; IF ruin_dup = 1 THEN SELECT COUNT(*) INTO \
             ruin_n FROM {to} WHERE {} FOR UPDATE; IF ruin_n = 0 THEN SIGNAL SQLSTATE '23000' SET MYSQL_ERRNO = 1062, \
             MESSAGE_TEXT = {}; END IF; UPDATE {to} SET {} WHERE {}; END IF; END;",
            self.quote_list(&link.columns),
            values.join(", "),
            at("NEW"),
            self.quote_literal(&format!("Duplicate entry for a key of {}", link.to)),
            sets.join(", "),
            at("NEW")
        );
        // In reverse, a row new to the new table is inserted: one whose old key the old table has
        // already (another row's, the old key no longer unique) fails, and is skipped as one the
        // old table can't take, rather than overwriting that row.
        let insert =
            format!("INSERT INTO {to} ({}) VALUES ({});", self.quote_list(&link.columns), values.join(", "));
        let fresh = if link.reverse { insert } else { upsert.clone() };
        let name = |suffix: &str| q(&format!("{}{suffix}", sync.name));
        let t = q(&sync.table);
        // The insert trigger last: introspection reads a sync without it as half made.
        vec![
            format!(
                "CREATE TRIGGER {} AFTER UPDATE ON {t} FOR EACH ROW BEGIN {handlers} IF NOT ({} <=> {}) THEN DELETE \
                 FROM {to} WHERE {}; {fresh} ELSE {upsert} END IF; END",
                name("_upd"),
                row("OLD"),
                row("NEW"),
                at("OLD")
            ),
            format!(
                "CREATE TRIGGER {} AFTER DELETE ON {t} FOR EACH ROW BEGIN {handlers} DELETE FROM {to} WHERE {}; END",
                name("_del"),
                at("OLD")
            ),
            format!(
                "CREATE TRIGGER {} AFTER INSERT ON {t} FOR EACH ROW BEGIN {handlers} {fresh} END",
                name("_ins")
            ),
        ]
    }

    /// A rebuild's swap (see `ruin_core::table_copy::Swap`), statement by statement, each
    /// committing on its own, with a progress record in `_ruin_meta` from the first to the last
    /// (the next plan finishes an interrupted swap from what introspection finds):
    ///
    /// 1. the next direction's triggers, created on the table moving in (writing a name that
    ///    doesn't exist yet, skipped until the `RENAME`);
    /// 2. foreign keys from other tables re-pointed at the table moving in, with
    ///    `foreign_key_checks` off (MySQL 8 points them at a renamed table, so they move first;
    ///    the table moving in holds every row they can name); a child column changing type with
    ///    the key is changed in between (MySQL refuses a key between differing types), copying
    ///    that table;
    /// 3. `AUTO_INCREMENT` carried on past the table moving out's;
    /// 4. one `RENAME TABLE` swapping both (atomic);
    /// 5. the last direction's triggers dropped, then the foreign keys of both tables renamed
    ///    (foreign key names are database-wide and can't be renamed: dropped and added back,
    ///    checks off), with their indexes.
    fn swap_tables(&self, swap: &ruin_core::table_copy::Swap) -> Vec<Statement> {
        use ruin_core::table_copy::{ChildState, SwapRecord, swap_key};
        let q = |c: &str| self.quote_ident(c);
        let lit = |c: &str| self.quote_literal(c);
        let (out_of, out_to) = swap.moving_out();
        let (out_of, out_to) = (out_of.to_string(), out_to.to_string());
        let incoming = swap.moving_in().to_string();
        let table = swap.table.clone();
        let mut out = vec![
            Statement::from(self.meta_ddl()),
            Statement::from(self.meta_upsert(
                &lit(&swap_key(&table)),
                &lit(&SwapRecord { feature: swap.feature.clone(), back: swap.back }.to_json()),
            )),
            Statement::from("SET @ruin_lock_wait_timeout = @@SESSION.lock_wait_timeout".to_string()),
            Statement::from(format!("SET SESSION lock_wait_timeout = {SWAP_LOCK_WAIT_SECONDS}")),
        ];
        let checks_off = || Statement::from("SET SESSION foreign_key_checks = 0".to_string());
        let checks_on = || Statement::from("SET SESSION foreign_key_checks = 1".to_string());
        if !swap.renamed {
            for sync in &swap.create_syncs {
                let mut sync = sync.clone();
                sync.table = incoming.clone();
                for suffix in ["_upd", "_del", "_ins"] {
                    out.push(Statement::from(format!(
                        "DROP TRIGGER IF EXISTS {}",
                        q(&format!("{}{suffix}", sync.name))
                    )));
                }
                for sql in self.create_copy_sync(&sync, sync.copy.as_ref().expect("a copy trigger")) {
                    out.push(Statement::from(sql).lock(metadata(&incoming, "metadata lock")));
                }
            }
            if !swap.children.is_empty() {
                out.push(checks_off());
            }
            for child in &swap.children {
                let c = q(&child.table);
                if child.state == ChildState::Out {
                    out.push(
                        Statement::from(format!(
                            "{}, ALGORITHM = INPLACE, LOCK = NONE",
                            self.drop_foreign_key(&child.table, &child.fk)
                        ))
                        .lock(metadata(&child.table, "metadata lock")),
                    );
                }
                for (_, to) in &child.retype {
                    out.push(
                        Statement::from(format!(
                            "ALTER TABLE {c} MODIFY {}, ALGORITHM = COPY",
                            self.column_def(to)
                        ))
                        .lock(Lock::table(
                            &child.table,
                            "ALGORITHM=COPY",
                            Blocks::Writes,
                            Duration::Rewrite,
                        )),
                    );
                }
                if child.state != ChildState::In {
                    let mut fk = child.fk.clone();
                    fk.ref_table = incoming.clone();
                    out.push(
                        Statement::from(format!(
                            "{}, ALGORITHM = INPLACE, LOCK = NONE",
                            self.add_foreign_key(&child.table, &fk)
                        ))
                        .lock(metadata(&child.table, "metadata lock")),
                    );
                }
            }
            if !swap.children.is_empty() {
                out.push(checks_on());
            }
            if !swap.identities.is_empty() {
                let ai = |t: &str| {
                    format!(
                        "COALESCE((SELECT AUTO_INCREMENT FROM information_schema.TABLES WHERE TABLE_SCHEMA = \
                         DATABASE() AND TABLE_NAME = {}), 1)",
                        lit(t)
                    )
                };
                out.push(Statement::from("SET SESSION information_schema_stats_expiry = 0".to_string()));
                out.push(Statement::from(format!(
                    "SET @ruin_ddl = CONCAT('ALTER TABLE {} AUTO_INCREMENT = ', GREATEST({}, {}))",
                    q(&incoming).replace('\'', "''"),
                    ai(&incoming),
                    ai(&out_of)
                )));
                out.push(Statement::from("PREPARE ruin_ddl FROM @ruin_ddl".to_string()));
                out.push(
                    Statement::from("EXECUTE ruin_ddl".to_string())
                        .lock(metadata(&incoming, "metadata lock")),
                );
                out.push(Statement::from("DEALLOCATE PREPARE ruin_ddl".to_string()));
                out.push(Statement::from(
                    "SET SESSION information_schema_stats_expiry = DEFAULT".to_string(),
                ));
            }
            out.push(
                Statement::from(format!(
                    "RENAME TABLE {} TO {}, {} TO {}",
                    q(&out_of),
                    q(&out_to),
                    q(&incoming),
                    q(&table)
                ))
                .locks([metadata(&out_of, "metadata lock"), metadata(&incoming, "metadata lock")]),
            );
        }
        for sync in &swap.drop_syncs {
            for suffix in ["_upd", "_del", "_ins"] {
                out.push(Statement::from(format!(
                    "DROP TRIGGER IF EXISTS {}",
                    q(&format!("{}{suffix}", sync.name))
                )));
            }
        }
        let renames = !swap.out_names.is_empty()
            || !swap.in_names.is_empty()
            || !swap.self_keys.is_empty()
            || !swap.drop_self_keys.is_empty();
        if renames {
            out.push(checks_off());
        }
        for key in &swap.drop_self_keys {
            out.push(Statement::from(format!(
                "ALTER TABLE {} DROP FOREIGN KEY {}, ALGORITHM = INPLACE, LOCK = NONE",
                q(&out_to),
                q(&key.display_name(&table))
            )));
        }
        // The index MySQL made for such a key outlives it.
        for index in &swap.drop_indexes {
            out.push(Statement::from(format!(
                "SET @ruin_ddl = IF((SELECT COUNT(*) FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = \
                 DATABASE() AND TABLE_NAME = {} AND INDEX_NAME = {}) > 0, {}, 'DO 0')",
                lit(&out_to),
                lit(index),
                lit(&format!(
                    "ALTER TABLE {} DROP INDEX {}, ALGORITHM = INPLACE, LOCK = NONE",
                    q(&out_to),
                    q(index)
                ))
            )));
            out.push(Statement::from("PREPARE ruin_ddl FROM @ruin_ddl".to_string()));
            out.push(Statement::from("EXECUTE ruin_ddl".to_string()));
            out.push(Statement::from("DEALLOCATE PREPARE ruin_ddl".to_string()));
        }
        // Names the table moving out gives up first, then the ones the table moving in takes.
        for change in swap.out_names.iter().chain(&swap.in_names) {
            let Some(fk) = &change.fk else { continue };
            let t = q(&change.table);
            let mut fk = fk.clone();
            // A key to itself references the table under its name now.
            if fk.ref_table == table || fk.ref_table == incoming || fk.ref_table == out_of {
                fk.ref_table = if change.table == table { table.clone() } else { change.table.clone() };
            }
            out.push(Statement::from(format!(
                "ALTER TABLE {t} DROP FOREIGN KEY {}, ALGORITHM = INPLACE, LOCK = NONE",
                q(&change.from)
            )));
            out.push(Statement::from(format!(
                "{}, ALGORITHM = INPLACE, LOCK = NONE",
                self.add_foreign_key(&change.table, &fk)
            )));
            // The index MySQL made for the key is named after it.
            out.push(Statement::from(format!(
                "SET @ruin_ddl = IF((SELECT COUNT(*) FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = \
                 DATABASE() AND TABLE_NAME = {} AND INDEX_NAME = {}) > 0, {}, 'DO 0')",
                lit(&change.table),
                lit(&change.from),
                lit(&format!(
                    "ALTER TABLE {t} RENAME INDEX {} TO {}, ALGORITHM = INPLACE, LOCK = NONE",
                    q(&change.from),
                    q(&change.to)
                ))
            )));
            out.push(Statement::from("PREPARE ruin_ddl FROM @ruin_ddl".to_string()));
            out.push(Statement::from("EXECUTE ruin_ddl".to_string()));
            out.push(Statement::from("DEALLOCATE PREPARE ruin_ddl".to_string()));
        }
        for key in &swap.self_keys {
            out.push(Statement::from(format!(
                "{}, ALGORITHM = INPLACE, LOCK = NONE",
                self.add_foreign_key(&table, key)
            )));
        }
        if renames {
            out.push(checks_on());
        }
        out.push(Statement::from(
            "SET SESSION lock_wait_timeout = COALESCE(@ruin_lock_wait_timeout, @@GLOBAL.lock_wait_timeout)"
                .to_string(),
        ));
        // `feature finish` labels the old table's drop from this record.
        if !swap.back {
            out.push(Statement::from(
                self.meta_upsert(&lit(&ruin_core::table_copy::feature_key(&table)), &lit(&swap.feature)),
            ));
        }
        out.push(Statement::from(self.meta_delete(&[swap_key(&table)])));
        out
    }

    fn create_link_sync(&self, sync: &SyncTrigger, link: &ruin_core::TableLink) -> Vec<String> {
        let q = |c: &str| self.quote_ident(c);
        let (t, to) = (q(&sync.table), q(&link.to));
        let row = |rec: &str| {
            link.key
                .iter()
                .map(|(f, k)| format!("{to}.{} = {rec}.{}", q(k), q(f)))
                .collect::<Vec<_>>()
                .join(" AND ")
        };
        let name = |suffix: &str| q(&format!("{}{suffix}", sync.name));
        let sets: Vec<String> =
            link.columns.iter().map(|(f, c)| format!("{to}.{} = NEW.{}", q(c), q(f))).collect();
        let same: Vec<String> =
            link.columns.iter().map(|(f, c)| format!("{to}.{} <=> NEW.{}", q(c), q(f))).collect();
        let mut write = format!(
            "UPDATE {to} SET {} WHERE {} AND NOT ({});",
            sets.join(", "),
            row("NEW"),
            same.join(" AND ")
        );
        if link.to_child {
            let cols: Vec<&(String, String)> = link.key.iter().chain(&link.columns).collect();
            let any: Vec<String> =
                link.columns.iter().map(|(f, _)| format!("NEW.{} IS NOT NULL", q(f))).collect();
            let first_key = q(&link.key[0].1);
            write.push_str(&format!(
                " IF ROW_COUNT() = 0 AND ({}) THEN INSERT INTO {to} ({}) VALUES ({}) ON DUPLICATE KEY UPDATE \
                 {first_key} = {first_key}; END IF;",
                any.join(" OR "),
                cols.iter().map(|(_, c)| q(c)).collect::<Vec<_>>().join(", "),
                link.insert_values("NEW", q),
            ));
        }
        let unchanged: Vec<String> =
            link.columns.iter().map(|(f, _)| format!("NEW.{0} <=> OLD.{0}", q(f))).collect();
        let mut sql = vec![format!(
            "CREATE TRIGGER {} AFTER UPDATE ON {t} FOR EACH ROW BEGIN IF NOT ({}) THEN {write} END IF; END",
            name("_upd"),
            unchanged.join(" AND ")
        )];
        // An insert follows the per-pair rules (#27): the new copy's value (written by the new
        // version) is kept, else the old copy's is taken, else the new column's declared default.
        // One way only here, so this table's row is never written.
        let inserted: Vec<(String, String)> = link
            .columns
            .iter()
            .enumerate()
            .map(|(i, (f, c))| {
                let mut parts = vec![format!("{to}.{}", q(c)), format!("NEW.{}", q(f))];
                parts.extend(link.default_of(i).map(str::to_string));
                (format!("{to}.{}", q(c)), format!("coalesce({})", parts.join(", ")))
            })
            .collect();
        let mut write_inserted = format!(
            "UPDATE {to} SET {} WHERE {} AND NOT ({});",
            inserted.iter().map(|(c, v)| format!("{c} = {v}")).collect::<Vec<_>>().join(", "),
            row("NEW"),
            inserted.iter().map(|(c, v)| format!("{c} <=> {v}")).collect::<Vec<_>>().join(" AND ")
        );
        if let Some(missing) = write.find(" IF ROW_COUNT() = 0") {
            write_inserted.push_str(&write[missing..]);
        }
        let insert = format!(
            "CREATE TRIGGER {} AFTER INSERT ON {t} FOR EACH ROW BEGIN {write_inserted} END",
            name("_ins")
        );
        if !link.to_child {
            let clear: Vec<String> =
                link.columns.iter().map(|(_, c)| format!("{to}.{} = NULL", q(c))).collect();
            let set: Vec<String> =
                link.columns.iter().map(|(_, c)| format!("{to}.{} IS NOT NULL", q(c))).collect();
            sql.push(format!(
                "CREATE TRIGGER {} AFTER DELETE ON {t} FOR EACH ROW BEGIN UPDATE {to} SET {} WHERE {} AND ({}); END",
                name("_del"),
                clear.join(", "),
                row("OLD"),
                set.join(" OR ")
            ));
        }
        // The insert trigger last: introspection reads a sync without it as half made.
        sql.push(insert);
        sql
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(ty: LogicalType, default: Option<&str>) -> Column {
        Column {
            name: "c".into(),
            ty,
            nullable: true,
            default: default.map(Into::into),
            identity: false,
            renamed_from: Vec::new(),
            generated: None,
        }
    }

    /// A derived stand-in is cast to the `CAST` target matching assignment to the column; read
    /// bare where there is none. Through a view's rendering, so the spelling survives `render_casts`.
    #[test]
    fn view_casts_name_mysql_targets() {
        let d = MysqlDialect::new(LATEST_VERSION).unwrap();
        let render = |ty: LogicalType| {
            let mut view = ruin_core::View::new(
                "v",
                "SELECT CAST((t.a / 100.0) AS ruin_cast_0) AS x FROM t",
                Vec::new(),
            );
            view.casts = vec![ruin_core::schema::ViewCast {
                ty,
                table: "t".into(),
                column: "x".into(),
                reads: Vec::new(),
            }];
            ruin_core::views::rendered_sql(&view, &|e, ty, c| d.view_cast(e, ty, c)).unwrap()
        };
        let cases = [
            (LogicalType::Float { bits: 32 }, "CAST((t.a / 100.0) AS FLOAT)"),
            (LogicalType::Float { bits: 64 }, "CAST((t.a / 100.0) AS DOUBLE)"),
            (
                LogicalType::Decimal { precision: Some(10), scale: Some(2) },
                "CAST((t.a / 100.0) AS DECIMAL(10,2))",
            ),
            (
                LogicalType::Decimal { precision: Some(12), scale: None },
                "CAST((t.a / 100.0) AS DECIMAL(12,0))",
            ),
            (LogicalType::Decimal { precision: None, scale: None }, "CAST((t.a / 100.0) AS DECIMAL)"),
            (LogicalType::Date, "CAST((t.a / 100.0) AS DATE)"),
            (LogicalType::Timestamp { tz: false }, "CAST((t.a / 100.0) AS DATETIME)"),
            (LogicalType::Json, "CAST((t.a / 100.0) AS JSON)"),
            // No exact cast: bare.
            (LogicalType::Int { bits: 32 }, "(t.a / 100.0)"),
            (LogicalType::Bool, "(t.a / 100.0)"),
            (LogicalType::Varchar { len: Some(40) }, "(t.a / 100.0)"),
            (LogicalType::Text, "(t.a / 100.0)"),
            (LogicalType::Char { len: Some(3) }, "(t.a / 100.0)"),
            (LogicalType::Uuid, "(t.a / 100.0)"),
            (LogicalType::Enum { name: "e".into() }, "(t.a / 100.0)"),
            (LogicalType::Time, "(t.a / 100.0)"),
            (LogicalType::Timestamp { tz: true }, "(t.a / 100.0)"),
            (LogicalType::Bytes, "(t.a / 100.0)"),
            (LogicalType::Native("year".into()), "(t.a / 100.0)"),
        ];
        for (ty, want) in cases {
            assert_eq!(render(ty.clone()), format!("SELECT {want} AS x FROM t"), "{ty:?}");
        }
    }

    /// ERROR 1215/3104/3733 come only when the statement runs: refused when planning. The first
    /// found by `ruin-sim`.
    #[test]
    fn foreign_keys_around_generated_columns_are_refused() {
        use ruin_core::schema::{ForeignKey, Generated, Table};
        let generated = |expr: &str, stored| Column {
            name: "g".into(),
            generated: Some(Generated { expr: expr.into(), stored }),
            ..column(LogicalType::Int { bits: 32 }, None)
        };
        let fk = |col: &str, on_delete| ForeignKey {
            name: Some("fk".into()),
            columns: vec![col.into()],
            ref_table: "p".into(),
            ref_columns: vec!["id".into()],
            on_delete,
            on_update: ReferentialAction::NoAction,
        };
        let schema = |g: Column, fk: ForeignKey| {
            let mut p = Table::new("p");
            p.columns.insert(
                "id".into(),
                Column { name: "id".into(), ..column(LogicalType::Int { bits: 32 }, None) },
            );
            p.primary_key = Some(ruin_core::PrimaryKey { columns: vec!["id".into()] });
            let mut t = Table::new("t");
            t.columns.insert(
                "a".into(),
                Column { name: "a".into(), ..column(LogicalType::Int { bits: 32 }, None) },
            );
            t.columns.insert("g".into(), g);
            t.foreign_keys.push(fk);
            let mut s = Schema::default();
            s.tables.insert("p".into(), p);
            s.tables.insert("t".into(), t);
            s
        };
        let d = MysqlDialect::default();
        let err = |s: Schema| d.validate_schema(&s).unwrap_err().to_string();
        let e = err(schema(generated("a + 1", true), fk("a", ReferentialAction::Cascade)));
        assert!(e.contains("on_delete = cascade on a, which stored generated column g reads"), "{e}");
        let e = err(schema(generated("a + 1", true), fk("g", ReferentialAction::SetNull)));
        assert!(e.contains("on_delete = set_null on generated column g"), "{e}");
        let e = err(schema(generated("a + 1", false), fk("g", ReferentialAction::NoAction)));
        assert!(e.contains("g is a virtual generated column"), "{e}");
        // What MySQL accepts.
        let ok = d.validate_schema(&schema(generated("a + 1", true), fk("a", ReferentialAction::Restrict)));
        assert!(ok.is_ok(), "{ok:?}");
        assert!(
            d.validate_schema(&schema(generated("a + 1", false), fk("a", ReferentialAction::SetNull)))
                .is_ok()
        );
        assert!(
            d.validate_schema(&schema(generated("a + 1", true), fk("g", ReferentialAction::Cascade))).is_ok()
        );
    }

    /// ERROR 1071 comes only when the index is built: refused when planning. Found by `ruin-sim`.
    #[test]
    fn keys_over_innodbs_limit_are_refused() {
        let schema = |len: u32, extra: &str| {
            ruin_hcl::parse_str(&format!(
                r#"
table "t" {{
  column "id" {{ type = bigint }}
  column "a" {{ type = varchar({len}) }}
  primary_key {{ columns = [column.id] }}
  index "t_a" {{
    key {{ expr = sql("lower(a)") }}
    key {{
      column = column.a
      {extra}
    }}
  }}
}}
"#
            ))
            .unwrap()
        };
        let d = MysqlDialect::default();
        let err = d.validate_schema(&schema(442, "")).unwrap_err().to_string();
        assert!(err.contains("table t, index t_a: its key can be 3536 bytes"), "{err}");
        d.validate_schema(&schema(384, "")).unwrap();
        d.validate_schema(&schema(442, "prefix = 64")).unwrap();
    }

    /// MySQL's ERROR 3823 comes only when the `ADD CONSTRAINT` runs, after earlier DDL has
    /// committed: refused when planning instead. Found by `ruin-sim`.
    #[test]
    fn checks_on_columns_a_foreign_key_action_writes_are_refused() {
        let schema = |action: &str| {
            ruin_hcl::parse_str(&format!(
                r#"
table "p" {{
  column "id" {{ type = bigint }}
  primary_key {{ columns = [column.id] }}
}}
table "c" {{
  column "id" {{ type = bigint }}
  column "p_id" {{ type = bigint }}
  primary_key {{ columns = [column.id] }}
  check "c_p_small" {{ expr = sql("p_id < 100") }}
  foreign_key "c_p_fk" {{
    columns    = [column.p_id]
    references = [table.p.column.id]
    {action}
  }}
}}
"#
            ))
            .unwrap()
        };
        let d = MysqlDialect::default();
        for action in
            ["on_delete = set_null", "on_delete = set_default", "on_update = cascade", "on_update = set_null"]
        {
            let err = d.validate_schema(&schema(action)).unwrap_err().to_string();
            assert!(
                err.contains("check c_p_small uses column p_id, which foreign key c_p_fk changes"),
                "{err}"
            );
        }
        // ON DELETE CASCADE deletes rows without writing the column: MySQL accepts it.
        for action in ["on_delete = no_action", "on_delete = restrict", "on_delete = cascade"] {
            d.validate_schema(&schema(action)).unwrap();
        }
    }

    /// What MySQL 8.0 and 8.4 do when forced (`ALGORITHM=INSTANT`/`INPLACE`, `LOCK=NONE`).
    #[test]
    fn locks_follow_the_algorithm_mysql_picks() {
        let d = MysqlDialect::default();
        let mode = |op: LogicalOp| d.locks(&op).remove(0).mode;
        let add = |default: Option<&str>| LogicalOp::AddColumn {
            table: "t".into(),
            column: column(LogicalType::Text, default),
        };
        assert_eq!(mode(add(None)), "ALGORITHM=INSTANT");
        // TEXT defaults are expressions, in parentheses: the table is copied.
        assert_eq!(mode(add(Some("'x'"))), "ALGORITHM=COPY, LOCK=SHARED");
        assert!(d.hazards(&add(Some("'x'"))).iter().any(|h| matches!(h, Hazard::TableRewrite(_))));
        let alter = |from: Column, to: Column| LogicalOp::AlterColumn { table: "t".into(), from, to };
        let varchar = |n| column(LogicalType::Varchar { len: Some(n) }, None);
        // The length prefix stays one byte (utf8mb4: up to 63 characters): metadata only.
        assert_eq!(mode(alter(varchar(40), varchar(60))), "ALGORITHM=INPLACE");
        assert!(d.hazards(&alter(varchar(40), varchar(60))).is_empty());
        assert_eq!(mode(alter(varchar(60), varchar(120))), "ALGORITHM=COPY, LOCK=SHARED");
        let not_null = Column { nullable: false, ..varchar(40) };
        assert_eq!(mode(alter(varchar(40), not_null)), "ALGORITHM=INPLACE, LOCK=NONE");
        let defaulted = Column { default: Some("'a'".into()), ..varchar(40) };
        assert_eq!(mode(alter(varchar(40), defaulted)), "ALGORITHM=INSTANT");
    }

    /// Dropping a primary key alone copies the table; with the new one added in the same
    /// statement it is rebuilt in place.
    #[test]
    fn primary_key_changes_are_one_statement() {
        let pk = |cols: &[&str]| {
            Some(ruin_core::PrimaryKey { columns: cols.iter().map(|c| c.to_string()).collect() })
        };
        let op = LogicalOp::SetPrimaryKey {
            table: "t".into(),
            from: pk(&["a"]),
            to: pk(&["a", "b"]),
            concurrently: false,
        };
        let stmts = MysqlDialect::default().lower_op(&op).unwrap();
        assert_eq!(stmts.len(), 1);
        assert_eq!(stmts[0].sql, "ALTER TABLE `t` DROP PRIMARY KEY, ADD PRIMARY KEY (`a`, `b`)");
        assert_eq!(stmts[0].locks[0].mode, "ALGORITHM=INPLACE, LOCK=NONE");
    }

    #[test]
    fn alias_table_maps_column_types() {
        let d = MysqlDialect::default();
        assert_eq!(d.parse_native_type("tinyint(1)"), LogicalType::Bool);
        assert_eq!(d.parse_native_type("int"), LogicalType::Int { bits: 32 });
        assert_eq!(d.parse_native_type("varchar(80)"), LogicalType::Varchar { len: Some(80) });
        assert_eq!(d.parse_native_type("datetime"), LogicalType::Timestamp { tz: false });
        assert_eq!(
            d.parse_native_type("decimal(10,2)"),
            LogicalType::Decimal { precision: Some(10), scale: Some(2) }
        );
        assert_eq!(d.parse_native_type("text"), LogicalType::Text);
    }

    /// `MODIFY COLUMN` restates the type, so whatever a neutral type would lose stays native.
    #[test]
    fn lossy_column_types_stay_native() {
        let d = MysqlDialect::default();
        for ty in [
            "tinyint",
            "mediumint",
            "int unsigned",
            "int(6) unsigned zerofill",
            "longtext",
            "mediumtext",
            "binary(16)",
            "datetime(6)",
            "enum('a','b')",
        ] {
            assert_eq!(d.parse_native_type(ty), LogicalType::Native(ty.into()), "{ty}");
        }
        assert!(d.types_equivalent(&LogicalType::Native("BIGINT".into()), &LogicalType::Int { bits: 64 }));
        assert!(d.types_equivalent(
            &LogicalType::Decimal { precision: None, scale: None },
            &d.parse_native_type("decimal(10,0)")
        ));
    }

    #[test]
    fn defaults_compare_numbers_by_value() {
        let d = MysqlDialect::default();
        for (a, b) in [("0.00", "0"), ("-12.500", "-12.5"), ("1e3", "1000"), ("-0.0", "0"), ("007", "7")] {
            assert_eq!(d.normalize_default(a), d.normalize_default(b), "{a} vs {b}");
        }
        assert_ne!(d.normalize_default("'0.00'"), d.normalize_default("0"));
        assert_eq!(
            d.normalize_default("CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP"),
            d.normalize_default("now() on update now()")
        );
    }

    #[test]
    fn string_defaults_escape_backslashes() {
        let d = MysqlDialect::default();
        let col = Column {
            default: Some(r"'O''Brien \ C:\temp'".into()),
            ..Column::new("a", LogicalType::Varchar { len: Some(50) })
        };
        assert_eq!(d.column_def(&col), r"`a` VARCHAR(50) DEFAULT 'O''Brien \\ C:\\temp'");
        let col = Column {
            default: Some("CURRENT_TIMESTAMP(6) ON UPDATE CURRENT_TIMESTAMP(6)".into()),
            ..Column::new("u", LogicalType::Native("datetime(6)".into()))
        };
        assert_eq!(
            d.column_def(&col),
            "`u` datetime(6) DEFAULT CURRENT_TIMESTAMP(6) ON UPDATE CURRENT_TIMESTAMP(6)"
        );
    }

    #[test]
    fn strips_charset_introducers_and_backticks() {
        assert_eq!(strip_mysql_decoration("(`kind` in (_utf8mb4'a',_utf8mb4'b'))"), "(kind in ('a','b'))");
        assert_eq!(strip_mysql_decoration("my_col = 'x_y'"), "my_col = 'x_y'");
        let d = MysqlDialect::default();
        assert_eq!(
            d.normalize_check("(`kind` in (_utf8mb4'a',_utf8mb4'b'))"),
            d.normalize_check("kind IN ('a', 'b')")
        );
    }

    #[test]
    fn rejects_old_versions() {
        assert!(MysqlDialect::new(Version::new(5, 7, 44)).is_err());
    }
}
