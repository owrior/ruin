use ruin_core::lifecycle::BackfillSource;
use ruin_core::locks::{Blocks, Duration, Lock};
use ruin_core::logical::LogicalOp;
use ruin_core::physical::Statement;
use ruin_core::schema::{Column, Schema, SyncGroup, SyncTrigger, Table, TableLink};
use ruin_core::sql::{SqlWriter, lower_standard};
use ruin_core::types::{Family, LogicalType, lookup_alias, split_type_name};
use ruin_core::version::{FeatureTable, Version};
use ruin_core::views::qualify_columns;
use ruin_core::{Capabilities, Dialect, Error, Result};

/// Native spellings SQLite users write, mapped to neutral families. SQLite accepts any type name,
/// so unknown names fall through to `LogicalType::Native`.
const ALIASES: &[(&str, Family)] = &[
    ("SMALLINT", Family::SmallInt),
    ("INT2", Family::SmallInt),
    ("TINYINT", Family::SmallInt),
    ("INT", Family::Int),
    ("INTEGER", Family::Int),
    ("MEDIUMINT", Family::Int),
    ("INT4", Family::Int),
    ("BIGINT", Family::BigInt),
    ("INT8", Family::BigInt),
    ("UNSIGNED BIG INT", Family::BigInt),
    ("REAL", Family::Real),
    ("FLOAT", Family::Double),
    ("DOUBLE", Family::Double),
    ("DOUBLE PRECISION", Family::Double),
    ("NUMERIC", Family::Decimal),
    ("DECIMAL", Family::Decimal),
    ("VARCHAR", Family::Varchar),
    ("VARYING CHARACTER", Family::Varchar),
    ("NVARCHAR", Family::Varchar),
    ("CHAR", Family::Char),
    ("CHARACTER", Family::Char),
    ("NCHAR", Family::Char),
    ("TEXT", Family::Text),
    ("CLOB", Family::Text),
    ("BOOLEAN", Family::Bool),
    ("BOOL", Family::Bool),
    ("BLOB", Family::Bytes),
    ("DATE", Family::Date),
    ("TIME", Family::Time),
    ("DATETIME", Family::Timestamp),
    ("TIMESTAMP", Family::Timestamp),
    ("TIMESTAMPTZ", Family::TimestampTz),
    ("UUID", Family::Uuid),
    ("JSON", Family::Json),
];

/// Prefix for the temporary table used while rebuilding.
const REBUILD_PREFIX: &str = "_ruin_new_";

/// Oldest SQLite ruin supports: `RENAME TO` that updates references (3.25) is needed for
/// table rebuilds.
pub const MIN_VERSION: Version = Version::new(3, 25, 0);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Feature {
    /// `ALTER TABLE ... DROP COLUMN`.
    DropColumn,
    /// `GENERATED ALWAYS AS (...)` columns.
    GeneratedColumns,
}

const FEATURES: FeatureTable<Feature> = FeatureTable(&[
    (Feature::DropColumn, Version::new(3, 35, 0)),
    (Feature::GeneratedColumns, Version::new(3, 31, 0)),
]);

#[derive(Debug, Clone, Copy)]
pub struct SqliteDialect {
    version: Version,
}

impl SqliteDialect {
    /// The identity column, which SQLite makes the rowid alias; an error if it can't be.
    fn identity_column<'t>(&self, table: &'t Table) -> Result<Option<&'t str>> {
        let identity: Vec<&Column> = table.columns.values().filter(|c| c.identity).collect();
        match identity.as_slice() {
            [] => Ok(None),
            [col] if table.primary_key.as_ref().is_some_and(|pk| pk.columns == [col.name.clone()]) => {
                Ok(Some(col.name.as_str()))
            }
            _ => Err(Error::Schema(format!(
                "{}: on sqlite an identity column must be the table's sole primary key column",
                table.name
            ))),
        }
    }

    /// The column that is the table's rowid as created: the identity column, or a lone primary
    /// key column declared exactly `INTEGER`.
    fn rowid_alias<'t>(&self, table: &'t Table) -> Result<Option<&'t str>> {
        if let Some(c) = self.identity_column(table)? {
            return Ok(Some(c));
        }
        Ok(match table.primary_key.as_ref().map(|pk| pk.columns.as_slice()) {
            Some([c])
                if table
                    .columns
                    .get(c)
                    .is_some_and(|col| self.render_type(&col.ty).eq_ignore_ascii_case("INTEGER")) =>
            {
                Some(table.columns[c].name.as_str())
            }
            _ => None,
        })
    }

    pub fn new(version: Version) -> Result<Self> {
        if version < MIN_VERSION {
            return Err(Error::UnsupportedVersion {
                dialect: "sqlite",
                version: version.to_string(),
                minimum: MIN_VERSION.to_string(),
            });
        }
        Ok(SqliteDialect { version })
    }

    /// The version of the SQLite library compiled into ruin.
    pub fn bundled_version() -> Version {
        Version::parse(rusqlite::version()).expect("rusqlite reports a numeric version")
    }

    fn supports(&self, feature: Feature) -> bool {
        FEATURES.supports(feature, self.version)
    }
}

impl Default for SqliteDialect {
    fn default() -> Self {
        SqliteDialect { version: Self::bundled_version() }
    }
}

/// SQLite's storage classes. Columns are stored by affinity, not declared type, so two declared
/// types with the same affinity are physically identical.
#[derive(Debug, PartialEq, Eq)]
enum Affinity {
    Integer,
    Text,
    Blob,
    Real,
    Numeric,
}

/// Affinity rules from <https://www.sqlite.org/datatype3.html#determination_of_column_affinity>.
fn affinity(declared: &str) -> Affinity {
    let t = declared.to_ascii_uppercase();
    if t.contains("INT") {
        Affinity::Integer
    } else if t.contains("CHAR") || t.contains("CLOB") || t.contains("TEXT") {
        Affinity::Text
    } else if t.contains("BLOB") || t.is_empty() {
        Affinity::Blob
    } else if t.contains("REAL") || t.contains("FLOA") || t.contains("DOUB") {
        Affinity::Real
    } else {
        Affinity::Numeric
    }
}

impl SqlWriter for SqliteDialect {
    fn foreign_triggers(&self, table: &str, allowed: &[String]) -> String {
        format!(
            "SELECT count(*) FROM sqlite_master WHERE type = 'trigger' AND tbl_name = {} AND name NOT IN ({})",
            self.quote_literal(table),
            self.name_list(allowed)
        )
    }

    /// As the column would store and compare it. A numeric column's affinity turns text that is
    /// an integer (`'01'`, `' 1'`) into that integer and leaves everything else as it is (a table
    /// that isn't STRICT stores 1.5 and `'abc'` in an INTEGER column unchanged; 1.0 and 1 compare
    /// equal anyway), so only that text is converted: a plain CAST would truncate and report
    /// duplicates the unique index accepts. A new column compares text with BINARY (an
    /// expression keeps its source column's collation, NOCASE say).
    fn key_value(&self, expr: &str, target: &Column) -> String {
        match &target.ty {
            LogicalType::Int { .. } | LogicalType::Decimal { .. } | LogicalType::Float { .. } => {
                // At most one sign, then 1 to 18 digits (within a 64-bit integer); anything else
                // is left as it is.
                let t = format!("trim(({expr}))");
                let digits =
                    format!("(CASE WHEN substr({t}, 1, 1) IN ('+', '-') THEN substr({t}, 2) ELSE {t} END)");
                format!(
                    "(CASE WHEN typeof(({expr})) = 'text' AND length({digits}) BETWEEN 1 AND 18 \
                     AND {digits} NOT GLOB '*[^0-9]*' THEN CAST({t} AS INTEGER) ELSE ({expr}) END)"
                )
            }
            LogicalType::Text | LogicalType::Varchar { .. } | LogicalType::Char { .. } => {
                format!("({expr}) COLLATE BINARY")
            }
            _ => format!("({expr})"),
        }
    }

