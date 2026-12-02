//! `step` blocks: one-off data changes, run once per database and recorded (see
//! `ruin_core::steps`).
//!
//! ```hcl
//! step "retire_payments_request" {
//!   description = "Retire payments.request"
//!   sql         = "UPDATE capabilities SET status = 'retired' WHERE slug = 'payments.request'"
//! }
//!
//! step "backfill_owners" {
//!   feature    = owner_split.migrate
//!   table      = table.accounts
//!   set        = { owner_id = sql("(SELECT id FROM users WHERE users.account_id = accounts.id)") }
//!   where      = sql("owner_id IS NULL")
//!   batch_size = 500
//!   verify     = sql("SELECT count(*) = 0 FROM accounts WHERE owner_id IS NULL")
//! }
//!
//! step "dedupe_emails" {
//!   sql    = <<-SQL
//!     UPDATE users SET email = NULL
//!     WHERE id NOT IN (SELECT keep FROM (SELECT min(id) AS keep FROM users GROUP BY email) k)
//!   SQL
//!   before = [unique.users_email_key]   # runs just before the plan adds it
//! }
//!
//! step "receipts_reissued" {
//!   feature = receipts_v2.migrate
//!   verify  = sql("SELECT NOT EXISTS (SELECT 1 FROM receipts WHERE version = 1)")
//! }
//! ```

use hcl::{Block, Expression, ObjectKey};
use ruin_core::schema::Schema;
use ruin_core::steps::{Action, DataStep, SetValue, Trigger};

use crate::features::{Features, batch_size};
use crate::{Result, attr, check_attrs, invalid, label, single_ref, string_value};

pub(crate) fn parse_block(block: &Block, features: &Features) -> Result<DataStep> {
    let name = label(block)?;
    let ctx = format!("step {name}");
    check_attrs(
        &block.body,
        &ctx,
        &[
            "description",
            "feature",
            "sql",
            "table",
            "set",
            "where",
            "batch_size",
            "verify",
            "after",
            "before",
        ],
    )?;
    if let Some(nested) = block.body.blocks().next() {
        return Err(invalid(format!("{ctx}: unexpected block `{}`", nested.identifier.as_str())));
    }
    let text = |key: &str| -> Result<Option<String>> {
        attr(&block.body, key)
            .map(|e| sql_text(e).map_err(|why| invalid(format!("{ctx}: `{key}` {why}"))))
            .transpose()
    };
    let description = text("description")?;
    let when = attr(&block.body, "feature").map(|e| features.step_trigger(e, &ctx)).transpose()?;
    let verify = text("verify")?;
    let sql = text("sql")?;
    let filter = text("where")?;
    let batch = batch_size(&block.body, &ctx)?;
    let table = match attr(&block.body, "table") {
        None => None,
        Some(Expression::String(s)) => Some(s.clone()),
        Some(e) => Some(
            single_ref(e, "table").ok_or_else(|| invalid(format!("{ctx}: `table` must be table.<name>")))?,
        ),
    };
    let set = attr(&block.body, "set").map(|e| assignments(e, &ctx)).transpose()?;

    let action = match (sql, set) {
        (Some(_), Some(_)) => {
            return Err(invalid(format!("{ctx}: give either `sql` or `set` (with `table`), not both")));
        }
        (Some(sql), None) => {
            if let Some(key) =
                [("table", table.is_some()), ("where", filter.is_some()), ("batch_size", batch.is_some())]
                    .into_iter()
                    .find_map(|(k, given)| given.then_some(k))
            {
                return Err(invalid(format!("{ctx}: `{key}` goes with `set`, not `sql`")));
            }
            if sql.trim().is_empty() {
                return Err(invalid(format!("{ctx}: `sql` is empty")));
            }
            Action::Sql { sql }
        }
        (None, Some(set)) => {
            let Some(table) = table else {
                return Err(invalid(format!("{ctx}: `set` needs `table`, the table it updates")));
            };
            Action::Set { table, set, filter, batch_size: batch }
        }
        (None, None) => {
            if table.is_some() || filter.is_some() || batch.is_some() {
                return Err(invalid(format!("{ctx}: `table`, `where` and `batch_size` go with `set`")));
            }
            if verify.is_none() {
                return Err(invalid(format!(
                    "{ctx}: nothing to do: give `sql`, `set` (with `table`), or `verify` alone (a check the \
                     application's own transform must satisfy)"
                )));
            }
            Action::Verify
        }
    };
    let after = match attr(&block.body, "after") {
        None => Vec::new(),
        Some(Expression::Array(items)) => items
            .iter()
            .map(|i| match i {
                Expression::String(s) => Ok(s.clone()),
                _ => single_ref(i, "step")
                    .ok_or_else(|| invalid(format!("{ctx}: `after` expects step.<name>"))),
            })
            .collect::<Result<Vec<_>>>()?,
        Some(_) => return Err(invalid(format!("{ctx}: `after` must be a list, e.g. [step.other]"))),
    };
    let before = match attr(&block.body, "before") {
        None => Vec::new(),
        Some(Expression::Array(items)) => items
            .iter()
            .map(|i| {
                BEFORE_KINDS
                    .iter()
                    .find_map(|kind| single_ref(i, kind).map(|name| format!("{kind}.{name}")))
                    .ok_or_else(|| {
                        invalid(format!(
                            "{ctx}: `before` expects unique.<name>, index.<name>, check.<name> or foreign_key.<name>"
                        ))
                    })
            })
            .collect::<Result<Vec<_>>>()?,
        Some(_) => return Err(invalid(format!("{ctx}: `before` must be a list, e.g. [unique.users_email_key]"))),
    };
    if !before.is_empty() && matches!(action, Action::Verify) {
        return Err(invalid(format!(
            "{ctx}: `before` needs something to run (`sql` or `set`); a verify-only step changes nothing"
        )));
    }
    Ok(DataStep { name, description, when, action, verify, after, before })
}

