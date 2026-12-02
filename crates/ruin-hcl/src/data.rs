//! `data` blocks: reference rows declared with the schema (see `ruin_core::data`).
//!
//! ```hcl
//! data "plans" {
//!   table = table.plans
//!   key   = [column.key]
//!   prune = false
//!   rows = [
//!     { key = "free", name = "Free", monthly_credits = 1000 },
//!   ]
//! }
//! ```
//!
//! `rows` may instead be `file("data/plans.csv")` or `file("plans.json")`, relative to the file
//! the block is in. A link table names its parents with `ref(table.plans, "pro")`.

use std::fmt::Write as _;
use std::path::Path;

use hcl::{Block, Expression, ObjectKey};
use indexmap::IndexMap;
use ruin_core::data::{DataSet, Literal, Row, Value};

use crate::{Result, attr, bool_attr, check_attrs, invalid, label, name_ref, quote, single_ref};

/// The function `keep_number_text` turns numbers in `rows` into, carrying their source text.
pub(crate) const NUMBER_MARKER: &str = "__ruin_number";

/// Parses a `data` block declared in `file` (whose directory `file()` paths are relative to).
pub(crate) fn parse_block(block: &Block, file: &str) -> Result<DataSet> {
    let name = label(block)?;
    let ctx = format!("data {name}");
    check_attrs(&block.body, &ctx, &["table", "key", "rows", "prune", "enabled"])?;
    if let Some(nested) = block.body.blocks().next() {
        return Err(invalid(format!("{ctx}: unexpected block `{}`", nested.identifier.as_str())));
    }
    let table = match attr(&block.body, "table") {
        Some(Expression::String(s)) => s.clone(),
        Some(e) => {
            single_ref(e, "table").ok_or_else(|| invalid(format!("{ctx}: `table` must be table.<name>")))?
        }
        None => return Err(invalid(format!("{ctx}: missing `table`"))),
    };
    let key = match attr(&block.body, "key") {
        Some(Expression::Array(items)) => items
            .iter()
            .map(|i| match i {
                Expression::String(s) => Ok(s.clone()),
                _ => single_ref(i, "column")
                    .ok_or_else(|| invalid(format!("{ctx}: `key` expects column.<name>"))),
            })
            .collect::<Result<Vec<_>>>()?,
        Some(_) => return Err(invalid(format!("{ctx}: `key` must be a list, e.g. [column.key]"))),
        None => return Err(invalid(format!("{ctx}: missing `key` (the columns identifying a row)"))),
    };
    let prune = bool_attr(&block.body, "prune", false, &ctx)?;
    let rows = match attr(&block.body, "rows") {
        None => return Err(invalid(format!("{ctx}: missing `rows`"))),
        Some(Expression::Array(items)) => items
            .iter()
            .enumerate()
            .map(|(i, item)| row(item, &format!("{ctx}, row {}", i + 1)))
            .collect::<Result<Vec<_>>>()?,
        Some(Expression::FuncCall(call)) if call.name.name.as_str() == "file" => match call.args.as_slice() {
            [Expression::String(path)] => load_file(file, path, &ctx)?,
            _ => return Err(invalid(format!("{ctx}: file() takes one string, the path"))),
        },
        Some(_) => return Err(invalid(format!("{ctx}: `rows` must be a list of objects or file(\"...\")"))),
    };
    Ok(DataSet { name, table, key, prune, rows })
}

fn row(expr: &Expression, ctx: &str) -> Result<IndexMap<String, Literal>> {
    let Expression::Object(obj) = expr else {
        return Err(invalid(format!("{ctx}: expected an object, {{ column = value, ... }}")));
    };
    let mut out = IndexMap::new();
    for (k, v) in obj {
        let column = match k {
            ObjectKey::Identifier(id) => id.as_str().to_string(),
            ObjectKey::Expression(Expression::String(s)) => s.clone(),
            ObjectKey::Expression(e) => match single_ref(e, "column") {
                Some(c) => c,
                None => return Err(invalid(format!("{ctx}: column names must be plain names or strings"))),
            },
            _ => return Err(invalid(format!("{ctx}: column names must be plain names or strings"))),
        };
        let value = literal(v).map_err(|e| invalid(format!("{ctx}, {column}: {e}")))?;
        if out.insert(column.clone(), value).is_some() {
            return Err(invalid(format!("{ctx}: column {column} given twice")));
        }
    }
    Ok(out)
}

