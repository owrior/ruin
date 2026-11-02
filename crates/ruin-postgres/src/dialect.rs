use ruin_core::lifecycle::BackfillSource;
use ruin_core::logical::{Hazard, LogicalOp};
use ruin_core::physical::{Statement, StepKind};
use ruin_core::schema::SyncTrigger;
use ruin_core::schema::{Check, Column, Schema};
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
    /// `pg_input_is_valid(text, type)`: whether a value would convert, without an error.
    InputIsValid,
}

const FEATURES: FeatureTable<Feature> = FeatureTable(&[
    (Feature::FastColumnDefault, Version::new(11, 0, 0)),
    (Feature::ExecuteFunction, Version::new(11, 0, 0)),
    (Feature::InputIsValid, Version::new(16, 0, 0)),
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
        let tag = dollar_tag(&body);
        Ok(vec![
            format!(
                "CREATE OR REPLACE FUNCTION {f}() RETURNS trigger LANGUAGE plpgsql AS {tag}\n{body}\n{tag}"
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

    /// Adds a check or foreign key (`clause`, named `name`) without scanning existing rows under
    /// the lock the `ADD` takes (`ACCESS EXCLUSIVE` for a check), then scans them with `VALIDATE
    /// CONSTRAINT`, whose lock lets writes through. The validation runs outside the plan's
    /// transaction: inside it, the `ADD`'s lock would be held through the scan.
    ///
    /// Rows that violate the constraint make the validation drop it again (a `NOT VALID`
    /// constraint still checks new writes, which the failed change must not leave behind), and
    /// the step after it fail the apply with `failure`. A validation that stops otherwise
    /// (cancelled, timed out) can leave the constraint `NOT VALID`; introspection treats that as
    /// absent, so the next plan drops it before adding it again.
    fn add_validated_separately(
        &self,
        table: &str,
        name: &str,
        clause: &str,
        failure: String,
    ) -> Vec<Statement> {
        let t = self.quote_ident(table);
        let n = self.quote_ident(name);
        let body = format!(
            "BEGIN ALTER TABLE {t} VALIDATE CONSTRAINT {n}; EXCEPTION WHEN check_violation OR \
             foreign_key_violation THEN ALTER TABLE {t} DROP CONSTRAINT {n}; END"
        );
        let tag = dollar_tag(&body);
        vec![
            Statement::from(format!("ALTER TABLE {t} DROP CONSTRAINT IF EXISTS {n}")),
            Statement::from(format!("ALTER TABLE {t} ADD {clause} NOT VALID")),
            Statement::non_transactional(format!("DO {tag} {body} {tag}")),
            Statement {
                sql: format!(
                    "SELECT count(*) FROM pg_constraint WHERE conrelid = {}::regclass AND conname = {}",
                    self.quote_literal(&t),
                    self.quote_literal(name)
                ),
                transactional: false,
                kind: StepKind::Check { expect: "1".into(), message: failure },
            },
        ]
    }

    /// Every change to one column, ordered so each statement can succeed:
    ///
    /// - Removing identity also drops the default: a `serial` column reads as identity, and its
    ///   `nextval()` default is what makes it one.
    /// - A default typed for the old type blocks `ALTER TYPE` (`default for column cannot be cast
    ///   automatically`), so it is dropped first and the new one set afterwards.
    /// - Enums convert through text: there is no cast between two enum types.
    /// - A new identity starts after the largest existing value, not at 1.
    fn alter_column_all(&self, table: &str, from: &Column, to: &Column) -> Vec<String> {
        let col = &to.name;
        let q = self.quote_ident(col);
        let mut out = Vec::new();
        let retype = !self.types_equivalent(&from.ty, &to.ty);
        let mut default_cleared = false;
        if from.identity && !to.identity {
            out.push(format!("{} DROP IDENTITY IF EXISTS", self.alter_column(table, col)));
            out.push(self.set_column_default(table, col, None));
            default_cleared = true;
        }
        if retype {
            if from.default.is_some() && !default_cleared {
                out.push(self.set_column_default(table, col, None));
                default_cleared = true;
            }
            let ty = self.render_type(&to.ty);
            let via_text = matches!(from.ty, LogicalType::Enum { .. }) && !matches!(to.ty, LogicalType::Text);
            let value = if via_text { format!("{q}::text") } else { q.clone() };
            out.push(format!("{} TYPE {ty} USING {value}::{ty}", self.alter_column(table, col)));
        }
        let set_default = if default_cleared { to.default.is_some() } else { from.default != to.default };
        if set_default {
            out.push(self.set_column_default(table, col, to.default.as_deref()));
        }
        if from.nullable != to.nullable {
            out.push(self.set_column_nullable(table, col, to.nullable));
        }
        if !from.identity && to.identity {
            out.push(format!("{} ADD {}", self.alter_column(table, col), self.identity_clause()));
            // `setval(seq, max + 1, false)`: the next value handed out is one past the largest.
            out.push(format!(
                "SELECT setval(pg_get_serial_sequence({}, {}), coalesce(max({q}), 0) + 1, false) FROM {}",
                self.quote_literal(&self.quote_ident(table)),
                self.quote_literal(col),
                self.quote_ident(table)
            ));
        }
        out
    }
}

impl Default for PostgresDialect {
    fn default() -> Self {
        PostgresDialect { version: LATEST_VERSION }
    }
}

impl SqlWriter for PostgresDialect {
    /// `timestamptz` is reported in the session's time zone; epoch seconds are not.
    fn read_value(&self, expr: &str, ty: &LogicalType) -> String {
        match ty {
            LogicalType::Timestamp { tz: true } => format!("extract(epoch from {expr})"),
            _ => expr.to_string(),
        }
    }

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
            rename_constraint: true,
            validate_constraints_separately: true,
        }
    }

    /// Only an exact `name` or `name(args)` maps to a neutral type, and only with the arguments
    /// that type carries. Anything else (arrays, `timestamp(3)`, `time with time zone`, ...) stays
    /// `native(...)` verbatim, so nothing is silently dropped.
    fn parse_native_type(&self, native: &str) -> LogicalType {
        let native = native.trim();
        let neutral = || {
            let (base, args) = split_type_name(native);
            let open = native.find('(');
            // Nothing may follow the closing parenthesis (`[]`, `with time zone`, ...).
            if open.is_some_and(|_| !native.ends_with(')')) || base.contains(['[', ')']) {
                return None;
            }
            let written = open.map_or(0, |o| native[o + 1..native.len() - 1].split(',').count());
            if args.len() != written {
                return None;
            }
            let family = lookup_alias(ALIASES, &base)?;
            let max_args = match family {
                Family::Decimal => 2,
                Family::Varchar | Family::Char => 1,
                _ => 0,
            };
            (args.len() <= max_args).then(|| family.with_args(&args))
        };
        neutral().unwrap_or_else(|| LogicalType::Native(native.to_string()))
    }

    /// Native types are compared in `format_type`'s spelling, so `native("timestamptz(0)")` or
    /// `native("int[]")` in a schema file matches what the catalog reports.
    fn types_equivalent(&self, a: &LogicalType, b: &LogicalType) -> bool {
        let canonical = |t: &LogicalType| match t {
            LogicalType::Native(s) => match self.parse_native_type(&canonical_native(s)) {
                LogicalType::Native(s) => LogicalType::Native(s.to_ascii_lowercase()),
                neutral => neutral,
            },
            other => other.clone(),
        };
        canonical(a) == canonical(b)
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
            LogicalOp::AlterColumn { table, from, to } => {
                Ok(self.alter_column_all(table, from, to).into_iter().map(Statement::from).collect())
            }
            // The primary key keeps the name it was created with (renamed tables, adopted
            // databases, names Postgres truncated), so look it up rather than assume
            // `<table>_pkey`.
            LogicalOp::SetPrimaryKey { table, from, to } => {
                let mut out = Vec::new();
                if from.is_some() {
                    let body = format!(
                        "BEGIN EXECUTE (SELECT format('ALTER TABLE %I DROP CONSTRAINT %I', {}, conname) \
                         FROM pg_constraint WHERE conrelid = {}::regclass AND contype = 'p'); END",
                        self.quote_literal(table),
                        self.quote_literal(&self.quote_ident(table))
                    );
                    let tag = dollar_tag(&body);
                    out.push(format!("DO {tag} {body} {tag}"));
                }
                if let Some(pk) = to {
                    out.push(self.add_primary_key(table, &pk.columns));
                }
                Ok(out.into_iter().map(Statement::from).collect())
            }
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
                let old = fit_identifier(&to.name, "__ruin_old");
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
            LogicalOp::AddCheck { table, check, validate_separately: true } => {
                let failure = format!(
                    "{table}: existing rows violate check {}, so it was not added. Fix those rows (or the check) \
                     and apply again",
                    check.name
                );
                Ok(self.add_validated_separately(table, &check.name, &self.check_clause(check), failure))
            }
            LogicalOp::AddForeignKey { table, fk, validate_separately: true } => {
                let name = fk.display_name(table);
                let failure = format!(
                    "{table}: existing rows violate foreign key {name} ({}) -> {}, so it was not added. Fix those \
                     rows and apply again",
                    fk.columns.join(", "),
                    fk.ref_table
                );
                Ok(self.add_validated_separately(table, &name, &self.foreign_key_clause(table, fk), failure))
            }
            // The new expression goes in under a temporary name and is validated before the old
            // check is dropped and the new one renamed (one transaction), so the table is always
            // covered by a validated check. A failed validation leaves the old check in place.
            LogicalOp::ReplaceCheck { table, from, to, validate_separately: true, .. } => {
                let temp = fit_identifier(&to.name, "__ruin_new");
                let clause = self.check_clause(&Check { name: temp.clone(), expr: to.expr.clone() });
                let failure = format!(
                    "{table}: existing rows violate the new expression of check {}; the old one is still in \
                     place. Fix those rows (or the check) and apply again",
                    to.name
                );
                let mut out = self.add_validated_separately(table, &temp, &clause, failure);
                out.push(Statement::from(self.drop_check(table, from)));
                out.push(Statement::from(format!(
                    "ALTER TABLE {} RENAME CONSTRAINT {} TO {}",
                    self.quote_ident(table),
                    self.quote_ident(&temp),
                    self.quote_ident(&to.name)
                )));
                Ok(out)
            }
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

    /// `pg_input_is_valid` (16+) tests a value's text against a type's input function without
    /// raising. That is exactly the conversion `USING col::type` does from a string type (and
    /// from an enum, which converts through text), and gives the same answer for integers and
    /// decimals to a narrower integer or decimal (their text is a valid literal of the target).
    /// Other conversions (`bool` to `int`, say) are casts of their own, not reparsing.
    fn cast_fails(&self, column: &str, from: &LogicalType, to: &LogicalType) -> Option<String> {
        use LogicalType as T;
        if !self.supports(Feature::InputIsValid) {
            return None;
        }
        let stringly = matches!(from, T::Text | T::Varchar { .. } | T::Char { .. } | T::Enum { .. });
        let numeric = matches!(from, T::Int { .. } | T::Decimal { .. })
            && matches!(to, T::Int { .. } | T::Decimal { .. });
        let target = matches!(
            to,
            T::Int { .. }
                | T::Float { .. }
                | T::Decimal { .. }
                | T::Varchar { .. }
                | T::Char { .. }
                | T::Bool
                | T::Date
                | T::Time
                | T::Timestamp { .. }
                | T::Uuid
                | T::Json
                | T::Enum { .. }
        );
        if !(stringly || numeric) || !target {
            return None;
        }
        Some(format!(
            "NOT pg_input_is_valid(CAST({column} AS text), {})",
            self.quote_literal(&self.render_type(to))
        ))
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

/// Postgres silently truncates identifiers to this many bytes.
const MAX_IDENTIFIER: usize = 63;

/// `base` + `suffix` as an identifier Postgres keeps whole: when too long, `base` is shortened
/// and a hash of it keeps the result distinct (truncation could otherwise give back `base`).
fn fit_identifier(base: &str, suffix: &str) -> String {
    if base.len() + suffix.len() <= MAX_IDENTIFIER {
        return format!("{base}{suffix}");
    }
    // FNV-1a: stable across builds and platforms.
    let hash =
        base.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
    let hash = format!("_{:08x}", hash as u32);
    let mut keep = MAX_IDENTIFIER - suffix.len() - hash.len();
    while !base.is_char_boundary(keep) {
        keep -= 1;
    }
    format!("{}{hash}{suffix}", &base[..keep])
}

/// A dollar-quote tag (`$ruin$`, `$ruin1$`, ...) that does not occur in `body`.
fn dollar_tag(body: &str) -> String {
    (0..)
        .map(|i| if i == 0 { "$ruin$".to_string() } else { format!("$ruin{i}$") })
        .find(|tag| !body.contains(tag.as_str()))
        .expect("some tag is free")
}

/// A native type in `format_type`'s spelling: `timestamptz(0)` → `timestamp(0) with time zone`,
/// `time(3)` → `time(3) without time zone`, `varchar(20)[]` → `character varying(20)[]`.
fn canonical_native(s: &str) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase();
    let mut elem = s.as_str();
    let mut dims = 0;
    while let Some(rest) = elem.strip_suffix("[]") {
        elem = rest.trim_end();
        dims += 1;
    }
    let (base, precision) = match elem.find('(') {
        Some(open) if elem.ends_with(')') => (&elem[..open], &elem[open..]),
        _ => (elem, ""),
    };
    let elem = match base.trim() {
        "timestamptz" => format!("timestamp{precision} with time zone"),
        "timetz" => format!("time{precision} with time zone"),
        "timestamp" | "time" if !precision.is_empty() => {
            format!("{}{precision} without time zone", base.trim())
        }
        _ => match PostgresDialect::default().parse_native_type(elem) {
            LogicalType::Native(_) => elem.to_string(),
            neutral => catalog_spelling(&neutral),
        },
    };
    // Postgres does not enforce array dimensions; `format_type` always says `[]`.
    format!("{elem}{}", if dims > 0 { "[]" } else { "" })
}

/// How `format_type` spells a neutral type (used for array elements).
fn catalog_spelling(ty: &LogicalType) -> String {
    match ty {
        LogicalType::Varchar { len: Some(n) } => format!("character varying({n})"),
        LogicalType::Varchar { len: None } => "character varying".into(),
        LogicalType::Char { len } => format!("character({})", len.unwrap_or(1)),
        LogicalType::Decimal { precision: Some(p), scale } => format!("numeric({p},{})", scale.unwrap_or(0)),
        LogicalType::Timestamp { tz: false } => "timestamp without time zone".into(),
        LogicalType::Timestamp { tz: true } => "timestamp with time zone".into(),
        LogicalType::Time => "time without time zone".into(),
        LogicalType::Float { bits: 64 } => "double precision".into(),
        other => PostgresDialect::default().render_type(other),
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
        assert_eq!(
            d.parse_native_type("numeric(10,2)"),
            LogicalType::Decimal { precision: Some(10), scale: Some(2) }
        );
    }

    /// Anything the neutral types can't hold exactly stays native, verbatim.
    #[test]
    fn keeps_unmodelled_type_details() {
        let d = PostgresDialect::default();
        for ty in [
            "timestamp(0) with time zone",
            "timestamp(3) without time zone",
            "time(3) with time zone",
            "time with time zone",
            "character varying(20)[]",
            "numeric(10,2)[]",
            "integer[]",
            "text[]",
            "bit(1)",
            "interval",
        ] {
            assert_eq!(d.parse_native_type(ty), LogicalType::Native(ty.into()), "{ty}");
        }
    }

    #[test]
    fn generated_names_fit_the_identifier_limit() {
        assert_eq!(fit_identifier("role", "__ruin_old"), "role__ruin_old");
        let long = "e".repeat(63);
        let fitted = fit_identifier(&long, "__ruin_old");
        assert_eq!(fitted.len(), 63);
        assert!(fitted.ends_with("__ruin_old") && fitted != long, "{fitted}");
        assert_ne!(fitted, fit_identifier(&"e".repeat(62), "__ruin_old"));
        // Multi-byte characters are never split.
        assert!(fit_identifier(&"é".repeat(40), "__ruin_old").len() <= 63);
    }

    #[test]
    fn dollar_tag_avoids_the_body() {
        assert_eq!(dollar_tag("x || 'a'"), "$ruin$");
        assert_eq!(dollar_tag("x || '$ruin$'"), "$ruin1$");
        assert_eq!(dollar_tag("'$ruin$' || '$ruin1$'"), "$ruin2$");
    }

    /// Hand-written native spellings match the catalog's, so they converge.
    #[test]
    fn native_spellings_compare_as_the_catalog_reports_them() {
        let d = PostgresDialect::default();
        let n = |s: &str| LogicalType::Native(s.into());
        for (written, catalog) in [
            ("timestamptz(0)", "timestamp(0) with time zone"),
            ("TIMESTAMP(3)", "timestamp(3) without time zone"),
            ("timetz", "time with time zone"),
            ("varchar(20)[]", "character varying(20)[]"),
            ("numeric(10, 2)[]", "numeric(10,2)[]"),
            ("int[]", "integer[]"),
            ("text[][]", "text[]"),
        ] {
            // Postgres doesn't track array dimensions: `text[][]` is `text[]`.
            assert!(d.types_equivalent(&n(written), &n(catalog)), "{written} vs {catalog}");
        }
        assert!(d.types_equivalent(&n("integer"), &LogicalType::Int { bits: 32 }));
        assert!(!d.types_equivalent(&n("timestamptz(0)"), &n("timestamp(0) without time zone")));
        assert!(!d.types_equivalent(&n("varchar(20)[]"), &LogicalType::Varchar { len: Some(20) }));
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
