//! Schema feature flags.
//!
//! ```hcl
//! feature "billing_v2" {
//!   default     = false
//!   description = "New invoicing tables"
//! }
//!
//! table "invoices" {
//!   enabled = feature.billing_v2
//!   ...
//! }
//! ```
//!
//! `enabled` accepts `true`/`false`, `feature.<name>`, `!expr`, `a && b` and `a || b`. Flags are
//! resolved while parsing, so the rest of ruin only ever sees the resulting schema.

use std::collections::BTreeMap;

use hcl::expr::{BinaryOperator, Operation, UnaryOperator};
use hcl::{Body, Expression, TraversalOperator};

use crate::{Error, Result, attr, check_attrs, invalid, label};

/// Flag values by name, as given in `ruin.toml` or on the command line.
pub type FeatureValues = BTreeMap<String, bool>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureDecl {
    pub name: String,
    pub default: bool,
    pub description: Option<String>,
}

#[derive(Debug, Default)]
pub(crate) struct Features {
    pub decls: BTreeMap<String, FeatureDecl>,
    pub values: FeatureValues,
}

impl Features {
    /// Collects `feature` blocks from every file, then layers `overrides` on top of defaults.
    pub fn collect<'a>(
        bodies: impl IntoIterator<Item = (&'a str, &'a Body)>,
        overrides: &FeatureValues,
    ) -> Result<Self> {
        let mut decls = BTreeMap::new();
        for (file, body) in bodies {
            for block in body.blocks().filter(|b| b.identifier.as_str() == "feature") {
                let name = label(block)?;
                let ctx = format!("{file}: feature {name}");
                check_attrs(&block.body, &ctx, &["default", "description"])?;
                let default = match attr(&block.body, "default") {
                    None => false,
                    Some(Expression::Bool(b)) => *b,
                    Some(_) => return Err(invalid(format!("{ctx}: `default` must be true or false"))),
                };
                let description = match attr(&block.body, "description") {
                    None => None,
                    Some(Expression::String(s)) => Some(s.clone()),
                    Some(_) => return Err(invalid(format!("{ctx}: `description` must be a string"))),
                };
                let decl = FeatureDecl { name: name.clone(), default, description };
                if decls.insert(name.clone(), decl).is_some() {
                    return Err(invalid(format!("{file}: feature `{name}` declared twice")));
                }
            }
        }

        let mut values: FeatureValues = decls.values().map(|d| (d.name.clone(), d.default)).collect();
        for (name, value) in overrides {
            match values.get_mut(name) {
                Some(slot) => *slot = *value,
                None => {
                    return Err(invalid(format!(
                        "unknown feature `{name}` (not declared in any schema file)"
                    )));
                }
            }
        }
        Ok(Features { decls, values })
    }

    /// Evaluates an `enabled` expression.
    pub fn eval(&self, expr: &Expression, ctx: &str) -> Result<bool> {
        match expr {
            Expression::Bool(b) => Ok(*b),
            Expression::Parenthesis(inner) => self.eval(inner, ctx),
            Expression::Traversal(t) => match (&t.expr, t.operators.as_slice()) {
                (Expression::Variable(v), [TraversalOperator::GetAttr(name)]) if v.as_str() == "feature" => {
                    self.values
                        .get(name.as_str())
                        .copied()
                        .ok_or_else(|| invalid(format!("{ctx}: unknown feature `{}`", name.as_str())))
                }
                _ => Err(invalid(format!("{ctx}: expected feature.<name>"))),
            },
            Expression::Operation(op) => match op.as_ref() {
                Operation::Unary(u) if u.operator == UnaryOperator::Not => Ok(!self.eval(&u.expr, ctx)?),
                Operation::Binary(b) if b.operator == BinaryOperator::And => {
                    Ok(self.eval(&b.lhs_expr, ctx)? && self.eval(&b.rhs_expr, ctx)?)
                }
                Operation::Binary(b) if b.operator == BinaryOperator::Or => {
                    Ok(self.eval(&b.lhs_expr, ctx)? || self.eval(&b.rhs_expr, ctx)?)
                }
                _ => Err(invalid(format!("{ctx}: `enabled` supports only !, && and ||"))),
            },
            _ => Err(invalid(format!("{ctx}: `enabled` must be true, false, or a feature expression"))),
        }
    }

    /// `enabled` for a block body; absent means enabled.
    pub fn enabled(&self, body: &Body, ctx: &str) -> Result<bool> {
        attr(body, "enabled").map_or(Ok(true), |e| self.eval(e, ctx))
    }

    /// Human-readable reason an element is disabled, e.g. `billing_v2=off`.
    pub fn reason(&self, body: &Body) -> String {
        let mut names = Vec::new();
        if let Some(expr) = attr(body, "enabled") {
            referenced(expr, &mut names);
        }
        if names.is_empty() {
            return "enabled = false".into();
        }
        names
            .iter()
            .map(|n| {
                format!("{n}={}", if self.values.get(n).copied().unwrap_or(false) { "on" } else { "off" })
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn referenced(expr: &Expression, out: &mut Vec<String>) {
    match expr {
        Expression::Parenthesis(inner) => referenced(inner, out),
        Expression::Traversal(t) => {
            if let [TraversalOperator::GetAttr(name)] = t.operators.as_slice() {
                out.push(name.as_str().to_string());
            }
        }
        Expression::Operation(op) => match op.as_ref() {
            Operation::Unary(u) => referenced(&u.expr, out),
            Operation::Binary(b) => {
                referenced(&b.lhs_expr, out);
                referenced(&b.rhs_expr, out);
            }
        },
        _ => {}
    }
}

/// Parses a `name=on` / `name=off` command-line flag.
pub fn parse_flag(s: &str) -> Result<(String, bool)> {
    let (name, value) =
        s.split_once('=').ok_or_else(|| Error::Invalid(format!("expected name=on|off, got `{s}`")))?;
    let value = match value.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "yes" => true,
        "off" | "false" | "0" | "no" => false,
        other => return Err(Error::Invalid(format!("feature `{name}`: expected on or off, got `{other}`"))),
    };
    Ok((name.trim().to_string(), value))
}
