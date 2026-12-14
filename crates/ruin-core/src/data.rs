//! Reference data: rows declared in `data` blocks, read back from the database, diffed by key
//! and written with one statement per row. Design: `docs/design/reference-data.md`.
//!
//! Values are compared in a canonical form per column type ([`Value`]), so an engine's spelling
//! of a value (`t` for true, `19.90` for `19.9`, a timestamp in the session's time zone) never
//! shows up as a change.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::dialect::{Database, Dialect};
use crate::error::{Error, Result};
use crate::logical::LogicalOp;
use crate::planner::Deferred;
use crate::schema::{Column, Schema, Table};
use crate::types::LogicalType;

/// A value as written in the schema files (or a CSV/JSON file they name).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Literal {
    Null,
    Bool(bool),
    /// The number's source text, so nothing is rounded on the way.
    Number(String),
    String(String),
    /// An object or list, serialized as JSON (for `json` columns).
    Json(String),
    /// `ref(table.plans, "pro")`: the id of the row of `table` whose data-block key is `key`.
    Ref {
        table: String,
        key: Vec<Literal>,
    },
}

/// A `data` block: rows of `table` that ruin owns, identified by `key`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DataSet {
    /// The block's label, for messages.
    pub name: String,
    pub table: String,
    pub key: Vec<String>,
    /// Delete rows whose key is not declared.
    #[serde(default)]
    pub prune: bool,
    /// Each row's columns, in the order written. A row manages only the columns it names.
    pub rows: Vec<IndexMap<String, Literal>>,
}

/// A value in canonical form for its column's type: equal values are equal here, whichever
/// side (schema files or database) they came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Value {
    Null,
    Bool(bool),
    /// Written bare in SQL.
    Number(String),
    /// Written as a string literal.
    Text(String),
    /// A foreign key named by the referenced row's key; written as a subquery.
    Ref(RowRef),
    /// A database value that could not be read as the column's type (or a reference that does
    /// not resolve): never equal to a declared value.
    Raw(String),
}

/// The row of `table` whose `key` columns hold these values; the value is its `column`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowRef {
    pub table: String,
    pub column: String,
    pub key: Cells,
}

/// Column values, in order.
pub type Cells = Vec<(String, Value)>;

/// One row: its key, and the other columns it manages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    pub key: Cells,
    pub values: Cells,
}

impl Row {
    fn key_values(&self) -> Vec<Value> {
        self.key.iter().map(|(_, v)| v.clone()).collect()
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => f.write_str("null"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Number(n) => f.write_str(n),
            Value::Text(s) => write!(f, "{s:?}"),
            Value::Ref(r) => f.write_str(&row_label(&r.table, &r.key)),
            Value::Raw(s) => write!(f, "{s} (unreadable as the column's type)"),
        }
    }
}

/// `plans[pro]`, `plan_capabilities[pro, vat.validate]`: a row by its key, for plans and messages.
pub fn row_label(table: &str, key: &Cells) -> String {
    format!("{table}[{}]", key.iter().map(|(_, v)| key_part(v)).collect::<Vec<_>>().join(", "))
}