    /// SQLite has no `CREATE OR REPLACE VIEW`: the view is dropped and created, inside the plan's
    /// single transaction, so no reader sees it missing.
    fn replace_view(&self, view: &ruin_core::View) -> Vec<String> {
        vec![self.drop_view(view), self.create_view(view)]
    }

    /// Views are read-only: writes through a compatibility view go through `INSTEAD OF`
    /// triggers writing the table, which find the row by its primary key (see
    /// `docs/design/table-replaces.md`). Dropping the view drops them.
    fn create_compat_view(&self, view: &ruin_core::View) -> Vec<String> {
        let mut out = vec![self.create_view(view)];
        let Some(compat) = &view.compat else { return out };
        let q = |s: &str| self.quote_ident(s);
        let written: Vec<&ruin_core::table_replaces::CompatColumn> =
            compat.columns.iter().filter(|c| !c.generated).collect();
        let trigger =
            |suffix: &str| q(&format!("{}_{suffix}", ruin_core::table_replaces::compat_name(&view.name)));
        let (name, table) = (q(&view.name), q(&compat.table));
        let key =
            compat.key.iter().map(|k| format!("{} = OLD.{}", q(k), q(k))).collect::<Vec<_>>().join(" AND ");
        // An omitted column arrives as NULL: a NOT NULL column with a default gets it.
        let values: Vec<String> = written
            .iter()
            .map(|c| match &c.default {
                Some(d) if !c.nullable => format!("coalesce(NEW.{}, {d})", q(&c.name)),
                _ => format!("NEW.{}", q(&c.name)),
            })
            .collect();
        out.push(format!(
            "CREATE TRIGGER {} INSTEAD OF INSERT ON {name} BEGIN INSERT INTO {table} ({}) VALUES ({}); END",
            trigger("ins"),
            written.iter().map(|c| q(&c.name)).collect::<Vec<_>>().join(", "),
            values.join(", ")
        ));
        out.push(format!(
            "CREATE TRIGGER {} INSTEAD OF UPDATE ON {name} BEGIN UPDATE {table} SET {} WHERE {key}; END",
            trigger("upd"),
            written
                .iter()
                .map(|c| format!("{} = NEW.{}", q(&c.name), q(&c.name)))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        out.push(format!(
            "CREATE TRIGGER {} INSTEAD OF DELETE ON {name} BEGIN DELETE FROM {table} WHERE {key}; END",
            trigger("del")
        ));
        out
    }

    fn replace_compat_view(&self, view: &ruin_core::View) -> Vec<String> {
        let mut out = vec![self.drop_view(view)];
        out.extend(self.create_compat_view(view));
        out
    }

    fn render_type(&self, ty: &LogicalType) -> String {
        match ty {
            LogicalType::Int { bits: 16 } => "SMALLINT".into(),
            LogicalType::Int { bits: 64 } => "BIGINT".into(),
            LogicalType::Int { .. } => "INTEGER".into(),
            LogicalType::Float { bits: 32 } => "REAL".into(),
            LogicalType::Float { .. } => "DOUBLE".into(),
            LogicalType::Decimal { precision: Some(p), scale: Some(s) } => format!("DECIMAL({p}, {s})"),
            LogicalType::Decimal { precision: Some(p), scale: None } => format!("DECIMAL({p})"),
            LogicalType::Decimal { .. } => "DECIMAL".into(),
            LogicalType::Varchar { len: Some(n) } => format!("VARCHAR({n})"),
            LogicalType::Varchar { len: None } => "VARCHAR".into(),
            LogicalType::Char { len: Some(n) } => format!("CHAR({n})"),
            LogicalType::Char { len: None } => "CHAR".into(),
            LogicalType::Text => "TEXT".into(),
            LogicalType::Bool => "BOOLEAN".into(),
            LogicalType::Bytes => "BLOB".into(),
            LogicalType::Date => "DATE".into(),
            LogicalType::Time => "TIME".into(),
            LogicalType::Timestamp { tz: false } => "TIMESTAMP".into(),
            LogicalType::Timestamp { tz: true } => "TIMESTAMPTZ".into(),
            LogicalType::Uuid => "UUID".into(),
            LogicalType::Json => "JSON".into(),
            // No enum type: stored as text (and not enforced).
            LogicalType::Enum { .. } => "TEXT".into(),
            LogicalType::Native(s) => s.clone(),
        }
    }

    /// Every ordinary table has a rowid; WITHOUT ROWID tables always have a primary key.
    fn row_locator(&self) -> Option<&'static str> {
        Some("rowid")
    }

    /// An update keeps a row's rowid.
    fn stable_row_id(&self) -> Option<&'static str> {
        Some("rowid")
    }

    /// Batched changes always walk the rowid (the table's own b-tree key, the primary key itself
    /// for an `INTEGER PRIMARY KEY`): a declared key may hold NULLs (SQLite allows them outside
    /// `INTEGER PRIMARY KEY`) or values that do not read back as text (BLOBs). Every table ruin
    /// manages has a rowid (`WITHOUT ROWID` is refused).
    fn walk_key(&self, _key: &[ruin_core::steps::KeyColumn]) -> Option<Vec<ruin_core::steps::KeyColumn>> {
        Some(vec![ruin_core::steps::KeyColumn {
            name: "rowid".into(),
            numeric: true,
            hex: false,
            locator: true,
            foreign: false,
        }])
    }

    /// No statistics to read: counted (SQLite counts a table quickly, from its smallest index).
    fn estimate_rows(&self, table: &str) -> Option<String> {
        Some(format!("SELECT count(*) FROM {}", self.quote_ident(table)))
    }

    /// Expression defaults must be parenthesised; literals and the time keywords must not be.
    fn default_clause(&self, expr: &str) -> String {
        if is_constant_default(expr) || is_time_keyword(expr) {
            format!("DEFAULT {expr}")
        } else {
            format!("DEFAULT ({expr})")
        }
    }

    /// An identity column must be SQLite's rowid alias: a lone `INTEGER PRIMARY KEY`, declared
    /// inline.
    fn create_table(&self, table: &Table, name: &str) -> Result<String> {
        let rowid = self.identity_column(table)?;

        let mut lines: Vec<String> = table
            .columns
            .values()
            .map(|c| {
                if rowid == Some(c.name.as_str()) {
                    format!("{} INTEGER PRIMARY KEY AUTOINCREMENT", self.quote_ident(&c.name))
                } else {
                    self.column_def(c)
                }
            })
            .collect();
        if let (Some(pk), None) = (&table.primary_key, rowid) {
            lines.push(format!("PRIMARY KEY ({})", self.quote_list(&pk.columns)));
        }
        for unique in table.uniques.values() {
            lines.push(self.unique_clause(unique));
        }
        for fk in &table.foreign_keys {
            lines.push(self.foreign_key_clause(&table.name, fk));
        }
        for check in table.checks.values() {
            lines.push(self.check_clause(check));
        }
        Ok(format!("CREATE TABLE {} (\n  {}\n)", self.quote_ident(name), lines.join(",\n  ")))
    }
}

