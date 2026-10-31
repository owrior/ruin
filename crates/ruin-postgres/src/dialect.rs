use ruin_core::lifecycle::BackfillSource;
use ruin_core::logical::{Hazard, LogicalOp};
use ruin_core::physical::Statement;
use ruin_core::schema::SyncTrigger;
use ruin_core::schema::{Column, Schema};
use ruin_core::sql::lower_standard;
use ruin_core::sql::{SqlWriter, strip_wrapping_parens};
use ruin_core::types::{Family, LogicalType, lookup_alias, split_type_name};
use ruin_core::version::{FeatureTable, Version};
use ruin_core::views::qualify_columns;
use ruin_core::{Capabilities, Dialect, Error, Result};

/// Names as written by users and as reported by `format_type()` / `information_schema`.
const ALIASES: &[(&str, Family)] = &[
    ("smallint", Family::SmallInt),
    ("int2", Family::SmallInt),
    ("integer", Family::Int),
    ("int", Family::Int),
    ("int4", Family::Int),
    ("bigint", Family::BigInt),
    ("int8", Family::BigInt),
    ("real", Family::Real),
    ("float4", Family::Real),
    ("double precision", Family::Double),
    ("float8", Family::Double),
    ("numeric", Family::Decimal),
    ("decimal", Family::Decimal),
    ("character varying", Family::Varchar),
    ("varchar", Family::Varchar),
    ("character", Family::Char),
    ("char", Family::Char),
    ("bpchar", Family::Char),
    ("text", Family::Text),
    ("boolean", Family::Bool),
    ("bool", Family::Bool),
    ("bytea", Family::Bytes),
    ("date", Family::Date),
    ("time", Family::Time),
    ("time without time zone", Family::Time),
    ("timestamp", Family::Timestamp),
    ("timestamp without time zone", Family::Timestamp),
    ("timestamptz", Family::TimestampTz),
    ("timestamp with time zone", Family::TimestampTz),
    ("uuid", Family::Uuid),
    ("json", Family::Json),
];

/// Identity columns arrived in 10; older servers are long out of support.
pub const MIN_VERSION: Version = Version::new(10, 0, 0);

/// Newest version this dialect has been checked against; the default for offline planning.
pub const LATEST_VERSION: Version = Version::new(18, 0, 0);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Feature {
    /// `ADD COLUMN ... DEFAULT <constant>` without rewriting the table.
    FastColumnDefault,
    /// `CREATE TRIGGER ... EXECUTE FUNCTION` (before 11: `EXECUTE PROCEDURE`).
    ExecuteFunction,
}

const FEATURES: FeatureTable<Feature> = FeatureTable(&[
    (Feature::FastColumnDefault, Version::new(11, 0, 0)),
    (Feature::ExecuteFunction, Version::new(11, 0, 0)),
]);

#[derive(Debug, Clone, Copy)]
pub struct PostgresDialect {
    version: Version,
}

impl PostgresDialect {
    /// A `BEFORE INSERT OR UPDATE` trigger function that sets the incoming row: on insert it
    /// fills whichever column is missing; on update it carries a change to the source over to the
    /// new column, or (with a reverse) an independent change to the new column back to the old.
    fn create_sync(&self, sync: &SyncTrigger) -> Result<Vec<String>> {
        let q = |c: &str| self.quote_ident(c);
        let on_new = |source: &BackfillSource| -> Result<String> {
            match source {
                BackfillSource::Column(c) => Ok(format!("NEW.{}", q(c))),
                BackfillSource::Sql(s) => qualify_columns(s, "NEW", &sync.columns).ok_or_else(|| {
                    Error::Schema(format!("{}: cannot parse backfill expression `{s}`", sync.name))
                }),
            }
        };
        let Some(source) = &sync.source else {
            return Err(Error::Schema(format!("{}: sync trigger without a source", sync.name)));
        };
        let new = format!("NEW.{}", q(&sync.column));
        let old_new = format!("OLD.{}", q(&sync.column));
        let value = on_new(source)?;

        let mut insert = vec![format!("IF {new} IS NULL THEN {new} := {value}; END IF;")];
        let changed: Vec<String> =
            sync.source_columns().iter().map(|c| format!("NEW.{0} IS DISTINCT FROM OLD.{0}", q(c))).collect();
        let mut update = Vec::new();
        if !changed.is_empty() {
            update.push(format!(
                "IF ({}) AND {new} IS NOT DISTINCT FROM {old_new} THEN {new} := {value};",
                changed.join(" OR ")
            ));
        }
        if let Some(rev) = &sync.reverse {
            let target = format!("NEW.{}", q(&rev.column));
            let old_target = format!("OLD.{}", q(&rev.column));
            let rev_value = on_new(&rev.value)?;
            insert.push(format!("IF {target} IS NULL THEN {target} := {rev_value}; END IF;"));
            // Only an independent change: the backfill's own writes match the source.
            let keyword = if update.is_empty() { "IF" } else { "ELSIF" };
            update.push(format!(
                "{keyword} {new} IS DISTINCT FROM {old_new} AND {target} IS NOT DISTINCT FROM {old_target} \
                 AND {new} IS DISTINCT FROM {value} THEN {target} := {rev_value};"
            ));
        }
        if !update.is_empty() {
            update.push("END IF;".into());
        }

        let f = q(&sync.name);
        let body = format!(
            "BEGIN\n  IF TG_OP = 'INSERT' THEN\n    {}\n  ELSE\n    {}\n  END IF;\n  RETURN NEW;\nEND",
            insert.join("\n    "),
            if update.is_empty() { "NULL;".to_string() } else { update.join("\n    ") }
        );
        let execute = if self.supports(Feature::ExecuteFunction) { "FUNCTION" } else { "PROCEDURE" };
        Ok(vec![
            format!(
                "CREATE OR REPLACE FUNCTION {f}() RETURNS trigger LANGUAGE plpgsql AS $ruin$\n{body}\n$ruin$"
            ),
            format!(
                "CREATE TRIGGER {f} BEFORE INSERT OR UPDATE ON {} FOR EACH ROW EXECUTE {execute} {f}()",
                q(&sync.table)
            ),
        ])
    }