fn number_text(expr: &Expression) -> Option<String> {
    match expr {
        Expression::Number(n) => Some(n.to_string()),
        Expression::FuncCall(call) if call.name.name.as_str() == NUMBER_MARKER => {
            match call.args.as_slice() {
                [Expression::String(s)] => Some(s.clone()),
                _ => None,
            }
        }
        Expression::Operation(op) => match op.as_ref() {
            hcl::expr::Operation::Unary(u) if u.operator == hcl::expr::UnaryOperator::Neg => {
                number_text(&u.expr).map(|t| format!("-{t}"))
            }
            _ => None,
        },
        _ => None,
    }
}

fn literal(expr: &Expression) -> std::result::Result<Literal, String> {
    if let Some(n) = number_text(expr) {
        return Ok(Literal::Number(n));
    }
    Ok(match expr {
        Expression::Null => Literal::Null,
        Expression::Bool(b) => Literal::Bool(*b),
        Expression::String(s) => Literal::String(s.clone()),
        Expression::TemplateExpr(_) => Literal::String(crate::string_value(expr)?),
        Expression::Array(_) | Expression::Object(_) => Literal::Json(json(expr)?.to_string()),
        Expression::FuncCall(call) if call.name.name.as_str() == "ref" => {
            let [target, key] = call.args.as_slice() else {
                return Err("ref() takes the table and its row's key: ref(table.plans, \"pro\")".into());
            };
            let table = single_ref(target, "table").ok_or("ref()'s first argument must be table.<name>")?;
            let key = match key {
                Expression::Array(items) => {
                    items.iter().map(literal).collect::<std::result::Result<_, _>>()?
                }
                other => vec![literal(other)?],
            };
            Literal::Ref { table, key }
        }
        Expression::FuncCall(call) => return Err(format!("unknown function {}()", call.name.name.as_str())),
        _ => return Err("expected a string, number, bool, null, object, list or ref(...)".into()),
    })
}

/// An object or list written in HCL, as JSON (for `json` columns).
fn json(expr: &Expression) -> std::result::Result<serde_json::Value, String> {
    if let Some(n) = number_text(expr) {
        return serde_json::from_str(&n).map_err(|_| format!("{n} is not a JSON number"));
    }
    Ok(match expr {
        Expression::Null => serde_json::Value::Null,
        Expression::Bool(b) => serde_json::Value::Bool(*b),
        Expression::String(s) => serde_json::Value::String(s.clone()),
        Expression::Array(items) => {
            serde_json::Value::Array(items.iter().map(json).collect::<Result<_, _>>()?)
        }
        Expression::Object(obj) => {
            let mut map = serde_json::Map::new();
            for (k, v) in obj {
                let key = match k {
                    ObjectKey::Identifier(id) => id.as_str().to_string(),
                    ObjectKey::Expression(Expression::String(s)) => s.clone(),
                    _ => return Err("object keys must be names or strings".into()),
                };
                map.insert(key, json(v)?);
            }
            serde_json::Value::Object(map)
        }
        _ => return Err("only literal values can go in a JSON value".into()),
    })
}

fn load_file(hcl_file: &str, path: &str, ctx: &str) -> Result<Vec<IndexMap<String, Literal>>> {
    let base = Path::new(hcl_file).parent().filter(|_| !hcl_file.starts_with('<')).unwrap_or(Path::new(""));
    let full = base.join(path);
    let text = std::fs::read_to_string(&full)
        .map_err(|error| invalid(format!("{ctx}: reading {}: {error}", full.display())))?;
    let file_ctx = format!("{ctx}, {}", full.display());
    match full.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() {
        Some("csv") => csv_rows(&text).map_err(|e| invalid(format!("{file_ctx}: {e}"))),
        Some("json") => json_rows(&text).map_err(|e| invalid(format!("{file_ctx}: {e}"))),
        _ => Err(invalid(format!("{ctx}: file() reads .csv or .json files, not {path}"))),
    }
}