impl Dialect for SqliteDialect {
    /// The conversion the column's affinity makes when it stores a value, written as an
    /// expression, so the stand-in shows as the column does once the view reads it (`250.0` from
    /// `price * 100` would show as `250` from an INTEGER column). A plain `CAST` would narrow: to
    /// INTEGER it truncates `2.5`, which an INTEGER column keeps, and to REAL or INTEGER it turns
    /// `'abc'` into 0. So each step converts only what the affinity converts: a comparison with
    /// a cast applies the same numeric conversion to text (`v = CAST(v AS INTEGER)` holds for
    /// `250.0`, `'250'` and `' 250 '`, not `2.5` or `'12abc'`). INTEGER and NUMERIC affinity keep
    /// integers and turn numeric text and whole reals into integers, other numbers into reals;
    /// REAL turns numbers and numeric text into reals; TEXT turns numbers into text. BLOB (none)
    /// converts nothing: bare. The stand-in is evaluated more than once. See
    /// docs/design/view-switching.md.
    fn view_cast(&self, expr: &str, ty: &LogicalType, _collation: Option<&str>) -> Option<String> {
        let v = expr;
        Some(match affinity(&self.render_type(ty)) {
            Affinity::Integer | Affinity::Numeric => format!(
                "CASE WHEN {v} = CAST({v} AS INTEGER) THEN CAST({v} AS INTEGER) \
                 WHEN {v} = CAST({v} AS REAL) THEN CASE WHEN CAST({v} AS REAL) = CAST(CAST({v} AS REAL) AS INTEGER) \
                 THEN CAST(CAST({v} AS REAL) AS INTEGER) ELSE CAST({v} AS REAL) END ELSE {v} END"
            ),
            Affinity::Real => format!(
                "CASE WHEN typeof({v}) IN ('integer', 'real') OR {v} = CAST({v} AS NUMERIC) THEN CAST({v} AS REAL) \
                 ELSE {v} END"
            ),
            Affinity::Text => {
                format!("CASE WHEN typeof({v}) IN ('integer', 'real') THEN CAST({v} AS TEXT) ELSE {v} END")
            }
            Affinity::Blob => return None,
        })
    }

    fn supports_virtual_tables(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        "sqlite"
    }

    fn version(&self) -> Version {
        self.version
    }

    /// Indexes share the schema-wide namespace of tables and views; names are case-insensitive;
    /// no length limit.
    fn rules(&self) -> ruin_core::validate::Rules {
        ruin_core::validate::Rules {
            index_names_schema_wide: true,
            case_insensitive_names: true,
            empty_tables: false,
            ..Default::default()
        }
    }