    pub fn new(version: Version) -> Result<Self> {
        if version < MIN_VERSION {
            return Err(Error::UnsupportedVersion {
                dialect: "postgres",
                version: version.to_string(),
                minimum: MIN_VERSION.to_string(),
            });
        }
        Ok(PostgresDialect { version })
    }

    fn supports(&self, feature: Feature) -> bool {
        FEATURES.supports(feature, self.version)
    }
}

impl Default for PostgresDialect {
    fn default() -> Self {
        PostgresDialect { version: LATEST_VERSION }
    }
}

impl SqlWriter for PostgresDialect {
    fn render_type(&self, ty: &LogicalType) -> String {
        match ty {
            LogicalType::Int { bits: 16 } => "smallint".into(),
            LogicalType::Int { bits: 64 } => "bigint".into(),
            LogicalType::Int { .. } => "integer".into(),
            LogicalType::Float { bits: 32 } => "real".into(),
            LogicalType::Float { .. } => "double precision".into(),
            LogicalType::Decimal { precision: Some(p), scale: Some(s) } => format!("numeric({p}, {s})"),
            LogicalType::Decimal { precision: Some(p), scale: None } => format!("numeric({p})"),
            LogicalType::Decimal { .. } => "numeric".into(),
            LogicalType::Varchar { len: Some(n) } => format!("varchar({n})"),
            LogicalType::Varchar { len: None } => "varchar".into(),
            LogicalType::Char { len: Some(n) } => format!("char({n})"),
            LogicalType::Char { len: None } => "char".into(),
            LogicalType::Text => "text".into(),
            LogicalType::Bool => "boolean".into(),
            LogicalType::Bytes => "bytea".into(),
            LogicalType::Date => "date".into(),
            LogicalType::Time => "time".into(),
            LogicalType::Timestamp { tz: false } => "timestamp".into(),
            LogicalType::Timestamp { tz: true } => "timestamptz".into(),
            LogicalType::Uuid => "uuid".into(),
            LogicalType::Json => "json".into(),
            LogicalType::Enum { name } => self.quote_ident(name),
            LogicalType::Native(s) => s.clone(),
        }
    }

    /// The physical row address, for batching tables without a primary key.
    fn row_locator(&self) -> Option<&'static str> {
        Some("ctid")
    }

    /// Postgres needs an explicit cast when there is no implicit one (e.g. `text` → `integer`).
    fn alter_column_type(&self, table: &str, col: &Column) -> String {
        let ty = self.render_type(&col.ty);
        format!(
            "{} TYPE {ty} USING {}::{ty}",
            self.alter_column(table, &col.name),
            self.quote_ident(&col.name)
        )
    }
}

