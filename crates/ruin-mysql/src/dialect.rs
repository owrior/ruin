use ruin_core::lifecycle::BackfillSource;
use ruin_core::logical::{Hazard, LogicalOp};
use ruin_core::physical::{Statement, StepKind};
use ruin_core::schema::{Column, ForeignKey, Index, ReferentialAction, Schema, SyncTrigger, Unique};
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
    fn quote_ident(&self, ident: &str) -> String {
        format!("`{}`", ident.replace('`', "``"))
    }

    fn quote_literal(&self, value: &str) -> String {
        format!("'{}'", value.replace('\\', "\\\\").replace('\'', "''"))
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
        if !col.nullable {
            def.push_str(" NOT NULL");
        }
        if let Some(d) = &col.default {
            let (value, on_update) = match split_on_update(d) {
                Some((value, on_update)) => (value, Some(on_update)),
                None => (d.as_str(), None),
            };
            let upper = value.trim().to_ascii_uppercase();
            let keyword = upper == "NOW()" || upper.starts_with("CURRENT_TIMESTAMP") || upper == "NULL";
            let value =
                standard_string_literal(value).map_or_else(|| value.to_string(), |s| self.quote_literal(&s));
            if keyword || (is_literal(&value) && !unindexable(&col.ty)) {
                def.push_str(&format!(" DEFAULT {value}"));
            } else {
                def.push_str(&format!(" DEFAULT ({value})"));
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
    fn backfill(
        &self,
        table: &str,
        column: &str,
        source: &BackfillSource,
        _key: &[String],
        batch_size: u32,
    ) -> Statement {
        let value = match source {
            BackfillSource::Column(c) => self.quote_ident(c),
            BackfillSource::Sql(s) => format!("({s})"),
        };
        let col = self.quote_ident(column);
        Statement {
            sql: format!(
                "UPDATE {} SET {col} = {value} WHERE {col} IS NULL AND {value} IS NOT NULL LIMIT {batch_size}",
                self.quote_ident(table)
            ),
            transactional: false,
            kind: StepKind::Batched,
        }
    }
}

impl Dialect for MysqlDialect {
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

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            transactional_ddl: false,
            concurrent_index: false,
            native_enums: false,
            rename_rewrites_checks: false,
            rename_constraint: false,
            validate_constraints_separately: false,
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
            let unique_indexes: Vec<String> =
                table.indexes.values().filter(|i| i.unique).map(|i| i.name.clone()).collect();
            for name in unique_indexes {
                let index = table.indexes.remove(&name).expect("listed above");
                table.uniques.insert(name.clone(), Unique { name, columns: index.columns });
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

    fn validate_schema(&self, schema: &Schema) -> Result<()> {
        for table in schema.tables.values() {
            let keyed = table
                .indexes
                .values()
                .map(|i| (&i.name, &i.columns))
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
                let keys: Vec<&Vec<String>> = target
                    .primary_key
                    .iter()
                    .map(|pk| &pk.columns)
                    .chain(target.uniques.values().map(|u| &u.columns))
                    .chain(target.indexes.values().map(|i| &i.columns))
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

    fn hazards(&self, op: &LogicalOp) -> Vec<Hazard> {
        let mut hazards = op.hazards();
        // `ADD COLUMN ... NOT NULL` without a default does not fail on MySQL: existing rows get
        // the type's implicit default, except for dates and times, whose zero value strict mode
        // rejects.
        if let LogicalOp::AddColumn { table, column } = op
            && !column.nullable
            && column.default.is_none()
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
        if let LogicalOp::AlterColumn { table, from, to } = op
            && !self.types_equivalent(&from.ty, &to.ty)
        {
            hazards.push(Hazard::TableRewrite(format!(
                "{table}.{}: changing {} to {} copies the table",
                to.name, from.ty, to.ty
            )));
        }
        hazards
    }

    fn lower_op(&self, op: &LogicalOp) -> Result<Vec<Statement>> {
        match op {
            // MODIFY restates the whole column, so one statement covers every change.
            LogicalOp::AlterColumn { table, to, .. } => Ok(vec![Statement::from(format!(
                "ALTER TABLE {} MODIFY COLUMN {}",
                self.quote_ident(table),
                self.column_def(to)
            ))]),
            // MySQL creates an index named after a foreign key when no existing index covers its
            // columns, and keeps it when the key is dropped. It is dropped too (if it exists), or
            // the next plan would find an undeclared index. (Introspection hides any index named
            // after its foreign key, so ruin cannot tell such an index from a declared one.)
            LogicalOp::DropForeignKey { table, fk } => {
                let name = fk.display_name(table);
                let drop_index =
                    format!("DROP INDEX {} ON {}", self.quote_ident(&name), self.quote_ident(table));
                Ok(vec![
                    Statement::from(self.drop_foreign_key(table, fk)),
                    Statement::from(format!(
                        "SET @ruin_ddl = IF((SELECT COUNT(*) FROM information_schema.STATISTICS \
                         WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = {} AND INDEX_NAME = {}) > 0, {}, 'DO 0')",
                        self.quote_literal(table),
                        self.quote_literal(&name),
                        self.quote_literal(&drop_index)
                    )),
                    Statement::from("PREPARE ruin_ddl FROM @ruin_ddl".to_string()),
                    Statement::from("EXECUTE ruin_ddl".to_string()),
                    Statement::from("DEALLOCATE PREPARE ruin_ddl".to_string()),
                ])
            }
            // One statement: MySQL commits each DDL statement, and between two the table would
            // run without the check.
            LogicalOp::ReplaceCheck { table, from, to, .. } => Ok(vec![Statement::from(format!(
                "ALTER TABLE {} DROP CHECK {}, ADD {}",
                self.quote_ident(table),
                self.quote_ident(&from.name),
                self.check_clause(to)
            ))]),
            LogicalOp::CreateSync { sync } => {
                Ok(self.create_sync(sync)?.into_iter().map(Statement::from).collect())
            }
            LogicalOp::DropSync { sync } => Ok(["_ins", "_upd"]
                .iter()
                .map(|suffix| {
                    Statement::from(format!(
                        "DROP TRIGGER IF EXISTS {}",
                        self.quote_ident(&format!("{}{suffix}", sync.name))
                    ))
                })
                .collect()),
            _ => lower_standard(self, op),
        }
    }
}

impl MysqlDialect {
    /// `BEFORE` triggers set the incoming row, as on Postgres; MySQL has no `IS DISTINCT FROM`,
    /// so changes are detected with the null-safe `<=>`.
    fn create_sync(&self, sync: &SyncTrigger) -> Result<Vec<String>> {
        let q = |c: &str| self.quote_ident(c);
        let on_new = |source: &BackfillSource| -> Result<String> {
            match source {
                BackfillSource::Column(c) => Ok(format!("NEW.{}", q(c))),
                BackfillSource::Sql(s) => {
                    qualify_columns(s, "NEW", &sync.columns).map(|e| format!("({e})")).ok_or_else(|| {
                        Error::Schema(format!("{}: cannot parse backfill expression `{s}`", sync.name))
                    })
                }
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

        let mut insert = vec![format!("IF {new} IS NULL THEN SET {new} = {value}; END IF;")];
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
            insert.push(format!("IF {target} IS NULL THEN SET {target} = {rev_value}; END IF;"));
            // Only an independent change: the backfill's own writes match the source.
            let keyword = if update.is_empty() { "IF" } else { "ELSEIF" };
            update.push(format!(
                "{keyword} NOT ({new} <=> {old_new}) AND {target} <=> {old_target} AND NOT ({new} <=> {value}) \
                 THEN SET {target} = {rev_value};"
            ));
        }
        let mut sql = vec![format!(
            "CREATE TRIGGER {} BEFORE INSERT ON {t} FOR EACH ROW BEGIN {} END",
            name("_ins"),
            insert.join(" ")
        )];
        if !update.is_empty() {
            sql.push(format!(
                "CREATE TRIGGER {} BEFORE UPDATE ON {t} FOR EACH ROW BEGIN {} END IF; END",
                name("_upd"),
                update.join(" ")
            ));
        }
        Ok(sql)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