    /// Expression keys, partial indexes, descending keys and per-key collations.
    fn index_support(&self) -> ruin_core::indexes::IndexSupport {
        ruin_core::indexes::IndexSupport {
            expressions: true,
            predicate: true,
            desc: true,
            collation: true,
            ..ruin_core::indexes::IndexSupport::PLAIN
        }
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            transactional_ddl: true,
            concurrent_index: false,
            native_enums: false,
            rename_rewrites_checks: true,
            rename_constraint: false,
            validate_constraints_separately: false,
            locks_up_front: false,
            roles: false,
            grants_follow_objects: false,
        }
    }

    /// A rebuild copies a generated column's values into the plain column it becomes.
    fn keeps_values_turning_plain(&self, _column: &Column) -> bool {
        true
    }

    fn validate_schema(&self, schema: &Schema) -> Result<()> {
        if !self.supports(Feature::GeneratedColumns)
            && let Some((t, c)) = schema
                .tables
                .values()
                .flat_map(|t| t.columns.values().map(move |c| (t, c)))
                .find(|(_, c)| c.is_generated())
        {
            return Err(Error::Schema(format!(
                "{}.{}: generated columns need SQLite 3.31 or later (this is {})",
                t.name, c.name, self.version
            )));
        }
        Ok(())
    }

    fn parse_native_type(&self, native: &str) -> LogicalType {
        let (base, args) = split_type_name(native);
        match lookup_alias(ALIASES, &base) {
            Some(family) => family.with_args(&args),
            None => LogicalType::Native(native.trim().to_string()),
        }
    }

    fn types_equivalent(&self, a: &LogicalType, b: &LogicalType) -> bool {
        affinity(&self.render_type(a)) == affinity(&self.render_type(b))
    }

    fn unconverted_values(&self) -> &'static str {
        "SQLite keeps a value that does not convert as it is (a column's type is only an affinity)"
    }

    /// SQLite never refuses a value: a column's type is an affinity, and a rebuild copying a value
    /// that doesn't convert to INTEGER keeps it as it is (`'v1'` stays text, `3.5` stays real).
    /// The test is what the copy stores: an integer, a real with no fraction, or text that reads
    /// as an integer (`' 12 '`, `'007'`, `'1e3'`; compared with NUMERIC affinity, `'12abc'`
    /// doesn't). Other target affinities aren't tested.
    fn cast_fails(&self, column: &str, from: &LogicalType, to: &LogicalType) -> Option<String> {
        if affinity(&self.render_type(to)) != Affinity::Integer
            || affinity(&self.render_type(from)) == Affinity::Integer
        {
            return None;
        }
        Some(format!(
            "NOT (CASE typeof({column}) WHEN 'integer' THEN 1 WHEN 'real' THEN {column} = CAST({column} AS INTEGER) \
             ELSE {column} = CAST({column} AS NUMERIC) AND typeof(CAST({column} AS NUMERIC)) = 'integer' END)"
        ))
    }

    fn normalize_default(&self, expr: &str) -> String {
        let mut s = expr.trim();
        while let Some(inner) = s.strip_prefix('(').and_then(|r| r.strip_suffix(')')) {
            s = inner.trim();
        }
        s.to_string()
    }

    fn supports_in_place(&self, op: &LogicalOp, current: &Schema) -> bool {
        match op {
            LogicalOp::CreateTable { .. }
            | LogicalOp::DropTable { .. }
            | LogicalOp::CreateIndex { .. }
            | LogicalOp::DropIndex { .. }
            | LogicalOp::RenameTable { .. }
            | LogicalOp::RenameToView { .. }
            | LogicalOp::RenameFromView { .. }
            | LogicalOp::FinishSwap { .. }
            | LogicalOp::RenameColumn { .. }
            | LogicalOp::CreateView { .. }
            | LogicalOp::DropView { .. }
            | LogicalOp::ReplaceView { .. }
            | LogicalOp::CreateVirtualTable { .. }
            | LogicalOp::DropVirtualTable { .. }
            | LogicalOp::RebuildTable { .. }
            | LogicalOp::Backfill { .. }
            | LogicalOp::CopyAcross { .. }
            | LogicalOp::VerifyFilled { .. }
            | LogicalOp::VerifyEvaluates { .. }
            | LogicalOp::CreateSync { .. }
            | LogicalOp::DropSync { .. }
            | LogicalOp::InsertRow { .. }
            | LogicalOp::UpdateRow { .. }
            | LogicalOp::DeleteRow { .. }
            | LogicalOp::RunStep { .. }
            | LogicalOp::VerifyStep { .. }
            | LogicalOp::RewriteValues { .. }
            | LogicalOp::CopyRows { .. }
            | LogicalOp::CopyGaps { .. }
            | LogicalOp::VerifyCopied { .. }
            | LogicalOp::CheckRebuild { .. }
            | LogicalOp::SwapTables { .. }
            | LogicalOp::ValidateForeignKeys { .. }
            | LogicalOp::ForgetCopy { .. }
            | LogicalOp::ForgetSwap { .. } => true,
            // Never planned: SQLite has no native enums.
            LogicalOp::CreateEnum { .. }
            | LogicalOp::DropEnum { .. }
            | LogicalOp::AddEnumValue { .. }
            | LogicalOp::RecreateEnum { .. }
            | LogicalOp::RenameEnumValue { .. } => true,
            // Never planned: SQLite has no roles.
            LogicalOp::CreateRole { .. }
            | LogicalOp::AdoptRole { .. }
            | LogicalOp::AlterRole { .. }
            | LogicalOp::DropRole { .. }
            | LogicalOp::ReleaseRole { .. }
            | LogicalOp::GrantPrivileges { .. }
            | LogicalOp::RevokePrivileges { .. } => true,
            // https://www.sqlite.org/lang_altertable.html#altertabaddcol
            // A virtual generated column can be added in place; a stored one can't ("cannot add a
            // STORED column").
            LogicalOp::AddColumn { column, .. } if column.is_generated() => !column.is_stored_generated(),
            LogicalOp::AddColumn { column, .. } => {
                !column.identity
                    && (column.nullable || column.default.is_some())
                    && column.default.as_deref().is_none_or(is_constant_default)
            }
            LogicalOp::DropColumn { table, column } => {
                self.supports(Feature::DropColumn) && column_is_droppable(current, table, &column.name)
            }
            LogicalOp::AlterColumn { .. }
            | LogicalOp::SetPrimaryKey { .. }
            | LogicalOp::AddForeignKey { .. }
            | LogicalOp::DropForeignKey { .. }
            | LogicalOp::RenameForeignKey { .. }
            | LogicalOp::AddCheck { .. }
            | LogicalOp::DropCheck { .. }
            | LogicalOp::ReplaceCheck { .. }
            | LogicalOp::AddUnique { .. }
            | LogicalOp::DropUnique { .. } => false,
        }
    }

    /// Every write takes the database's write lock, held until the plan's single transaction
    /// commits (<https://www.sqlite.org/lockingv3.html>, <https://www.sqlite.org/wal.html>); what
    /// differs is how long each statement takes. `DROP COLUMN` rewrites every row
    /// (<https://www.sqlite.org/lang_altertable.html#altertabdropcol>). Tables the plan creates
    /// need no mention (see `Dialect::lower`), and neither do reference rows (a row each).
    fn locks(&self, op: &LogicalOp) -> Vec<Lock> {
        use Duration::{Brief, Build, Rewrite, Rows, Scan};
        let duration = match op {
            LogicalOp::DropColumn { .. } | LogicalOp::RebuildTable { .. } => Rewrite,
            LogicalOp::CreateIndex { .. } => Build,
            LogicalOp::Backfill { .. } | LogicalOp::RewriteValues { .. } | LogicalOp::CopyAcross { .. } => {
                Rows
            }
            LogicalOp::RunStep { step, .. }
                if matches!(step.action, ruin_core::steps::Action::Set { .. }) =>
            {
                Rows
            }
            LogicalOp::VerifyFilled { .. } | LogicalOp::VerifyEvaluates { .. } => Scan,
            LogicalOp::DropTable { .. }
            | LogicalOp::RenameTable { .. }
            | LogicalOp::RenameColumn { .. }
            | LogicalOp::AddColumn { .. }
            | LogicalOp::DropIndex { .. }
            | LogicalOp::DropView { .. }
            | LogicalOp::ReplaceView { .. }
            | LogicalOp::CreateSync { .. }
            | LogicalOp::DropSync { .. } => Brief,
            _ => return Vec::new(),
        };
        let table = match op {
            LogicalOp::RenameTable { from, .. } => from.as_str(),
            other => other.table_name(),
        };
        vec![write_lock(table, duration)]
    }

    fn explain_lowering(&self, op: &LogicalOp) -> Option<String> {
        match op {
            LogicalOp::RewriteValues { .. } => Some(
                "the column's check is suspended while the rows are rewritten (inside the plan's transaction); a \
                 rebuild that changes the check copies the rewritten rows and checks every one"
                    .into(),
            ),
            _ => None,
        }
    }

    /// The write lock, for the whole apply (see `SqliteDatabase::lock_apply`).
    fn apply_lock(&self) -> Option<ruin_core::dialect::ApplyLock> {
        Some(ruin_core::dialect::ApplyLock {
            mode: "write lock",
            on: "the database",
            whole_apply: false,
            blocks: Blocks::Writes,
        })
    }

    fn lock_note(&self) -> Option<&'static str> {
        Some(
            "SQLite applies the plan in one transaction holding the database's write lock: other \
             connections' writes wait (up to their busy timeout) until it commits. In WAL mode \
             reads continue throughout; in rollback-journal mode they wait while SQLite writes to \
             the database file (at commit, or earlier when the changes outgrow its page cache, as \
             a large copy does).",
        )
    }

    fn lower_op(&self, op: &LogicalOp) -> Result<Vec<Statement>> {
        if let LogicalOp::CreateSync { sync } = op {
            return Ok(self
                .create_sync(sync)?
                .into_iter()
                .map(|sql| Statement::from(sql).locks(self.locks(op)))
                .collect());
        }
        if let LogicalOp::DropSync { sync } = op {
            return Ok(SYNC_SUFFIXES
                .iter()
                .map(|suffix| {
                    Statement::from(format!(
                        "DROP TRIGGER IF EXISTS {}",
                        self.quote_ident(&format!("{}{suffix}", sync.name))
                    ))
                    .locks(self.locks(op))
                })
                .collect());
        }
        // An enum value rename's rewrite runs while the column's check may still refuse the new
        // value (a one-shot rename: the rebuild that changes the check comes after, and copies
        // the rewritten rows, checking them). The check is suspended around the rewrite only,
        // inside the plan's transaction.
        if let LogicalOp::RewriteValues { .. } = op {
            let mut stmts = vec![Statement::from("PRAGMA ignore_check_constraints = ON".to_string())];
            stmts.extend(
                lower_standard(self, op)?.into_iter().map(|s| Statement { transactional: true, ..s }),
            );
            stmts.push(Statement::from("PRAGMA ignore_check_constraints = OFF".to_string()));
            return Ok(stmts);
        }
        if let LogicalOp::SwapTables { swap } = op {
            return self.swap_tables(swap);
        }
        if let LogicalOp::CheckRebuild {
            table,
            feature,
            check: ruin_core::table_copy::RebuildCheck::Carried { .. },
        } = op
        {
            // The rebuild drops the user's own triggers with the table's name: refused.
            return Ok(vec![Statement {
                sql: format!(
                    "SELECT count(*) FROM sqlite_master WHERE type = 'trigger' AND tbl_name = {} AND name NOT GLOB \
                     '_ruin_*'",
                    self.quote_literal(table)
                ),
                transactional: true,
                kind: ruin_core::StepKind::Check {
                    expect: "0".into(),
                    message: format!(
                        "table {table} has triggers ruin doesn't manage, which the rebuild (feature {feature}) would \
                         leave on the old table; drop them first, and create them again after the swap"
                    ),
                },
                locks: Vec::new(),
            }]);
        }
        let LogicalOp::RebuildTable { from, to } = op else {
            let mut stmts = lower_standard(self, op)?;
            // Everything, batches included, runs in the plan's single transaction (see
            // SqliteDatabase::execute), so say so.
            for stmt in &mut stmts {
                stmt.transactional = true;
            }
            return Ok(stmts);
        };
        // https://www.sqlite.org/lang_altertable.html#otheralter
        let tmp = format!("{REBUILD_PREFIX}{}", to.name);
        let brief = |sql: String| Statement::from(sql).lock(write_lock(&to.name, Duration::Brief));
        let mut sql = vec![brief(self.create_table(to, &tmp)?)];
        // Generated columns are computed as the rows go in (an insert can't give them). A
        // generated column turning plain is copied: it keeps its values.
        let shared: Vec<String> = to
            .columns
            .values()
            .filter(|c| !c.is_generated() && from.columns.contains_key(&c.name))
            .map(|c| c.name.clone())
            .collect();
        if !shared.is_empty() {
            // Rows keep their rowids: an FTS5 external-content index, or the application, may
            // hold them. Where the new table's key is the rowid itself, the key carries it.
            let mut cols = self.quote_list(&shared);
            if self.rowid_alias(to)?.is_none() {
                cols = format!("rowid, {cols}");
            }
            sql.push(
                Statement::from(format!(
                    "INSERT INTO {} ({cols}) SELECT {cols} FROM {}",
                    self.quote_ident(&tmp),
                    self.quote_ident(&from.name)
                ))
                .lock(write_lock(&to.name, Duration::Rewrite)),
            );
        }
        sql.push(brief(self.drop_table(&from.name)));
        sql.push(brief(format!(
            "ALTER TABLE {} RENAME TO {}",
            self.quote_ident(&tmp),
            self.quote_ident(&to.name)
        )));
        for index in to.indexes.values() {
            sql.push(
                Statement::from(self.create_index(&to.name, index))
                    .lock(write_lock(&to.name, Duration::Build)),
            );
        }
        // Dropping the old table dropped the user's triggers on it; re-create them as stored
        // (the optimizer refuses rebuilds where that SQL may no longer fit).
        sql.extend(from.triggers.values().cloned().map(brief));
        Ok(sql)
    }
}