/// What a step's `before` can name: the constraints and indexes whose addition it prepares for.
pub(crate) const BEFORE_KINDS: [&str; 4] = ["unique", "index", "check", "foreign_key"];

/// `sql("...")`, a string or a heredoc.
fn sql_text(expr: &Expression) -> std::result::Result<String, String> {
    match expr {
        Expression::FuncCall(call) if call.name.name.as_str() == "sql" => match call.args.as_slice() {
            [arg] => string_value(arg),
            _ => Err("sql() takes one string".into()),
        },
        _ => string_value(expr).map_err(|_| "must be a string, heredoc or sql(\"...\")".to_string()),
    }
}

/// `{ column = value, ... }`: `sql("...")` for an expression, else a literal.
fn assignments(expr: &Expression, ctx: &str) -> Result<Vec<(String, SetValue)>> {
    let Expression::Object(obj) = expr else {
        return Err(invalid(format!("{ctx}: `set` must be an object, {{ column = sql(\"...\"), ... }}")));
    };
    let mut out: Vec<(String, SetValue)> = Vec::new();
    for (k, v) in obj {
        let column = match k {
            ObjectKey::Identifier(id) => id.as_str().to_string(),
            ObjectKey::Expression(Expression::String(s)) => s.clone(),
            ObjectKey::Expression(e) => single_ref(e, "column")
                .ok_or_else(|| invalid(format!("{ctx}: `set` keys must be column names")))?,
            _ => return Err(invalid(format!("{ctx}: `set` keys must be column names"))),
        };
        let value = match v {
            Expression::FuncCall(call) if call.name.name.as_str() == "sql" => {
                SetValue::Sql(sql_text(v).map_err(|why| invalid(format!("{ctx}, set {column}: {why}")))?)
            }
            Expression::Null => SetValue::Null,
            Expression::Bool(b) => SetValue::Bool(*b),
            Expression::Number(n) => SetValue::Number(n.to_string()),
            Expression::Operation(op) => match op.as_ref() {
                hcl::expr::Operation::Unary(u) if u.operator == hcl::expr::UnaryOperator::Neg => {
                    match &u.expr {
                        Expression::Number(n) => SetValue::Number(format!("-{n}")),
                        _ => {
                            return Err(invalid(format!(
                                "{ctx}, set {column}: use sql(\"...\") for expressions"
                            )));
                        }
                    }
                }
                _ => return Err(invalid(format!("{ctx}, set {column}: use sql(\"...\") for expressions"))),
            },
            other => SetValue::Text(
                string_value(other)
                    .map_err(|_| invalid(format!("{ctx}, set {column}: use sql(\"...\") for expressions")))?,
            ),
        };
        if out.iter().any(|(c, _)| *c == column) {
            return Err(invalid(format!("{ctx}: `set` names {column} twice")));
        }
        out.push((column, value));
    }
    if out.is_empty() {
        return Err(invalid(format!("{ctx}: `set` names no columns")));
    }
    Ok(out)
}