fn key_part(value: &Value) -> String {
    match value {
        Value::Text(s) if !s.is_empty() && !s.contains([',', '[', ']', '"']) && s.trim() == s => s.clone(),
        Value::Ref(r) if r.key.len() == 1 => key_part(&r.key[0].1),
        Value::Ref(r) => {
            format!("({})", r.key.iter().map(|(_, v)| key_part(v)).collect::<Vec<_>>().join(", "))
        }
        Value::Raw(s) => s.clone(),
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------------------------------------
// Canonical values

/// A declared value in canonical form for a column of type `ty`. References are resolved by
/// [`desired_rows`], not here.
pub fn canonical(ty: &LogicalType, lit: &Literal) -> std::result::Result<Value, String> {
    let text = match lit {
        Literal::Null => return Ok(Value::Null),
        Literal::Bool(true) => "true",
        Literal::Bool(false) => "false",
        Literal::Number(s) | Literal::String(s) | Literal::Json(s) => s.as_str(),
        Literal::Ref { .. } => return Err("ref() is only allowed on a foreign key column".into()),
    };
    let not_json = || match lit {
        Literal::Json(_) => Err("an object or list only fits a json column".to_string()),
        _ => Ok(()),
    };
    Ok(match ty {
        LogicalType::Int { .. } => {
            not_json()?;
            if matches!(lit, Literal::Bool(_)) {
                return Err("expected a whole number, got a bool".into());
            }
            Value::Number(
                canonical_int(text).ok_or_else(|| format!("expected a whole number, got {text:?}"))?,
            )
        }
        LogicalType::Float { bits } => {
            not_json()?;
            let bad = || format!("expected a number, got {text:?}");
            let t = text.trim();
            if *bits == 32 {
                let v: f32 = t.parse().map_err(|_| bad())?;
                if !v.is_finite() {
                    return Err(bad());
                }
                Value::Number(v.to_string())
            } else {
                let v: f64 = t.parse().map_err(|_| bad())?;
                if !v.is_finite() {
                    return Err(bad());
                }
                Value::Number(v.to_string())
            }
        }
        LogicalType::Decimal { scale, .. } => {
            not_json()?;
            Value::Number(canonical_decimal(text, *scale)?)
        }
        LogicalType::Bool => match lit {
            Literal::Bool(b) => Value::Bool(*b),
            _ => match text.trim().to_ascii_lowercase().as_str() {
                "true" | "t" | "1" | "yes" | "on" => Value::Bool(true),
                "false" | "f" | "0" | "no" | "off" => Value::Bool(false),
                _ => return Err(format!("expected true or false, got {text:?}")),
            },
        },
        LogicalType::Json => {
            let parsed: serde_json::Value = match lit {
                Literal::Bool(b) => serde_json::Value::Bool(*b),
                _ => serde_json::from_str(text).map_err(|e| format!("not valid JSON ({e}): {text:?}"))?,
            };
            Value::Text(canonical_json(&parsed))
        }
        LogicalType::Date => {
            not_json()?;
            let (y, m, d) =
                parse_date(text.trim()).ok_or_else(|| format!("expected a date YYYY-MM-DD, got {text:?}"))?;
            Value::Text(format!("{y:04}-{m:02}-{d:02}"))
        }
        LogicalType::Time => {
            not_json()?;
            let t =
                parse_time(text.trim()).ok_or_else(|| format!("expected a time HH:MM[:SS], got {text:?}"))?;
            Value::Text(t.to_string())
        }
        LogicalType::Timestamp { tz } => {
            not_json()?;
            Value::Text(canonical_timestamp(text.trim(), *tz)?)
        }
        LogicalType::Uuid => {
            not_json()?;
            Value::Text(canonical_uuid(text).ok_or_else(|| format!("expected a UUID, got {text:?}"))?)
        }
        LogicalType::Char { .. } => {
            not_json()?;
            Value::Text(text.trim_end_matches(' ').to_string())
        }
        LogicalType::Bytes => return Err("bytes columns are not supported in data blocks".into()),
        LogicalType::Varchar { .. }
        | LogicalType::Text
        | LogicalType::Enum { .. }
        | LogicalType::Native(_) => {
            not_json()?;
            Value::Text(text.to_string())
        }
    })
}

/// A value read from the database, as text (`None` for NULL), in canonical form. Timestamps
/// with a time zone are read as epoch seconds where the engine reports them in the session's
/// zone (see `SqlWriter::read_value`).
pub fn canonical_read(ty: &LogicalType, raw: Option<&str>) -> Value {
    let Some(s) = raw else { return Value::Null };
    if matches!(ty, LogicalType::Timestamp { tz: true })
        && let Some(instant) = epoch_instant(s)
    {
        return Value::Text(instant);
    }
    canonical(ty, &Literal::String(s.to_string())).unwrap_or_else(|_| Value::Raw(s.to_string()))
}

fn split_sign(s: &str) -> (bool, &str) {
    match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    }
}

fn canonical_int(s: &str) -> Option<String> {
    let (neg, digits) = split_sign(s.trim());
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let d = digits.trim_start_matches('0');
    Some(match (d.is_empty(), neg) {
        (true, _) => "0".into(),
        (false, true) => format!("-{d}"),
        (false, false) => d.to_string(),
    })
}

fn canonical_decimal(s: &str, scale: Option<u8>) -> std::result::Result<String, String> {
    let bad = || format!("expected a decimal number, got {s:?}");
    let (neg, rest) = split_sign(s.trim());
    let (int, frac) = rest.split_once('.').unwrap_or((rest, ""));
    if (int.is_empty() && frac.is_empty())
        || !int.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(bad());
    }
    let int = int.trim_start_matches('0');
    let frac = frac.trim_end_matches('0');
    if let Some(scale) = scale
        && frac.len() > scale as usize
    {
        return Err(format!(
            "{s} has more decimal places than the column keeps ({scale}); it would be rounded and never match"
        ));
    }
    let int = if int.is_empty() { "0" } else { int };
    let mut out = String::new();
    if neg && !(int == "0" && frac.is_empty()) {
        out.push('-');
    }
    out.push_str(int);
    if !frac.is_empty() {
        out.push('.');
        out.push_str(frac);
    }
    Ok(out)
}

/// JSON with object keys sorted and no whitespace.
fn canonical_json(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let inner: Vec<String> = entries
                .into_iter()
                .map(|(k, v)| format!("{}:{}", serde_json::Value::String(k.clone()), canonical_json(v)))
                .collect();
            format!("{{{}}}", inner.join(","))
        }
        serde_json::Value::Array(items) => {
            format!("[{}]", items.iter().map(canonical_json).collect::<Vec<_>>().join(","))
        }
        // Numbers through f64 where they have a fraction, so `1.50` and `1.5` agree.
        serde_json::Value::Number(n) if !(n.is_i64() || n.is_u64()) => {
            n.as_f64().map_or_else(|| n.to_string(), |f| serde_json::Value::from(f).to_string())
        }
        other => other.to_string(),
    }
}