impl SqliteDialect {
    /// A table rebuild's swap at contract (see `ruin_core::table_copy`): SQLite's table rebuild,
    /// in the plan's transaction, keeping the old table as `_ruin_old_<table>` (without its
    /// indexes, whose names the new table takes). Renamed with `legacy_alter_table` on, so the
    /// foreign keys, views and triggers naming the table keep naming it, and read the new one.
    /// Swapping back drops the new table and renames the old one back (losing the writes since).
    fn swap_tables(&self, swap: &ruin_core::table_copy::Swap) -> Result<Vec<Statement>> {
        let q = |c: &str| self.quote_ident(c);
        let brief = |sql: String| Statement::from(sql).lock(write_lock(&swap.table, Duration::Brief));
        let legacy = |on: bool| {
            Statement::from(format!("PRAGMA legacy_alter_table = {}", if on { "ON" } else { "OFF" }))
        };
        let mut sql = Vec::new();
        if swap.back {
            sql.push(brief(self.drop_table(&swap.table)));
            sql.push(legacy(true));
            sql.push(brief(format!("ALTER TABLE {} RENAME TO {}", q(&swap.old), q(&swap.table))));
            sql.push(legacy(false));
            return Ok(sql);
        }
        let Some(to) = &swap.incoming else {
            return Err(ruin_core::Error::Schema(format!(
                "internal: swap of {} without its new shape",
                swap.table
            )));
        };
        let tmp = format!("{REBUILD_PREFIX}{}", to.name);
        sql.push(brief(self.create_table(to, &tmp)?));
        let shared: Vec<String> =
            to.columns.values().filter(|c| !c.is_generated()).map(|c| c.name.clone()).collect();
        let mut cols = self.quote_list(&shared);
        if self.rowid_alias(to)?.is_none() {
            cols = format!("rowid, {cols}");
        }
        sql.push(
            Statement::from(format!(
                "INSERT INTO {} ({cols}) SELECT {cols} FROM {}",
                q(&tmp),
                q(&swap.table)
            ))
            .lock(write_lock(&swap.table, Duration::Rewrite)),
        );
        for index in &swap.outgoing_indexes {
            sql.push(brief(format!("DROP INDEX {}", q(index))));
        }
        sql.push(legacy(true));
        sql.push(brief(format!("ALTER TABLE {} RENAME TO {}", q(&swap.table), q(&swap.old))));
        sql.push(brief(format!("ALTER TABLE {} RENAME TO {}", q(&tmp), q(&swap.table))));
        sql.push(legacy(false));
        // An AUTOINCREMENT key goes on past the old table's sequence: ids handed out and then
        // deleted aren't reused.
        if to.columns.values().any(|c| c.identity) {
            let (t, o) = (self.quote_literal(&swap.table), self.quote_literal(&swap.old));
            sql.push(brief(format!(
                "UPDATE sqlite_sequence SET seq = (SELECT max(seq) FROM sqlite_sequence WHERE name IN ({t}, {o})) \
                 WHERE name = {t}"
            )));
            sql.push(brief(format!(
                "INSERT INTO sqlite_sequence (name, seq) SELECT {t}, seq FROM sqlite_sequence WHERE name = {o} AND \
                 NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = {t})"
            )));
        }
        for index in to.indexes.values() {
            sql.push(
                Statement::from(self.create_index(&to.name, index))
                    .lock(write_lock(&to.name, Duration::Build)),
            );
        }
        // No copy triggers name the feature here: `feature finish` reads it from this record.
        sql.push(Statement::from(self.meta_ddl()));
        sql.push(Statement::from(self.meta_upsert(
            &self.quote_literal(&ruin_core::table_copy::feature_key(&swap.table)),
            &self.quote_literal(&swap.feature),
        )));
        Ok(sql)
    }
}

/// SQLite's database-wide write lock, taken by a statement working on `table`.
fn write_lock(table: &str, duration: Duration) -> Lock {
    Lock::database(table, "write lock", Blocks::Writes, duration)
}

/// SQLite needs one trigger per event; each sync trigger is up to three, named with these.
pub(crate) const SYNC_SUFFIXES: [&str; 3] = ["_ins", "_fwd", "_rev"];

