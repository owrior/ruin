use std::fmt;

use serde::{Deserialize, Serialize};

/// Dialect-neutral column type.
///
/// Every dialect maps its native spellings (`int4`, `INTEGER`, `int`) into this space through its
/// alias table, so the differ compares meaning rather than text.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LogicalType {
    Int {
        bits: u8,
    },
    Float {
        bits: u8,
    },
    Decimal {
        precision: Option<u8>,
        scale: Option<u8>,
    },
    Varchar {
        len: Option<u32>,
    },
    Char {
        len: Option<u32>,
    },
    Text,
    Bool,
    Bytes,
    Date,
    Time,
    Timestamp {
        tz: bool,
    },
    Uuid,
    Json,
    /// A named enumerated type declared in the schema (`Schema::enums`). Engines without native
    /// enums store it as text.
    Enum {
        name: String,
    },
    /// Escape hatch for types ruin does not model; compared verbatim (case-insensitively).
    Native(#[serde(with = "native_repr")] String),
}

/// Serializes `Native`'s name as `{"name": ...}`: an internally tagged enum can't carry a bare
/// string in a newtype variant.
mod native_repr {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct Repr<T> {
        name: T,
    }

    pub fn serialize<S: Serializer>(name: &str, s: S) -> Result<S::Ok, S::Error> {
        Repr { name }.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        Ok(Repr::<String>::deserialize(d)?.name)
    }
}

impl fmt::Display for LogicalType {
    /// Renders the neutral spelling used in HCL files.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LogicalType::Int { bits: 16 } => f.write_str("smallint"),
            LogicalType::Int { bits: 64 } => f.write_str("bigint"),
            LogicalType::Int { .. } => f.write_str("int"),
            LogicalType::Float { bits: 32 } => f.write_str("real"),
            LogicalType::Float { .. } => f.write_str("double"),
            LogicalType::Decimal { precision: Some(p), scale: Some(s) } => write!(f, "decimal({p}, {s})"),
            LogicalType::Decimal { precision: Some(p), scale: None } => write!(f, "decimal({p})"),
            LogicalType::Decimal { .. } => f.write_str("decimal"),
            LogicalType::Varchar { len: Some(n) } => write!(f, "varchar({n})"),
            LogicalType::Varchar { len: None } => f.write_str("varchar"),
            LogicalType::Char { len: Some(n) } => write!(f, "char({n})"),
            LogicalType::Char { len: None } => f.write_str("char"),
            LogicalType::Text => f.write_str("text"),
            LogicalType::Bool => f.write_str("bool"),
            LogicalType::Bytes => f.write_str("bytes"),
            LogicalType::Date => f.write_str("date"),
            LogicalType::Time => f.write_str("time"),
            LogicalType::Timestamp { tz: false } => f.write_str("timestamp"),
            LogicalType::Timestamp { tz: true } => f.write_str("timestamptz"),
            LogicalType::Uuid => f.write_str("uuid"),
            LogicalType::Json => f.write_str("json"),
            LogicalType::Enum { name } => write!(f, "enum.{name}"),
            LogicalType::Native(s) => write!(f, "native({s:?})"),
        }
    }
}

/// Coarse type family. Alias tables map a base name to a family; parameters are applied after.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    SmallInt,
    Int,
    BigInt,
    Real,
    Double,
    Decimal,
    Varchar,
    Char,
    Text,
    Bool,
    Bytes,
    Date,
    Time,
    Timestamp,
    TimestampTz,
    Uuid,
    Json,
}

impl Family {
    pub fn with_args(self, args: &[u32]) -> LogicalType {
        let arg = |i: usize| args.get(i).copied();
        match self {
            Family::SmallInt => LogicalType::Int { bits: 16 },
            Family::Int => LogicalType::Int { bits: 32 },
            Family::BigInt => LogicalType::Int { bits: 64 },
            Family::Real => LogicalType::Float { bits: 32 },
            Family::Double => LogicalType::Float { bits: 64 },
            Family::Decimal => {
                LogicalType::Decimal { precision: arg(0).map(|v| v as u8), scale: arg(1).map(|v| v as u8) }
            }
            Family::Varchar => LogicalType::Varchar { len: arg(0) },
            Family::Char => LogicalType::Char { len: arg(0) },
            Family::Text => LogicalType::Text,
            Family::Bool => LogicalType::Bool,
            Family::Bytes => LogicalType::Bytes,
            Family::Date => LogicalType::Date,
            Family::Time => LogicalType::Time,
            Family::Timestamp => LogicalType::Timestamp { tz: false },
            Family::TimestampTz => LogicalType::Timestamp { tz: true },
            Family::Uuid => LogicalType::Uuid,
            Family::Json => LogicalType::Json,
        }
    }
}

/// Neutral names accepted in HCL `type = ...` attributes.
pub const NEUTRAL_ALIASES: &[(&str, Family)] = &[
    ("smallint", Family::SmallInt),
    ("int", Family::Int),
    ("integer", Family::Int),
    ("bigint", Family::BigInt),
    ("real", Family::Real),
    ("float", Family::Double),
    ("double", Family::Double),
    ("decimal", Family::Decimal),
    ("numeric", Family::Decimal),
    ("varchar", Family::Varchar),
    ("char", Family::Char),
    ("text", Family::Text),
    ("bool", Family::Bool),
    ("boolean", Family::Bool),
    ("bytes", Family::Bytes),
    ("blob", Family::Bytes),
    ("date", Family::Date),
    ("time", Family::Time),
    ("timestamp", Family::Timestamp),
    ("timestamptz", Family::TimestampTz),
    ("uuid", Family::Uuid),
    ("json", Family::Json),
];

pub fn lookup_alias(table: &[(&str, Family)], name: &str) -> Option<Family> {
    table.iter().find(|(alias, _)| alias.eq_ignore_ascii_case(name)).map(|(_, family)| *family)
}

/// Splits a native type string such as `VARCHAR(255)` or `numeric(10, 2)` into its base name and
/// numeric arguments. Multi-word names (`double precision`) are kept whole.
pub fn split_type_name(s: &str) -> (String, Vec<u32>) {
    let s = s.trim();
    match s.find('(') {
        Some(open) => {
            let base = s[..open].trim().to_string();
            let inner = s[open + 1..].trim_end_matches(|c: char| c == ')' || c.is_whitespace());
            let args = inner.split(',').filter_map(|a| a.trim().parse().ok()).collect();
            (base, args)
        }
        None => (s.to_string(), Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_parameterised_types() {
        assert_eq!(split_type_name("VARCHAR(255)"), ("VARCHAR".into(), vec![255]));
        assert_eq!(split_type_name("numeric( 10 , 2 )"), ("numeric".into(), vec![10, 2]));
        assert_eq!(split_type_name("double precision"), ("double precision".into(), vec![]));
    }

    #[test]
    fn neutral_aliases_are_case_insensitive() {
        assert_eq!(lookup_alias(NEUTRAL_ALIASES, "BIGINT"), Some(Family::BigInt));
        assert_eq!(lookup_alias(NEUTRAL_ALIASES, "nope"), None);
    }
}

#[cfg(test)]
mod serde_tests {
    use super::LogicalType;

    #[test]
    fn native_round_trips() {
        let t = LogicalType::Native("varchar(20)[]".into());
        let json = serde_json::to_string(&t).unwrap();
        assert_eq!(json, r#"{"kind":"native","name":"varchar(20)[]"}"#);
        assert_eq!(serde_json::from_str::<LogicalType>(&json).unwrap(), t);
    }
}
