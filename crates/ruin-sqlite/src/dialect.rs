use ruin_core::logical::{LogicalOp, LogicalPlan};
use ruin_core::physical::{PhysicalPlan, Step};
use ruin_core::schema::{Column, Index, ReferentialAction, Table};
use ruin_core::types::{Family, LogicalType, lookup_alias, split_type_name};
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

#[derive(Debug, Default, Clone, Copy)]
pub struct SqliteDialect;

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

impl Dialect for SqliteDialect {
    fn name(&self) -> &'static str {
        "sqlite"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities { transactional_ddl: true, concurrent_index: false }
    }

    fn parse_native_type(&self, native: &str) -> LogicalType {
        let (base, args) = split_type_name(native);
        match lookup_alias(ALIASES, &base) {
            Some(family) => family.with_args(&args),
            None => LogicalType::Native(native.trim().to_string()),
        }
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
            LogicalType::Native(s) => s.clone(),
        }
    }

    fn types_equivalent(&self, a: &LogicalType, b: &LogicalType) -> bool {
        affinity(&self.render_type(a)) == affinity(&self.render_type(b))
    }

    fn normalize_default(&self, expr: &str) -> String {
        let mut s = expr.trim();
        while let Some(inner) = s.strip_prefix('(').and_then(|r| r.strip_suffix(')')) {
            s = inner.trim();
        }
        s.to_string()
    }

    fn supports_in_place(&self, op: &LogicalOp) -> bool {
        match op {
            LogicalOp::CreateTable { .. }
            | LogicalOp::DropTable { .. }
            | LogicalOp::CreateIndex { .. }
            | LogicalOp::DropIndex { .. }
            | LogicalOp::RebuildTable { .. } => true,
            // https://www.sqlite.org/lang_altertable.html#altertabaddcol
            LogicalOp::AddColumn { column, .. } => {
                !column.identity
                    && (column.nullable || column.default.is_some())
                    && column.default.as_deref().is_none_or(is_constant_default)
            }
            // DROP COLUMN exists but refuses indexed, keyed, or referenced columns; a rebuild is
            // always correct.
            LogicalOp::DropColumn { .. }
            | LogicalOp::AlterColumn { .. }
            | LogicalOp::SetPrimaryKey { .. }
            | LogicalOp::AddForeignKey { .. }
            | LogicalOp::DropForeignKey { .. } => false,
        }
    }

    fn lower(&self, plan: &LogicalPlan) -> Result<PhysicalPlan> {
        let mut steps = Vec::new();
        for (id, node) in plan.nodes.iter().enumerate() {
            let mut push = |sql: String| steps.push(Step::new(id, sql));
            match &node.op {
                LogicalOp::CreateTable { table } => push(self.create_table(table, &table.name)?),
                LogicalOp::DropTable { table } => push(format!("DROP TABLE {}", q(&table.name))),
                LogicalOp::AddColumn { table, column } => {
                    push(format!("ALTER TABLE {} ADD COLUMN {}", q(table), self.column_def(column)))
                }
                LogicalOp::CreateIndex { table, index } => push(create_index(table, index)),
                LogicalOp::DropIndex { index, .. } => push(format!("DROP INDEX {}", q(&index.name))),
                LogicalOp::RebuildTable { from, to } => {
                    // https://www.sqlite.org/lang_altertable.html#otheralter
                    let tmp = format!("{REBUILD_PREFIX}{}", to.name);
                    push(self.create_table(to, &tmp)?);
                    let shared: Vec<String> =
                        to.columns.keys().filter(|c| from.columns.contains_key(*c)).map(|c| q(c)).collect();
                    if !shared.is_empty() {
                        let cols = shared.join(", ");
                        push(format!(
                            "INSERT INTO {} ({cols}) SELECT {cols} FROM {}",
                            q(&tmp),
                            q(&from.name)
                        ));
                    }
                    push(format!("DROP TABLE {}", q(&from.name)));
                    push(format!("ALTER TABLE {} RENAME TO {}", q(&tmp), q(&to.name)));
                    for index in to.indexes.values() {
                        push(create_index(&to.name, index));
                    }
                }
                op => {
                    return Err(Error::Unsupported { dialect: self.name(), op: format!("{op:?}") });
                }
            }
        }
        Ok(PhysicalPlan { dialect: self.name().into(), steps })
    }
}

