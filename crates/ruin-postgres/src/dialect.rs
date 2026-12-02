use ruin_core::lifecycle::BackfillSource;
use ruin_core::locks::{Blocks, Duration, Lock};
use ruin_core::logical::{Hazard, LogicalOp};
use ruin_core::physical::{Statement, StepKind};
use ruin_core::schema::{Check, Column, Schema};
use ruin_core::schema::{SyncTrigger, TableLink};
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
    /// `GRANT`/`REVOKE` on a table lock it (`ACCESS SHARE`, observed in `pg_locks`); before 18
    /// they only update the catalog.
    GrantLocksTable,
}

const FEATURES: FeatureTable<Feature> = FeatureTable(&[
    (Feature::FastColumnDefault, Version::new(11, 0, 0)),
    (Feature::ExecuteFunction, Version::new(11, 0, 0)),
    (Feature::InputIsValid, Version::new(16, 0, 0)),
    (Feature::GrantLocksTable, Version::new(18, 0, 0)),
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
        if let Some(rewrite) = &sync.rewrite {
            return Ok(self.create_rewrite_sync(sync, &rewrite.values));
        }
        if let Some(link) = &sync.link {
            return Ok(self.create_link_sync(sync, link));
        }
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

        // On insert, one rule per pair (#27): a value in the new column came from the new version
        // (it has no default until contract), so it is mirrored to the old one; otherwise the old
        // value is copied; if both are unset, the new column's declared default (`sync.default`) applies
        // to both.
        let rev = sync.reverse.as_ref().map(|rev| -> Result<String> {
            Ok(format!("NEW.{} := {};", q(&rev.column), on_new(&rev.value)?))
        });
        let rev = rev.transpose()?;
        let mut insert = vec![match &rev {
            Some(mirror) => format!("IF {new} IS NOT NULL THEN {mirror} ELSE"),
            None => format!("IF {new} IS NULL THEN"),
        }];
        insert.push(format!("  {new} := {value};"));
        if let Some(default) = &sync.default {
            insert.push(format!(
                "  IF {new} IS NULL THEN {new} := {default}; {}END IF;",
                rev.as_ref().map(|m| format!("{m} ")).unwrap_or_default()
            ));
        }
        insert.push("END IF;".into());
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

        let body = format!(
            "BEGIN\n  IF TG_OP = 'INSERT' THEN\n    {}\n  ELSE\n    {}\n  END IF;\n  RETURN NEW;\nEND",
            insert.join("\n    "),
            if update.is_empty() { "NULL;".to_string() } else { update.join("\n    ") }
        );
        Ok(self.trigger_function(sync, &body))
    }

    /// An enum value rename's trigger (see `ruin_core::enum_renames`): a `BEFORE INSERT OR
    /// UPDATE` function storing the new value for a write of the old one. Compared as text, and
    /// on every update rather than `UPDATE OF` the column, so the column's type can be recreated
    /// while the trigger exists.
    fn create_rewrite_sync(&self, sync: &SyncTrigger, values: &[(String, String)]) -> Vec<String> {
        let col = format!("NEW.{}", self.quote_ident(&sync.column));
        let branches: Vec<String> = values
            .iter()
            .enumerate()
            .map(|(i, (old, new))| {
                format!(
                    "{} {col}::text = {} THEN {col} := {};",
                    if i == 0 { "IF" } else { "ELSIF" },
                    self.quote_literal(old),
                    self.quote_literal(new)
                )
            })
            .collect();
        let body = format!("BEGIN\n  {}\n  END IF;\n  RETURN NEW;\nEND", branches.join("\n  "));
        self.trigger_function(sync, &body)
    }

    /// A table move's trigger (see `ruin_core::table_moves`): an `AFTER` row trigger writing the
    /// moved columns to the same row of the other table, only where they differ (so the other
    /// table's trigger writing back changes nothing, and stops there). Into a child table a
    /// missing row is inserted when there is a value; deleting a child row clears the parent's
    /// copies.
    fn create_link_sync(&self, sync: &SyncTrigger, link: &TableLink) -> Vec<String> {
        let q = |c: &str| self.quote_ident(c);
        let to = q(&link.to);
        let row = |rec: &str| {
            link.key
                .iter()
                .map(|(f, t)| format!("{} = {rec}.{}", q(t), q(f)))
                .collect::<Vec<_>>()
                .join(" AND ")
        };
        let sets: Vec<String> =
            link.columns.iter().map(|(f, t)| format!("{} = NEW.{}", q(t), q(f))).collect();
        let differ: Vec<String> = link
            .columns
            .iter()
            .map(|(f, t)| format!("{to}.{} IS DISTINCT FROM NEW.{}", q(t), q(f)))
            .collect();
        let unchanged: Vec<String> =
            link.columns.iter().map(|(f, _)| format!("NEW.{0} IS NOT DISTINCT FROM OLD.{0}", q(f))).collect();
        let mut body = Vec::new();
        if !link.to_child {
            let clear: Vec<String> = link.columns.iter().map(|(_, t)| format!("{} = NULL", q(t))).collect();
            let set: Vec<String> =
                link.columns.iter().map(|(_, t)| format!("{to}.{} IS NOT NULL", q(t))).collect();
            body.push(format!(
                "IF TG_OP = 'DELETE' THEN\n    UPDATE {to} SET {} WHERE {} AND ({});\n    RETURN NULL;\n  END IF;",
                clear.join(", "),
                row("OLD"),
                set.join(" OR ")
            ));
        }
        body.push(format!(
            "IF TG_OP = 'UPDATE' AND {} THEN\n    RETURN NULL;\n  END IF;",
            unchanged.join(" AND ")
        ));
        // An insert follows the per-pair rules (#27): the new copy's value wins, else the old
        // copy's, else the new column's declared default; with two-way sync the inserted row is
        // then updated to match. An update carries the change over.
        let inserted: Vec<(String, String)> = link
            .columns
            .iter()
            .enumerate()
            .map(|(i, (f, t))| {
                let (ours, theirs) = (format!("NEW.{}", q(f)), format!("{to}.{}", q(t)));
                let mut parts = if link.back { vec![ours, theirs] } else { vec![theirs, ours] };
                parts.extend(link.default_of(i).map(str::to_string));
                (q(t), format!("coalesce({})", parts.join(", ")))
            })
            .collect();
        let inserted_differ: Vec<String> =
            inserted.iter().map(|(t, v)| format!("{to}.{t} IS DISTINCT FROM {v}")).collect();
        let inserted: Vec<String> = inserted.iter().map(|(t, v)| format!("{t} = {v}")).collect();
        let mut on_insert = vec![format!(
            "UPDATE {to} SET {} WHERE {} AND ({});",
            inserted.join(", "),
            row("NEW"),
            inserted_differ.join(" OR ")
        )];
        let mut on_update = vec![format!(
            "UPDATE {to} SET {} WHERE {} AND ({});",
            sets.join(", "),
            row("NEW"),
            differ.join(" OR ")
        )];
        if link.to_child {
            let cols: Vec<&(String, String)> = link.key.iter().chain(&link.columns).collect();
            let any: Vec<String> =
                link.columns.iter().map(|(f, _)| format!("NEW.{} IS NOT NULL", q(f))).collect();
            let insert = format!(
                "IF NOT FOUND AND ({}) THEN\n      INSERT INTO {to} ({}) VALUES ({}) ON CONFLICT DO NOTHING;\n    END IF;",
                any.join(" OR "),
                cols.iter().map(|(_, t)| q(t)).collect::<Vec<_>>().join(", "),
                link.insert_values("NEW", q)
            );
            on_insert.push(insert.clone());
            on_update.push(insert);
        }
        if link.both_ways {
            let own = q(&sync.table);
            let matched: Vec<String> =
                link.key.iter().map(|(f, t)| format!("_o.{} = {own}.{}", q(t), q(f))).collect();
            let pulled: Vec<String> =
                link.columns.iter().map(|(f, t)| format!("{} = _o.{}", q(f), q(t))).collect();
            let apart: Vec<String> = link
                .columns
                .iter()
                .map(|(f, t)| format!("{own}.{} IS DISTINCT FROM _o.{}", q(f), q(t)))
                .collect();
            let this_row: Vec<String> =
                link.key.iter().map(|(f, _)| format!("{own}.{0} = NEW.{0}", q(f))).collect();
            on_insert.push(format!(
                "UPDATE {own} SET {} FROM {to} AS _o WHERE {} AND {} AND ({});",
                pulled.join(", "),
                this_row.join(" AND "),
                matched.join(" AND "),
                apart.join(" OR ")
            ));
        }
        body.push(format!(
            "IF TG_OP = 'INSERT' THEN\n    {}\n  ELSE\n    {}\n  END IF;",
            on_insert.join("\n    "),
            on_update.join("\n    ")
        ));
        body.push("RETURN NULL;".into());
        let body = format!("BEGIN\n  {}\nEND", body.join("\n  "));
        let events = if link.to_child { "INSERT OR UPDATE" } else { "INSERT OR UPDATE OR DELETE" };
        let f = q(&sync.name);
        let execute = if self.supports(Feature::ExecuteFunction) { "FUNCTION" } else { "PROCEDURE" };
        let tag = dollar_tag(&body);
        vec![
            format!(
                "CREATE OR REPLACE FUNCTION {f}() RETURNS trigger LANGUAGE plpgsql AS {tag}\n{body}\n{tag}"
            ),
            format!(
                "CREATE TRIGGER {f} AFTER {events} ON {} FOR EACH ROW EXECUTE {execute} {f}()",
                q(&sync.table)
            ),
        ]
    }

    /// The function with `body` and the row trigger calling it, both named after the sync.
    fn trigger_function(&self, sync: &SyncTrigger, body: &str) -> Vec<String> {
        let q = |c: &str| self.quote_ident(c);
        let f = q(&sync.name);
        let execute = if self.supports(Feature::ExecuteFunction) { "FUNCTION" } else { "PROCEDURE" };
        let tag = dollar_tag(body);
        vec![
            format!(
                "CREATE OR REPLACE FUNCTION {f}() RETURNS trigger LANGUAGE plpgsql AS {tag}\n{body}\n{tag}"
            ),
            format!(
                "CREATE TRIGGER {f} BEFORE INSERT OR UPDATE ON {} FOR EACH ROW EXECUTE {execute} {f}()",
                q(&sync.table)
            ),
        ]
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
    ///
    /// `references` is a foreign key's referenced table (`None` for a check), which the `ADD` and
    /// the validation lock too.
    fn add_validated_separately(
        &self,
        table: &str,
        name: &str,
        clause: &str,
        references: Option<&str>,
        failure: String,
    ) -> Vec<Statement> {
        let t = self.quote_ident(table);
        let n = self.quote_ident(name);
        let body = format!(
            "BEGIN ALTER TABLE {t} VALIDATE CONSTRAINT {n}; EXCEPTION WHEN check_violation OR \
             foreign_key_violation THEN ALTER TABLE {t} DROP CONSTRAINT {n}; END"
        );
        let tag = dollar_tag(&body);
        let add = match references {
            Some(parent) => vec![
                Lock::table(table, SHARE_ROW_EXCLUSIVE, Blocks::Writes, Duration::Brief),
                Lock::table(parent, SHARE_ROW_EXCLUSIVE, Blocks::Writes, Duration::Brief),
            ],
            None => vec![exclusive(table, Duration::Brief)],
        };
        let mut validate = vec![Lock::table(table, SHARE_UPDATE_EXCLUSIVE, Blocks::Nothing, Duration::Scan)];
        if let Some(parent) = references {
            validate.push(Lock::table(parent, "ROW SHARE", Blocks::Nothing, Duration::Scan).during(table));
        }
        vec![
            Statement::from(format!("ALTER TABLE {t} DROP CONSTRAINT IF EXISTS {n}"))
                .lock(exclusive(table, Duration::Brief)),
            Statement::from(format!("ALTER TABLE {t} ADD {clause} NOT VALID")).locks(add),
            Statement::non_transactional(format!("DO {tag} {body} {tag}")).locks(validate),
            Statement {
                sql: format!(
                    "SELECT count(*) FROM pg_constraint WHERE conrelid = {}::regclass AND conname = {}",
                    self.quote_literal(&t),
                    self.quote_literal(name)
                ),
                transactional: false,
                kind: StepKind::Check { expect: "1".into(), message: failure },
                locks: Vec::new(),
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
    fn alter_column_all(&self, table: &str, from: &Column, to: &Column) -> Vec<Statement> {
        let col = &to.name;
        let q = self.quote_ident(col);
        let mut out = Vec::new();
        let brief = |sql: String| Statement::from(sql).lock(exclusive(table, Duration::Brief));
        let retype = !self.types_equivalent(&from.ty, &to.ty);
        let mut default_cleared = false;
        if from.identity && !to.identity {
            out.push(brief(format!("{} DROP IDENTITY IF EXISTS", self.alter_column(table, col))));
            out.push(brief(self.set_column_default(table, col, None)));
            default_cleared = true;
        }
        if retype {
            if from.default.is_some() && !default_cleared {
                out.push(brief(self.set_column_default(table, col, None)));
                default_cleared = true;
            }
            let ty = self.render_type(&to.ty);
            let via_text = matches!(from.ty, LogicalType::Enum { .. }) && !matches!(to.ty, LogicalType::Text);
            let value = if via_text { format!("{q}::text") } else { q.clone() };
            let duration =
                if binary_coercible(&from.ty, &to.ty) { Duration::Brief } else { Duration::Rewrite };
            out.push(
                Statement::from(format!("{} TYPE {ty} USING {value}::{ty}", self.alter_column(table, col)))
                    .lock(exclusive(table, duration)),
            );
        }
        let set_default = if default_cleared { to.default.is_some() } else { from.default != to.default };
        if set_default {
            out.push(brief(self.set_column_default(table, col, to.default.as_deref())));
        }
        if from.nullable != to.nullable {
            // Setting NOT NULL scans the table for NULLs (Postgres 12+ skips the scan when a
            // validated check proves it; ruin doesn't add one).
            let duration = if to.nullable { Duration::Brief } else { Duration::Scan };
            out.push(
                Statement::from(self.set_column_nullable(table, col, to.nullable))
                    .lock(exclusive(table, duration)),
            );
        }
        if !from.identity && to.identity {
            out.push(brief(format!("{} ADD {}", self.alter_column(table, col), self.identity_clause())));
            // `setval(seq, max + 1, false)`: the next value handed out is one past the largest.
            out.push(
                Statement::from(format!(
                    "SELECT setval(pg_get_serial_sequence({}, {}), coalesce(max({q}), 0) + 1, false) FROM {}",
                    self.quote_literal(&self.quote_ident(table)),
                    self.quote_literal(col),
                    self.quote_ident(table)
                ))
                .lock(Lock::table(table, "ACCESS SHARE", Blocks::Nothing, Duration::Scan)),
            );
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

    fn hex_read(&self, expr: &str) -> String {
        format!("encode({expr}, 'hex')")
    }

    fn hex_literal(&self, hex: &str) -> String {
        format!("'\\x{hex}'::bytea")
    }

    /// The planner's estimate (-1, or 0, before the table is first vacuumed or analyzed).
    fn estimate_rows(&self, table: &str) -> Option<String> {
        // A literal, not a parameter: to_regclass takes `cstring` on older servers.
        Some(format!(
            "SELECT reltuples::bigint FROM pg_class WHERE oid = to_regclass({})",
            self.quote_literal(&self.quote_ident(table))
        ))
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

    /// Everything but prefix lengths; `INCLUDE` from 11, `NULLS NOT DISTINCT` from 15. Only
    /// b-trees enforce uniqueness.
    fn index_support(&self) -> ruin_core::indexes::IndexSupport {
        use ruin_core::IndexMethod::*;
        ruin_core::indexes::IndexSupport {
            expressions: true,
            predicate: true,
            desc: true,
            nulls: true,
            include: self.version >= Version::new(11, 0, 0),
            methods: &[BTree, Hash, Gin, Gist, Brin, SpGist],
            unique_methods: &[BTree],
            opclass: true,
            collation: true,
            prefix: false,
            nulls_not_distinct: self.version >= Version::new(15, 0, 0),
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
            roles: true,
            grants_follow_objects: true,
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
            LogicalOp::AlterColumn { table, from, to } => Ok(self.alter_column_all(table, from, to)),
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
                    out.push(
                        Statement::from(format!("DO {tag} {body} {tag}"))
                            .lock(exclusive(table, Duration::Brief)),
                    );
                }
                if let Some(pk) = to {
                    let add =
                        LogicalOp::SetPrimaryKey { table: table.clone(), from: None, to: Some(pk.clone()) };
                    out.push(
                        Statement::from(self.add_primary_key(table, &pk.columns)).locks(self.locks(&add)),
                    );
                }
                Ok(out)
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
            // In place (10+): rows, defaults and checks holding the value hold the new name.
            LogicalOp::RenameEnumValue { name, from, to } => Ok(vec![Statement::from(format!(
                "ALTER TYPE {} RENAME VALUE {} TO {}",
                self.quote_ident(name),
                self.quote_literal(from),
                self.quote_literal(to)
            ))]),
            LogicalOp::RecreateEnum { from, to, columns } => {
                let old = fit_identifier(&to.name, "__ruin_old");
                let mut sql = vec![
                    Statement::from(format!(
                        "ALTER TYPE {} RENAME TO {}",
                        self.quote_ident(&from.name),
                        self.quote_ident(&old)
                    )),
                    Statement::from(self.create_enum(to)),
                ];
                let ty = self.quote_ident(&to.name);
                for c in columns {
                    let brief = |sql: String| Statement::from(sql).lock(exclusive(&c.table, Duration::Brief));
                    // Typed defaults block the conversion; drop and restore them around it.
                    sql.push(brief(self.set_column_default(&c.table, &c.column, None)));
                    sql.push(
                        Statement::from(format!(
                            "{} TYPE {ty} USING {}::text::{ty}",
                            self.alter_column(&c.table, &c.column),
                            self.quote_ident(&c.column)
                        ))
                        .lock(exclusive(&c.table, Duration::Rewrite)),
                    );
                    if let Some(d) = &c.default {
                        sql.push(brief(self.set_column_default(&c.table, &c.column, Some(d))));
                    }
                }
                sql.push(Statement::from(format!("DROP TYPE {}", self.quote_ident(&old))));
                Ok(sql)
            }
            // Concurrent builds can't run in a transaction. A failed one leaves an INVALID index of
            // the same name behind (introspection ignores those), so clear any leftover first.
            LogicalOp::CreateIndex { table, index, concurrently: true } => {
                let name = self.quote_ident(&index.name);
                let create = self.create_index(table, index).replacen("INDEX", "INDEX CONCURRENTLY", 1);
                let drop =
                    LogicalOp::DropIndex { table: table.clone(), index: index.clone(), concurrently: true };
                Ok(vec![
                    Statement::non_transactional(format!("DROP INDEX CONCURRENTLY IF EXISTS {name}"))
                        .locks(self.locks(&drop)),
                    Statement::non_transactional(create).locks(self.locks(op)),
                ])
            }
            LogicalOp::DropIndex { index, concurrently: true, .. } => Ok(vec![
                Statement::non_transactional(format!(
                    "DROP INDEX CONCURRENTLY {}",
                    self.quote_ident(&index.name)
                ))
                .locks(self.locks(op)),
            ]),
            LogicalOp::AddCheck { table, check, validate_separately: true } => {
                let failure = format!(
                    "{table}: existing rows violate check {}, so it was not added. Fix those rows (or the check) \
                     and apply again",
                    check.name
                );
                Ok(self.add_validated_separately(
                    table,
                    &check.name,
                    &self.check_clause(check),
                    None,
                    failure,
                ))
            }
            LogicalOp::AddForeignKey { table, fk, validate_separately: true } => {
                let name = fk.display_name(table);
                let failure = format!(
                    "{table}: existing rows violate foreign key {name} ({}) -> {}, so it was not added. Fix those \
                     rows and apply again",
                    fk.columns.join(", "),
                    fk.ref_table
                );
                let clause = self.foreign_key_clause(table, fk);
                Ok(self.add_validated_separately(table, &name, &clause, Some(&fk.ref_table), failure))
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
                let mut out = self.add_validated_separately(table, &temp, &clause, None, failure);
                out.push(
                    Statement::from(self.drop_check(table, from)).lock(exclusive(table, Duration::Brief)),
                );
                out.push(
                    Statement::from(format!(
                        "ALTER TABLE {} RENAME CONSTRAINT {} TO {}",
                        self.quote_ident(table),
                        self.quote_ident(&temp),
                        self.quote_ident(&to.name)
                    ))
                    .lock(exclusive(table, Duration::Brief)),
                );
                Ok(out)
            }
            // The function locks no table; the trigger does.
            LogicalOp::CreateSync { sync } => {
                let [function, trigger] =
                    <[String; 2]>::try_from(self.create_sync(sync)?).expect("two statements");
                Ok(vec![Statement::from(function), Statement::from(trigger).locks(self.locks(op))])
            }
            LogicalOp::DropSync { sync } => {
                let f = self.quote_ident(&sync.name);
                Ok(vec![
                    Statement::from(format!(
                        "DROP TRIGGER IF EXISTS {f} ON {}",
                        self.quote_ident(&sync.table)
                    ))
                    .locks(self.locks(op)),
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

    /// Table lock levels from <https://www.postgresql.org/docs/current/sql-altertable.html> and
    /// <https://www.postgresql.org/docs/current/explicit-locking.html>: `ALTER TABLE` takes
    /// `ACCESS EXCLUSIVE` unless noted; adding a foreign key `SHARE ROW EXCLUSIVE` on both tables;
    /// `VALIDATE CONSTRAINT` `SHARE UPDATE EXCLUSIVE` (and `ROW SHARE` on a key's referenced
    /// table); `CREATE INDEX` `SHARE`, `CONCURRENTLY` `SHARE UPDATE EXCLUSIVE`; `CREATE TRIGGER`
    /// `SHARE ROW EXCLUSIVE`. Dropping a foreign key, or a table that has one, drops its triggers
    /// on the referenced table under `ACCESS EXCLUSIVE` there too (observed in `pg_locks`).
    fn locks(&self, op: &LogicalOp) -> Vec<Lock> {
        use Duration::{Brief, Build, Rows, Scan};
        let brief = |t: &str| vec![exclusive(t, Brief)];
        match op {
            LogicalOp::CreateTable { table } => {
                referenced(table.foreign_keys.iter().map(|fk| &fk.ref_table), &table.name)
                    .map(|parent| Lock::table(parent, SHARE_ROW_EXCLUSIVE, Blocks::Writes, Brief))
                    .collect()
            }
            LogicalOp::DropTable { table } => {
                let mut locks = brief(&table.name);
                locks.extend(referenced(table.foreign_keys.iter().map(|fk| &fk.ref_table), &table.name).map(
                    |parent| exclusive(parent, Brief).with_note("its foreign keys' triggers there go too"),
                ));
                locks
            }
            LogicalOp::RenameTable { from, .. } => brief(from),
            LogicalOp::GrantPrivileges { object, .. } | LogicalOp::RevokePrivileges { object, .. }
                if self.supports(Feature::GrantLocksTable) =>
            {
                vec![Lock::table(object, "ACCESS SHARE", Blocks::Nothing, Brief)]
            }
            LogicalOp::AddColumn { table, column } => vec![self.add_column_lock(table, column)],
            LogicalOp::AlterColumn { table, from, to } => {
                // Asked about one change at a time; `alter_column_all` lowers the real thing.
                let duration =
                    if !self.types_equivalent(&from.ty, &to.ty) && !binary_coercible(&from.ty, &to.ty) {
                        Duration::Rewrite
                    } else if from.nullable && !to.nullable {
                        Scan
                    } else {
                        Brief
                    };
                vec![exclusive(table, duration)]
            }
            LogicalOp::SetPrimaryKey { table, to: Some(_), .. } => vec![exclusive(table, Build)],
            LogicalOp::CreateIndex { table, concurrently: false, .. } => {
                vec![Lock::table(table, "SHARE", Blocks::Writes, Build)]
            }
            LogicalOp::CreateIndex { table, concurrently: true, .. } => {
                vec![
                    Lock::table(table, SHARE_UPDATE_EXCLUSIVE, Blocks::Nothing, Build).with_note(
                        "first waits for transactions already using the table, then reads it twice",
                    ),
                ]
            }
            LogicalOp::DropIndex { table, concurrently: true, .. } => {
                vec![
                    Lock::table(table, SHARE_UPDATE_EXCLUSIVE, Blocks::Nothing, Brief)
                        .with_note("waits for transactions already using the table"),
                ]
            }
            LogicalOp::AddForeignKey { table, fk, .. } => vec![
                Lock::table(table, SHARE_ROW_EXCLUSIVE, Blocks::Writes, Scan),
                Lock::table(&fk.ref_table, SHARE_ROW_EXCLUSIVE, Blocks::Writes, Scan).during(table),
            ],
            LogicalOp::DropForeignKey { table, fk } => {
                let mut locks = brief(table);
                if fk.ref_table != *table {
                    locks.push(exclusive(&fk.ref_table, Brief).with_note("the key's triggers there go too"));
                }
                locks
            }
            LogicalOp::AddUnique { table, .. } => vec![exclusive(table, Build)],
            LogicalOp::AddCheck { table, .. } => vec![exclusive(table, Scan)],
            LogicalOp::SetPrimaryKey { table, .. }
            | LogicalOp::RenameColumn { table, .. }
            | LogicalOp::DropColumn { table, .. }
            | LogicalOp::DropIndex { table, .. }
            | LogicalOp::RenameForeignKey { table, .. }
            | LogicalOp::DropUnique { table, .. }
            | LogicalOp::DropCheck { table, .. }
            | LogicalOp::ReplaceCheck { table, .. }
            | LogicalOp::DropSync { sync: ruin_core::SyncTrigger { table, .. } } => brief(table),
            LogicalOp::DropView { view } => brief(&view.name),
            LogicalOp::CreateSync { sync } => {
                vec![Lock::table(&sync.table, SHARE_ROW_EXCLUSIVE, Blocks::Writes, Brief)]
            }
            LogicalOp::Backfill { table, .. } | LogicalOp::RewriteValues { table, .. } => vec![
                Lock::table(table, "ROW EXCLUSIVE", Blocks::Writes, Rows)
                    .with_note("one batch at a time, each committed on its own"),
            ],
            LogicalOp::CopyAcross { link, .. } => vec![
                Lock::table(&link.to, "ROW EXCLUSIVE", Blocks::Writes, Rows)
                    .with_note("one batch at a time, each committed on its own"),
                Lock::table(&link.from, "ACCESS SHARE", Blocks::Nothing, Rows).during(&link.to),
            ],
            LogicalOp::VerifyFilled { table, .. } | LogicalOp::VerifyEvaluates { table, .. } => {
                vec![Lock::table(table, "ACCESS SHARE", Blocks::Nothing, Scan)]
            }
            LogicalOp::RunStep { step, .. } => match &step.action {
                ruin_core::steps::Action::Set { table, .. } => {
                    vec![Lock::table(table, "ROW EXCLUSIVE", Blocks::Writes, Rows)]
                }
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    /// Changing the type of a column a foreign key uses (on either side) drops and adds the key
    /// again, re-checking it: `ACCESS EXCLUSIVE` on the other table too (its triggers are
    /// replaced) while the referencing rows are read (observed in `pg_locks`; Postgres skips this
    /// when the old values need no conversion).
    fn schema_locks(&self, op: &LogicalOp, current: &Schema) -> Vec<Lock> {
        let LogicalOp::AlterColumn { table, from, to } = op else { return Vec::new() };
        if self.types_equivalent(&from.ty, &to.ty) || binary_coercible(&from.ty, &to.ty) {
            return Vec::new();
        }
        let mut locks = Vec::new();
        for t in current.tables.values() {
            for fk in &t.foreign_keys {
                let lock = if t.name == *table && fk.columns.contains(&to.name) && fk.ref_table != *table {
                    exclusive(&fk.ref_table, Duration::Scan).during(table)
                } else if fk.ref_table == *table && fk.ref_columns.contains(&to.name) && t.name != *table {
                    exclusive(&t.name, Duration::Scan)
                } else {
                    continue;
                };
                let lock = lock.with_note("the foreign key is checked again");
                if !locks.contains(&lock) {
                    locks.push(lock);
                }
            }
        }
        locks
    }

    fn lock_note(&self) -> Option<&'static str> {
        Some(
            "A lock that makes reads or writes wait first waits for the transactions already using the table, and \
             the table's other queries queue behind it meanwhile: a long transaction can stall a table even for a \
             brief change (Postgres' lock_timeout bounds the wait).",
        )
    }

    fn explain_lowering(&self, op: &LogicalOp) -> Option<String> {
        match op {
            LogicalOp::ReplaceCheck { validate_separately: true, .. } => Some(
                "the new expression is added NOT VALID under a temporary name (new writes are checked at once), \
                 validated without blocking writes, then the old check is dropped and the new one renamed in one \
                 transaction: the table is always covered by a validated check"
                    .into(),
            ),
            LogicalOp::ReplaceCheck { .. } => {
                Some("the old check is dropped and the new one added in the same transaction".into())
            }
            LogicalOp::AddCheck { validate_separately: true, .. }
            | LogicalOp::AddForeignKey { validate_separately: true, .. } => Some(
                "added NOT VALID (new writes are checked at once), then the existing rows validated outside the \
                 plan's transaction without blocking writes; if some fail, it is dropped again and the apply fails"
                    .into(),
            ),
            LogicalOp::CreateIndex { concurrently: true, .. } => Some(
                "built CONCURRENTLY, outside a transaction; an INVALID index of the same name left by a failed build \
                 is dropped first"
                    .into(),
            ),
            LogicalOp::RecreateEnum { .. } => Some(
                "Postgres can't remove or reorder enum values: the type is renamed, the new one created, each column \
                 converted through text (defaults dropped and restored around it), then the old type dropped"
                    .into(),
            ),
            LogicalOp::AlterColumn { from, to, .. }
                if from.default.is_some() && !self.types_equivalent(&from.ty, &to.ty) =>
            {
                Some(
                    "a default typed for the old type blocks the type change: it is dropped first and set again after"
                        .into(),
                )
            }
            _ => None,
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

const SHARE_ROW_EXCLUSIVE: &str = "SHARE ROW EXCLUSIVE";
const SHARE_UPDATE_EXCLUSIVE: &str = "SHARE UPDATE EXCLUSIVE";

/// `ACCESS EXCLUSIVE` on `table`: reads and writes wait.
fn exclusive(table: &str, duration: Duration) -> Lock {
    Lock::table(table, "ACCESS EXCLUSIVE", Blocks::ReadsAndWrites, duration)
}

/// The tables `parents` names other than `table` itself, each once.
fn referenced<'a>(
    parents: impl Iterator<Item = &'a String>,
    table: &'a str,
) -> impl Iterator<Item = &'a str> {
    let mut seen: Vec<&str> = Vec::new();
    parents.map(String::as_str).filter(move |p| {
        let new = *p != table && !seen.contains(p);
        if new {
            seen.push(p);
        }
        new
    })
}

/// Functions a column default may call that Postgres marks volatile: adding a column with such a
/// default rewrites the table to evaluate it for every row.
const VOLATILE_FUNCTIONS: &[&str] = &[
    "random",
    "gen_random_uuid",
    "uuid_generate_v1",
    "uuid_generate_v1mc",
    "uuid_generate_v4",
    "nextval",
    "clock_timestamp",
    "timeofday",
    "txid_current",
    "setseed",
];

/// Functions that are not volatile (`now()` is stable: one value per transaction), so a
/// default calling only these is stored once (Postgres 11+).
const NONVOLATILE_FUNCTIONS: &[&str] = &[
    "now",
    "current_timestamp",
    "current_date",
    "localtimestamp",
    "statement_timestamp",
    "transaction_timestamp",
    "lower",
    "upper",
    "coalesce",
    "concat",
    "make_date",
    "jsonb_build_object",
    "json_build_object",
    "array",
];

/// Whether a default expression is volatile: `Some(true)` calls a volatile function,
/// `Some(false)` calls none or only known non-volatile ones, `None` can't tell.
fn default_is_volatile(expr: &str) -> Option<bool> {
    let lower = expr.to_ascii_lowercase();
    let calls: Vec<&str> = lower
        .match_indices('(')
        .map(|(i, _)| {
            let before = lower[..i].trim_end();
            let start = before
                .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'))
                .map_or(0, |p| p + 1);
            before[start..].rsplit('.').next().unwrap_or("")
        })
        .filter(|name| !name.is_empty())
        .collect();
    if calls.iter().any(|c| VOLATILE_FUNCTIONS.contains(c)) {
        Some(true)
    } else if calls.iter().all(|c| NONVOLATILE_FUNCTIONS.contains(c)) {
        Some(false)
    } else {
        None
    }
}

impl PostgresDialect {
    /// `ADD COLUMN` is a catalog change unless every row needs a value computed for it: an
    /// identity, a volatile default, or (before 11) any default.
    fn add_column_lock(&self, table: &str, column: &Column) -> Lock {
        if column.identity {
            return exclusive(table, Duration::Rewrite);
        }
        let Some(default) = &column.default else { return exclusive(table, Duration::Brief) };
        if !self.supports(Feature::FastColumnDefault) {
            return exclusive(table, Duration::Rewrite);
        }
        match default_is_volatile(default) {
            Some(true) => exclusive(table, Duration::Rewrite),
            Some(false) => exclusive(table, Duration::Brief),
            None => exclusive(table, Duration::Brief)
                .with_note("rewrites the table instead if the default is volatile"),
        }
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

    fn column(ty: LogicalType, default: Option<&str>) -> Column {
        Column {
            name: "c".into(),
            ty,
            nullable: true,
            default: default.map(Into::into),
            identity: false,
            renamed_from: Vec::new(),
        }
    }

    fn durations(d: &PostgresDialect, op: &LogicalOp) -> Vec<(String, Duration)> {
        d.lower_op(op).unwrap().iter().flat_map(|s| &s.locks).map(|l| (l.mode.clone(), l.duration)).collect()
    }

    /// Adding a column rewrites the table only when each row needs its own value.
    #[test]
    fn add_column_rewrites_only_for_volatile_defaults() {
        let add = |default: Option<&str>, version| {
            let op = LogicalOp::AddColumn { table: "t".into(), column: column(LogicalType::Text, default) };
            let d = PostgresDialect::new(Version::new(version, 0, 0)).unwrap();
            let lock = d.locks(&op).remove(0);
            (lock.duration, lock.note.is_some())
        };
        assert_eq!(add(None, 18), (Duration::Brief, false));
        assert_eq!(add(Some("'x'"), 18), (Duration::Brief, false));
        assert_eq!(add(Some("now()"), 18), (Duration::Brief, false));
        assert_eq!(add(Some("gen_random_uuid()::text"), 18), (Duration::Rewrite, false));
        assert_eq!(add(Some("my_func()"), 18), (Duration::Brief, true));
        assert_eq!(add(Some("'x'"), 10), (Duration::Rewrite, false));
    }

    #[test]
    fn column_changes_lock_for_what_they_do() {
        let d = PostgresDialect::default();
        let alter = |from: Column, to: Column| LogicalOp::AlterColumn { table: "t".into(), from, to };
        let varchar = |n| LogicalType::Varchar { len: Some(n) };
        // Longer varchar: catalog only. Shorter: rewrite.
        let longer = alter(column(varchar(5), None), column(varchar(20), None));
        assert_eq!(durations(&d, &longer), [("ACCESS EXCLUSIVE".to_string(), Duration::Brief)]);
        let shorter = alter(column(varchar(20), None), column(varchar(5), None));
        assert_eq!(durations(&d, &shorter), [("ACCESS EXCLUSIVE".to_string(), Duration::Rewrite)]);
        // SET NOT NULL scans.
        let tighten = alter(
            column(LogicalType::Text, None),
            Column { nullable: false, ..column(LogicalType::Text, None) },
        );
        assert_eq!(durations(&d, &tighten), [("ACCESS EXCLUSIVE".to_string(), Duration::Scan)]);
    }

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