impl SqliteDialect {
    /// `BEFORE` triggers cannot modify the row in SQLite, so these are `AFTER` triggers that
    /// update it, guarded by `WHEN` so each fires only on the change it handles (and SQLite does
    /// not re-fire triggers from within triggers by default).
    fn create_sync(&self, sync: &SyncTrigger) -> Result<Vec<String>> {
        let q = |c: &str| self.quote_ident(c);
        // An enum value rename's trigger (see `ruin_core::enum_renames`): a row written with the
        // old value is updated to the new one (on insert, and on an update of the column).
        if let Some(rewrite) = &sync.rewrite {
            let t = q(&sync.table);
            let col = q(&sync.column);
            let row = if sync.key.is_empty() {
                "rowid = NEW.rowid".to_string()
            } else {
                sync.key.iter().map(|k| format!("{0} = NEW.{0}", q(k))).collect::<Vec<_>>().join(" AND ")
            };
            let olds: Vec<String> = rewrite.values.iter().map(|(old, _)| self.quote_literal(old)).collect();
            let cases: Vec<String> = rewrite
                .values
                .iter()
                .map(|(old, new)| {
                    format!("WHEN {} THEN {}", self.quote_literal(old), self.quote_literal(new))
                })
                .collect();
            let update =
                format!("UPDATE {t} SET {col} = CASE {col} {} ELSE {col} END WHERE {row};", cases.join(" "));
            let when = format!("NEW.{col} IN ({})", olds.join(", "));
            let name = |suffix: &str| q(&format!("{}{suffix}", sync.name));
            return Ok(vec![
                format!("CREATE TRIGGER {} AFTER INSERT ON {t} WHEN {when} BEGIN {update} END", name("_ins")),
                format!(
                    "CREATE TRIGGER {} AFTER UPDATE OF {col} ON {t} WHEN {when} BEGIN {update} END",
                    name("_fwd")
                ),
            ]);
        }
        if let Some(link) = &sync.link {
            return Ok(self.create_link_sync(sync, link));
        }
        if let Some(group) = &sync.group {
            return self.create_group_sync(sync, group);
        }
        let Some(source) = &sync.source else {
            return Err(Error::Schema(format!("{}: sync trigger without a source", sync.name)));
        };
        let in_row = |s: &BackfillSource| match s {
            BackfillSource::Column(c) => q(c),
            BackfillSource::Sql(e) => format!("({e})"),
        };
        let on_new = |s: &BackfillSource| -> Result<String> {
            match s {
                BackfillSource::Column(c) => Ok(format!("NEW.{}", q(c))),
                BackfillSource::Sql(e) => qualify_columns(e, &sync.table, "NEW", &sync.columns)
                    .map(|e| format!("({e})"))
                    .ok_or_else(|| {
                        Error::Schema(format!("{}: cannot parse backfill expression `{e}`", sync.name))
                    }),
            }
        };
        let t = q(&sync.table);
        let new = q(&sync.column);
        let row = if sync.key.is_empty() {
            "rowid = NEW.rowid".to_string()
        } else {
            sync.key.iter().map(|k| format!("{0} = NEW.{0}", q(k))).collect::<Vec<_>>().join(" AND ")
        };
        let name = |suffix: &str| q(&format!("{}{suffix}", sync.name));
        let value = in_row(source);

        // On insert, one rule per pair (#27): a value in the new column came from the new version
        // (it has no default until contract), so it is mirrored to the old one; otherwise the old
        // value is copied; if both are unset, the new column's declared default (`sync.default`) applies
        // to both.
        // `NEW` keeps the inserted values throughout, so each statement sees which case it is.
        let mut body = Vec::new();
        let fill = match &sync.default {
            Some(default) => format!("coalesce({value}, {default})"),
            None => value.clone(),
        };
        if let Some(rev) = &sync.reverse {
            let target = q(&rev.column);
            body.push(format!(
                "UPDATE {t} SET {target} = {} WHERE {row} AND NEW.{new} IS NOT NULL;",
                in_row(&rev.value)
            ));
        }
        body.push(format!("UPDATE {t} SET {new} = {fill} WHERE {row} AND NEW.{new} IS NULL;"));
        if let (Some(rev), Some(_)) = (&sync.reverse, &sync.default) {
            body.push(format!(
                "UPDATE {t} SET {} = {} WHERE {row} AND NEW.{new} IS NULL AND {} IS NULL;",
                q(&rev.column),
                in_row(&rev.value),
                on_new(source)?
            ));
        }
        let when = if sync.reverse.is_some() { String::new() } else { format!(" WHEN NEW.{new} IS NULL") };
        let mut sql = vec![format!(
            "CREATE TRIGGER {} AFTER INSERT ON {t}{when} BEGIN {} END",
            name("_ins"),
            body.join(" ")
        )];

        let sources = sync.source_columns();
        if !sources.is_empty() {
            let changed: Vec<String> =
                sources.iter().map(|c| format!("NEW.{0} IS NOT OLD.{0}", q(c))).collect();
            let of: Vec<String> = sources.iter().map(|c| q(c)).collect();
            // Not the write-back of the new column (by `_rev` or the insert trigger, which fire
            // this one from inside): with a lossy pair (`cents / 100`) copying it forward again
            // would clobber the new column's value. An old-version write of exactly that value
            // is left alone too, which changes nothing it reads.
            let echo = match &sync.reverse {
                Some(rev) => format!(" AND NEW.{} IS NOT {}", q(&rev.column), on_new(&rev.value)?),
                None => String::new(),
            };
            sql.push(format!(
                "CREATE TRIGGER {} AFTER UPDATE OF {} ON {t} WHEN ({}) AND NEW.{new} IS OLD.{new}{echo} \
                 BEGIN UPDATE {t} SET {new} = {value} WHERE {row}; END",
                name("_fwd"),
                of.join(", "),
                changed.join(" OR ")
            ));
        }
        if let Some(rev) = &sync.reverse {
            let target = q(&rev.column);
            // Only an independent change: the backfill's own writes match the source.
            sql.push(format!(
                "CREATE TRIGGER {} AFTER UPDATE OF {new} ON {t} \
                 WHEN NEW.{new} IS NOT OLD.{new} AND NEW.{target} IS OLD.{target} AND NEW.{new} IS NOT {} \
                 BEGIN UPDATE {t} SET {target} = {} WHERE {row}; END",
                name("_rev"),
                on_new(source)?,
                in_row(&rev.value)
            ));
        }
        Ok(sql)
    }
}

impl SqliteDialect {
    /// A column group's triggers (a split or merge, see `ruin_core::schema::SyncGroup`): `AFTER`
    /// triggers updating the row, each `UPDATE` setting a whole side in one `SET` (evaluated
    /// against the row before it, so the assignments are simultaneous).
    ///
    /// - `_ins`: one `UPDATE` per insert rule, each guarded by its condition on `NEW`, which
    ///   keeps the inserted values throughout, so exactly one applies.
    /// - `_fwd` (`AFTER UPDATE OF` the columns `using` reads): the new side follows a change the
    ///   new side didn't share; skipped where every old column is what `reverse` gives for the
    ///   new side already (the forward guard: a write-back by `_ins` or `_rev`, which fire this
    ///   one from inside, must not be copied forward again over a lossy round trip).
    /// - `_rev` (`AFTER UPDATE OF` the new side, with `reverse`): the old side follows a change
    ///   it didn't share, unless the new side is what `using` gives already (the backfill's own
    ///   writes).
    fn create_group_sync(&self, sync: &SyncTrigger, group: &SyncGroup) -> Result<Vec<String>> {
        let q = |c: &str| self.quote_ident(c);
        let in_row = |s: &BackfillSource| match s {
            BackfillSource::Column(c) => q(c),
            BackfillSource::Sql(e) => format!("({e})"),
        };
        let on_new = |s: &BackfillSource| -> Result<String> {
            match s {
                BackfillSource::Column(c) => Ok(format!("NEW.{}", q(c))),
                BackfillSource::Sql(e) => qualify_columns(e, &sync.table, "NEW", &sync.columns)
                    .map(|e| format!("({e})"))
                    .ok_or_else(|| Error::Schema(format!("{}: cannot parse transform `{e}`", sync.name))),
            }
        };
        let t = q(&sync.table);
        let row = if sync.key.is_empty() {
            "rowid = NEW.rowid".to_string()
        } else {
            sync.key.iter().map(|k| format!("{0} = NEW.{0}", q(k))).collect::<Vec<_>>().join(" AND ")
        };
        let name = |suffix: &str| q(&format!("{}{suffix}", sync.name));
        let new = group.new_columns();
        let join = |parts: Vec<String>, sep: &str| parts.join(sep);
        let any_set = |cols: &[String]| {
            join(cols.iter().map(|c| format!("NEW.{} IS NOT NULL", q(c))).collect(), " OR ")
        };
        let none_set =
            |cols: &[String]| join(cols.iter().map(|c| format!("NEW.{} IS NULL", q(c))).collect(), " AND ");
        let changed = |cols: &[String]| {
            join(cols.iter().map(|c| format!("NEW.{0} IS NOT OLD.{0}", q(c))).collect(), " OR ")
        };
        let unchanged = |cols: &[String]| {
            join(cols.iter().map(|c| format!("NEW.{0} IS OLD.{0}", q(c))).collect(), " AND ")
        };
        let set = |pairs: &[(String, BackfillSource)]| {
            join(pairs.iter().map(|(c, v)| format!("{} = {}", q(c), in_row(v))).collect(), ", ")
        };
        let matches = |pairs: &[(String, BackfillSource)]| -> Result<String> {
            Ok(join(
                pairs
                    .iter()
                    .map(|(c, v)| Ok(format!("NEW.{} IS {}", q(c), on_new(v)?)))
                    .collect::<Result<Vec<_>>>()?,
                " AND ",
            ))
        };
        let both = !group.reverse.is_empty();
        let neither = format!("{} AND {}", none_set(&new), none_set(&group.old));

        let mut body = Vec::new();
        if both {
            body.push(format!("UPDATE {t} SET {} WHERE {row} AND ({});", set(&group.reverse), any_set(&new)));
        }
        body.push(format!(
            "UPDATE {t} SET {} WHERE {row} AND {} AND ({});",
            set(&group.forward),
            none_set(&new),
            any_set(&group.old)
        ));
        if !group.defaults.is_empty() {
            let defaults: Vec<String> =
                group.defaults.iter().map(|(c, d)| format!("{} = {d}", q(c))).collect();
            body.push(format!("UPDATE {t} SET {} WHERE {row} AND {neither};", defaults.join(", ")));
            if both {
                body.push(format!("UPDATE {t} SET {} WHERE {row} AND {neither};", set(&group.reverse)));
            }
        }
        let mut sql =
            vec![format!("CREATE TRIGGER {} AFTER INSERT ON {t} BEGIN {} END", name("_ins"), body.join(" "))];

        let sources = sync.group_sources();
        let of: Vec<String> = sources.iter().map(|c| q(c)).collect();
        // The guard only where nothing but the old side changed: a change to another column
        // `using` reads (a `middle`, a lookup's key) is a real change to carry forward.
        let others: Vec<String> = sources.iter().filter(|c| !group.old.contains(c)).cloned().collect();
        let guard = match (both, others.is_empty()) {
            (false, _) => String::new(),
            (true, true) => format!(" AND NOT ({})", matches(&group.reverse)?),
            (true, false) => format!(" AND (NOT ({}) OR {})", matches(&group.reverse)?, changed(&others)),
        };
        sql.push(format!(
            "CREATE TRIGGER {} AFTER UPDATE OF {} ON {t} WHEN ({}) AND {}{guard} BEGIN UPDATE {t} SET {} WHERE {row}; END",
            name("_fwd"),
            of.join(", "),
            changed(&sources),
            unchanged(&new),
            set(&group.forward)
        ));
        if both {
            let of: Vec<String> = new.iter().map(|c| q(c)).collect();
            sql.push(format!(
                "CREATE TRIGGER {} AFTER UPDATE OF {} ON {t} WHEN ({}) AND {} AND NOT ({}) \
                 BEGIN UPDATE {t} SET {} WHERE {row}; END",
                name("_rev"),
                of.join(", "),
                changed(&new),
                unchanged(&group.old),
                matches(&group.forward)?,
                set(&group.reverse)
            ));
        }
        Ok(sql)
    }