impl Dialect for PostgresDialect {
    fn name(&self) -> &'static str {
        "postgres"
    }

    fn version(&self) -> Version {
        self.version
    }

    /// Index names, unique constraints included (they are indexes), share the schema-wide
    /// namespace of tables and views (`pg_class`); identifiers past 63 bytes are truncated.
    fn rules(&self) -> ruin_core::validate::Rules {
        ruin_core::validate::Rules {
            max_identifier_bytes: Some(63),
            index_names_schema_wide: true,
            unique_names_schema_wide: true,
            ..Default::default()
        }
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            transactional_ddl: true,
            concurrent_index: true,
            native_enums: true,
            rename_rewrites_checks: true,
        }
    }

    fn parse_native_type(&self, native: &str) -> LogicalType {
        let (base, args) = split_type_name(native);
        match lookup_alias(ALIASES, &base) {
            Some(family) => family.with_args(&args),
            None => LogicalType::Native(native.trim().to_string()),
        }
    }

    fn types_equivalent(&self, a: &LogicalType, b: &LogicalType) -> bool {
        match (a, b) {
            (LogicalType::Native(x), LogicalType::Native(y)) => x.eq_ignore_ascii_case(y),
            _ => a == b,
        }
    }

    /// `pg_get_expr` reports defaults with casts and lower-case keywords (`'draft'::text`,
    /// `'5'::bigint`, `true`); reduce both sides to the plain literal.
    fn normalize_default(&self, expr: &str) -> String {
        let mut s = strip_wrapping_parens(expr.trim());
        if let Some(lit) = quoted_literal_prefix(s)
            && s[lit.len()..].starts_with("::")
        {
            s = lit;
        }
        if let Some(inner) = s.strip_prefix('\'').and_then(|r| r.strip_suffix('\''))
            && inner.parse::<f64>().is_ok()
        {
            s = inner;
        }
        let upper = s.to_ascii_uppercase();
        match upper.as_str() {
            "TRUE" | "FALSE" | "NULL" | "CURRENT_TIMESTAMP" | "CURRENT_DATE" | "CURRENT_TIME"
            | "LOCALTIMESTAMP" | "LOCALTIME" => upper,
            _ => s.to_string(),
        }
    }

    fn supports_in_place(&self, op: &LogicalOp, _current: &Schema) -> bool {
        !matches!(op, LogicalOp::RebuildTable { .. })
    }

    fn lower_op(&self, op: &LogicalOp) -> Result<Vec<Statement>> {
        match op {
            // ADD VALUE cannot be used by later statements in the same transaction (and before 12
            // could not run in one at all), so it runs on its own.
            LogicalOp::AddEnumValue { name, value, after, before } => {
                let position = match (after, before) {
                    (Some(prev), _) => format!(" AFTER {}", self.quote_literal(prev)),
                    (None, Some(next)) => format!(" BEFORE {}", self.quote_literal(next)),
                    (None, None) => String::new(),
                };
                let sql = format!(
                    "ALTER TYPE {} ADD VALUE {}{position}",
                    self.quote_ident(name),
                    self.quote_literal(value)
                );
                Ok(vec![Statement::non_transactional(sql)])
            }
            LogicalOp::RecreateEnum { from, to, columns } => {
                let old = format!("{}__ruin_old", to.name);
                let mut sql = vec![
                    format!(
                        "ALTER TYPE {} RENAME TO {}",
                        self.quote_ident(&from.name),
                        self.quote_ident(&old)
                    ),
                    self.create_enum(to),
                ];
                let ty = self.quote_ident(&to.name);
                for c in columns {
                    // Typed defaults block the conversion; drop and restore them around it.
                    sql.push(self.set_column_default(&c.table, &c.column, None));
                    sql.push(format!(
                        "{} TYPE {ty} USING {}::text::{ty}",
                        self.alter_column(&c.table, &c.column),
                        self.quote_ident(&c.column)
                    ));
                    if let Some(d) = &c.default {
                        sql.push(self.set_column_default(&c.table, &c.column, Some(d)));
                    }
                }
                sql.push(format!("DROP TYPE {}", self.quote_ident(&old)));
                Ok(sql.into_iter().map(Statement::from).collect())
            }
            // Concurrent builds can't run in a transaction. A failed one leaves an INVALID index of
            // the same name behind (introspection ignores those), so clear any leftover first.
            LogicalOp::CreateIndex { table, index, concurrently: true } => {
                let name = self.quote_ident(&index.name);
                let create = self.create_index(table, index).replacen("INDEX", "INDEX CONCURRENTLY", 1);
                Ok(vec![
                    Statement::non_transactional(format!("DROP INDEX CONCURRENTLY IF EXISTS {name}")),
                    Statement::non_transactional(create),
                ])
            }
            LogicalOp::DropIndex { index, concurrently: true, .. } => Ok(vec![Statement::non_transactional(
                format!("DROP INDEX CONCURRENTLY {}", self.quote_ident(&index.name)),
            )]),
            LogicalOp::CreateSync { sync } => {
                Ok(self.create_sync(sync)?.into_iter().map(Statement::from).collect())
            }
            LogicalOp::DropSync { sync } => {
                let f = self.quote_ident(&sync.name);
                Ok(vec![
                    Statement::from(format!(
                        "DROP TRIGGER IF EXISTS {f} ON {}",
                        self.quote_ident(&sync.table)
                    )),
                    Statement::from(format!("DROP FUNCTION IF EXISTS {f}()")),
                ])
            }
            _ => lower_standard(self, op),
        }
    }

    fn hazards(&self, op: &LogicalOp) -> Vec<Hazard> {
        let mut hazards = op.hazards();
        match op {
            LogicalOp::AddColumn { table, column }
                if column.default.is_some() && !self.supports(Feature::FastColumnDefault) =>
            {
                hazards.push(Hazard::TableRewrite(format!(
                    "{table}: ADD COLUMN with a default rewrites the table before Postgres 11"
                )));
            }
            LogicalOp::AlterColumn { table, from, to } if !binary_coercible(&from.ty, &to.ty) => {
                hazards.push(Hazard::TableRewrite(format!(
                    "{table}.{}: changing {} to {} rewrites the table under an ACCESS EXCLUSIVE lock",
                    to.name, from.ty, to.ty
                )));
            }
            _ => {}
        }
        hazards
    }
}