/// Checks the steps against the schema they run on: `after` names declared steps without a
/// cycle, `before` declared constraints, and a `set` step due at this stage updates a table and columns that exist then. (A step
/// waiting for a later stage is checked when the environment gets there; one past its stage never
/// runs.)
pub(crate) fn check(
    schema: &Schema,
    features: &Features,
    constraints: &std::collections::BTreeSet<String>,
) -> Result<()> {
    ruin_core::steps::order(&schema.steps).map_err(invalid)?;
    for step in schema.steps.values() {
        if let Some(unknown) = step.before.iter().find(|b| !constraints.contains(*b)) {
            return Err(invalid(format!(
                "step {}: `before` names {unknown}, which no table declares",
                step.name
            )));
        }
        let due_here = match &step.when {
            None => true,
            Some(Trigger::Flag { enabled, .. }) => *enabled,
            Some(Trigger::Stage { feature, stage }) => features.stage(feature) == Some(*stage),
        };
        let Action::Set { table, set, .. } = &step.action else { continue };
        if !due_here {
            continue;
        }
        let at = match &step.when {
            Some(Trigger::Stage { feature, stage }) => format!(" at {feature}.{stage}"),
            _ => String::new(),
        };
        let Some(t) = schema.tables.get(table) else {
            return Err(invalid(format!("step {}: table {table} does not exist{at}", step.name)));
        };
        for (column, _) in set {
            if !t.columns.contains_key(column) {
                return Err(invalid(format!(
                    "step {}: column {table}.{column} does not exist{at}",
                    step.name
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use ruin_core::lifecycle::Stage;
    use ruin_core::steps::{Action, SetValue, Trigger};

    const TABLES: &str = r#"
feature "owner_split" { lifecycle = true }
feature "beta" { default = false }

table "accounts" {
  column "id" { type = int }
  column "owner_id" {
    type = int
    from { feature = owner_split.expand }
  }
  primary_key { columns = [column.id] }
}
"#;

    fn parse(steps: &str, stage: &str) -> crate::Result<ruin_core::Schema> {
        let overrides = [("owner_split".to_string(), stage.to_string())].into();
        crate::parse_str_with(&format!("{TABLES}\n{steps}"), &overrides).map(|l| l.schema)
    }

    fn err(steps: &str) -> String {
        parse(steps, "migrate").unwrap_err().to_string()
    }

    #[test]
    fn the_three_forms_parse() {
        let schema = parse(
            r#"
step "retire" {
  description = "Retire it"
  sql = <<-SQL
    UPDATE accounts SET id = id
  SQL
}
step "backfill_owners" {
  feature    = owner_split.migrate
  table      = "accounts"
  set        = { owner_id = sql("id * 2"), id = 5 }
  where      = sql("owner_id IS NULL")
  batch_size = 500
  verify     = sql("SELECT count(*) = 0 FROM accounts WHERE owner_id IS NULL")
  after      = [step.retire]
}
step "gate" {
  feature = owner_split.contract
  verify  = "SELECT true"
}
step "beta_only" {
  feature = beta
  sql     = "UPDATE accounts SET id = id"
}
"#,
            "migrate",
        )
        .unwrap();
        let retire = &schema.steps["retire"];
        assert_eq!(retire.action, Action::Sql { sql: "UPDATE accounts SET id = id\n".into() });
        assert_eq!(retire.description.as_deref(), Some("Retire it"));
        let fill = &schema.steps["backfill_owners"];
        assert_eq!(fill.when, Some(Trigger::Stage { feature: "owner_split".into(), stage: Stage::Migrate }));
        assert_eq!(
            fill.action,
            Action::Set {
                table: "accounts".into(),
                set: vec![
                    ("owner_id".into(), SetValue::Sql("id * 2".into())),
                    ("id".into(), SetValue::Number("5".into()))
                ],
                filter: Some("owner_id IS NULL".into()),
                batch_size: Some(500),
            }
        );
        assert_eq!(fill.after, ["retire"]);
        assert_eq!(schema.steps["gate"].action, Action::Verify);
        assert_eq!(
            schema.steps["beta_only"].when,
            Some(Trigger::Flag { feature: "beta".into(), enabled: false })
        );
    }

    #[test]
    fn mistakes_are_explained() {
        let e = err("step \"s\" {\n  feature = owner_split\n  sql = \"UPDATE accounts SET id = 1\"\n}\n");
        assert!(e.contains("say at which stage the step runs, e.g. feature = owner_split.migrate"), "{e}");
        let e = err("step \"s\" {\n  feature = beta.expand\n  sql = \"x\"\n}\n");
        assert!(e.contains("on/off feature; it has no stages"), "{e}");
        let e = err("step \"s\" {\n  sql = \"x\"\n  table = \"accounts\"\n  set = { id = 1 }\n}\n");
        assert!(e.contains("either `sql` or `set`"), "{e}");
        let e = err("step \"s\" {\n  set = { id = 1 }\n}\n");
        assert!(e.contains("`set` needs `table`"), "{e}");
        let e = err("step \"s\" {\n  description = \"nothing\"\n}\n");
        assert!(e.contains("nothing to do"), "{e}");
        let e = err("step \"s\" {\n  sql = \"x\"\n  batch_size = 5\n}\n");
        assert!(e.contains("`batch_size` goes with `set`"), "{e}");
        let e = err("step \"s\" {\n  sql = \"x\"\n  after = [step.nope]\n}\n");
        assert!(e.contains("step nope, which is not declared"), "{e}");
        let e = err(
            "step \"a\" {\n  sql = \"x\"\n  after = [step.b]\n}\nstep \"b\" {\n  sql = \"x\"\n  after = [step.a]\n}\n",
        );
        assert!(e.contains("steps a, b: their `after` lists form a cycle"), "{e}");
        let e = err("step \"s\" {\n  table = table.accounts\n  set = { nope = 1 }\n}\n");
        assert!(e.contains("column accounts.nope does not exist"), "{e}");
    }

    #[test]
    fn before_names_constraints() {
        let with_key = TABLES.replace(
            "  primary_key { columns = [column.id] }\n}",
            "  primary_key { columns = [column.id] }\n  unique \"accounts_owner_key\" { columns = [column.owner_id] }\n}",
        );
        let parse = |step: &str| {
            let overrides = [("owner_split".to_string(), "expand".to_string())].into();
            crate::parse_str_with(&format!("{with_key}\n{step}"), &overrides).map(|l| l.schema)
        };
        let schema =
            parse("step \"s\" {\n  sql = \"UPDATE accounts SET owner_id = NULL\"\n  before = [unique.accounts_owner_key]\n}\n")
                .unwrap();
        assert_eq!(schema.steps["s"].before, ["unique.accounts_owner_key"]);
        let e = parse("step \"s\" {\n  sql = \"x\"\n  before = [unique.nope]\n}\n").unwrap_err().to_string();
        assert!(e.contains("`before` names unique.nope, which no table declares"), "{e}");
        let e = parse("step \"s\" {\n  sql = \"x\"\n  before = [step.other]\n}\n").unwrap_err().to_string();
        assert!(e.contains("`before` expects unique.<name>"), "{e}");
        let e = parse("step \"s\" {\n  verify = \"SELECT 1\"\n  before = [unique.accounts_owner_key]\n}\n")
            .unwrap_err()
            .to_string();
        assert!(e.contains("a verify-only step changes nothing"), "{e}");
    }

    #[test]
    fn steps_are_checked_against_the_stage_they_run_at() {
        let fill = "step \"s\" {\n  feature = owner_split.expand\n  table = table.accounts\n  set = { owner_id = 1 }\n}\n";
        // Waiting at off (the column doesn't exist yet), checked at expand, past it afterwards.
        parse(fill, "off").unwrap();
        parse(fill, "expand").unwrap();
        let too_early = "step \"s\" {\n  table = table.accounts\n  set = { owner_id = 1 }\n}\n";
        let e = parse(too_early, "off").unwrap_err().to_string();
        assert!(e.contains("column accounts.owner_id does not exist"), "{e}");
    }
}
