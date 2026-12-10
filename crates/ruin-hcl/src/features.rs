//! Schema feature flags.
//!
//! Two kinds:
//!
//! ```hcl
//! # On/off: gate elements with `enabled`.
//! feature "billing_v2" {
//!   default     = false
//!   description = "New invoicing tables"
//! }
//!
//! table "invoices" {
//!   enabled = feature.billing_v2
//! }
//!
//! # Lifecycle (expand / migrate / contract): bind elements to stages with `from` / `until`.
//! feature "email_rename" { lifecycle = true }
//!
//! table "users" {
//!   column "email" {
//!     ...
//!     until = email_rename            # stage defaults to contract
//!   }
//!   column "email_address" {
//!     ...
//!     from {
//!       feature  = email_rename.expand
//!       backfill = column.email       # or sql("...")
//!     }
//!   }
//! }
//! ```
//!
//! `enabled` accepts `true`/`false`, `feature.<name>`, `!expr`, `a && b` and `a || b`. Flags are
//! resolved while parsing, so the rest of ruin only ever sees the resulting schema.

use std::collections::BTreeMap;
use std::fmt;

use hcl::expr::{BinaryOperator, Operation, UnaryOperator};
use hcl::{Body, Expression, TraversalOperator};
use ruin_core::lifecycle::{BackfillSource, Stage};

use crate::{
    Error, Result, attr, backfill_source, check_attrs, column_list, invalid, label, parse_default, single_ref,
};

/// Flag settings by name as given in `ruin.toml` or on the command line, unparsed: `off` means
/// different things for the two kinds, so values are interpreted against the declaration.
pub type FeatureOverrides = BTreeMap<String, String>;

/// Effective value of every declared feature.
pub type FeatureValues = BTreeMap<String, FeatureValue>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeatureValue {
    Flag(bool),
    Stage(Stage),
}

impl fmt::Display for FeatureValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FeatureValue::Flag(true) => f.write_str("on"),
            FeatureValue::Flag(false) => f.write_str("off"),
            FeatureValue::Stage(stage) => write!(f, "{stage}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureDecl {
    pub name: String,
    pub default: FeatureValue,
    pub description: Option<String>,
    /// `requires = [feature.f.contract]`: this lifecycle feature may leave off only once each
    /// named feature has reached the named stage.
    pub requires: Vec<(String, Stage)>,
}

impl FeatureDecl {
    pub fn is_lifecycle(&self) -> bool {
        matches!(self.default, FeatureValue::Stage(_))
    }

    fn parse_value(&self, raw: &str) -> Result<FeatureValue> {
        let raw = raw.trim();
        if self.is_lifecycle() {
            return raw
                .parse::<Stage>()
                .map(FeatureValue::Stage)
                .map_err(|e| invalid(format!("feature `{}` is a lifecycle feature: {e}", self.name)));
        }
        match raw.to_ascii_lowercase().as_str() {
            "on" | "true" | "1" | "yes" => Ok(FeatureValue::Flag(true)),
            "off" | "false" | "0" | "no" => Ok(FeatureValue::Flag(false)),
            other => Err(invalid(format!("feature `{}`: expected on or off, got `{other}`", self.name))),
        }
    }
}

/// Whether an element is present, and how lifecycle features shape it.
#[derive(Debug, Default)]
pub(crate) struct Presence {
    pub present: bool,
    /// Lifecycle features binding this element (via `from` and/or `until`).
    pub bound_by: Vec<String>,
    /// The feature named by `from`, if any (backfills belong to it).
    pub from_feature: Option<String>,
    /// `from { backfill = ... }`: where a new column's data comes from.
    pub backfill: Option<BackfillSource>,
    /// `from { batch_size = ... }`: rows per backfill batch.
    pub batch_size: Option<u32>,
    /// `from { sync = "..." }`: keep the columns in step with triggers while both app versions
    /// run (only set before contract).
    pub sync: Option<SyncMode>,
    /// `from { reverse = sql("...") }`: value for the old column, for sql() backfills with
    /// bidirectional sync.
    pub reverse: Option<String>,
    /// `replaces { column = column.x }`: the old column this one replaces.
    pub replaces: Option<String>,
    /// `replaces { columns = [column.a, column.b] }`: the old columns this one merges (a column
    /// group, see docs/design/multi-column-replaces.md), each with its `reverse` (empty: synced
    /// forward only). Their definitions are in the block's `before`.
    pub merges: Option<Vec<String>>,
    pub merge_reverse: Vec<(String, String)>,
    /// `replaces { column = table.t.column.x }`: the column of another table this one takes
    /// over from (a table split or merge, see `ruin_core::table_moves`), as `(table, column)`.
    pub moves_from: Option<(String, String)>,
    /// How a moved column's two copies are kept in step (`None`: they are not), whatever the
    /// stage.
    pub move_sync: Option<SyncMode>,
    /// `from { backfill = column.x }`: the column this one replaces, at any stage. Views reading
    /// whichever of the pair is absent are switched to the other.
    pub copy_of: Option<String>,
    /// `NOT NULL` is relaxed: a column added with `from` before contract (rows are not filled
    /// yet), or one being removed with `until` from expand on (the new app no longer writes it).
    pub relax_not_null: bool,
    /// The column is filled by copying (a backfill, or a column moving from another table) and
    /// the feature is before contract: it is added without its default, so a row not copied yet
    /// is NULL in it, and the copy triggers can tell the new version's writes apart (#27).
    pub defer_default: bool,
    /// Absent because of a lifecycle stage (not an on/off flag). References to such elements are
    /// dropped along with them rather than reported as errors.
    pub absent_by_lifecycle: bool,
    /// `from { backfill = ... }` (or `replaces`) as declared, whatever the stage: where the
    /// column's data comes from and how the two are kept in step, for the rollback rules.
    pub pair: Option<(BackfillSource, Option<SyncMode>)>,
    /// `tighten` on a column `replaces` adds: its feature, its `fill` (until its contract) and
    /// batch size, a backfill after the column's own.
    pub tighten_fill: Option<(String, Option<BackfillSource>, Option<u32>)>,
    /// The feature whose `until` (or a sibling's `replaces`) removes this element, whatever the
    /// stage.
    pub retired_by: Option<String>,
    /// The feature that adds this element (`from`, `replaces`) or removes it (`until`, a
    /// sibling's `replaces`), whatever the stage; not one that only tightens it.
    pub reshaped_by: Option<String>,
}