fn canonical_uuid(s: &str) -> Option<String> {
    let s = s.trim();
    let ok = s.len() == 36
        && s.char_indices()
            .all(|(i, c)| if [8, 13, 18, 23].contains(&i) { c == '-' } else { c.is_ascii_hexdigit() });
    ok.then(|| s.to_ascii_lowercase())
}

fn digits(s: &str, n: usize) -> Option<u32> {
    (s.len() == n && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().ok()).flatten()
}

fn parse_date(s: &str) -> Option<(i64, u32, u32)> {
    let mut parts = s.split('-');
    let y = digits(parts.next()?, 4)? as i64;
    let m = digits(parts.next()?, 2)?;
    let d = digits(parts.next()?, 2)?;
    (parts.next().is_none() && (1..=12).contains(&m) && (1..=31).contains(&d)).then_some((y, m, d))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Time {
    h: u32,
    m: u32,
    s: u32,
    /// Fractional seconds, trailing zeros removed.
    frac: String,
}

impl fmt::Display for Time {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}:{:02}", self.h, self.m, self.s)?;
        if !self.frac.is_empty() {
            write!(f, ".{}", self.frac)?;
        }
        Ok(())
    }
}

fn parse_time(s: &str) -> Option<Time> {
    let (hms, frac) = s.split_once('.').unwrap_or((s, ""));
    if !frac.bytes().all(|b| b.is_ascii_digit()) || frac.len() > 9 {
        return None;
    }
    let mut parts = hms.split(':');
    let h = digits(parts.next()?, 2)?;
    let m = digits(parts.next()?, 2)?;
    let sec = match parts.next() {
        Some(p) => digits(p, 2)?,
        None if frac.is_empty() => 0,
        None => return None,
    };
    if parts.next().is_some() || h > 23 || m > 59 || sec > 60 {
        return None;
    }
    Some(Time { h, m, s: sec, frac: frac.trim_end_matches('0').to_string() })
}

/// Minutes east of UTC: `Z`, `+HH`, `+HHMM`, `+HH:MM`.
fn parse_offset(s: &str) -> Option<i64> {
    if s == "Z" || s == "z" {
        return Some(0);
    }
    let (neg, rest) = match s.as_bytes().first()? {
        b'+' => (false, &s[1..]),
        b'-' => (true, &s[1..]),
        _ => return None,
    };
    let rest = rest.replace(':', "");
    let (h, m) = match rest.len() {
        2 => (digits(&rest, 2)?, 0),
        4 => (digits(&rest[..2], 2)?, digits(&rest[2..], 2)?),
        _ => return None,
    };
    let minutes = (h * 60 + m) as i64;
    Some(if neg { -minutes } else { minutes })
}

fn canonical_timestamp(s: &str, tz: bool) -> std::result::Result<String, String> {
    let bad = || format!("expected a timestamp YYYY-MM-DD HH:MM:SS, got {s:?}");
    let date = s.get(..10).ok_or_else(bad)?;
    let (y, mo, d) = parse_date(date).ok_or_else(bad)?;
    let rest = &s[10..];
    let (time, offset) = if rest.is_empty() {
        (Time { h: 0, m: 0, s: 0, frac: String::new() }, None)
    } else {
        let rest = rest.strip_prefix([' ', 'T', 't']).ok_or_else(bad)?;
        let zone_at = rest.find(['Z', 'z', '+', '-']).unwrap_or(rest.len());
        let time = parse_time(rest[..zone_at].trim()).ok_or_else(bad)?;
        let zone = rest[zone_at..].trim();
        let offset = if zone.is_empty() { None } else { Some(parse_offset(zone).ok_or_else(bad)?) };
        (time, offset)
    };
    if !tz {
        if offset.is_some() {
            return Err(format!(
                "{s:?}: a timestamp without time zone takes no offset (use timestamptz for instants)"
            ));
        }
        return Ok(format!("{y:04}-{mo:02}-{d:02} {time}"));
    }
    let secs = days_from_civil(y, mo, d) * 86_400 + (time.h * 3600 + time.m * 60 + time.s) as i64
        - offset.unwrap_or(0) * 60;
    Ok(format_instant(secs, &time.frac))
}

/// `YYYY-MM-DD HH:MM:SS[.f]+00:00` for seconds since the epoch.
fn format_instant(secs: i64, frac: &str) -> String {
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    let rem = secs.rem_euclid(86_400);
    let time =
        Time { h: (rem / 3600) as u32, m: (rem % 3600 / 60) as u32, s: (rem % 60) as u32, frac: frac.into() };
    format!("{y:04}-{m:02}-{d:02} {time}+00:00")
}