/// The leading `'...'` string literal of `s` (with `''` escapes), if it starts with one.
fn quoted_literal_prefix(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'\'') {
        return None;
    }
    let mut i = 1;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            if bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            return Some(&s[..=i]);
        }
        i += 1;
    }
    None
}

/// Type changes Postgres performs without rewriting rows: same type, lengthening or unbounding
/// a `varchar`, or `varchar` → `text`.
fn binary_coercible(from: &LogicalType, to: &LogicalType) -> bool {
    match (from, to) {
        _ if from == to => true,
        (LogicalType::Varchar { len: Some(a) }, LogicalType::Varchar { len: Some(b) }) => b >= a,
        (LogicalType::Varchar { .. }, LogicalType::Varchar { len: None } | LogicalType::Text) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alias_table_maps_catalog_spellings() {
        let d = PostgresDialect::default();
        assert_eq!(d.parse_native_type("character varying(80)"), LogicalType::Varchar { len: Some(80) });
        assert_eq!(d.parse_native_type("int8"), LogicalType::Int { bits: 64 });
        assert_eq!(d.parse_native_type("timestamp with time zone"), LogicalType::Timestamp { tz: true });
        assert_eq!(d.parse_native_type("citext"), LogicalType::Native("citext".into()));
    }

    #[test]
    fn int_and_bigint_differ_on_postgres() {
        let d = PostgresDialect::default();
        assert!(!d.types_equivalent(&LogicalType::Int { bits: 32 }, &LogicalType::Int { bits: 64 }));
    }

    #[test]
    fn rejects_versions_below_minimum() {
        let err = PostgresDialect::new(Version::new(9, 6, 0)).unwrap_err();
        assert!(err.to_string().contains("postgres 9.6.0 is not supported (minimum 10.0.0)"), "{err}");
    }

    #[test]
    fn normalizes_catalog_defaults() {
        let d = PostgresDialect::default();
        assert_eq!(d.normalize_default("'draft'::text"), "'draft'");
        assert_eq!(d.normalize_default("'it''s'::character varying"), "'it''s'");
        assert_eq!(d.normalize_default("'5'::bigint"), "5");
        assert_eq!(d.normalize_default("(-1)"), "-1");
        assert_eq!(d.normalize_default("true"), "TRUE");
        assert_eq!(d.normalize_default("CURRENT_TIMESTAMP"), "CURRENT_TIMESTAMP");
        assert_eq!(d.normalize_default("(a) + (b)"), "(a) + (b)");
        assert_eq!(d.normalize_default("now()"), "now()");
    }

    #[test]
    fn trigger_syntax_follows_the_version() {
        let sync = SyncTrigger {
            column: "b".into(),
            source: Some(BackfillSource::Column("a".into())),
            columns: vec!["a".into(), "b".into()],
            ..SyncTrigger::named("_ruin_sync_t_b_0", "t")
        };
        let sql = |major| {
            PostgresDialect::new(Version::new(major, 0, 0)).unwrap().create_sync(&sync).unwrap().join("\n")
        };
        assert!(sql(17).contains("EXECUTE FUNCTION"), "{}", sql(17));
        assert!(sql(10).contains("EXECUTE PROCEDURE"), "{}", sql(10));
    }

    #[test]
    fn varchar_widening_is_free() {
        let v = |n| LogicalType::Varchar { len: Some(n) };
        assert!(binary_coercible(&v(10), &v(20)));
        assert!(binary_coercible(&v(10), &LogicalType::Text));
        assert!(!binary_coercible(&v(20), &v(10)));
        assert!(!binary_coercible(&LogicalType::Int { bits: 32 }, &LogicalType::Int { bits: 64 }));
    }
}