    /// A table move's triggers (see `ruin_core::table_moves`): after an insert (`_ins`), or an
    /// update of the moved columns (`_fwd`), the other table's row is updated where it differs
    /// (so its own trigger writing back changes nothing), and into a child table inserted if
    /// missing and there is a value. Into a parent, deleting the child row clears the copies
    /// (`_rev`, the suffix free on a cross-table sync).
    fn create_link_sync(&self, sync: &SyncTrigger, link: &TableLink) -> Vec<String> {
        let q = |c: &str| self.quote_ident(c);
        let (t, to) = (q(&sync.table), q(&link.to));
        let row = |rec: &str| {
            link.key
                .iter()
                .map(|(f, k)| format!("{} = {rec}.{}", q(k), q(f)))
                .collect::<Vec<_>>()
                .join(" AND ")
        };
        let name = |suffix: &str| q(&format!("{}{suffix}", sync.name));
        let sets: Vec<String> =
            link.columns.iter().map(|(f, c)| format!("{} = NEW.{}", q(c), q(f))).collect();
        let differ: Vec<String> =
            link.columns.iter().map(|(f, c)| format!("{} IS NOT NEW.{}", q(c), q(f))).collect();
        let mut write = format!(
            "UPDATE {to} SET {} WHERE {} AND ({});",
            sets.join(", "),
            row("NEW"),
            differ.join(" OR ")
        );
        if link.to_child {
            let cols: Vec<&(String, String)> = link.key.iter().chain(&link.columns).collect();
            let any: Vec<String> =
                link.columns.iter().map(|(f, _)| format!("NEW.{} IS NOT NULL", q(f))).collect();
            write.push_str(&format!(
                " INSERT INTO {to} ({}) SELECT {} WHERE ({}) AND NOT EXISTS (SELECT 1 FROM {to} WHERE {});",
                cols.iter().map(|(_, c)| q(c)).collect::<Vec<_>>().join(", "),
                link.insert_values("NEW", q),
                any.join(" OR "),
                row("NEW")
            ));
        }
        // An insert follows the per-pair rules (#27): the new copy's value wins, else the old
        // copy's, else the new column's declared default; with two-way sync the inserted row is
        // then updated to match. An update carries the change over (`write`).
        let inserted: Vec<(String, String)> = link
            .columns
            .iter()
            .enumerate()
            .map(|(i, (f, c))| {
                let (ours, theirs) = (format!("NEW.{}", q(f)), format!("{to}.{}", q(c)));
                let mut parts = if link.back { vec![ours, theirs] } else { vec![theirs, ours] };
                parts.extend(link.default_of(i).map(str::to_string));
                (q(c), format!("coalesce({})", parts.join(", ")))
            })
            .collect();
        let mut on_insert = format!(
            "UPDATE {to} SET {} WHERE {} AND ({});",
            inserted.iter().map(|(c, v)| format!("{c} = {v}")).collect::<Vec<_>>().join(", "),
            row("NEW"),
            inserted.iter().map(|(c, v)| format!("{to}.{c} IS NOT {v}")).collect::<Vec<_>>().join(" OR ")
        );
        if let Some(missing) = write.find(" INSERT INTO") {
            on_insert.push_str(&write[missing..]);
        }
        if link.both_ways {
            let own = q(&sync.table);
            let matched: Vec<String> =
                link.key.iter().map(|(f, k)| format!("_o.{} = {own}.{}", q(k), q(f))).collect();
            let pulled: Vec<String> = link
                .columns
                .iter()
                .map(|(f, c)| {
                    format!("{} = (SELECT _o.{} FROM {to} AS _o WHERE {})", q(f), q(c), matched.join(" AND "))
                })
                .collect();
            let apart: Vec<String> =
                link.columns.iter().map(|(f, c)| format!("_o.{} IS NOT {own}.{}", q(c), q(f))).collect();
            let this_row: Vec<String> =
                link.key.iter().map(|(f, _)| format!("{0} = NEW.{0}", q(f))).collect();
            on_insert.push_str(&format!(
                " UPDATE {own} SET {} WHERE {} AND EXISTS (SELECT 1 FROM {to} AS _o WHERE {} AND ({}));",
                pulled.join(", "),
                this_row.join(" AND "),
                matched.join(" AND "),
                apart.join(" OR ")
            ));
        }
        let of: Vec<String> = link.columns.iter().map(|(f, _)| q(f)).collect();
        let changed: Vec<String> =
            link.columns.iter().map(|(f, _)| format!("NEW.{0} IS NOT OLD.{0}", q(f))).collect();
        let mut sql = vec![
            format!("CREATE TRIGGER {} AFTER INSERT ON {t} BEGIN {on_insert} END", name("_ins")),
            format!(
                "CREATE TRIGGER {} AFTER UPDATE OF {} ON {t} WHEN {} BEGIN {write} END",
                name("_fwd"),
                of.join(", "),
                changed.join(" OR ")
            ),
        ];
        if !link.to_child {
            let clear: Vec<String> = link.columns.iter().map(|(_, c)| format!("{} = NULL", q(c))).collect();
            let set: Vec<String> =
                link.columns.iter().map(|(_, c)| format!("{} IS NOT NULL", q(c))).collect();
            sql.push(format!(
                "CREATE TRIGGER {} AFTER DELETE ON {t} BEGIN UPDATE {to} SET {} WHERE {} AND ({}); END",
                name("_rev"),
                clear.join(", "),
                row("OLD"),
                set.join(" OR ")
            ));
        }
        sql
    }
}

/// `DROP COLUMN` refuses columns that are part of a key, index or foreign key, on either side.
/// <https://www.sqlite.org/lang_altertable.html#altertabdropcol>
fn column_is_droppable(current: &Schema, table: &str, column: &str) -> bool {
    let Some(t) = current.tables.get(table) else { return false };
    let named = |cols: &[String]| cols.iter().any(|c| c == column);
    let in_pk = t.primary_key.as_ref().is_some_and(|pk| named(&pk.columns));
    let in_index = t.indexes.values().any(|i| named(&i.referenced_columns()));
    let in_fk = t.foreign_keys.iter().any(|fk| named(&fk.columns));
    // "error in table t after drop column: no such column", from a generated column reading it.
    let read_by_generated = t.columns.values().filter_map(|c| c.generated.as_ref()).any(|g| {
        ruin_core::views::referenced_columns(&g.expr).iter().any(|c| c.eq_ignore_ascii_case(column))
    });
    let referenced = current
        .tables
        .values()
        .flat_map(|other| &other.foreign_keys)
        .any(|fk| fk.ref_table == table && named(&fk.ref_columns));
    !(in_pk || in_index || in_fk || referenced || read_by_generated)
}