/// Epoch seconds as the database reports them (`1704067200`, `1704067200.250000`).
fn epoch_instant(s: &str) -> Option<String> {
    let (neg, rest) = split_sign(s.trim());
    let (int, frac) = rest.split_once('.').unwrap_or((rest, ""));
    if int.is_empty() || !int.bytes().all(|b| b.is_ascii_digit()) || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let mut nanos_text: String = frac.chars().take(9).collect();
    while nanos_text.len() < 9 {
        nanos_text.push('0');
    }
    let total: i128 = int.parse::<i128>().ok()? * 1_000_000_000 + nanos_text.parse::<i128>().ok()?;
    let total = if neg { -total } else { total };
    let secs = total.div_euclid(1_000_000_000) as i64;
    let nanos = total.rem_euclid(1_000_000_000);
    let frac = format!("{nanos:09}");
    Some(format_instant(secs, frac.trim_end_matches('0')))
}

// Howard Hinnant's civil-date algorithms.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

// ---------------------------------------------------------------------------------------------
// Declared rows

/// Whether `key` is exactly the primary key or a unique constraint or index of `table`.
fn is_unique_key(table: &Table, key: &[String]) -> bool {
    let set: BTreeSet<&String> = key.iter().collect();
    let same = |cols: &[String]| cols.iter().collect::<BTreeSet<_>>() == set;
    table.primary_key.as_ref().is_some_and(|pk| same(&pk.columns))
        || table.uniques.values().any(|u| same(&u.columns))
        || table.indexes.values().any(|i| i.is_unique_key() && same(&i.columns()))
}

/// A data block's rows in canonical form, references resolved to their parent's key. Problems
/// are reported per row.
pub fn desired_rows(schema: &Schema, set: &DataSet) -> std::result::Result<Vec<Row>, Vec<String>> {
    let ctx = format!("data {}", set.name);
    let Some(table) = schema.tables.get(&set.table) else {
        return Err(vec![format!("{ctx}: table {} is not declared", set.table)]);
    };
    let mut problems = Vec::new();
    let mut parent_keys: BTreeMap<String, Vec<Vec<Value>>> = BTreeMap::new();
    let mut rows = Vec::new();
    for (i, lits) in set.rows.iter().enumerate() {
        let rctx = format!("{ctx}, row {}", i + 1);
        let mut cell = |col: &str, lit: &Literal| -> std::result::Result<Value, String> {
            let Some(column) = table.columns.get(col) else {
                return Err(format!("{rctx}: table {} has no column {col}", table.name));
            };
            match lit {
                Literal::Ref { table: parent, key } => {
                    resolve_ref(schema, table, column, parent, key, &mut parent_keys).map(Value::Ref)
                }
                _ => canonical(&column.ty, lit),
            }
            .map_err(|e| format!("{rctx}, {col}: {e}"))
        };
        let mut key = Vec::new();
        let mut complete = true;
        for k in &set.key {
            match lits.get(k) {
                None => {
                    problems.push(format!("{rctx}: no value for key column {k}"));
                    complete = false;
                }
                Some(Literal::Null) => {
                    problems.push(format!("{rctx}: key column {k} cannot be null"));
                    complete = false;
                }
                Some(lit) => match cell(k, lit) {
                    Ok(v) => key.push((k.clone(), v)),
                    Err(e) => {
                        problems.push(e);
                        complete = false;
                    }
                },
            }
        }
        let mut values = Vec::new();
        for (col, lit) in lits.iter().filter(|(c, _)| !set.key.contains(c)) {
            match cell(col, lit) {
                Ok(v) => values.push((col.clone(), v)),
                Err(e) => problems.push(e),
            }
        }
        if complete {
            rows.push(Row { key, values });
        }
    }
    if problems.is_empty() { Ok(rows) } else { Err(problems) }
}

/// `ref(table.<parent>, key)` on `column`: the parent's id column (from the column's foreign key)
/// and the parent row's key, which must be one of the parent data block's rows.
fn resolve_ref(
    schema: &Schema,
    table: &Table,
    column: &Column,
    parent: &str,
    key: &[Literal],
    parent_keys: &mut BTreeMap<String, Vec<Vec<Value>>>,
) -> std::result::Result<RowRef, String> {
    if parent == table.name {
        return Err("ref() to the same table is not supported; give the key column's value itself".into());
    }
    let fk = table
        .foreign_keys
        .iter()
        .find(|fk| fk.columns == [column.name.clone()] && fk.ref_table == parent)
        .ok_or_else(|| {
            format!(
                "ref(table.{parent}, ...) needs a foreign_key from {}.{} to {parent}, which says which column \
                 of {parent} the value comes from",
                table.name, column.name
            )
        })?;
    let (Some(pset), Some(ptable)) = (schema.data.get(parent), schema.tables.get(parent)) else {
        return Err(format!(
            "ref(table.{parent}, ...): {parent} has no data block; ref() finds a row by its data block's key"
        ));
    };
    if key.len() != pset.key.len() {
        return Err(format!(
            "ref(table.{parent}, ...) gives {} key value(s), but data {}'s key has {} ({})",
            key.len(),
            pset.name,
            pset.key.len(),
            pset.key.join(", ")
        ));
    }
    let mut cells = Vec::new();
    for (k, lit) in pset.key.iter().zip(key) {
        let ty = &ptable.columns.get(k).ok_or_else(|| format!("{parent} has no column {k}"))?.ty;
        if matches!(lit, Literal::Ref { .. }) {
            return Err("ref() inside ref() is not supported".into());
        }
        cells.push((k.clone(), canonical(ty, lit)?));
    }
    let known = parent_keys.entry(parent.to_string()).or_insert_with(|| {
        pset.rows
            .iter()
            .filter_map(|r| {
                pset.key
                    .iter()
                    .map(|k| {
                        let ty = &ptable.columns.get(k)?.ty;
                        canonical(ty, r.get(k)?).ok()
                    })
                    .collect::<Option<Vec<Value>>>()
            })
            .collect()
    });
    let wanted: Vec<Value> = cells.iter().map(|(_, v)| v.clone()).collect();
    if !known.contains(&wanted) {
        return Err(format!("no row {} in data {}", row_label(parent, &cells), pset.name));
    }
    Ok(RowRef { table: parent.to_string(), column: fk.ref_columns[0].clone(), key: cells })
}