/// An array of objects; JSON's own types map onto literals, nested objects and lists to `json`.
fn json_rows(text: &str) -> std::result::Result<Vec<IndexMap<String, Literal>>, String> {
    let value: serde_json::Value = serde_json::from_str(text).map_err(|e| format!("not valid JSON: {e}"))?;
    let serde_json::Value::Array(items) = value else {
        return Err("expected an array of objects".into());
    };
    items
        .into_iter()
        .enumerate()
        .map(|(i, item)| {
            let serde_json::Value::Object(map) = item else {
                return Err(format!("item {} is not an object", i + 1));
            };
            Ok(map
                .into_iter()
                .map(|(k, v)| {
                    let lit = match v {
                        serde_json::Value::Null => Literal::Null,
                        serde_json::Value::Bool(b) => Literal::Bool(b),
                        serde_json::Value::Number(n) => Literal::Number(n.to_string()),
                        serde_json::Value::String(s) => Literal::String(s),
                        other => Literal::Json(other.to_string()),
                    };
                    (k, lit)
                })
                .collect())
        })
        .collect()
}

/// A header row of column names, then records (RFC 4180: `"` quoting with `""` inside, fields
/// may span lines, CRLF or LF). An empty unquoted field is NULL; `""` is the empty string.
pub(crate) fn csv_rows(text: &str) -> std::result::Result<Vec<IndexMap<String, Literal>>, String> {
    let records = parse_csv(text)?;
    let mut records = records.into_iter();
    let Some(header) = records.next() else { return Ok(Vec::new()) };
    let header: Vec<String> = header
        .into_iter()
        .map(
            |(f, quoted)| {
                if f.is_empty() && !quoted { Err("empty column name in the header") } else { Ok(f) }
            },
        )
        .collect::<std::result::Result<_, _>>()?;
    records
        .enumerate()
        .map(|(i, record)| {
            if record.len() != header.len() {
                return Err(format!(
                    "record {} has {} fields, the header {}",
                    i + 1,
                    record.len(),
                    header.len()
                ));
            }
            Ok(header
                .iter()
                .cloned()
                .zip(record)
                .map(|(c, (f, quoted))| {
                    (c, if f.is_empty() && !quoted { Literal::Null } else { Literal::String(f) })
                })
                .collect())
        })
        .collect()
}

/// Records of (field, was it quoted). Blank lines are skipped.
fn parse_csv(text: &str) -> std::result::Result<Vec<Vec<(String, bool)>>, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut records = Vec::new();
    let mut record: Vec<(String, bool)> = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    let mut line = 1;
    let mut at_start = true; // of a field
    while let Some(c) = chars.next() {
        match c {
            '"' if at_start => {
                quoted = true;
                at_start = false;
                loop {
                    match chars.next() {
                        None => return Err(format!("line {line}: unterminated quoted field")),
                        Some('"') if chars.peek() == Some(&'"') => {
                            chars.next();
                            field.push('"');
                        }
                        Some('"') => break,
                        Some(c) => {
                            if c == '\n' {
                                line += 1;
                            }
                            field.push(c);
                        }
                    }
                }
                if !matches!(chars.peek(), None | Some(',') | Some('\n') | Some('\r')) {
                    return Err(format!("line {line}: unexpected text after a quoted field"));
                }
            }
            ',' => {
                record.push((std::mem::take(&mut field), quoted));
                quoted = false;
                at_start = true;
            }
            '\r' if chars.peek() == Some(&'\n') => {}
            '\n' => {
                record.push((std::mem::take(&mut field), quoted));
                if !(record.len() == 1 && record[0].0.is_empty() && !record[0].1) {
                    records.push(std::mem::take(&mut record));
                }
                record.clear();
                quoted = false;
                at_start = true;
                line += 1;
            }
            '"' => {
                return Err(format!("line {line}: a quote inside an unquoted field (quote the whole field)"));
            }
            c => {
                field.push(c);
                at_start = false;
            }
        }
    }
    if !at_start || !record.is_empty() || quoted {
        record.push((field, quoted));
        records.push(record);
    }
    Ok(records)
}