/// What a `replaces` takes over from.
enum Replaced {
    /// A column of the same table.
    Column(String),
    /// A column of another table, and how the two copies are kept in step.
    Across { table: String, column: String, sync: Option<SyncMode> },
    /// Several columns of the same table merged into this one, each with its `reverse`.
    Merge { columns: Vec<String>, reverse: Vec<(String, String)> },
}

/// `table.<t>.column.<c>` (or with index syntax): a column of another table.
pub(crate) fn other_table_column(expr: &Expression) -> Option<(String, String)> {
    match crate::ref_path(expr, "table")?.as_slice() {
        [t, kw, c] if kw == "column" => Some((t.clone(), c.clone())),
        _ => None,
    }
}

/// `sync = "bidirectional"`: writes to either column fill the other. `"forward"`: only writes to
/// the old column fill the new one (the old column is never written back).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncMode {
    Bidirectional,
    Forward,
}

/// A parsed `from` / `until`.
struct LifecycleSpec {
    feature: String,
    stage: Stage,
    backfill: Option<BackfillSource>,
    batch_size: Option<u32>,
    sync: Option<SyncMode>,
    reverse: Option<String>,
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
        overrides: &FeatureOverrides,
    ) -> Result<Self> {
        let mut decls = BTreeMap::new();
        for (file, body) in bodies {
            for block in body.blocks().filter(|b| b.identifier.as_str() == "feature") {
                let name = label(block)?;
                let ctx = format!("{file}: feature {name}");
                check_attrs(&block.body, &ctx, &["default", "description", "lifecycle", "requires"])?;
                let lifecycle = match attr(&block.body, "lifecycle") {
                    None => false,
                    Some(Expression::Bool(b)) => *b,
                    Some(_) => return Err(invalid(format!("{ctx}: `lifecycle` must be true or false"))),
                };
                let default = match (lifecycle, attr(&block.body, "default")) {
                    (false, None) => FeatureValue::Flag(false),
                    (false, Some(Expression::Bool(b))) => FeatureValue::Flag(*b),
                    (true, None) => FeatureValue::Stage(Stage::Off),
                    (true, Some(Expression::String(s))) => {
                        FeatureValue::Stage(s.parse().map_err(|e| invalid(format!("{ctx}: {e}")))?)
                    }
                    (false, Some(_)) => {
                        return Err(invalid(format!("{ctx}: `default` must be true or false")));
                    }
                    (true, Some(_)) => return Err(invalid(format!("{ctx}: `default` must be a stage name"))),
                };
                let description = match attr(&block.body, "description") {
                    None => None,
                    Some(Expression::String(s)) => Some(s.clone()),
                    Some(_) => return Err(invalid(format!("{ctx}: `description` must be a string"))),
                };
                let requires = match attr(&block.body, "requires") {
                    None => Vec::new(),
                    Some(_) if !lifecycle => {
                        return Err(invalid(format!(
                            "{ctx}: `requires` applies to lifecycle features (lifecycle = true)"
                        )));
                    }
                    Some(Expression::Array(items)) => {
                        items.iter().map(|e| requirement(e, &ctx)).collect::<Result<Vec<_>>>()?
                    }
                    Some(_) => {
                        return Err(invalid(format!(
                            "{ctx}: `requires` must be a list like [feature.other.contract]"
                        )));
                    }
                };
                let decl = FeatureDecl { name: name.clone(), default, description, requires };
                if decls.insert(name.clone(), decl).is_some() {
                    return Err(invalid(format!("{file}: feature `{name}` declared twice")));
                }
            }
        }
        check_requires(&decls)?;

        let mut values: FeatureValues = decls.values().map(|d| (d.name.clone(), d.default)).collect();
        for (name, raw) in overrides {
            let Some(decl) = decls.get(name) else {
                return Err(invalid(format!("unknown feature `{name}` (not declared in any schema file)")));
            };
            values.insert(name.clone(), decl.parse_value(raw)?);
        }
        Ok(Features { decls, values })
    }

    /// Every lifecycle feature's `requires`.
    pub(crate) fn requires(&self) -> ruin_core::lifecycle::Requires {
        self.decls
            .values()
            .filter(|d| !d.requires.is_empty())
            .map(|d| (d.name.clone(), d.requires.clone()))
            .collect()
    }

    /// Whether `a` can leave off only once `b` is at contract: `a` requires `b.contract`, directly
    /// or through other features (`a` requires `h` at some stage, which requires `b.contract`).
    /// Requiring an earlier stage of `b` would let both change the same thing at once.
    pub(crate) fn after_contract_of(&self, a: &str, b: &str) -> bool {
        let mut seen = std::collections::BTreeSet::new();
        let mut todo = vec![a];
        while let Some(f) = todo.pop() {
            if !seen.insert(f) {
                continue;
            }
            for (other, stage) in self.decls.get(f).map(|d| d.requires.as_slice()).unwrap_or_default() {
                if other == b && *stage == Stage::Contract {
                    return true;
                }
                todo.push(other);
            }
        }
        false
    }

    pub(crate) fn stage(&self, name: &str) -> Option<Stage> {
        match self.values.get(name) {
            Some(FeatureValue::Stage(s)) => Some(*s),
            _ => None,
        }
    }

    /// Evaluates an `enabled` expression (on/off features only).
    pub fn eval(&self, expr: &Expression, ctx: &str) -> Result<bool> {
        match expr {
            Expression::Bool(b) => Ok(*b),
            Expression::Parenthesis(inner) => self.eval(inner, ctx),
            Expression::Traversal(t) => match (&t.expr, t.operators.as_slice()) {
                (Expression::Variable(v), [TraversalOperator::GetAttr(name)]) if v.as_str() == "feature" => {
                    match self.values.get(name.as_str()) {
                        Some(FeatureValue::Flag(on)) => Ok(*on),
                        Some(FeatureValue::Stage(_)) => Err(invalid(format!(
                            "{ctx}: `{}` is a lifecycle feature; use from {{ feature = {0} }} or until = {0}",
                            name.as_str()
                        ))),
                        None => Err(invalid(format!("{ctx}: unknown feature `{}`", name.as_str()))),
                    }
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

    /// A lifecycle feature reference: `name`, `name.stage`, `feature.name` or `feature.name.stage`.
    /// The stage defaults to `default` (expand for `from`, contract for `until`).
    pub(crate) fn stage_ref(&self, expr: &Expression, default: Stage, ctx: &str) -> Result<(String, Stage)> {
        let err = || invalid(format!("{ctx}: expected <feature> or <feature>.<expand|migrate|contract>"));
        let (root, path): (&str, Vec<&str>) = match expr {
            Expression::Variable(v) => (v.as_str(), Vec::new()),
            Expression::Traversal(t) => {
                let Expression::Variable(v) = &t.expr else { return Err(err()) };
                let path = t
                    .operators
                    .iter()
                    .map(|op| match op {
                        TraversalOperator::GetAttr(id) => Ok(id.as_str()),
                        _ => Err(err()),
                    })
                    .collect::<Result<Vec<_>>>()?;
                (v.as_str(), path)
            }
            _ => return Err(err()),
        };
        let (name, stage) = match (root, path.as_slice()) {
            ("feature", [name]) => (*name, None),
            ("feature", [name, stage]) => (*name, Some(*stage)),
            (name, []) => (name, None),
            (name, [stage]) => (name, Some(*stage)),
            _ => return Err(err()),
        };
        match self.values.get(name) {
            Some(FeatureValue::Stage(_)) => {}
            Some(FeatureValue::Flag(_)) => {
                return Err(invalid(format!(
                    "{ctx}: `{name}` is an on/off feature; use enabled = feature.{name}, or declare it with lifecycle = true"
                )));
            }
            None => return Err(invalid(format!("{ctx}: unknown feature `{name}`"))),
        }
        let stage = match stage {
            None => default,
            Some(s) => s.parse::<Stage>().ok().filter(|s| *s != Stage::Off).ok_or_else(err)?,
        };
        Ok((name.to_string(), stage))
    }

    /// `until = <ref>` (an attribute: it only ever names the feature) or
    /// `from { feature = <ref> [backfill = ...] }` (a block: it also says where the data comes
    /// from). Each has exactly one form, so schemas read the same everywhere.
    fn lifecycle_spec(
        &self,
        body: &Body,
        key: &str,
        default: Stage,
        ctx: &str,
    ) -> Result<Option<LifecycleSpec>> {
        let attr_form = attr(body, key);
        let block_form = body.blocks().find(|b| b.identifier.as_str() == key);
        match (attr_form, block_form) {
            (Some(expr), _) if key == "from" => Err(invalid(format!(
                "{ctx}: `from` is a block: from {{ feature = {} }}",
                hcl::format::to_string(expr).unwrap_or_else(|_| "<feature>".into())
            ))),
            (_, Some(_)) if key == "until" => {
                Err(invalid(format!("{ctx}: `until` is an attribute: until = <feature>[.<stage>]")))
            }
            (Some(expr), _) => {
                let (feature, stage) = self.stage_ref(expr, default, &format!("{ctx}, {key}"))?;
                Ok(Some(LifecycleSpec {
                    feature,
                    stage,
                    backfill: None,
                    batch_size: None,
                    sync: None,
                    reverse: None,
                }))
            }
            (None, Some(block)) => {
                let bctx = format!("{ctx}, {key}");
                check_attrs(&block.body, &bctx, &["feature", "backfill", "batch_size", "sync", "reverse"])?;
                let Some(expr) = attr(&block.body, "feature") else {
                    return Err(invalid(format!("{bctx}: missing `feature`")));
                };
                let (feature, stage) = self.stage_ref(expr, default, &bctx)?;
                let backfill =
                    attr(&block.body, "backfill").map(|e| backfill_source(e, &bctx)).transpose()?;
                if backfill.is_none() && attr(&block.body, "batch_size").is_some() {
                    return Err(invalid(format!("{bctx}: `batch_size` only applies with `backfill`")));
                }
                let batch_size = batch_size(&block.body, &bctx)?;
                let sync = match attr(&block.body, "sync") {
                    None => None,
                    Some(Expression::String(s)) if s == "bidirectional" => Some(SyncMode::Bidirectional),
                    Some(Expression::String(s)) if s == "forward" => Some(SyncMode::Forward),
                    Some(_) => {
                        return Err(invalid(format!(
                            "{bctx}: `sync` must be \"bidirectional\" (writes to either column fill the other) \
                             or \"forward\" (writes to the old column fill the new one)"
                        )));
                    }
                };
                if sync.is_some() && backfill.is_none() {
                    return Err(invalid(format!(
                        "{bctx}: `sync` needs `backfill` (what the new column follows)"
                    )));
                }
                let reverse = match attr(&block.body, "reverse") {
                    None => None,
                    Some(_) if sync != Some(SyncMode::Bidirectional) => {
                        return Err(invalid(format!(
                            "{bctx}: `reverse` only applies with sync = \"bidirectional\""
                        )));
                    }
                    Some(Expression::FuncCall(call)) if call.name.name.as_str() == "sql" => {
                        match call.args.as_slice() {
                            [Expression::String(s)] => Some(s.clone()),
                            _ => return Err(invalid(format!("{bctx}: sql() takes one string argument"))),
                        }
                    }
                    Some(_) => return Err(invalid(format!("{bctx}: `reverse` must be sql(\"...\")"))),
                };
                Ok(Some(LifecycleSpec { feature, stage, backfill, batch_size, sync, reverse }))
            }
            (None, None) => Ok(None),
        }
    }

    /// `feature = ...` of a `step` block: `<lifecycle feature>.<stage>` (the stage is required:
    /// it says when the step runs), or an on/off feature's name.
    pub(crate) fn step_trigger(&self, expr: &Expression, ctx: &str) -> Result<ruin_core::steps::Trigger> {
        use ruin_core::steps::Trigger;
        let err = || {
            invalid(format!(
                "{ctx}: `feature` must be <lifecycle feature>.<expand|migrate|contract> or an on/off feature's name"
            ))
        };
        let path: Vec<&str> = match expr {
            Expression::Variable(v) => vec![v.as_str()],
            Expression::Traversal(t) => {
                let Expression::Variable(v) = &t.expr else { return Err(err()) };
                let mut path = vec![v.as_str()];
                for op in &t.operators {
                    let TraversalOperator::GetAttr(id) = op else { return Err(err()) };
                    path.push(id.as_str());
                }
                path
            }
            _ => return Err(err()),
        };
        let path = match path.as_slice() {
            ["feature", rest @ ..] if !rest.is_empty() => rest.to_vec(),
            _ => path,
        };
        let name = path[0];
        match (self.values.get(name), path.len()) {
            (None, _) => Err(invalid(format!("{ctx}: unknown feature `{name}`"))),
            (Some(FeatureValue::Flag(on)), 1) => {
                Ok(Trigger::Flag { feature: name.to_string(), enabled: *on })
            }
            (Some(FeatureValue::Flag(_)), _) => Err(invalid(format!(
                "{ctx}: `{name}` is an on/off feature; it has no stages: feature = {name}"
            ))),
            (Some(FeatureValue::Stage(_)), 1) => Err(invalid(format!(
                "{ctx}: `{name}` is a lifecycle feature: say at which stage the step runs, e.g. feature = {name}.migrate"
            ))),
            (Some(FeatureValue::Stage(_)), 2) => {
                let (feature, stage) = self.stage_ref(expr, Stage::Expand, ctx)?;
                Ok(Trigger::Stage { feature, stage })
            }
            _ => Err(err()),
        }
    }

    /// `feature = <name>` in the shorthand blocks: a lifecycle feature, no stage.
    pub fn shorthand_feature(&self, body: &Body, ctx: &str) -> Result<String> {
        let Some(expr) = attr(body, "feature") else {
            if attr(body, "via").is_some() {
                return Err(invalid(format!(
                    "{ctx}: unknown attribute `via`; name the feature with `feature = <name>`"
                )));
            }
            return Err(invalid(format!("{ctx}: missing `feature` (the lifecycle feature)")));
        };
        let has_stage = match expr {
            Expression::Traversal(t) => match &t.expr {
                Expression::Variable(v) if v.as_str() == "feature" => t.operators.len() == 2,
                _ => !t.operators.is_empty(),
            },
            _ => false,
        };
        if has_stage {
            return Err(invalid(format!("{ctx}: `feature` takes a feature name, without a stage")));
        }
        Ok(self.stage_ref(expr, Stage::Expand, ctx)?.0)
    }

    /// `replaces { column = column.old, feature = f, using = sql(..), reverse = sql(..), sync = .., batch_size = n }`
    /// as the equivalent `from` spec, plus the old column.
    fn replaces_spec(&self, body: &Body, ctx: &str) -> Result<Option<(LifecycleSpec, Replaced)>> {
        let Some(block) = body.blocks().find(|b| b.identifier.as_str() == "replaces") else {
            return Ok(None);
        };
        let rctx = format!("{ctx}, replaces");
        check_attrs(
            &block.body,
            &rctx,
            &["column", "columns", "feature", "using", "reverse", "sync", "batch_size", "carry_constraints"],
        )?;
        if let Some(nested) = block.body.blocks().find(|b| b.identifier.as_str() != "before") {
            return Err(invalid(format!("{rctx}: unexpected block `{}`", nested.identifier.as_str())));
        }
        if attr(&block.body, "columns").is_some() {
            return self.merge_spec(&block.body, &rctx).map(Some);
        }
        if block.body.blocks().next().is_some() {
            return Err(invalid(format!(
                "{rctx}: `before` declares the old columns of a merge (`columns = [...]`); with `column`, declare \
                 the old column as a column of the table"
            )));
        }
        if let Some((table, column)) = attr(&block.body, "column").and_then(other_table_column) {
            return self.move_spec(&block.body, &rctx, table, column).map(Some);
        }
        let Some(old) = attr(&block.body, "column").and_then(|e| single_ref(e, "column")) else {
            return Err(invalid(format!(
                "{rctx}: `column` must be column.<name> (a column of this table) or table.<table>.column.<name> \
                 (one moving here from another table)"
            )));
        };
        let feature = self.shorthand_feature(&block.body, &rctx)?;
        let using = attr(&block.body, "using").map(|e| backfill_source(e, &rctx)).transpose()?;
        let reverse = match attr(&block.body, "reverse") {
            None => None,
            Some(Expression::FuncCall(call)) if call.name.name.as_str() == "sql" => {
                match call.args.as_slice() {
                    [Expression::String(s)] => Some(s.clone()),
                    _ => return Err(invalid(format!("{rctx}: sql() takes one string argument"))),
                }
            }
            Some(Expression::Object(_)) => {
                return Err(invalid(format!(
                    "{rctx}: `reverse` is a map only for a merge (`columns = [...]`); here it is sql(\"...\")"
                )));
            }
            Some(_) => return Err(invalid(format!("{rctx}: `reverse` must be sql(\"...\")"))),
        };
        // Defaults: a plain copy syncs both ways; a transform syncs back only with `reverse`.
        let sync = match attr(&block.body, "sync") {
            None if using.is_none() || reverse.is_some() => Some(SyncMode::Bidirectional),
            None => Some(SyncMode::Forward),
            Some(Expression::String(s)) if s == "bidirectional" => Some(SyncMode::Bidirectional),
            Some(Expression::String(s)) if s == "forward" => Some(SyncMode::Forward),
            Some(Expression::String(s)) if s == "none" => None,
            Some(_) => {
                return Err(invalid(format!(
                    "{rctx}: `sync` must be \"bidirectional\", \"forward\" or \"none\""
                )));
            }
        };
        let batch_size = batch_size(&block.body, &rctx)?;
        let backfill = Some(using.unwrap_or(BackfillSource::Column(old.clone())));
        Ok(Some((
            LifecycleSpec { feature, stage: Stage::Expand, backfill, batch_size, sync, reverse },
            Replaced::Column(old),
        )))
    }

    /// `replaces { columns = [column.a, column.b], feature = f, using = sql(..), reverse = { a =
    /// sql(..), b = sql(..) }, sync = .., batch_size = n, before { column "a" { .. } ... } }`: a
    /// merge of several old columns into this one (see docs/design/multi-column-replaces.md).
    fn merge_spec(&self, body: &Body, rctx: &str) -> Result<(LifecycleSpec, Replaced)> {
        if attr(body, "column").is_some() {
            return Err(invalid(format!(
                "{rctx}: use either `column` (one old column) or `columns` (a merge of several), not both"
            )));
        }
        let columns = column_list(body, rctx)?;
        if columns.len() < 2 {
            return Err(invalid(format!(
                "{rctx}: `columns` merges several old columns; for one, write column = column.<name>"
            )));
        }
        for (i, c) in columns.iter().enumerate() {
            if columns[..i].contains(c) {
                return Err(invalid(format!("{rctx}: `columns` names {c} twice")));
            }
        }
        if matches!(attr(body, "carry_constraints"), Some(Expression::Bool(true))) {
            return Err(invalid(format!(
                "{rctx}: `carry_constraints` can't apply to a merge (a constraint on the old columns has no \
                 equivalent on the new one); declare the constraints the new column should have"
            )));
        }
        let feature = self.shorthand_feature(body, rctx)?;
        let using = match attr(body, "using") {
            Some(e @ Expression::FuncCall(_)) => match backfill_source(e, rctx)? {
                BackfillSource::Sql(s) => s,
                BackfillSource::Column(_) => unreachable!("a function call"),
            },
            Some(_) => return Err(invalid(format!("{rctx}: `using` must be sql(\"...\")"))),
            None => {
                return Err(invalid(format!(
                    "{rctx}: a merge needs `using` (the new column's value from the old ones); there is no plain \
                     copy of several columns"
                )));
            }
        };
        let reverse: Vec<(String, String)> = match attr(body, "reverse") {
            None => Vec::new(),
            Some(Expression::Object(entries)) => {
                let mut out = Vec::new();
                for (key, value) in entries {
                    let key = match key {
                        hcl::ObjectKey::Identifier(id) => id.as_str().to_string(),
                        hcl::ObjectKey::Expression(Expression::String(s)) => s.clone(),
                        _ => {
                            return Err(invalid(format!(
                                "{rctx}: `reverse` keys are the old columns' names"
                            )));
                        }
                    };
                    let value = match value {
                        Expression::FuncCall(call) if call.name.name.as_str() == "sql" => {
                            match call.args.as_slice() {
                                [Expression::String(s)] => s.clone(),
                                _ => return Err(invalid(format!("{rctx}: sql() takes one string argument"))),
                            }
                        }
                        _ => return Err(invalid(format!("{rctx}: `reverse.{key}` must be sql(\"...\")"))),
                    };
                    if !columns.contains(&key) {
                        return Err(invalid(format!(
                            "{rctx}: `reverse` names {key}, which is not one of `columns` ({})",
                            columns.join(", ")
                        )));
                    }
                    out.push((key, value));
                }
                // In the order of `columns`.
                let mut ordered = Vec::new();
                for c in &columns {
                    match out.iter().find(|(k, _)| k == c) {
                        Some(entry) => ordered.push(entry.clone()),
                        None => {
                            return Err(invalid(format!(
                                "{rctx}: `reverse` has no entry for {c}: a write to the new column would leave it \
                                 stale. Give every column in `columns` an entry, or leave `reverse` out to sync \
                                 forward only"
                            )));
                        }
                    }
                }
                ordered
            }
            Some(_) => {
                return Err(invalid(format!(
                    "{rctx}: `reverse` of a merge is a map with one entry per old column: {{ {} }}",
                    columns.iter().map(|c| format!("{c} = sql(\"...\")")).collect::<Vec<_>>().join(", ")
                )));
            }
        };
        let sync = match attr(body, "sync") {
            None if reverse.is_empty() => Some(SyncMode::Forward),
            None => Some(SyncMode::Bidirectional),
            Some(Expression::String(s)) if s == "bidirectional" => Some(SyncMode::Bidirectional),
            Some(Expression::String(s)) if s == "forward" => Some(SyncMode::Forward),
            Some(Expression::String(s)) if s == "none" => None,
            Some(_) => {
                return Err(invalid(format!(
                    "{rctx}: `sync` must be \"bidirectional\", \"forward\" or \"none\""
                )));
            }
        };
        if sync == Some(SyncMode::Bidirectional) && reverse.is_empty() {
            return Err(invalid(format!(
                "{rctx}: bidirectional sync of a merge needs `reverse` (each old column's value), or use sync = \
                 \"forward\""
            )));
        }
        let spec = LifecycleSpec {
            feature,
            stage: Stage::Expand,
            backfill: Some(BackfillSource::Sql(using)),
            batch_size: batch_size(body, rctx)?,
            sync,
            reverse: None,
        };
        Ok((spec, Replaced::Merge { columns, reverse }))
    }

    /// `replaces { column = table.<t>.column.<c>, feature = f, sync = .., batch_size = n }`: a
    /// column moving here from table `t` (a split or merge). The values are copied as they are.
    fn move_spec(
        &self,
        body: &Body,
        rctx: &str,
        table: String,
        column: String,
    ) -> Result<(LifecycleSpec, Replaced)> {
        for key in ["using", "reverse"] {
            if attr(body, key).is_some() {
                return Err(invalid(format!(
                    "{rctx}: `{key}` does not apply to a column moving from another table: its values are copied \
                     as they are. Move it first, then change it with a replaces on this table"
                )));
            }
        }
        if attr(body, "carry_constraints").is_some() {
            return Err(invalid(format!(
                "{rctx}: `carry_constraints` does not apply to a column moving from another table: constraints do \
                 not follow it across; declare the ones it should have here"
            )));
        }
        let feature = self.shorthand_feature(body, rctx)?;
        let sync = match attr(body, "sync") {
            None => Some(SyncMode::Bidirectional),
            Some(Expression::String(s)) if s == "bidirectional" => Some(SyncMode::Bidirectional),
            Some(Expression::String(s)) if s == "forward" => Some(SyncMode::Forward),
            Some(Expression::String(s)) if s == "none" => None,
            Some(_) => {
                return Err(invalid(format!(
                    "{rctx}: `sync` must be \"bidirectional\", \"forward\" or \"none\""
                )));
            }
        };
        let spec = LifecycleSpec {
            feature,
            stage: Stage::Expand,
            backfill: None,
            batch_size: batch_size(body, rctx)?,
            sync: None,
            reverse: None,
        };
        Ok((spec, Replaced::Across { table, column, sync }))
    }

    /// `tighten { feature = f, fill = "..." | 0 | sql("...") | column.x, batch_size = n }`.
    #[allow(clippy::type_complexity)]
    fn tighten_spec(
        &self,
        body: &Body,
        ctx: &str,
    ) -> Result<Option<(String, Option<BackfillSource>, Option<u32>)>> {
        let Some(block) = body.blocks().find(|b| b.identifier.as_str() == "tighten") else { return Ok(None) };
        let tctx = format!("{ctx}, tighten");
        check_attrs(&block.body, &tctx, &["feature", "fill", "batch_size"])?;
        let feature = self.shorthand_feature(&block.body, &tctx)?;
        let fill = match attr(&block.body, "fill") {
            None => None,
            Some(e @ Expression::Traversal(_)) => Some(backfill_source(e, &tctx)?),
            Some(e) => Some(BackfillSource::Sql(
                parse_default(e).map_err(|m| invalid(format!("{tctx}: `fill`: {m}")))?,
            )),
        };
        Ok(Some((feature, fill, batch_size(&block.body, &tctx)?)))
    }

    /// The presence of a column removed when `feature` reaches contract (`until = feature`).
    pub fn until_presence(&self, feature: &str) -> Presence {
        let current = self.stage(feature).unwrap_or(Stage::Off);
        Presence {
            present: current < Stage::Contract,
            absent_by_lifecycle: current >= Stage::Contract,
            relax_not_null: current >= Stage::Expand,
            bound_by: vec![feature.to_string()],
            retired_by: Some(feature.to_string()),
            reshaped_by: Some(feature.to_string()),
            ..Presence::default()
        }
    }

    /// Resolves `enabled`, `from` / `replaces`, `until` and `tighten` for an element.
    /// `implicit_until` marks a column a sibling `replaces`.
    pub fn presence(&self, body: &Body, ctx: &str, implicit_until: Option<&str>) -> Result<Presence> {
        let enabled = attr(body, "enabled").map_or(Ok(true), |e| self.eval(e, ctx))?;
        let mut p = Presence { present: enabled, ..Presence::default() };

        let from = self.lifecycle_spec(body, "from", Stage::Expand, ctx)?;
        let from = match (from, self.replaces_spec(body, ctx)?) {
            (Some(_), Some(_)) => {
                return Err(invalid(format!("{ctx}: use either `from` or `replaces`, not both")));
            }
            (Some(spec), None) => Some(spec),
            (None, Some((spec, Replaced::Column(old)))) => {
                p.replaces = Some(old);
                Some(spec)
            }
            (None, Some((spec, Replaced::Across { table, column, sync }))) => {
                p.moves_from = Some((table, column));
                p.move_sync = sync;
                Some(spec)
            }
            (None, Some((spec, Replaced::Merge { columns, reverse }))) => {
                p.merges = Some(columns);
                p.merge_reverse = reverse;
                Some(spec)
            }
            (None, None) => None,
        };
        if let Some(LifecycleSpec { feature, stage: at, backfill, batch_size, sync, reverse }) = from {
            let current = self.stage(&feature).unwrap_or(Stage::Off);
            if current < at {
                p.present = false;
                p.absent_by_lifecycle = enabled;
            }
            p.relax_not_null |= current < Stage::Contract;
            p.from_feature = Some(feature.clone());
            if let Some(BackfillSource::Column(old)) = &backfill {
                p.copy_of = Some(old.clone());
            }
            p.defer_default = current < Stage::Contract && (backfill.is_some() || p.moves_from.is_some());
            p.pair = backfill.clone().map(|source| (source, sync));
            // Backfills run on entering expand and migrate; at contract the source may be gone.
            p.backfill = backfill.filter(|_| current < Stage::Contract);
            p.batch_size = batch_size;
            // Triggers only while both app versions may run.
            p.sync = sync.filter(|_| current < Stage::Contract);
            p.reverse = reverse;
            p.reshaped_by = Some(feature.clone());
            p.bound_by.push(feature);
        }

        let until = match self.lifecycle_spec(body, "until", Stage::Contract, ctx)? {
            Some(spec) => Some((spec.feature, spec.stage)),
            None => implicit_until.map(|f| (f.to_string(), Stage::Contract)),
        };
        if let Some((feature, at)) = until {
            let current = self.stage(&feature).unwrap_or(Stage::Off);
            if current >= at {
                p.present = false;
                p.absent_by_lifecycle = enabled;
            }
            p.relax_not_null |= current >= Stage::Expand;
            p.retired_by = Some(feature.clone());
            p.reshaped_by.get_or_insert_with(|| feature.clone());
            p.bound_by.push(feature);
        }

        if let Some((feature, fill, batch_size)) = self.tighten_spec(body, ctx)? {
            let current = self.stage(&feature).unwrap_or(Stage::Off);
            if p.from_feature.is_some() {
                // A column `replaces` adds: `fill` covers the rows its backfill leaves NULL (the
                // old column's NULLs), after that backfill.
                if p.replaces.is_none() && p.merges.is_none() {
                    return Err(invalid(format!(
                        "{ctx}: `tighten` applies to existing columns and to columns `replaces` adds, not ones added \
                         with `from`"
                    )));
                }
                p.relax_not_null |= current < Stage::Contract;
                p.tighten_fill =
                    Some((feature.clone(), fill.filter(|_| current < Stage::Contract), batch_size));
                if !p.bound_by.contains(&feature) {
                    p.bound_by.push(feature);
                }
                return Ok(p);
            }
            p.relax_not_null |= current < Stage::Contract;
            p.from_feature = Some(feature.clone());
            p.backfill = fill.filter(|_| current < Stage::Contract);
            p.batch_size = batch_size;
            p.bound_by.push(feature);
        }
        Ok(p)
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
            .map(|n| format!("{n}={}", self.values.get(n).map_or("off".to_string(), ToString::to_string)))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// One entry of `requires`: `feature.f.<stage>` or `f.<stage>`; the stage defaults to contract.
pub(crate) fn requirement(expr: &Expression, ctx: &str) -> Result<(String, Stage)> {
    let err = || {
        invalid(format!(
            "{ctx}: each `requires` entry must be feature.<name>.<expand|migrate|contract> (e.g. feature.f.contract)"
        ))
    };
    let path: Vec<&str> = match expr {
        Expression::Variable(v) => vec![v.as_str()],
        Expression::Traversal(t) => {
            let Expression::Variable(v) = &t.expr else { return Err(err()) };
            let mut path = vec![v.as_str()];
            for op in &t.operators {
                let TraversalOperator::GetAttr(id) = op else { return Err(err()) };
                path.push(id.as_str());
            }
            path
        }
        _ => return Err(err()),
    };
    let path = match path.as_slice() {
        ["feature", rest @ ..] if !rest.is_empty() => rest.to_vec(),
        _ => path,
    };
    match path.as_slice() {
        [name] => Ok((name.to_string(), Stage::Contract)),
        [name, stage] => {
            let stage = stage.parse::<Stage>().ok().filter(|s| *s != Stage::Off).ok_or_else(err)?;
            Ok((name.to_string(), stage))
        }
        _ => Err(err()),
    }
}

/// `requires` names declared lifecycle features other than its own, and has no cycle (features
/// waiting on each other could never start).
fn check_requires(decls: &BTreeMap<String, FeatureDecl>) -> Result<()> {
    for decl in decls.values() {
        for (other, _) in &decl.requires {
            match decls.get(other) {
                None => {
                    return Err(invalid(format!(
                        "feature {}: requires unknown feature `{other}`",
                        decl.name
                    )));
                }
                Some(d) if !d.is_lifecycle() => {
                    return Err(invalid(format!(
                        "feature {}: requires `{other}`, an on/off feature; requires names lifecycle features",
                        decl.name
                    )));
                }
                Some(d) if d.name == decl.name => {
                    return Err(invalid(format!("feature {}: requires itself", decl.name)));
                }
                Some(_) => {}
            }
        }
    }
    // Depth-first search for a cycle.
    fn visit<'a>(
        name: &'a str,
        decls: &'a BTreeMap<String, FeatureDecl>,
        path: &mut Vec<&'a str>,
        done: &mut std::collections::BTreeSet<&'a str>,
    ) -> Result<()> {
        if let Some(i) = path.iter().position(|n| *n == name) {
            let mut cycle = path[i..].to_vec();
            cycle.push(name);
            return Err(invalid(format!(
                "features require each other in a cycle ({}), so none of them could leave off",
                cycle.join(" -> ")
            )));
        }
        if !done.insert(name) {
            return Ok(());
        }
        path.push(name);
        for (other, _) in &decls[name].requires {
            visit(other, decls, path, done)?;
        }
        path.pop();
        Ok(())
    }
    let mut done = std::collections::BTreeSet::new();
    for name in decls.keys() {
        visit(name, decls, &mut Vec::new(), &mut done)?;
    }
    Ok(())
}

/// `batch_size = <positive whole number>`, if given.
pub(crate) fn batch_size(body: &Body, ctx: &str) -> Result<Option<u32>> {
    match attr(body, "batch_size") {
        None => Ok(None),
        Some(Expression::Number(n)) => match n.as_u64() {
            Some(v) if v > 0 => Ok(Some(v as u32)),
            _ => Err(invalid(format!("{ctx}: `batch_size` must be a positive whole number"))),
        },
        Some(_) => Err(invalid(format!("{ctx}: `batch_size` must be a positive whole number"))),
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

/// Parses a `name=value` command-line flag: `billing_v2=on`, `email_rename=migrate`.
pub fn parse_flag(s: &str) -> Result<(String, String)> {
    let (name, value) = s
        .split_once('=')
        .ok_or_else(|| Error::Invalid(format!("expected name=value (on, off or a stage), got `{s}`")))?;
    Ok((name.trim().to_string(), value.trim().to_string()))
}