/// Problems with the schema's data blocks, checked offline.
pub fn validate(schema: &Schema) -> Vec<String> {
    let mut problems = Vec::new();
    for set in schema.data.values() {
        let ctx = format!("data {}", set.name);
        let Some(table) = schema.tables.get(&set.table) else {
            problems.push(format!("{ctx}: table {} is not declared", set.table));
            continue;
        };
        if schema.ignore.matches(crate::ignore::ObjectKind::Table, &set.table) {
            problems.push(format!("{ctx}: table {} is ignored, so ruin cannot manage its rows", set.table));
        }
        if set.key.is_empty() {
            problems.push(format!("{ctx}: `key` names no columns"));
            continue;
        }
        let mut key_ok = true;
        for k in &set.key {
            match table.columns.get(k) {
                None => {
                    problems.push(format!("{ctx}: key column {k} is not a column of {}", table.name));
                    key_ok = false;
                }
                Some(c) if matches!(c.ty, LogicalType::Json | LogicalType::Bytes) => {
                    problems.push(format!("{ctx}: key column {k} is {}, which cannot be compared", c.ty));
                }
                Some(_) => {}
            }
        }
        if key_ok && !is_unique_key(table, &set.key) {
            problems.push(format!(
                "{ctx}: key ({}) must be the primary key or a unique key of {}, so each declared row is one \
                 database row",
                set.key.join(", "),
                table.name
            ));
        }
        // Generated columns compute their values: engines refuse one given in an insert.
        let generated: BTreeSet<&String> = set
            .rows
            .iter()
            .flat_map(|r| r.keys())
            .filter(|c| table.columns.get(*c).is_some_and(|c| c.is_generated()))
            .collect();
        for col in generated {
            problems.push(format!(
                "{ctx}: {}.{col} is a generated column; its value is computed, so rows cannot give it",
                table.name
            ));
        }
        // Columns each insert must give.
        for col in table
            .columns
            .values()
            .filter(|c| !c.nullable && c.default.is_none() && !c.identity && !c.is_generated())
        {
            let missing: Vec<String> = set
                .rows
                .iter()
                .enumerate()
                .filter(|(_, r)| !r.contains_key(&col.name))
                .map(|(i, _)| (i + 1).to_string())
                .collect();
            if !missing.is_empty() {
                problems.push(format!(
                    "{ctx}: {}.{} is NOT NULL without a default, so every row must give it (row {} does not)",
                    table.name,
                    col.name,
                    missing.join(", ")
                ));
            }
        }
        // A column takes ref() in every row or in none.
        let mut kinds: BTreeMap<&String, BTreeSet<bool>> = BTreeMap::new();
        for row in &set.rows {
            for (col, lit) in row.iter().filter(|(_, l)| !matches!(l, Literal::Null)) {
                kinds.entry(col).or_default().insert(matches!(lit, Literal::Ref { .. }));
            }
        }
        for col in kinds.iter().filter(|(_, k)| k.len() > 1).map(|(c, _)| c) {
            problems.push(format!("{ctx}: column {col} mixes ref() and plain values; use one or the other"));
        }
        match desired_rows(schema, set) {
            Err(p) => problems.extend(p),
            Ok(rows) => {
                let mut seen: Vec<Vec<Value>> = Vec::new();
                for row in &rows {
                    let k = row.key_values();
                    if seen.contains(&k) {
                        problems.push(format!(
                            "{ctx}: row {} is declared twice",
                            row_label(&set.table, &row.key)
                        ));
                    } else {
                        seen.push(k);
                    }
                }
            }
        }
    }
    if let Err(e) = table_order(schema) {
        problems.push(e);
    }
    problems
}

/// Tables whose rows `set`'s rows need first: foreign keys and `ref()`s to other data blocks.
pub(crate) fn parents(schema: &Schema, set: &DataSet) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = schema
        .tables
        .get(&set.table)
        .map(|t| t.foreign_keys.iter().map(|fk| fk.ref_table.clone()).collect())
        .unwrap_or_default();
    for row in &set.rows {
        for lit in row.values() {
            if let Literal::Ref { table, .. } = lit {
                out.insert(table.clone());
            }
        }
    }
    out.retain(|t| *t != set.table && schema.data.contains_key(t));
    out
}

