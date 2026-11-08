//! Which index properties an engine can build (`Dialect::index_support`), checked against the
//! desired schema before planning. See `docs/design/rich-indexes.md`.

use crate::error::{Error, Result};
use crate::schema::{Index, IndexMethod, Schema};

/// What an engine's `CREATE INDEX` accepts beyond plain ascending b-tree keys on columns.
#[derive(Debug, Clone, Copy)]
pub struct IndexSupport {
    pub expressions: bool,
    pub predicate: bool,
    pub desc: bool,
    pub nulls: bool,
    pub include: bool,
    pub methods: &'static [IndexMethod],
    /// Methods that can enforce uniqueness.
    pub unique_methods: &'static [IndexMethod],
    pub opclass: bool,
    pub collation: bool,
    pub prefix: bool,
    pub nulls_not_distinct: bool,
}

impl IndexSupport {
    /// Plain indexes only.
    pub const PLAIN: IndexSupport = IndexSupport {
        expressions: false,
        predicate: false,
        desc: false,
        nulls: false,
        include: false,
        methods: &[IndexMethod::BTree],
        unique_methods: &[IndexMethod::BTree],
        opclass: false,
        collation: false,
        prefix: false,
        nulls_not_distinct: false,
    };
}

/// The first property of an index in `schema` that `support` lacks, as an error naming the
/// table, the index and the property.
pub fn validate(schema: &Schema, engine: &str, support: &IndexSupport) -> Result<()> {
    let engine = match engine {
        "sqlite" => "SQLite",
        "postgres" => "Postgres",
        "mysql" => "MySQL",
        other => other,
    };
    for table in schema.tables.values() {
        for index in table.indexes.values() {
            if let Some(what) = unsupported(index, support) {
                return Err(Error::Schema(format!(
                    "table {}, index {}: {engine} {what}",
                    table.name, index.name
                )));
            }
        }
    }
    Ok(())
}

fn unsupported(index: &Index, s: &IndexSupport) -> Option<String> {
    if !s.methods.contains(&index.using) {
        let names: Vec<&str> = s.methods.iter().map(|m| m.keyword()).collect();
        return Some(format!(
            "has no `{}` index method (supported: {})",
            index.using.keyword(),
            names.join(", ")
        ));
    }
    if index.unique && !s.unique_methods.contains(&index.using) {
        return Some(format!("cannot build a unique `{}` index", index.using.keyword()));
    }
    if !index.include.is_empty() && !s.include {
        return Some("does not support `include` columns".into());
    }
    if index.predicate.is_some() && !s.predicate {
        return Some("does not support partial indexes (`where`)".into());
    }
    if !index.nulls_distinct && !s.nulls_not_distinct {
        return Some("does not support `nulls_distinct = false`".into());
    }
    if !index.nulls_distinct && !index.unique {
        return Some("only applies `nulls_distinct = false` to unique indexes (add `unique = true`)".into());
    }
    for (n, key) in index.keys.iter().enumerate() {
        let at = || match key.column() {
            Some(c) => format!("key {} ({c})", n + 1),
            None => format!("key {}", n + 1),
        };
        if key.expr().is_some() && !s.expressions {
            return Some(format!("does not support expression keys ({})", at()));
        }
        if key.desc && !s.desc {
            return Some(format!("does not support descending keys ({})", at()));
        }
        if key.nulls.is_some() && !s.nulls {
            return Some(format!("does not support `nulls` ordering ({})", at()));
        }
        if key.opclass.is_some() && !s.opclass {
            return Some(format!("does not support operator classes ({})", at()));
        }
        if key.collation.is_some() && !s.collation {
            return Some(format!("does not support per-key collations ({})", at()));
        }
        if key.prefix.is_some() && !s.prefix {
            return Some(format!("does not support prefix lengths ({})", at()));
        }
        if key.prefix.is_some() && key.expr().is_some() {
            return Some(format!("can't take a prefix of an expression ({})", at()));
        }
    }
    None
}