impl SqliteDialect {
    fn column_def(&self, col: &Column) -> String {
        let mut def = format!("{} {}", q(&col.name), self.render_type(&col.ty));
        if !col.nullable {
            def.push_str(" NOT NULL");
        }
        if let Some(d) = &col.default {
            if is_constant_default(d) || is_time_keyword(d) {
                def.push_str(&format!(" DEFAULT {d}"));
            } else {
                def.push_str(&format!(" DEFAULT ({d})"));
            }
        }
        def
    }

    fn create_table(&self, table: &Table, name: &str) -> Result<String> {
        // An identity column must be SQLite's rowid alias: a lone `INTEGER PRIMARY KEY`.
        let rowid = match table.columns.values().filter(|c| c.identity).collect::<Vec<_>>().as_slice() {
            [] => None,
            [col] if table.primary_key.as_ref().is_some_and(|pk| pk.columns == [col.name.clone()]) => {
                Some(col.name.clone())
            }
            _ => {
                return Err(Error::Schema(format!(
                    "{}: on sqlite an identity column must be the table's sole primary key column",
                    table.name
                )));
            }
        };

        let mut lines: Vec<String> = table
            .columns
            .values()
            .map(|c| {
                if rowid.as_deref() == Some(c.name.as_str()) {
                    format!("{} INTEGER PRIMARY KEY AUTOINCREMENT", q(&c.name))
                } else {
                    self.column_def(c)
                }
            })
            .collect();
        if let (Some(pk), None) = (&table.primary_key, &rowid) {
            lines.push(format!("PRIMARY KEY ({})", q_list(&pk.columns)));
        }
        for fk in &table.foreign_keys {
            let mut line = format!(
                "CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({})",
                q(&fk.display_name(&table.name)),
                q_list(&fk.columns),
                q(&fk.ref_table),
                q_list(&fk.ref_columns)
            );
            if fk.on_delete != ReferentialAction::NoAction {
                line.push_str(&format!(" ON DELETE {}", fk.on_delete.as_sql()));
            }
            if fk.on_update != ReferentialAction::NoAction {
                line.push_str(&format!(" ON UPDATE {}", fk.on_update.as_sql()));
            }
            lines.push(line);
        }
        Ok(format!("CREATE TABLE {} (\n  {}\n)", q(name), lines.join(",\n  ")))
    }
}

fn create_index(table: &str, index: &Index) -> String {
    format!(
        "CREATE {}INDEX {} ON {} ({})",
        if index.unique { "UNIQUE " } else { "" },
        q(&index.name),
        q(table),
        q_list(&index.columns)
    )
}

fn is_time_keyword(expr: &str) -> bool {
    matches!(expr.trim().to_ascii_uppercase().as_str(), "CURRENT_TIMESTAMP" | "CURRENT_DATE" | "CURRENT_TIME")
}

/// Literal defaults that `ALTER TABLE ADD COLUMN` accepts.
fn is_constant_default(expr: &str) -> bool {
    let s = expr.trim();
    s.parse::<f64>().is_ok()
        || matches!(s.to_ascii_uppercase().as_str(), "NULL" | "TRUE" | "FALSE")
        || (s.len() >= 2 && s.starts_with('\'') && s.ends_with('\''))
}

pub(crate) fn q(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn q_list(idents: &[String]) -> String {
    idents.iter().map(|i| q(i)).collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alias_table_maps_native_spellings() {
        let d = SqliteDialect;
        assert_eq!(d.parse_native_type("integer"), LogicalType::Int { bits: 32 });
        assert_eq!(d.parse_native_type("INT8"), LogicalType::Int { bits: 64 });
        assert_eq!(d.parse_native_type("varchar(40)"), LogicalType::Varchar { len: Some(40) });
        assert_eq!(d.parse_native_type("DATETIME"), LogicalType::Timestamp { tz: false });
        assert_eq!(d.parse_native_type("weird"), LogicalType::Native("weird".into()));
    }

    #[test]
    fn equivalence_follows_affinity() {
        let d = SqliteDialect;
        let int = LogicalType::Int { bits: 32 };
        let big = LogicalType::Int { bits: 64 };
        assert!(d.types_equivalent(&int, &big));
        assert!(d.types_equivalent(&LogicalType::Varchar { len: Some(10) }, &LogicalType::Text));
        assert!(!d.types_equivalent(&int, &LogicalType::Text));
    }

    #[test]
    fn normalizes_parenthesised_defaults() {
        assert_eq!(SqliteDialect.normalize_default(" ((0)) "), "0");
    }
}