/// Data tables, parents before children.
fn table_order(schema: &Schema) -> std::result::Result<Vec<String>, String> {
    let deps: BTreeMap<&String, BTreeSet<String>> =
        schema.data.iter().map(|(t, set)| (t, parents(schema, set))).collect();
    let mut order: Vec<String> = Vec::new();
    while order.len() < deps.len() {
        let next = deps
            .iter()
            .find(|(t, ps)| !order.contains(t) && ps.iter().all(|p| order.contains(p)))
            .map(|(t, _)| (*t).clone());
        match next {
            Some(t) => order.push(t),
            None => {
                let stuck: Vec<&str> =
                    deps.keys().filter(|t| !order.contains(t)).map(|t| t.as_str()).collect();
                return Err(format!(
                    "data blocks for {} reference each other in a cycle, so their rows cannot be ordered",
                    stuck.join(", ")
                ));
            }
        }
    }
    Ok(order)
}

// ---------------------------------------------------------------------------------------------
// Reading the database

/// What to read for one data block: enough to repeat the read when a saved plan is applied.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DataRead {
    /// The table as the schema files name it (where its rows go in `Schema::rows`).
    pub table: String,
    /// Its name in the database now (differs while a rename is pending).
    pub source: String,
    pub key: Vec<String>,
    /// Key columns first, in key order.
    pub columns: Vec<ReadColumn>,
    /// The declared keys: rows with other keys are not read. `None` reads every row (`prune`).
    #[serde(default)]
    pub keys: Option<Vec<Vec<Value>>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReadColumn {
    pub name: String,
    pub source: String,
    #[serde(rename = "type")]
    pub ty: LogicalType,
    /// For a column declared with `ref()`: read the parent's key instead of the id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<ReadRef>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReadRef {
    pub table: String,
    pub source: String,
    pub column: String,
    pub source_column: String,
    pub key: Vec<ReadKey>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReadKey {
    pub name: String,
    pub source: String,
    #[serde(rename = "type")]
    pub ty: LogicalType,
}

fn current_table<'a>(current: &'a Schema, desired: &Schema, want: &Table) -> Option<&'a Table> {
    current
        .tables
        .get(&want.name)
        .or_else(|| want.renamed_from.iter().rev().find_map(|o| current.tables.get(o)))
        // A table-level `replaces` renaming it this plan, either way (see `table_replaces`).
        .or_else(|| {
            desired.table_replaces.iter().find_map(|r| {
                let other = if r.new == want.name {
                    &r.old
                } else if r.old == want.name {
                    &r.new
                } else {
                    return None;
                };
                current.tables.get(other)
            })
        })
}

fn current_column(have: &Table, col: &Column) -> Option<String> {
    if have.columns.contains_key(&col.name) {
        return Some(col.name.clone());
    }
    col.renamed_from.iter().rev().find(|o| have.columns.contains_key(*o)).cloned()
}

/// The reads planning `desired` against `current` needs: one per data block whose table exists.
/// Columns that do not exist yet are not read (their rows are updated once they do).
pub fn reads(current: &Schema, desired: &Schema) -> Result<Vec<DataRead>> {
    let mut out = Vec::new();
    for set in desired.data.values() {
        let Some(want) = desired.tables.get(&set.table) else { continue };
        let Some(have) = current_table(current, desired, want) else { continue };
        let rows = desired_rows(desired, set).map_err(|p| Error::Schema(p.join("\n")))?;
        let mut names: Vec<String> = set.key.clone();
        for row in &set.rows {
            for c in row.keys() {
                if !names.contains(c) {
                    names.push(c.clone());
                }
            }
        }
        let mut columns = Vec::new();
        let mut key_missing = false;
        for name in names {
            let Some(col) = want.columns.get(&name) else { continue };
            let Some(source) = current_column(have, col) else {
                key_missing |= set.key.contains(&name);
                continue;
            };
            let reference = read_ref(current, desired, set, want, &name);
            columns.push(ReadColumn { name, source, ty: col.ty.clone(), reference });
        }
        if key_missing {
            continue;
        }
        let keys = (!set.prune).then(|| rows.iter().map(Row::key_values).collect());
        out.push(DataRead {
            table: set.table.clone(),
            source: have.name.clone(),
            key: set.key.clone(),
            columns,
            keys,
        });
    }
    Ok(out)
}