/// A `data` block holding `rows` (as read from the database), for `ruin dump --data`.
pub fn data_to_hcl(table: &str, key: &[String], rows: &[Row]) -> String {
    let mut out = String::new();
    writeln!(out, "data {} {{", quote(table)).unwrap();
    writeln!(out, "  table = {}", name_ref("table", &[table])).unwrap();
    let key_refs: Vec<String> = key.iter().map(|k| name_ref("column", &[k])).collect();
    writeln!(out, "  key   = [{}]", key_refs.join(", ")).unwrap();
    writeln!(out, "  rows = [").unwrap();
    for row in rows {
        let cells: Vec<String> = row
            .key
            .iter()
            .chain(&row.values)
            .map(|(c, v)| {
                let name = if hcl_edit::Ident::try_new(c.as_str()).is_ok() { c.clone() } else { quote(c) };
                format!("{name} = {}", value_hcl(v))
            })
            .collect();
        writeln!(out, "    {{ {} }},", cells.join(", ")).unwrap();
    }
    writeln!(out, "  ]").unwrap();
    out.push_str("}\n");
    out
}

fn value_hcl(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.clone(),
        Value::Text(s) | Value::Raw(s) => quote(s),
        Value::Ref(r) => quote(&r.key.first().map(|(_, v)| v.to_string()).unwrap_or_default()),
    }
}

