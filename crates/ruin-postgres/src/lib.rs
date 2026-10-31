//! Postgres dialect.
//!
//! Lowering only for now; introspection and a live driver come later. Having a second dialect
//! from the start keeps the logical plan honest: SQLite folds most changes into table rebuilds,
//! while Postgres performs them in place.

use ruin_core::logical::{LogicalOp, LogicalPlan};
use ruin_core::physical::{PhysicalPlan, Step};
use ruin_core::schema::{Column, ForeignKey, ReferentialAction, Table};
use ruin_core::types::{Family, LogicalType, lookup_alias, split_type_name};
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

#[derive(Debug, Default, Clone, Copy)]
pub struct PostgresDialect;

impl Dialect for PostgresDialect {
    fn name(&self) -> &'static str {
        "postgres"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities { transactional_ddl: true, concurrent_index: true }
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
            LogicalType::Native(s) => s.clone(),
        }
    }

    fn types_equivalent(&self, a: &LogicalType, b: &LogicalType) -> bool {
        match (a, b) {
            (LogicalType::Native(x), LogicalType::Native(y)) => x.eq_ignore_ascii_case(y),
            _ => a == b,
        }
    }

    fn supports_in_place(&self, op: &LogicalOp) -> bool {
        !matches!(op, LogicalOp::RebuildTable { .. })
    }

    fn lower(&self, plan: &LogicalPlan) -> Result<PhysicalPlan> {
        let mut steps = Vec::new();
        for (id, node) in plan.nodes.iter().enumerate() {
            let mut push = |sql: String| steps.push(Step::new(id, sql));
            match &node.op {
                LogicalOp::CreateTable { table } => push(self.create_table(table)),
                LogicalOp::DropTable { table } => push(format!("DROP TABLE {}", q(&table.name))),
                LogicalOp::AddColumn { table, column } => {
                    push(format!("ALTER TABLE {} ADD COLUMN {}", q(table), self.column_def(column)))
                }
                LogicalOp::DropColumn { table, column } => {
                    push(format!("ALTER TABLE {} DROP COLUMN {}", q(table), q(&column.name)))
                }
                LogicalOp::AlterColumn { table, from, to } => {
                    let alter = format!("ALTER TABLE {} ALTER COLUMN {}", q(table), q(&to.name));
                    if !self.types_equivalent(&from.ty, &to.ty) {
                        let ty = self.render_type(&to.ty);
                        push(format!("{alter} TYPE {ty} USING {}::{ty}", q(&to.name)));
                    }
                    if from.default != to.default {
                        match &to.default {
                            Some(d) => push(format!("{alter} SET DEFAULT {d}")),
                            None => push(format!("{alter} DROP DEFAULT")),
                        }
                    }
                    if from.nullable != to.nullable {
                        push(format!("{alter} {} NOT NULL", if to.nullable { "DROP" } else { "SET" }));
                    }
                    if from.identity != to.identity {
                        push(if to.identity {
                            format!("{alter} ADD GENERATED BY DEFAULT AS IDENTITY")
                        } else {
                            format!("{alter} DROP IDENTITY")
                        });
                    }
                }
                LogicalOp::SetPrimaryKey { table, from, to } => {
                    if from.is_some() {
                        // TODO: use the introspected constraint name once Postgres introspection
                        // lands; `<table>_pkey` is only the default.
                        push(format!(
                            "ALTER TABLE {} DROP CONSTRAINT {}",
                            q(table),
                            q(&format!("{table}_pkey"))
                        ));
                    }
                    if let Some(pk) = to {
                        push(format!("ALTER TABLE {} ADD PRIMARY KEY ({})", q(table), q_list(&pk.columns)));
                    }
                }
                LogicalOp::CreateIndex { table, index } => push(format!(
                    "CREATE {}INDEX {} ON {} ({})",
                    if index.unique { "UNIQUE " } else { "" },
                    q(&index.name),
                    q(table),
                    q_list(&index.columns)
                )),
                LogicalOp::DropIndex { index, .. } => push(format!("DROP INDEX {}", q(&index.name))),
                LogicalOp::AddForeignKey { table, fk } => {
                    push(format!("ALTER TABLE {} ADD {}", q(table), fk_constraint(table, fk)))
                }
                LogicalOp::DropForeignKey { table, fk } => {
                    push(format!("ALTER TABLE {} DROP CONSTRAINT {}", q(table), q(&fk.display_name(table))))
                }
                op @ LogicalOp::RebuildTable { .. } => {
                    return Err(Error::Unsupported { dialect: self.name(), op: format!("{op:?}") });
                }
            }
        }
        Ok(PhysicalPlan { dialect: self.name().into(), steps })
    }
}

impl PostgresDialect {
    fn column_def(&self, col: &Column) -> String {
        let mut def = format!("{} {}", q(&col.name), self.render_type(&col.ty));
        if col.identity {
            def.push_str(" GENERATED BY DEFAULT AS IDENTITY");
        }
        if !col.nullable {
            def.push_str(" NOT NULL");
        }
        if let Some(d) = &col.default {
            def.push_str(&format!(" DEFAULT {d}"));
        }
        def
    }

    fn create_table(&self, table: &Table) -> String {
        let mut lines: Vec<String> = table.columns.values().map(|c| self.column_def(c)).collect();
        if let Some(pk) = &table.primary_key {
            lines.push(format!("PRIMARY KEY ({})", q_list(&pk.columns)));
        }
        for fk in &table.foreign_keys {
            lines.push(fk_constraint(&table.name, fk));
        }
        format!("CREATE TABLE {} (\n  {}\n)", q(&table.name), lines.join(",\n  "))
    }
}

fn fk_constraint(table: &str, fk: &ForeignKey) -> String {
    let mut s = format!(
        "CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({})",
        q(&fk.display_name(table)),
        q_list(&fk.columns),
        q(&fk.ref_table),
        q_list(&fk.ref_columns)
    );
    if fk.on_delete != ReferentialAction::NoAction {
        s.push_str(&format!(" ON DELETE {}", fk.on_delete.as_sql()));
    }
    if fk.on_update != ReferentialAction::NoAction {
        s.push_str(&format!(" ON UPDATE {}", fk.on_update.as_sql()));
    }
    s
}

fn q(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn q_list(idents: &[String]) -> String {
    idents.iter().map(|i| q(i)).collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alias_table_maps_catalog_spellings() {
        let d = PostgresDialect;
        assert_eq!(d.parse_native_type("character varying(80)"), LogicalType::Varchar { len: Some(80) });
        assert_eq!(d.parse_native_type("int8"), LogicalType::Int { bits: 64 });
        assert_eq!(d.parse_native_type("timestamp with time zone"), LogicalType::Timestamp { tz: true });
        assert_eq!(d.parse_native_type("citext"), LogicalType::Native("citext".into()));
    }

    #[test]
    fn int_and_bigint_differ_on_postgres() {
        let d = PostgresDialect;
        assert!(!d.types_equivalent(&LogicalType::Int { bits: 32 }, &LogicalType::Int { bits: 64 }));
    }
}