fn read_ref(
    current: &Schema,
    desired: &Schema,
    set: &DataSet,
    want: &Table,
    column: &str,
) -> Option<ReadRef> {
    let parent = set.rows.iter().find_map(|r| match r.get(column) {
        Some(Literal::Ref { table, .. }) => Some(table.clone()),
        _ => None,
    })?;
    let fk =
        want.foreign_keys.iter().find(|fk| fk.columns == [column.to_string()] && fk.ref_table == parent)?;
    let pset = desired.data.get(&parent)?;
    let pwant = desired.tables.get(&parent)?;
    let phave = current_table(current, desired, pwant)?;
    let source_column = current_column(phave, pwant.columns.get(&fk.ref_columns[0])?)?;
    let key = pset
        .key
        .iter()
        .map(|k| {
            let col = pwant.columns.get(k)?;
            Some(ReadKey { name: k.clone(), source: current_column(phave, col)?, ty: col.ty.clone() })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(ReadRef {
        table: parent,
        source: phave.name.clone(),
        column: fk.ref_columns[0].clone(),
        source_column,
        key,
    })
}

/// The `SELECT` for one read: each column (through `SqlWriter::read_value`), and for a `ref()`
/// column its raw id followed by the referenced row's key columns.
pub fn read_query(d: &dyn Dialect, read: &DataRead) -> String {
    let (t, p) = ("ruin_t", "ruin_p");
    let mut exprs = Vec::new();
    for c in &read.columns {
        let col = format!("{t}.{}", d.quote_ident(&c.source));
        exprs.push(d.read_value(&col, &c.ty));
        if let Some(r) = &c.reference {
            for k in &r.key {
                exprs.push(format!(
                    "(SELECT {} FROM {} {p} WHERE {p}.{} {} {col})",
                    d.read_value(&format!("{p}.{}", d.quote_ident(&k.source)), &k.ty),
                    d.quote_ident(&r.source),
                    d.quote_ident(&r.source_column),
                    d.catalog_op("=")
                ));
            }
        }
    }
    format!("SELECT {} FROM {} {t}", exprs.join(", "), d.quote_ident(&read.source))
}

/// Reads the rows each read covers, in canonical form, sorted by key.
pub fn read(db: &mut dyn Database, reads: &[DataRead]) -> Result<BTreeMap<String, Vec<Row>>> {
    let mut out = BTreeMap::new();
    for r in reads {
        let sql = read_query(db.dialect(), r);
        let records = db
            .query_rows(&sql)
            .map_err(|e| Error::Database(format!("reading the rows of data {}: {e}", r.table)))?;
        let mut rows = Vec::new();
        for record in records {
            let mut fields = record.into_iter();
            let mut cells = Vec::new();
            for c in &r.columns {
                let raw = fields.next().flatten();
                let value = match &c.reference {
                    None => canonical_read(&c.ty, raw.as_deref()),
                    Some(rf) => {
                        let keys: Vec<Option<String>> =
                            (0..rf.key.len()).map(|_| fields.next().flatten()).collect();
                        match raw {
                            None => Value::Null,
                            Some(raw) if keys.iter().any(Option::is_none) => Value::Raw(raw),
                            Some(_) => Value::Ref(RowRef {
                                table: rf.table.clone(),
                                column: rf.column.clone(),
                                key: rf
                                    .key
                                    .iter()
                                    .zip(keys)
                                    .map(|(k, v)| (k.name.clone(), canonical_read(&k.ty, v.as_deref())))
                                    .collect(),
                            }),
                        }
                    }
                };
                cells.push((c.name.clone(), value));
            }
            let values = cells.split_off(r.key.len().min(cells.len()));
            let row = Row { key: cells, values };
            if r.keys.as_ref().is_some_and(|keys| !keys.contains(&row.key_values())) {
                continue;
            }
            rows.push(row);
        }
        sort_rows(&mut rows);
        out.insert(r.table.clone(), rows);
    }
    Ok(out)
}

fn sort_rows(rows: &mut [Row]) {
    rows.sort_by_cached_key(|r| serde_json::to_string(&r.key).unwrap_or_default());
}

/// For offline plans (`ruin diff`): takes `current`'s own data blocks as the rows its database
/// holds, for every read planning `desired` would make, and its roles as ones the database
/// manages (see `roles`).
pub fn assume_applied(current: &mut Schema, desired: &Schema) -> Result<()> {
    for role in current.roles.values_mut() {
        role.managed = true;
    }
    for r in reads(current, desired)? {
        let mut rows = match current.data.get(&r.source) {
            Some(set) => desired_rows(current, set).map_err(|p| Error::Schema(p.join("\n")))?,
            None => Vec::new(),
        };
        if let Some(keys) = &r.keys {
            rows.retain(|row| keys.contains(&row.key_values()));
        }
        sort_rows(&mut rows);
        current.rows.insert(r.table, rows);
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Diffing

/// Row operations turning `current` rows into the declared ones: inserts and updates parents
/// first, then (`prune`) deletes, children first. With `defer_destructive`, deletes are left
/// out and reported instead.
pub fn diff(
    current: &BTreeMap<String, Vec<Row>>,
    desired: &Schema,
    defer_destructive: bool,
) -> Result<(Vec<LogicalOp>, Vec<Deferred>)> {
    let order = table_order(desired).map_err(Error::Schema)?;
    let mut ops = Vec::new();
    let mut deletes: Vec<(String, Vec<Row>)> = Vec::new();
    for table in order {
        let set = &desired.data[&table];
        let want = desired_rows(desired, set).map_err(|p| Error::Schema(p.join("\n")))?;
        let have = current.get(&table).map(Vec::as_slice).unwrap_or_default();
        for row in &want {
            let Some(old) = have.iter().find(|h| h.key == row.key) else {
                ops.push(LogicalOp::InsertRow {
                    table: table.clone(),
                    key: row.key.clone(),
                    values: row.values.clone(),
                });
                continue;
            };
            let mut set_cells = Vec::new();
            let mut from = Vec::new();
            for (col, value) in &row.values {
                let before = old.values.iter().find(|(c, _)| c == col).map(|(_, v)| v.clone());
                if before.as_ref() != Some(value) {
                    set_cells.push((col.clone(), value.clone()));
                    from.push((col.clone(), before));
                }
            }
            if !set_cells.is_empty() {
                ops.push(LogicalOp::UpdateRow {
                    table: table.clone(),
                    key: row.key.clone(),
                    set: set_cells,
                    from,
                });
            }
        }
        if set.prune {
            let gone: Vec<Row> =
                have.iter().filter(|h| !want.iter().any(|w| w.key == h.key)).cloned().collect();
            deletes.push((table, gone));
        }
    }
    let mut deferred = Vec::new();
    for (table, gone) in deletes.into_iter().rev() {
        for row in gone {
            if defer_destructive {
                deferred.push(Deferred::DeleteRow { table: table.clone(), row: row_label(&table, &row.key) });
            } else {
                ops.push(LogicalOp::DeleteRow { table: table.clone(), key: row.key });
            }
        }
    }
    Ok((ops, deferred))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lit(s: &str) -> Literal {
        Literal::String(s.into())
    }

    #[test]
    fn numbers_are_canonical() {
        let dec = LogicalType::Decimal { precision: Some(10), scale: Some(2) };
        assert_eq!(canonical(&dec, &lit("019.90")), Ok(Value::Number("19.9".into())));
        assert_eq!(canonical(&dec, &lit("-0.00")), Ok(Value::Number("0".into())));
        assert!(canonical(&dec, &lit("1.234")).unwrap_err().contains("rounded"));
        assert_eq!(canonical(&LogicalType::Int { bits: 32 }, &lit("+007")), Ok(Value::Number("7".into())));
        assert!(canonical(&LogicalType::Int { bits: 32 }, &lit("1.5")).is_err());
        assert_eq!(
            canonical(&LogicalType::Float { bits: 64 }, &lit("1e+20")),
            canonical(&LogicalType::Float { bits: 64 }, &Literal::Number("100000000000000000000".into()))
        );
    }

    #[test]
    fn engine_spellings_read_back_equal() {
        assert_eq!(canonical_read(&LogicalType::Bool, Some("t")), Value::Bool(true));
        assert_eq!(canonical_read(&LogicalType::Bool, Some("0")), Value::Bool(false));
        assert_eq!(
            canonical_read(&LogicalType::Char { len: Some(4) }, Some("ab  ")),
            Value::Text("ab".into())
        );
        assert_eq!(
            canonical_read(&LogicalType::Json, Some(r#"{"b": [1, 2], "a": 1.50}"#)),
            canonical(&LogicalType::Json, &Literal::Json(r#"{"a":1.5,"b":[1,2]}"#.into())).unwrap()
        );
        assert_eq!(canonical_read(&LogicalType::Int { bits: 32 }, Some("x")), Value::Raw("x".into()));
    }

    #[test]
    fn instants_are_compared_in_utc() {
        let tz = LogicalType::Timestamp { tz: true };
        let want = canonical(&tz, &lit("2024-03-01T01:30:00+02:00")).unwrap();
        assert_eq!(want, Value::Text("2024-02-29 23:30:00+00:00".into()));
        assert_eq!(canonical_read(&tz, Some("1709249400.000000")), want);
        assert_eq!(canonical_read(&tz, Some("1709249400")), want);
        assert_eq!(canonical_read(&tz, Some("-0.5")), Value::Text("1969-12-31 23:59:59.5+00:00".into()));
        let plain = LogicalType::Timestamp { tz: false };
        assert_eq!(
            canonical(&plain, &lit("2024-01-02T03:04")),
            Ok(Value::Text("2024-01-02 03:04:00".into()))
        );
        assert!(canonical(&plain, &lit("2024-01-02 03:04:00Z")).unwrap_err().contains("timestamptz"));
        assert_eq!(canonical(&LogicalType::Time, &lit("10:00:00.500")), Ok(Value::Text("10:00:00.5".into())));
    }

    #[test]
    fn labels_name_rows_by_key() {
        let key = vec![
            (
                "plan".to_string(),
                Value::Ref(RowRef {
                    table: "plans".into(),
                    column: "id".into(),
                    key: vec![("key".into(), Value::Text("pro".into()))],
                }),
            ),
            ("n".to_string(), Value::Number("2".into())),
            ("s".to_string(), Value::Text("a, b".into())),
        ];
        assert_eq!(row_label("links", &key), r#"links[pro, 2, "a, b"]"#);
    }
}