/// Keeps the exact text of numbers in `rows` (HCL numbers are floats), like `default` does.
pub(crate) fn keep_row_numbers(expr: &mut hcl_edit::expr::Expression) {
    use hcl_edit::expr::{Expression as E, FuncCall};
    match expr {
        E::Number(n) => {
            if let Some(text) = n.as_repr().map(|r| r.split_whitespace().collect::<String>()) {
                let call =
                    FuncCall::new(hcl::Identifier::unchecked(NUMBER_MARKER), vec![E::from(text)].into());
                *expr = E::from(call);
            }
        }
        E::Array(items) => items.iter_mut().for_each(keep_row_numbers),
        E::Object(obj) => obj.iter_mut().for_each(|(_, v)| keep_row_numbers(v.expr_mut())),
        E::FuncCall(call) => call.args.iter_mut().for_each(keep_row_numbers),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_quoting() {
        let rows =
            csv_rows("code,name,note\r\na,\"Say \"\"hi\"\", ok\",\nb,\"two\nlines\",\"\"\n\n").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["name"], Literal::String("Say \"hi\", ok".into()));
        assert_eq!(rows[0]["note"], Literal::Null);
        assert_eq!(rows[1]["name"], Literal::String("two\nlines".into()));
        assert_eq!(rows[1]["note"], Literal::String(String::new()));
        assert!(csv_rows("a,b\n1\n").unwrap_err().contains("record 1 has 1 fields"));
        assert!(csv_rows("a\n\"x\n").unwrap_err().contains("unterminated"));
        assert!(csv_rows("a\nx\"y\n").unwrap_err().contains("quote inside"));
    }

    #[test]
    fn json_rows_keep_types() {
        let rows = json_rows(r#"[{"k": "a", "n": 1.50, "b": true, "z": null, "j": {"x": [1]}}]"#).unwrap();
        assert_eq!(rows[0]["n"], Literal::Number("1.5".into()));
        assert_eq!(rows[0]["b"], Literal::Bool(true));
        assert_eq!(rows[0]["z"], Literal::Null);
        assert_eq!(rows[0]["j"], Literal::Json(r#"{"x":[1]}"#.into()));
        assert!(json_rows("{}").is_err());
    }

    const TABLES: &str = r#"
feature "extras" { default = false }
feature "tiers" { lifecycle = true }

table "plans" {
  column "id" {
    type     = bigint
    identity = true
  }
  column "code" {
    type = varchar(20)
    null = false
  }
  column "credits" {
    type = int
    null = false
  }
  column "price" {
    type = decimal(30, 2)
  }
  column "settings" {
    type = json
  }
  column "colour" {
    type    = varchar(20)
    enabled = feature.extras
  }
  column "tier" {
    type = varchar(20)
    from {
      feature = tiers.migrate
    }
  }
  primary_key { columns = [column.id] }
  unique "plans_code_key" { columns = [column.code] }
}

table "caps" {
  column "id" {
    type     = bigint
    identity = true
  }
  column "code" {
    type = varchar(20)
    null = false
  }
  column "plan_id" {
    type = bigint
  }
  primary_key { columns = [column.id] }
  unique "caps_code_key" { columns = [column.code] }
  foreign_key "caps_plan_fk" {
    columns    = [column.plan_id]
    references = [table.plans.column.id]
  }
}
"#;

    fn with(data: &str) -> crate::Result<ruin_core::Schema> {
        crate::parse_str(&format!("{TABLES}\n{data}"))
    }

    fn problems(data: &str) -> String {
        with(data).unwrap().validate().unwrap_err()
    }

    const PLANS: &str = r#"
data "plans" {
  table = table.plans
  key   = [column.code]
  rows = [
    { code = "free", credits = 1000, price = 123456789012345678.55, settings = { a = [1, -2.5], b = null } },
    { code = "pro", credits = -5 },
  ]
}
"#;

    #[test]
    fn rows_parse_with_exact_numbers_and_json() {
        let schema = with(PLANS).unwrap();
        schema.validate().unwrap();
        let set = &schema.data["plans"];
        assert_eq!(set.name, "plans");
        assert_eq!(set.key, ["code"]);
        assert!(!set.prune);
        assert_eq!(set.rows[0]["price"], Literal::Number("123456789012345678.55".into()));
        assert_eq!(set.rows[0]["settings"], Literal::Json(r#"{"a":[1,-2.5],"b":null}"#.into()));
        assert_eq!(set.rows[1]["credits"], Literal::Number("-5".into()));
    }

    #[test]
    fn refs_name_the_parent_row_by_key() {
        let caps = r#"
data "caps" {
  table = table.caps
  key   = [column.code]
  prune = true
  rows = [
    { code = "export", plan_id = ref(table.plans, "pro") },
  ]
}
"#;
        let schema = with(&format!("{PLANS}{caps}")).unwrap();
        schema.validate().unwrap();
        assert!(schema.data["caps"].prune);
        assert_eq!(
            schema.data["caps"].rows[0]["plan_id"],
            Literal::Ref { table: "plans".into(), key: vec![Literal::String("pro".into())] }
        );
        let missing = caps.replace("\"pro\")", "\"gold\")");
        let err = with(&format!("{PLANS}{missing}")).unwrap().validate().unwrap_err();
        assert!(err.contains("no row plans[gold] in data plans"), "{err}");
        let err = problems(caps);
        assert!(err.contains("plans has no data block"), "{err}");
    }

    #[test]
    fn data_blocks_are_checked_against_the_table() {
        let block = |rows: &str, key: &str| {
            format!(
                "data \"plans\" {{\n  table = table.plans\n  key = [{key}]\n  rows = [\n{rows}\n  ]\n}}\n"
            )
        };
        let err = problems(&block("{ code = \"a\", credits = 1, nope = 1 },", "column.code"));
        assert!(err.contains("table plans has no column nope"), "{err}");
        let err = problems(&block("{ code = \"a\", credits = 1 },", "column.credits"));
        assert!(err.contains("must be the primary key or a unique key"), "{err}");
        let err = problems(&block("{ code = \"a\" },", "column.code"));
        assert!(err.contains("plans.credits is NOT NULL without a default"), "{err}");
        let err = problems(&block("{ code = \"a\", credits = 1, price = 1.005 },", "column.code"));
        assert!(err.contains("more decimal places"), "{err}");
        let err = problems(&block("{ code = \"a\", credits = \"many\" },", "column.code"));
        assert!(err.contains("expected a whole number"), "{err}");
        let err =
            problems(&block("{ code = \"a\", credits = 1 },\n{ code = \"a\", credits = 2 },", "column.code"));
        assert!(err.contains("row plans[a] is declared twice"), "{err}");
        let err = problems(&block("{ credits = 1 },", "column.code"));
        assert!(err.contains("no value for key column code"), "{err}");
    }

    #[test]
    fn data_blocks_follow_features() {
        let colour = "data \"plans\" {\n  table = table.plans\n  key = [column.code]\n  rows = [\n    \
                      { code = \"a\", credits = 1, colour = \"red\" },\n  ]\n}\n";
        let err = with(colour).unwrap_err().to_string();
        assert!(err.contains("column plans.colour is disabled (extras=off)"), "{err}");
        // Gated like the column, it is simply not managed.
        let gated = colour.replace("table = table.plans", "table = table.plans\n  enabled = feature.extras");
        assert!(with(&gated).unwrap().data.is_empty());

        let tier = colour.replace("colour = \"red\"", "tier = \"paid\"");
        let err = with(&tier).unwrap_err().to_string();
        assert!(
            err.contains("column plans.tier does not exist at this lifecycle stage (tiers is at off)"),
            "{err}"
        );
        let overrides = [("tiers".to_string(), "migrate".to_string())].into_iter().collect();
        let loaded = crate::parse_str_with(&format!("{TABLES}\n{tier}"), &overrides).unwrap();
        loaded.schema.validate().unwrap();
    }

    #[test]
    fn data_blocks_follow_a_table_a_lifecycle_feature_adds() {
        let schema = r#"
feature "lookup" { lifecycle = true }
table "statuses" {
  from { feature = lookup }
  column "id" { type = int }
  column "code" { type = varchar(20) }
  primary_key { columns = [column.id] }
  unique "statuses_code_key" { columns = [column.code] }
}
data "statuses" {
  table = table.statuses
  key   = [column.code]
  rows  = [{ id = 1, code = "new" }]
}
"#;
        let at = |stage: &str| {
            let overrides = [("lookup".to_string(), stage.to_string())].into_iter().collect();
            crate::parse_str_with(schema, &overrides).unwrap().schema
        };
        // Absent with its table at off; managed from expand.
        assert!(at("off").data.is_empty());
        let expand = at("expand");
        assert_eq!(expand.data["statuses"].rows.len(), 1);
        expand.validate().unwrap();
        // Still checked while absent: one block per table, declared columns.
        let twice = format!(
            "{schema}{}",
            schema[schema.find("data ").unwrap()..].replace("data \"statuses\"", "data \"more\"")
        );
        let overrides = [("lookup".to_string(), "off".to_string())].into_iter().collect();
        let err = crate::parse_str_with(&twice, &overrides).unwrap_err().to_string();
        assert!(err.contains("already has data block"), "{err}");
        let typo = schema.replace("{ id = 1, code", "{ id = 1, kode");
        let err = crate::parse_str_with(&typo, &overrides).unwrap_err().to_string();
        assert!(err.contains("table statuses has no column kode"), "{err}");
        // And gone again with a table removed at contract.
        let until = schema.replace("from { feature = lookup }", "until = lookup");
        let overrides = [("lookup".to_string(), "contract".to_string())].into_iter().collect();
        assert!(crate::parse_str_with(&until, &overrides).unwrap().schema.data.is_empty());
    }

    #[test]
    fn one_data_block_per_table() {
        let twice = format!("{PLANS}{}", PLANS.replace("data \"plans\"", "data \"more_plans\""));
        let err = with(&twice).unwrap_err().to_string();
        assert!(err.contains("already has data block plans"), "{err}");
    }
}