fn is_time_keyword(expr: &str) -> bool {
    matches!(expr.trim().to_ascii_uppercase().as_str(), "CURRENT_TIMESTAMP" | "CURRENT_DATE" | "CURRENT_TIME")
}

/// Literal defaults that `ALTER TABLE ADD COLUMN` accepts.
fn is_constant_default(expr: &str) -> bool {
    let s = expr.trim();
    s.parse::<f64>().is_ok()
        || matches!(s.to_ascii_uppercase().as_str(), "NULL" | "TRUE" | "FALSE")
        || is_string_literal(s)
}

/// Exactly one `'...'` literal (with `''` escapes) — not `'a' || 'b'`.
fn is_string_literal(s: &str) -> bool {
    let Some(body) = s.strip_prefix('\'') else { return false };
    let mut chars = body.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c == '\'' {
            if chars.peek().is_some_and(|(_, n)| *n == '\'') {
                chars.next();
                continue;
            }
            return i == body.len() - 1;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A derived stand-in's cast converts each value as the column's affinity would store it:
    /// the view reads the same value, of the same storage class, before and after it switches to
    /// the column. Through a view's rendering, so the SQL also survives `render_casts`.
    #[test]
    fn view_casts_follow_affinity() {
        let d = SqliteDialect::default();
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let values = [
            "250.0",
            "250.7",
            "'250'",
            "'250.0'",
            "' 250 '",
            "'250.5'",
            "'abc'",
            "'12abc'",
            "1e20",
            "'1e20'",
            "'1e16'",
            "1e16",
            "3",
            "-0.0",
            "NULL",
            "x'3132'",
            "'2024-01-02'",
            "9007199254740993",
            "9.3e18",
            "'0x10'",
            "'9223372036854775807'",
            "'9223372036854775808'",
            "'+5'",
            "'-5.'",
            "'.5'",
            "'5e-1'",
            "1e300",
            "'4503599627370497.0'",
        ];
        let types = [
            LogicalType::Int { bits: 32 },
            LogicalType::Int { bits: 64 },
            LogicalType::Decimal { precision: Some(10), scale: Some(2) },
            LogicalType::Date,
            LogicalType::Bool,
            LogicalType::Float { bits: 64 },
            LogicalType::Float { bits: 32 },
            LogicalType::Text,
            LogicalType::Varchar { len: Some(5) },
        ];
        // Read from a column without affinity and from expressions: a stand-in is either.
        let sources = ["src", "coalesce(src, NULL)", "(src || '')", "icol", "rcol", "tcol"];
        for ty in &types {
            conn.execute_batch(&format!(
                "DROP TABLE IF EXISTS t; CREATE TABLE t (src, icol INTEGER, rcol REAL, tcol TEXT, col {});",
                d.render_type(ty)
            ))
            .unwrap();
            for v in values {
                conn.execute(
                    &format!("INSERT INTO t (src, icol, rcol, tcol) VALUES ({v}, {v}, {v}, {v})"),
                    [],
                )
                .unwrap();
            }
            for source in sources {
                let mut view = ruin_core::View::new(
                    "v",
                    format!("SELECT CAST(({source}) AS ruin_cast_0) AS x FROM t"),
                    Vec::new(),
                );
                view.casts = vec![ruin_core::schema::ViewCast {
                    ty: ty.clone(),
                    table: "t".into(),
                    column: "col".into(),
                    reads: Vec::new(),
                }];
                let rendered =
                    ruin_core::views::rendered_sql(&view, &|e, ty, c| d.view_cast(e, ty, c)).unwrap();
                let derived = rendered.strip_prefix("SELECT ").unwrap().strip_suffix(" AS x FROM t").unwrap();
                conn.execute(&format!("UPDATE t SET col = {source}"), []).unwrap();
                let mut stmt = conn
                    .prepare(&format!(
                        "SELECT {source}, quote(col), typeof(col), quote({derived}), typeof({derived}) FROM t"
                    ))
                    .unwrap();
                let rows = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, rusqlite::types::Value>(0)?,
                            (r.get::<_, String>(1)?, r.get::<_, String>(2)?),
                            (r.get::<_, String>(3)?, r.get::<_, String>(4)?),
                        ))
                    })
                    .unwrap();
                for row in rows {
                    let (value, stored, read) = row.unwrap();
                    assert_eq!(read, stored, "{ty:?} from {source} = {value:?}: {derived}");
                }
            }
        }
        // BLOB affinity converts nothing: read bare.
        assert_eq!(d.view_cast("(x)", &LogicalType::Bytes, None), None);
    }

    /// The uniqueness pre-check's key for an integer column converts only what the column's
    /// affinity would: text that is one optional sign and up to 18 digits.
    #[test]
    fn integer_keys_follow_affinity() {
        let d = SqliteDialect::default();
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let key = |v: &str| -> String {
            let sql =
                format!("SELECT quote({})", d.key_value(v, &Column::new("c", LogicalType::Int { bits: 64 })));
            conn.query_row(&sql, [], |r| r.get::<_, String>(0)).unwrap()
        };
        assert_eq!(key("'01'"), "1");
        assert_eq!(key("' 1'"), "1");
        assert_eq!(key("'-7'"), "-7");
        assert_eq!(key("'+7'"), "7");
        assert_eq!(key("1.5"), "1.5");
        assert_eq!(key("'abc'"), "'abc'");
        assert_eq!(key("'--1'"), "'--1'");
        assert_eq!(key("'+-2'"), "'+-2'");
        assert_eq!(key("'99999999999999999999'"), "'99999999999999999999'");
        assert_eq!(key("'99999999999999999998'"), "'99999999999999999998'");
        assert_eq!(key("''"), "''");
    }

    #[test]
    fn alias_table_maps_native_spellings() {
        let d = SqliteDialect::default();
        assert_eq!(d.parse_native_type("integer"), LogicalType::Int { bits: 32 });
        assert_eq!(d.parse_native_type("INT8"), LogicalType::Int { bits: 64 });
        assert_eq!(d.parse_native_type("varchar(40)"), LogicalType::Varchar { len: Some(40) });
        assert_eq!(d.parse_native_type("DATETIME"), LogicalType::Timestamp { tz: false });
        assert_eq!(d.parse_native_type("weird"), LogicalType::Native("weird".into()));
    }

    #[test]
    fn equivalence_follows_affinity() {
        let d = SqliteDialect::default();
        let int = LogicalType::Int { bits: 32 };
        let big = LogicalType::Int { bits: 64 };
        assert!(d.types_equivalent(&int, &big));
        assert!(d.types_equivalent(&LogicalType::Varchar { len: Some(10) }, &LogicalType::Text));
        assert!(!d.types_equivalent(&int, &LogicalType::Text));
    }

    #[test]
    fn recognises_single_string_literals() {
        assert!(is_string_literal("'draft'"));
        assert!(is_string_literal("'it''s'"));
        assert!(!is_string_literal("'a' || 'b'"));
        assert!(!is_string_literal("'unterminated"));
        assert!(!is_constant_default("'a' || 'b'"));
    }

    #[test]
    fn normalizes_parenthesised_defaults() {
        assert_eq!(SqliteDialect::default().normalize_default(" ((0)) "), "0");
    }
}
