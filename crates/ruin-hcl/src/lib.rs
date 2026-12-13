//! HCL front end: parses Terraform-style schema files into a [`ruin_core::Schema`], and dumps a
//! schema back to HCL.
//!
//! ```hcl
//! table "users" {
//!   column "id"    { type = bigint }
//!   column "email" {
//!     type = varchar(255)
//!     null = false
//!   }
//!   primary_key { columns = [column.id] }
//!   index "users_email_uq" {
//!     columns = [column.email]
//!     unique  = true
//!   }
//! }
//! ```
//!
//! References name things with `.name`, or with an index, `["name"]`, for names that are not
//! HCL identifiers: `column["sel ect"]`, `enum["Mood"]`,
//! `references = [table["Order Items"].column["ID"]]`. The string form `"table.column"` is kept
//! for two-part names only; with a dot inside a name it is ambiguous and refused.
//!
//! Roles and their privileges on tables and views (Postgres and MySQL):
//!
//! ```hcl
//! role "status_page" {
//!   login = true
//! }
//!
//! grant {
//!   role       = role.status_page
//!   privileges = ["select"]
//!   on         = [table.calls, view.daily_stats]
//! }
//! ```

mod data;
mod edit;
mod features;
mod steps;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

pub use data::data_to_hcl;
pub use edit::{CastType, FinishInputs, FinishReport, finish_feature, finish_inputs, finish_qualified_views};
pub use features::{FeatureDecl, FeatureOverrides, FeatureValue, FeatureValues, parse_flag};
use features::{Features, Presence, SyncMode};
use hcl::eval::{Context, Evaluate};
use hcl::{Block, BlockLabel, Body, Expression, TraversalOperator};
use ruin_core::ignore::{Ignore, ObjectKind};
use ruin_core::lifecycle::{
    Backfill, BackfillSource, Binding, Element, Pair, PairSync, Requires, Stage, Stages, StarView,
};
use ruin_core::schema::{
    Check, Column, Enum, ForeignKey, Generated, Grant, Index, IndexKey, IndexMethod, KeyPart, NullsOrder,
    PrimaryKey, ReferentialAction, Role, Schema, Table, Unique, ValueRename, View,
};
use ruin_core::types::{Family, LogicalType, NEUTRAL_ALIASES, lookup_alias, split_type_name};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{file}: {error}")]
    Parse { file: String, error: hcl::Error },
    #[error("{0}")]
    Invalid(String),
    #[error("{path}: {error}")]
    Io { path: String, error: std::io::Error },
}

type Result<T, E = Error> = std::result::Result<T, E>;

fn invalid(msg: impl Into<String>) -> Error {
    Error::Invalid(msg.into())
}

/// Adds a sync trigger to the desired schema, refusing a second one under the same name (they are
/// keyed by name, so it would silently replace the first, whose writes would go unsynced).
fn insert_sync(
    syncs: &mut std::collections::BTreeMap<String, ruin_core::SyncTrigger>,
    sync: ruin_core::SyncTrigger,
) -> Result<()> {
    if let Some(other) = syncs.get(&sync.name) {
        return Err(invalid(format!(
            "sync triggers for {}.{} and {}.{} would both be named {}",
            other.table, other.column, sync.table, sync.column, sync.name
        )));
    }
    syncs.insert(sync.name.clone(), sync);
    Ok(())
}

/// The result of loading schema files: the resolved schema plus the flags that shaped it.
#[derive(Debug)]
pub struct Loaded {
    pub schema: Schema,
    /// Effective value of every declared feature.
    pub features: FeatureValues,
    pub feature_decls: BTreeMap<String, FeatureDecl>,
    /// Effective stage of every lifecycle feature.
    pub stages: Stages,
    /// Elements controlled by lifecycle features, whether present at this stage or not.
    pub bindings: Vec<Binding>,
    /// `backfill` declarations on present columns.
    pub backfills: Vec<Backfill>,
    /// Old columns that `replaces` derives without a declaration, while present: they must
    /// already exist in the database.
    pub existing_columns: Vec<ruin_core::ExistingColumn>,
    /// Things that are allowed but probably not what was meant (e.g. a constraint on a replaced
    /// column with no counterpart on the new one).
    pub warnings: Vec<String>,
    /// Constraints `replaces` carries from old columns to new ones, at every stage (whether
    /// present at this one or not), for `feature finish` to write into the files.
    pub carried: Vec<CarriedConstraint>,
    /// Columns moving from one table to another (a table split or merge), at every stage.
    pub moves: Vec<ColumnMove>,
    /// Views reading with `*` a table whose columns lifecycle features change: planning refuses
    /// to move those features out of off (`ruin_core::lifecycle::refuse_star_views`).
    pub star_views: Vec<StarView>,
    /// Every old/new pair of each lifecycle feature, at every stage, with how it is synced: what
    /// decides which rollbacks are safe (see `ruin_core::lifecycle::transitions`).
    pub pairs: Vec<Pair>,
    /// Each lifecycle feature's `requires`.
    pub requires: Requires,
    /// Views with a `before` block (present at this stage), with the feature it follows:
    /// `feature finish` deletes the block and leaves `sql` as it is.
    pub befores: BTreeMap<String, String>,
}

/// A column moving to another table: `replaces { column = table.<from>.column.<c> }` on a column
/// of `to_table` (see `ruin_core::table_moves`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnMove {
    pub feature: String,
    pub from_table: String,
    pub from_column: String,
    pub to_table: String,
    pub to_column: String,
}

/// A constraint that `replaces` carried from the old column to the new one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarriedConstraint {
    pub feature: String,
    pub table: String,
    /// `index`, `unique`, `check` or `foreign_key`.
    pub kind: &'static str,
    pub name: String,
    /// The old column's constraint it was carried from (same kind, same table).
    pub source: String,
    /// The constraint as an HCL block, indented for a table body.
    pub hcl: String,
}

impl Loaded {
    /// Effective value of every on/off feature (those gating schema elements and those only
    /// applications read alike), as published to `_ruin_features`.
    pub fn flags(&self) -> BTreeMap<String, bool> {
        self.features
            .iter()
            .filter_map(|(name, value)| match value {
                FeatureValue::Flag(on) => Some((name.clone(), *on)),
                FeatureValue::Stage(_) => None,
            })
            .collect()
    }
}

/// Loads a schema path (a directory of `.hcl` files, or one file) with feature overrides.
pub fn load(path: &Path, overrides: &FeatureOverrides) -> Result<Loaded> {
    let files = if path.is_dir() {
        let io = |error| Error::Io { path: path.display().to_string(), error };
        let mut files: Vec<_> = std::fs::read_dir(path)
            .map_err(io)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|ext| ext == "hcl"))
            .collect();
        files.sort();
        files
    } else {
        vec![path.to_path_buf()]
    };

    let mut sources = Vec::new();
    for file in files {
        let src = std::fs::read_to_string(&file)
            .map_err(|error| Error::Io { path: file.display().to_string(), error })?;
        sources.push((file.display().to_string(), src));
    }
    load_sources(&sources, overrides)
}

/// Parses a schema path with every feature at its default.
pub fn parse_path(path: &Path) -> Result<Schema> {
    Ok(load(path, &FeatureOverrides::new())?.schema)
}

pub fn parse_str(src: &str) -> Result<Schema> {
    Ok(parse_str_with(src, &FeatureOverrides::new())?.schema)
}

pub fn parse_str_with(src: &str, overrides: &FeatureOverrides) -> Result<Loaded> {
    load_sources(&[("<input>".to_string(), src.to_string())], overrides)
}

fn load_sources(sources: &[(String, String)], overrides: &FeatureOverrides) -> Result<Loaded> {
    let mut bodies = Vec::new();
    for (file, src) in sources {
        let body = parse_body(src).map_err(|error| Error::Parse { file: file.clone(), error })?;
        if let Some(attr) = body.attributes().next() {
            return Err(invalid(format!("{file}: unexpected top-level attribute `{}`", attr.key.as_str())));
        }
        bodies.push((file.as_str(), body));
    }

    // Pass 1: flags, from all files, so any file can use any flag.
    let features = Features::collect(bodies.iter().map(|(f, b)| (*f, b)), overrides)?;
    let requires = features.requires();
    let stages: Stages = features
        .values
        .iter()
        .filter_map(|(name, v)| match v {
            FeatureValue::Stage(s) => Some((name.clone(), *s)),
            FeatureValue::Flag(_) => None,
        })
        .collect();
    // Features out of the order `requires` declares are not an error here (moves into such a
    // state are refused when planned, and `validate` reports it), so that commands can still put
    // them right. But one ahead of a feature it requires may fail on what that one has not added
    // yet: say why.
    let unmet = ruin_core::lifecycle::unmet_requirements(&stages, &requires);
    let resolved = resolve(&bodies, &features, stages, requires);
    match (resolved, unmet.first()) {
        (Err(e), Some(unmet)) => Err(invalid(format!("{e}\n(features are out of order here: {unmet})"))),
        (resolved, _) => resolved,
    }
}

/// Pass 2 of [`load_sources`]: the schema elements, with the features resolved.
fn resolve(
    bodies: &[(&str, Body)],
    features: &Features,
    stages: Stages,
    requires: Requires,
) -> Result<Loaded> {
    // Pass 2: tables, with disabled elements left out.
    let mut parser = Parser {
        features,
        schema: Schema::default(),
        disabled: BTreeMap::new(),
        lifecycle_absent: BTreeSet::new(),
        column_features: BTreeMap::new(),
        bindings: Vec::new(),
        backfills: Vec::new(),
        column_copies: Vec::new(),
        existing_columns: Vec::new(),
        warnings: Vec::new(),
        replacements: Vec::new(),
        constraint_sources: BTreeMap::new(),
        constraint_names: BTreeMap::new(),
        declared_constraints: BTreeSet::new(),
        carried: Vec::new(),
        declared_columns: BTreeSet::new(),
        declared_defaults: BTreeMap::new(),
        absent_table_columns: BTreeSet::new(),
        absent_tables: BTreeMap::new(),
        moves: scan_moves(bodies, features)?,
        pairs: Vec::new(),
        column_pairs: Vec::new(),
        retired: BTreeSet::new(),
        pending_syncs: Vec::new(),
        groups: Vec::new(),
        pending_groups: Vec::new(),
        derivations: Vec::new(),
        declared_types: BTreeMap::new(),
        changed_tables: BTreeMap::new(),
        reshaped: BTreeSet::new(),
        final_columns: BTreeMap::new(),
        star_views: Vec::new(),
        befores: BTreeMap::new(),
        table_replaces: Vec::new(),
        table_rebuilds: Vec::new(),
    };
    check_view_names(bodies, features)?;
    let mut data_sets = Vec::new();
    let mut grant_blocks = Vec::new();
    for (file, body) in bodies {
        for block in body.blocks() {
            match block.identifier.as_str() {
                "feature" => {}
                "data" => {
                    let presence =
                        features.presence(&block.body, &format!("data {}", label(block)?), None)?;
                    // A data block switched off manages nothing: its rows stay as they are.
                    if presence.present {
                        data_sets.push(data::parse_block(block, file)?);
                    }
                }
                "table" => parser.table(block, file)?,
                "view" => parser.view(block, file)?,
                "virtual_table" => parser.virtual_table(block, file)?,
                "enum" => parser.enumeration(block, file)?,
                "ignore" => parse_ignore(block, file, &mut parser.schema.ignore)?,
                "role" => parser.role(block, file)?,
                // Once every table and view is known.
                "grant" => grant_blocks.push((*file, block)),
                "step" => {
                    let step =
                        steps::parse_block(block, features).map_err(|e| invalid(format!("{file}: {e}")))?;
                    if parser.schema.steps.contains_key(&step.name) {
                        return Err(invalid(format!("{file}: step `{}` declared twice", step.name)));
                    }
                    parser.schema.steps.insert(step.name.clone(), step);
                }
                other => return Err(invalid(format!("{file}: unknown block `{other}`"))),
            }
        }
    }
    for (file, block) in grant_blocks {
        parser.grant(block, file)?;
    }
    parser.resolve_moves()?;
    parser.build_syncs()?;
    parser.warn_differing_defaults();
    parser.carry_constraints();
    parser.inherit_lifecycle();
    parser.check_primary_key_lifecycle()?;
    parser.map_old_form_views()?;
    parser.switch_views()?;
    parser.enum_rename_columns()?;
    parser.check_disabled_references()?;
    parser.check_backfills()?;
    parser.check_data(data_sets)?;
    steps::check(&parser.schema, features, &parser.declared_constraints)?;
    parser.check_overlaps()?;
    parser.settle_pairs();
    parser.rename_replaced_tables()?;
    parser.check_rebuilds()?;

    Ok(Loaded {
        star_views: parser.star_views,
        schema: parser.schema,
        features: features.values.clone(),
        feature_decls: features.decls.clone(),
        stages,
        bindings: parser.bindings,
        backfills: parser.backfills,
        existing_columns: parser.existing_columns,
        warnings: parser.warnings,
        carried: parser.carried,
        pairs: parser.pairs,
        requires,
        befores: parser.befores.iter().map(|(v, b)| (v.clone(), b.feature.clone())).collect(),
        moves: parser
            .moves
            .iter()
            .map(|m| ColumnMove {
                feature: m.feature.clone(),
                from_table: m.from.clone(),
                from_column: m.from_column.clone(),
                to_table: m.to.clone(),
                to_column: m.to_column.clone(),
            })
            .collect(),
    })
}

/// One block per view name, whatever its features: two blocks under one name (one `until = f`,
/// one `from { feature = f.contract }`) were how a view changed shape across a lifecycle feature
/// before `before` (#68). They are an error, whose message shows the `before` block that does the
/// same: the same SQL at every stage, so the database plans no changes once it is written.
fn check_view_names(bodies: &[(&str, Body)], features: &Features) -> Result<()> {
    let mut by_name: BTreeMap<String, Vec<(&str, &Block)>> = BTreeMap::new();
    for (file, body) in bodies {
        for block in body.blocks().filter(|b| b.identifier.as_str() == "view") {
            by_name.entry(label(block)?).or_default().push((file, block));
        }
    }
    for (name, blocks) in by_name {
        // Blocks gated only by on/off features are one view at a time, as tables are (a second
        // one enabled with the first is "defined twice" when loading); lifecycle-bound ones were
        // the old way of changing a view across a feature's stages.
        let lifecycle = |b: &Block| {
            attr(&b.body, "until").is_some()
                || b.body.blocks().any(|c| matches!(c.identifier.as_str(), "from" | "before"))
        };
        if blocks.len() < 2 || !blocks.iter().any(|(_, b)| lifecycle(b)) {
            continue;
        }
        let mut files: Vec<&str> = blocks.iter().map(|(f, _)| *f).collect();
        files.dedup();
        let lead = format!(
            "view `{name}` is declared {} times (in {}). A view is declared once, in its final shape; for SQL \
             that differs at the stages before a lifecycle feature's contract, give it a `before` block (two \
             blocks under one name are no longer read)",
            blocks.len(),
            files.join(", ")
        );
        let Some(equivalent) = before_equivalent(&name, &blocks, features) else {
            return Err(invalid(format!(
                "{lead}:\n  view {} {{\n    sql = \"<the SQL from the feature's contract on>\"\n    before {{\n      \
                 feature = <feature>   # or <feature>.<stage>; the stage defaults to contract\n      sql     = \
                 \"<the SQL before it>\"\n    }}\n  }}",
                quote(&name)
            )));
        };
        return Err(invalid(format!(
            "{lead}. These two blocks are, at every stage, the same as this one (replace them with it; the \
             database then plans no changes):\n{equivalent}"
        )));
    }
    Ok(())
}

/// The one view block with `before` that reads as the two-block form `blocks` does at every
/// stage: one block `until = f[.s]`, the other `from { feature = f[.s] }`, at the same stage, with
/// nothing else lifecycle-bound. `None` for any other pair.
fn before_equivalent(name: &str, blocks: &[(&str, &Block)], features: &Features) -> Option<String> {
    let [(_, a), (_, b)] = blocks else { return None };
    let stage_of = |block: &Block, key: &str, default: Stage| -> Option<(String, Stage)> {
        let expr = match key {
            "until" => attr(&block.body, "until")?,
            _ => attr(&block.body.blocks().find(|b| b.identifier.as_str() == "from")?.body, "feature")?,
        };
        features.stage_ref(expr, default, "").ok()
    };
    let plain = |block: &Block, key: &str| {
        block.body.attributes().all(|a| ["sql", "depends_on", key].contains(&a.key.as_str()))
            && block.body.blocks().all(|b| key == "from" && b.identifier.as_str() == "from")
            && block.body.blocks().count() <= 1
    };
    let (old, new) = [(*a, *b), (*b, *a)]
        .into_iter()
        .find(|(old, new)| plain(old, "until") && plain(new, "from") && attr(&old.body, "until").is_some())?;
    let (feature, stage) = stage_of(old, "until", Stage::Contract)?;
    if stage_of(new, "from", Stage::Expand)? != (feature.clone(), stage) {
        return None;
    }
    let sql = |block: &Block| attr(&block.body, "sql").and_then(|e| string_value(e).ok());
    let (old_sql, new_sql) = (sql(old)?, sql(new)?);
    let at = if stage == Stage::Contract { feature } else { format!("{feature}.{stage}") };
    // Both blocks' (`depends_on` only orders the view among the others).
    let mut items: Vec<String> = Vec::new();
    for block in [new, old] {
        if let Some(Expression::Array(list)) = attr(&block.body, "depends_on") {
            for item in list.iter().filter_map(|i| hcl::format::to_string(i).ok()) {
                if !items.contains(&item) {
                    items.push(item);
                }
            }
        }
    }
    let depends_on =
        if items.is_empty() { String::new() } else { format!("  depends_on = [{}]\n", items.join(", ")) };
    Some(format!(
        "view {} {{\n  sql = {}\n{depends_on}  before {{\n    feature = {at}\n    sql     = {}\n  }}\n}}",
        quote(name),
        quote(&new_sql),
        quote(&old_sql)
    ))
}

/// Parses HCL, keeping the source text of numeric `default` and `fill` values: HCL numbers are
/// 64-bit floats, which would silently round `123456789012345678.55` or `99999999999999999999`.
/// Such numbers are handed on as `sql("<text>")`, which becomes the same SQL literal verbatim.
fn parse_body(src: &str) -> Result<Body, hcl::Error> {
    let mut body = hcl_edit::parser::parse_body(src).map_err(hint_parse_error)?;
    keep_number_text(&mut body);
    Ok(body.into())
}

fn keep_number_text(body: &mut hcl_edit::structure::Body) {
    use hcl_edit::expr::{Expression as E, FuncCall};
    for mut attr in body.attributes_mut() {
        if attr.key.as_str() == "rows" {
            data::keep_row_numbers(attr.value_mut());
            continue;
        }
        if !matches!(attr.key.as_str(), "default" | "fill") {
            continue;
        }
        let E::Number(n) = attr.value_mut() else { continue };
        let Some(text) = n.as_repr().map(|r| r.split_whitespace().collect::<String>()) else { continue };
        let call = FuncCall::new(hcl::Identifier::unchecked("sql"), vec![E::from(text)].into());
        *attr.value_mut() = E::from(call);
    }
    for block in body.blocks_mut() {
        keep_number_text(&mut block.body);
    }
}

/// HCL allows one attribute per line, also in a one-line block, and the parser's complaint
/// (`expected }`) doesn't say so. Adds that hint when it is the likely cause.
fn hint_parse_error(e: hcl_edit::parser::Error) -> hcl::Error {
    let before: String = e.line().chars().take(e.location().column().saturating_sub(1)).collect();
    let in_one_line_block = before.rfind('{').is_some_and(|open| before[open..].contains('='));
    if e.message().starts_with("invalid block body") && in_one_line_block {
        return hcl::Error::Message(format!(
            "{e}\n  hint: HCL allows one attribute per line; a block written on one line can hold only \
             one attribute, so put each attribute on its own line"
        ));
    }
    hcl::Error::from(e)
}

struct Parser<'a> {
    features: &'a Features,
    schema: Schema,
    /// Elements switched off by flags (`table` or `table.column`), with the reason. Used to explain
    /// references to them, which would otherwise surface as baffling "unknown column" errors.
    disabled: BTreeMap<String, String>,
    /// Elements absent at the current lifecycle stage (`table` or `table.column`). Constraints
    /// referencing them follow them out instead of erroring.
    lifecycle_absent: BTreeSet<String>,
    /// Lifecycle features binding each column (`table.column`), inherited by its constraints.
    column_features: BTreeMap<String, Vec<String>>,
    bindings: Vec<Binding>,
    backfills: Vec<Backfill>,
    /// (feature, table, new column, old column) for every `backfill = column.<old>`, at any stage.
    column_copies: Vec<(String, String, String, String)>,
    existing_columns: Vec<ruin_core::ExistingColumn>,
    warnings: Vec<String>,
    /// Every `replaces` of a present table, at any stage.
    replacements: Vec<Replacement>,
    /// Every constraint declared on each table and not switched off by a flag, whether present
    /// at this stage or not: what `replaces` carries over.
    constraint_sources: BTreeMap<String, Vec<TableConstraint>>,
    /// Every constraint name declared on each table, whatever its flags or stage, so carried
    /// names are the same in every environment.
    constraint_names: BTreeMap<String, BTreeSet<String>>,
    /// Every constraint and index declared, as `kind.name` (`unique.users_email_key`), whatever
    /// its flags or stage: what a step's `before` may name.
    declared_constraints: BTreeSet<String>,
    carried: Vec<CarriedConstraint>,
    /// Every column block, as `(table, column)`, whatever its flags or stage.
    declared_columns: BTreeSet<(String, String)>,
    /// The declared default of every column not switched off by a flag, at any stage (a column
    /// added by copying has none in the schema until contract).
    declared_defaults: BTreeMap<(String, String), Option<String>>,
    /// The columns of tables absent at this stage, as `(table, column)`: what a data block that
    /// follows such a table may name.
    absent_table_columns: BTreeSet<(String, String)>,
    /// Tables absent at this stage, as declared (columns, primary key, unique constraints and
    /// indexes): what a lookup reading one is checked against.
    absent_tables: BTreeMap<String, Table>,
    /// Every `replaces` naming a column of another table, at any stage, found before the tables
    /// are read: their old columns go at contract (whether declared or derived).
    moves: Vec<MoveDecl>,
    /// Every old/new pair of a lifecycle feature, at any stage (see `ruin_core::lifecycle::Pair`).
    pairs: Vec<Pair>,
    /// Same-table column pairs, as (pair, table, source), kept in `pairs` only where the feature
    /// retires the source (see [`Parser::settle_pairs`]).
    column_pairs: Vec<(Pair, String, BackfillSource)>,
    /// Columns a feature removes, as (feature, table, column), at any stage.
    retired: BTreeSet<(String, String, String)>,
    /// Synced columns, as (table, context, column), built into triggers once every table is
    /// known ([`Parser::build_syncs`]): a lookup in `using` or `reverse` resolves its names
    /// against the tables it reads.
    pending_syncs: Vec<(String, String, PendingSync)>,
    /// Column groups (splits and merges) of present tables, at any stage.
    groups: Vec<GroupDecl>,
    /// Column groups whose columns are all present and synced at this stage, as (table,
    /// group), built into one trigger each once every table is known.
    pending_groups: Vec<(String, PendingGroup)>,
    /// Every column filled with an expression (`replaces { using }`, `from { backfill = sql() }`),
    /// at any stage: what a view reading it stands in with while it is absent.
    derivations: Vec<Derivation>,
    /// The declared type of every column not switched off by a flag, at any stage.
    declared_types: BTreeMap<(String, String), LogicalType>,
    /// Tables whose columns a lifecycle feature adds or removes, with those features: a view may
    /// not read them with `*`.
    changed_tables: BTreeMap<String, BTreeSet<String>>,
    /// Columns a lifecycle feature adds or removes, as (feature, table, column), at any stage:
    /// what a view with `before` may read of no other feature.
    reshaped: BTreeSet<(String, String, String)>,
    /// Each present table's columns in their final shape (after every feature's contract), in
    /// declaration order: the column list a `*` view is told to write instead.
    final_columns: BTreeMap<String, Vec<String>>,
    star_views: Vec<StarView>,
    /// Views with a `before` block, present at this stage, by name.
    befores: BTreeMap<String, ViewBefore>,
    /// Table-level `replaces` (a table renamed through a lifecycle feature), at any stage, with
    /// the context naming each in errors.
    table_replaces: Vec<(ruin_core::table_replaces::TableReplace, String)>,
    /// `rebuild` blocks (a table copied into a new shape), at any stage, with their contexts.
    table_rebuilds: Vec<(ruin_core::table_copy::TableRebuild, String)>,
}

/// A view's `before { feature = f[.stage], sql = ... }`: `before.sql` while `f` is below `stage`
/// (contract by default), `sql` from then on. Neither is derived further: with `before`, the
/// author has taken the view over for `f` (see docs/design/view-switching.md).
#[derive(Debug, Clone)]
struct ViewBefore {
    feature: String,
    stage: Stage,
    /// Whether `before.sql` is the SQL at this stage.
    active: bool,
    /// Both texts, `sql` and `before.sql`: checked against other features at every stage.
    texts: [String; 2],
}

/// What stands in for a column a view reads while it is absent (see [`Parser::switch_views`]).
struct SwapSource {
    feature: String,
    /// A cast stand-in (read-only through the view).
    derived: Option<Derived>,
    /// Whether the absent column is the final-shape one (a view written in its final shape,
    /// derived before expand), not the one the feature removes (an old-form view, derived from
    /// contract).
    final_view: bool,
    /// The column a view reads in its final shape, as `table.column`.
    final_shape: String,
}

/// A derived stand-in, for the read-only warning.
struct Derived {
    expr: String,
    /// What it is derived from, for the warning (`items.{cents}`).
    from: String,
    /// What to write directly instead.
    write: String,
}

/// A column filled with an expression over its table's row: `replaces { using = U, reverse =
/// V }` or `from { backfill = sql(U) }`. A view reading `column` before it exists reads
/// `CAST(U AS <its type>)` instead; one reading `old` after contract reads `CAST(V AS <old's
/// type>)` (see docs/design/view-switching.md).
#[derive(Debug, Clone)]
struct Derivation {
    feature: String,
    table: String,
    column: String,
    using: String,
    ty: LogicalType,
    /// The replaced column and its `reverse`, for a `replaces`.
    old: Option<String>,
    reverse: Option<String>,
}

/// `column "new" { replaces { column = table.<from>.column.<old>, feature = f } }` on table `to`:
/// a column moving from another table.
#[derive(Debug, Clone)]
struct MoveDecl {
    feature: String,
    from: String,
    from_column: String,
    to: String,
    to_column: String,
    sync: Option<SyncMode>,
    batch_size: Option<u32>,
    /// The new column as declared (the old one is derived from it when not declared).
    column: Column,
    /// Names the `replaces` in errors.
    ctx: String,
}

/// Every `replaces` naming a column of another table, read before any table (and whether or
/// not its own table is present at this stage), so that each table knows which of its columns
/// go at contract.
fn scan_moves(bodies: &[(&str, Body)], features: &Features) -> Result<Vec<MoveDecl>> {
    let mut out: Vec<MoveDecl> = Vec::new();
    for (_, body) in bodies {
        for table in body.blocks().filter(|b| b.identifier.as_str() == "table") {
            let to = label(table)?;
            let tctx = format!("table {to}");
            for column in table.body.blocks().filter(|b| b.identifier.as_str() == "column") {
                let to_column = label(column)?;
                let cctx = format!("{tctx}, column {to_column}");
                let presence = features.presence(&column.body, &cctx, None)?;
                let (Some((from, from_column)), Some(feature)) = (presence.moves_from, presence.from_feature)
                else {
                    continue;
                };
                let ctx = format!("{cctx}, replaces");
                if from == to {
                    return Err(invalid(format!(
                        "{ctx}: {from}.{from_column} is a column of this table: write column.{from_column}"
                    )));
                }
                if out.iter().any(|m| m.from == from && m.from_column == from_column) {
                    return Err(invalid(format!(
                        "{ctx}: column {from}.{from_column} is moved by more than one column; each column moves once"
                    )));
                }
                out.push(MoveDecl {
                    feature,
                    from,
                    from_column,
                    to: to.clone(),
                    to_column,
                    sync: presence.move_sync,
                    batch_size: presence.batch_size,
                    column: parse_column(column, &tctx)?,
                    ctx,
                });
            }
        }
    }
    Ok(out)
}

/// A column group of a table (see docs/design/multi-column-replaces.md): a split (one old
/// column, several new ones, each with its own `replaces` naming the old column) or a merge
/// (several old columns, declared in the `before` of the one new column's `replaces`).
#[derive(Debug, Clone)]
struct GroupDecl {
    feature: String,
    table: String,
    old: Vec<String>,
    new: Vec<String>,
}

/// A column group's members as read at this stage: one trigger keeps both sides in step, and
/// one backfill fills the new side.
#[derive(Debug, Clone)]
struct PendingGroup {
    feature: String,
    old: Vec<String>,
    new: Vec<String>,
    /// Each new column read so far: its `using` and declared default.
    members: Vec<(String, String, Option<String>)>,
    /// Each old column's `reverse`.
    reverse: Vec<(String, String)>,
    mode: Option<SyncMode>,
    backfill: bool,
    batch_size: Option<u32>,
    /// Names the group in errors.
    ctx: String,
}

/// `column "new" { replaces { column = column.old, feature = f } }` on `table`.
#[derive(Debug, Clone)]
struct Replacement {
    feature: String,
    table: String,
    new: String,
    old: String,
    /// `carry_constraints` (default true): constraints on the old column get an equivalent on the
    /// new one.
    carry: bool,
    /// A plain copy (no `using`): the values are the same, so foreign keys referencing the old
    /// column can move to the new one.
    copy: bool,
}

/// An index, unique constraint, check or foreign key of a table.
#[derive(Debug, Clone)]
enum TableConstraint {
    Index(Index),
    Unique(Unique),
    Check(Check),
    ForeignKey(ForeignKey),
}

impl TableConstraint {
    fn kind(&self) -> &'static str {
        match self {
            TableConstraint::Index(_) => "index",
            TableConstraint::Unique(_) => "unique",
            TableConstraint::Check(_) => "check",
            TableConstraint::ForeignKey(_) => "foreign_key",
        }
    }

    fn name(&self, table: &str) -> String {
        match self {
            TableConstraint::Index(i) => i.name.clone(),
            TableConstraint::Unique(u) => u.name.clone(),
            TableConstraint::Check(c) => c.name.clone(),
            TableConstraint::ForeignKey(fk) => fk.display_name(table),
        }
    }

    fn set_name(&mut self, name: String) {
        match self {
            TableConstraint::Index(i) => i.name = name,
            TableConstraint::Unique(u) => u.name = name,
            TableConstraint::Check(c) => c.name = name,
            TableConstraint::ForeignKey(fk) => fk.name = Some(name),
        }
    }

    /// The table's columns it uses (a check's are those its expression mentions).
    fn columns(&self) -> Vec<String> {
        match self {
            TableConstraint::Index(i) => i.referenced_columns(),
            TableConstraint::Unique(u) => u.columns.clone(),
            TableConstraint::Check(c) => ruin_core::views::referenced_columns(&c.expr).into_iter().collect(),
            TableConstraint::ForeignKey(fk) => fk.columns.clone(),
        }
    }

    /// Columns whose values it keeps unique, if it does.
    fn unique_key(&self) -> Option<Vec<String>> {
        match self {
            TableConstraint::Index(i) if i.is_unique_key() && i.nulls_distinct => Some(i.columns()),
            TableConstraint::Unique(u) => Some(u.columns.clone()),
            _ => None,
        }
    }

    /// The same constraint on `new` instead of `old` (same name for now). `None` for a check
    /// whose expression cannot be parsed to rewrite.
    fn moved(&self, old: &str, new: &str) -> Option<TableConstraint> {
        let swap = |cols: &[String]| {
            cols.iter().map(|c| if c == old { new.to_string() } else { c.clone() }).collect()
        };
        Some(match self {
            TableConstraint::Index(i) => TableConstraint::Index(i.rename_column(old, new)?),
            TableConstraint::Unique(u) => {
                TableConstraint::Unique(Unique { columns: swap(&u.columns), ..u.clone() })
            }
            TableConstraint::Check(c) => TableConstraint::Check(Check {
                expr: ruin_core::views::rename_column_in_expr(&c.expr, old, new)?,
                ..c.clone()
            }),
            TableConstraint::ForeignKey(fk) => {
                TableConstraint::ForeignKey(ForeignKey { columns: swap(&fk.columns), ..fk.clone() })
            }
        })
    }

    /// Whether `other` does the same job (names aside): the same uniqueness, index, check or
    /// reference.
    fn equivalent(&self, other: &TableConstraint) -> bool {
        let sorted = |cols: &[String]| {
            let mut cols = cols.to_vec();
            cols.sort();
            cols
        };
        if let (Some(a), Some(b)) = (self.unique_key(), other.unique_key()) {
            return sorted(&a) == sorted(&b);
        }
        match (self, other) {
            (TableConstraint::Index(a), TableConstraint::Index(b)) => {
                let canonical = |i: &Index| {
                    let mut i = i.clone();
                    i.name = String::new();
                    let exprs: Vec<String> = i
                        .expressions()
                        .iter()
                        .map(|e| ruin_core::views::canonical_expr(e).unwrap_or_else(|| e.clone()))
                        .collect();
                    i.set_expressions(&exprs);
                    i
                };
                canonical(a) == canonical(b)
            }
            (TableConstraint::Check(a), TableConstraint::Check(b)) => {
                let canonical =
                    |e: &str| ruin_core::views::canonical_expr(e).unwrap_or_else(|| e.to_string());
                canonical(&a.expr) == canonical(&b.expr)
            }
            (TableConstraint::ForeignKey(a), TableConstraint::ForeignKey(b)) => {
                a.columns == b.columns && a.ref_table == b.ref_table && a.ref_columns == b.ref_columns
            }
            _ => false,
        }
    }

    fn hcl(&self, table: &str) -> String {
        match self {
            TableConstraint::Index(i) => index_hcl(i),
            TableConstraint::Unique(u) => unique_hcl(u),
            TableConstraint::Check(c) => check_hcl(c),
            TableConstraint::ForeignKey(fk) => foreign_key_hcl(table, fk),
        }
    }

    /// Adds it to `table`; `ctx` names the table in errors.
    fn insert_into(self, table: &mut Table, ctx: &str) -> Result<()> {
        match self {
            TableConstraint::Index(index) => {
                table.indexes.insert(index.name.clone(), index);
            }
            TableConstraint::Unique(unique) => {
                if table.uniques.insert(unique.name.clone(), unique).is_some() {
                    return Err(invalid(format!("{ctx}: duplicate unique")));
                }
            }
            TableConstraint::Check(check) => {
                if table.checks.insert(check.name.clone(), check).is_some() {
                    return Err(invalid(format!("{ctx}: duplicate check")));
                }
            }
            TableConstraint::ForeignKey(fk) => table.foreign_keys.push(fk),
        }
        Ok(())
    }
}

impl Parser<'_> {
    fn bind(&mut self, presence: &Presence, element: Element) {
        for feature in &presence.bound_by {
            self.bindings.push(Binding { feature: feature.clone(), element: element.clone() });
        }
    }

    /// Records why an element is absent; returns whether it is present.
    fn admit(&mut self, presence: &Presence, key: String, body: &Body) -> bool {
        if !presence.present {
            if presence.absent_by_lifecycle {
                self.lifecycle_absent.insert(key);
            } else {
                self.disabled.insert(key, self.features.reason(body));
            }
        }
        presence.present
    }

    fn table(&mut self, block: &Block, file: &str) -> Result<()> {
        let name = label(block)?;
        let ctx = format!("table {name}");
        check_attrs(&block.body, &ctx, &["enabled", "from", "until", "renamed_from"])?;
        // A table-level `replaces` renames the table; the rest of the body says when it exists.
        let own: Body = block
            .body
            .iter()
            .filter(|s| !matches!(s, hcl::Structure::Block(b) if matches!(b.identifier.as_str(), "replaces" | "rebuild")))
            .cloned()
            .collect();
        let presence = self.features.presence(&own, &ctx, None)?;
        self.table_replace(block, &name, &ctx)?;
        self.bind(&presence, Element::Table { table: name.clone() });
        if !self.admit(&presence, name.clone(), &block.body) {
            // Its columns, for checking a data block that follows the table.
            for child in block.body.blocks().filter(|b| b.identifier.as_str() == "column") {
                self.absent_table_columns.insert((name.clone(), label(child)?));
            }
            self.absent_tables.insert(name.clone(), declared_keys(block, &name, &ctx));
            return Ok(());
        }
        if self.schema.tables.contains_key(&name) {
            return Err(invalid(format!("{file}: table `{name}` defined twice")));
        }
        // The feature that creates this table, if any: its columns start out with the table, so
        // there are no existing rows for a default to mask.
        let created_by = presence.from_feature.clone();

        let mut table =
            Table { renamed_from: string_list_attr(&block.body, "renamed_from", &ctx)?, ..Table::new(&name) };
        let mut pending_syncs: Vec<PendingSync> = Vec::new();

        // Columns a sibling `replaces`: they are removed at that feature's contract.
        let declared: BTreeSet<String> = block
            .body
            .blocks()
            .filter(|b| b.identifier.as_str() == "column")
            .filter_map(|b| label(b).ok())
            .collect();
        let mut replaced_by: BTreeMap<String, String> = BTreeMap::new();
        // Columns moving to another table go at contract too.
        for m in self.moves.iter().filter(|m| m.from == name) {
            replaced_by.insert(m.from_column.clone(), m.feature.clone());
        }
        // Sibling `replaces` blocks naming the same old column (a split), as (new column, block).
        let mut by_old: Vec<(String, Vec<(String, &Block)>)> = Vec::new();
        let mut local_groups: Vec<PendingGroup> = Vec::new();
        // `tighten` fills of group members: after the group's backfill, or they would fill the
        // new side first, the sync would write it back over the old side, and the group's
        // backfill would find nothing left to copy.
        let mut group_fills: Vec<Backfill> = Vec::new();
        for column in block.body.blocks().filter(|b| b.identifier.as_str() == "column") {
            let Some(rep) = column.body.blocks().find(|b| b.identifier.as_str() == "replaces") else {
                continue;
            };
            let new = label(column)?;
            let rctx = format!("{ctx}, column {new}, replaces");
            let feature = self.features.shorthand_feature(&rep.body, &rctx)?;
            if attr(&rep.body, "columns").is_some() {
                // A merge: its old columns are declared in its `before`.
                let olds = column_list(&rep.body, &rctx)?;
                for old in &olds {
                    if *old == new {
                        return Err(invalid(format!(
                            "{rctx}: a column cannot replace itself; `columns` names the existing columns `{new}` \
                             takes over from"
                        )));
                    }
                    if declared.contains(old) {
                        return Err(invalid(format!(
                            "{rctx}: column `{old}` is merged into {new}, so it is declared in the replaces' `before` \
                             block, not as a column of the table; remove its column block"
                        )));
                    }
                    if replaced_by.insert(old.clone(), feature.clone()).is_some() {
                        return Err(invalid(format!(
                            "{ctx}: column `{old}` is replaced by more than one column; each old column can be \
                             replaced once (a column belongs to at most one split, merge or pair)"
                        )));
                    }
                    self.replacements.push(Replacement {
                        feature: feature.clone(),
                        table: name.clone(),
                        new: new.clone(),
                        old: old.clone(),
                        carry: false,
                        copy: false,
                    });
                }
                self.groups.push(GroupDecl {
                    feature: feature.clone(),
                    table: name.clone(),
                    old: olds.clone(),
                    new: vec![new.clone()],
                });
                local_groups.push(PendingGroup {
                    feature,
                    old: olds,
                    new: vec![new],
                    members: Vec::new(),
                    reverse: Vec::new(),
                    mode: None,
                    backfill: false,
                    batch_size: None,
                    ctx: rctx,
                });
                continue;
            }
            if let Some(old) = attr(&rep.body, "column").and_then(|e| single_ref(e, "column")) {
                if old == new {
                    return Err(invalid(format!(
                        "{rctx}: a column cannot replace itself; `column` names the existing column `{new}` takes \
                         over from"
                    )));
                }
                let old_generated = block.body.blocks().any(|b| {
                    b.identifier.as_str() == "column"
                        && label(b).ok().as_deref() == Some(old.as_str())
                        && attr(&b.body, "generated").is_some()
                });
                if old_generated {
                    return Err(invalid(format!(
                        "{rctx}: column `{old}` is generated, so a `replaces` can't move its values (the triggers \
                         keeping the columns in step would read and write it); change or drop it directly instead"
                    )));
                }
                match by_old.iter_mut().find(|(o, _)| *o == old) {
                    Some((_, blocks)) => blocks.push((new, rep)),
                    None => by_old.push((old, vec![(new, rep)])),
                }
            }
        }
        for (old, blocks) in by_old {
            let [(new, rep)] = blocks.as_slice() else {
                let group = self.split_group(&ctx, &old, &blocks)?;
                if replaced_by.insert(old.clone(), group.feature.clone()).is_some() {
                    return Err(invalid(format!(
                        "{ctx}: column `{old}` is replaced by more than one column; each old column can be \
                         replaced once (a column belongs to at most one split, merge or pair)"
                    )));
                }
                for new in &group.new {
                    self.replacements.push(Replacement {
                        feature: group.feature.clone(),
                        table: name.clone(),
                        new: new.clone(),
                        old: old.clone(),
                        carry: false,
                        copy: false,
                    });
                }
                self.groups.push(GroupDecl {
                    feature: group.feature.clone(),
                    table: name.clone(),
                    old: group.old.clone(),
                    new: group.new.clone(),
                });
                local_groups.push(group);
                continue;
            };
            let rctx = format!("{ctx}, column {new}, replaces");
            let feature = self.features.shorthand_feature(&rep.body, &rctx)?;
            if replaced_by.insert(old.clone(), feature.clone()).is_some() {
                return Err(invalid(format!(
                    "{ctx}: column `{old}` is replaced by more than one column; each old column can be \
                     replaced once"
                )));
            }
            self.replacements.push(Replacement {
                feature,
                table: name.clone(),
                new: new.clone(),
                old,
                carry: bool_attr(&rep.body, "carry_constraints", true, &rctx)?,
                copy: attr(&rep.body, "using").is_none(),
            });
        }

        for child in block.body.blocks() {
            let kind = child.identifier.as_str();
            if kind == "from" || kind == "until" {
                continue; // the table's own lifecycle, handled by presence()
            }
            if kind == "primary_key" {
                if table.primary_key.is_some() {
                    return Err(invalid(format!("{ctx}: more than one primary_key")));
                }
                let pctx = format!("{ctx}, primary_key");
                check_attrs(&child.body, &pctx, &["columns"])?;
                if let Some(nested) = child.body.blocks().next() {
                    return Err(invalid(format!(
                        "{pctx}: unexpected block `{}`",
                        nested.identifier.as_str()
                    )));
                }
                table.primary_key = Some(PrimaryKey { columns: column_list(&child.body, &pctx)? });
                continue;
            }
            if kind == "dialect" {
                return Err(invalid(format!("{ctx}: `dialect` blocks are not supported yet")));
            }
            if kind == "replaces" || kind == "rebuild" {
                continue; // the table's own rename or rebuild, read by table_replace() / table_rebuild()
            }

            let child_name = label(child)?;
            let cctx = format!("{ctx}, {kind} {child_name}");
            if kind == "column" {
                self.declared_columns.insert((name.clone(), child_name.clone()));
            }
            let allowed_blocks: &[&str] = match kind {
                "column" => &["from", "until", "replaces", "tighten"],
                "index" => &["from", "until", "key"],
                _ => &["from", "until"],
            };
            if let Some(nested) =
                child.body.blocks().find(|b| !allowed_blocks.contains(&b.identifier.as_str()))
            {
                return Err(invalid(format!("{cctx}: unexpected block `{}`", nested.identifier.as_str())));
            }
            let implicit_until =
                if kind == "column" { replaced_by.get(&child_name).map(String::as_str) } else { None };
            let presence = self.features.presence(&child.body, &cctx, implicit_until)?;
            let from_itself = |source: &Option<BackfillSource>| matches!(source, Some(BackfillSource::Column(c)) if *c == child_name);
            if kind == "column"
                && (presence.copy_of.as_deref() == Some(child_name.as_str())
                    || from_itself(&presence.backfill))
            {
                return Err(invalid(format!(
                    "{cctx}: a column cannot be backfilled from itself; name the column its data comes from"
                )));
            }
            let element = if kind == "column" {
                Element::Column { table: name.clone(), column: child_name.clone() }
            } else {
                Element::Constraint { table: name.clone(), name: child_name.clone() }
            };
            self.bind(&presence, element);
            if kind == "column"
                && let (Some((source, sync)), Some(feature)) = (&presence.pair, &presence.from_feature)
            {
                let what = match source {
                    BackfillSource::Column(old) => format!("{name}.{old} -> {name}.{child_name}"),
                    BackfillSource::Sql(expr) => format!("sql({expr}) -> {name}.{child_name}"),
                };
                let pair =
                    Pair { feature: feature.clone(), what, sync: pair_sync(*sync), refuses_expand: None };
                self.column_pairs.push((pair, name.clone(), source.clone()));
            }
            if kind == "column"
                && let Some(feature) = &presence.retired_by
            {
                self.retired.insert((feature.clone(), name.clone(), child_name.clone()));
            }
            if kind == "column"
                && let (Some(old), Some(feature)) = (&presence.copy_of, &presence.from_feature)
            {
                self.column_copies.push((feature.clone(), name.clone(), child_name.clone(), old.clone()));
            }
            if kind == "column" && !presence.bound_by.is_empty() {
                // Recorded even when absent, so constraints on a removed column are labelled too.
                self.column_features.insert(format!("{name}.{child_name}"), presence.bound_by.clone());
            }
            // A merge's old columns, declared in its `before`, whether or not the new one exists yet.
            if kind == "column"
                && let (Some(olds), Some(feature)) = (&presence.merges, &presence.from_feature)
            {
                self.merge_before(&mut table, child, olds, feature, &ctx)?;
            }
            // The undeclared old column of a `replaces`, whether or not the new one exists yet.
            if kind == "column"
                && let (Some(old), Some(feature)) = (&presence.replaces, &presence.from_feature)
                && !declared.contains(old)
            {
                self.synthesize_replaced(&mut table, child, old, feature, presence.copy_of.is_some(), &ctx)?;
            }
            let key = if kind == "column" {
                format!("{name}.{child_name}")
            } else {
                format!("{name}#{child_name}")
            };
            // Constraints are read whether present at this stage or not: `replaces` carries them
            // over at every stage alike.
            let constraint = match kind {
                "column" => None,
                _ => {
                    self.constraint_names.entry(name.clone()).or_default().insert(child_name.clone());
                    self.declared_constraints.insert(format!("{kind}.{child_name}"));
                    if !presence.present && !presence.absent_by_lifecycle {
                        None // switched off by a flag
                    } else {
                        let c = parse_constraint(child, kind, &child_name, &ctx)?;
                        self.constraint_sources.entry(name.clone()).or_default().push(c.clone());
                        Some(c)
                    }
                }
            };
            let parsed = if kind == "column" && (presence.present || presence.absent_by_lifecycle) {
                let col = parse_column(child, &ctx)?;
                self.declared_defaults.insert((name.clone(), child_name.clone()), col.default.clone());
                self.declared_types.insert((name.clone(), child_name.clone()), col.ty.clone());
                Some(col)
            } else {
                None
            };
            if let Some(col) = &parsed {
                if let (Some((BackfillSource::Sql(using), _)), Some(feature), Some(olds)) =
                    (&presence.pair, &presence.from_feature, &presence.merges)
                {
                    // One per old column: a view reading it at contract reads its `reverse`.
                    for old in olds {
                        self.derivations.push(Derivation {
                            feature: feature.clone(),
                            table: name.clone(),
                            column: child_name.clone(),
                            using: using.clone(),
                            ty: col.ty.clone(),
                            old: Some(old.clone()),
                            reverse: presence
                                .merge_reverse
                                .iter()
                                .find(|(c, _)| c == old)
                                .map(|(_, r)| r.clone()),
                        });
                    }
                } else if let (Some((BackfillSource::Sql(using), _)), Some(feature)) =
                    (&presence.pair, &presence.from_feature)
                {
                    self.derivations.push(Derivation {
                        feature: feature.clone(),
                        table: name.clone(),
                        column: child_name.clone(),
                        using: using.clone(),
                        ty: col.ty.clone(),
                        old: presence.replaces.clone(),
                        reverse: presence.replaces.as_ref().and(presence.reverse.clone()),
                    });
                }
                if let Some(feature) = &presence.reshaped_by {
                    self.changed_tables.entry(name.clone()).or_default().insert(feature.clone());
                    self.reshaped.insert((feature.clone(), name.clone(), child_name.clone()));
                }
                if presence.retired_by.is_none() {
                    self.final_columns.entry(name.clone()).or_default().push(child_name.clone());
                }
            }
            if !self.admit(&presence, key, &child.body) {
                continue;
            }
            if let Some(constraint) = constraint {
                constraint.insert_into(&mut table, &ctx)?;
                continue;
            }

            match kind {
                "column" => {
                    let mut col = match parsed {
                        Some(col) => col,
                        None => parse_column(child, &ctx)?,
                    };
                    if col.is_generated() && presence.backfill.is_some() {
                        return Err(invalid(format!(
                            "{ctx}, column {}: a generated column computes its values, so it cannot `replaces` \
                             another (which copies values into it); change its expression instead",
                            col.name
                        )));
                    }
                    if presence.relax_not_null && !col.identity {
                        col.nullable = true;
                    }
                    // Filled by copying into a table that has rows: no default while the copy
                    // runs, so it and the triggers see which rows are not copied yet (#21, #27).
                    // Until contract where a trigger fills inserts that leave the column out (a
                    // sync); otherwise until migrate, after the catch-up copy, so the new
                    // version's inserts get the default from then on.
                    // (A moved column's, which depends on which way it moves, in `resolve_moves`.)
                    let until = if presence.sync.is_some() { Stage::Contract } else { Stage::Migrate };
                    let stage = presence.from_feature.as_ref().and_then(|f| self.features.stage(f));
                    let defer = presence.defer_default
                        && presence.moves_from.is_none()
                        && stage.unwrap_or(Stage::Off) < until
                        && (created_by.is_none() || created_by != presence.from_feature);
                    let declared_default = if defer { col.default.take() } else { col.default.clone() };
                    if let Some(group) = local_groups.iter_mut().find(|g| g.new.contains(&col.name)) {
                        // One trigger and one backfill for the whole group, once all are read.
                        if let Some(BackfillSource::Sql(using)) = &presence.backfill {
                            group.members.push((col.name.clone(), using.clone(), declared_default));
                        }
                        group.mode = presence.sync;
                        group.backfill = presence.backfill.is_some();
                        group.batch_size = group.batch_size.or(presence.batch_size);
                        if presence.merges.is_some() {
                            group.reverse = presence.merge_reverse.clone();
                        } else if let (Some(old), Some(rev)) = (&presence.replaces, &presence.reverse)
                            && group.reverse.is_empty()
                        {
                            group.reverse = vec![(old.clone(), rev.clone())];
                        }
                    } else if let (Some(mode), Some(source)) = (presence.sync, &presence.backfill) {
                        pending_syncs.push(PendingSync {
                            feature: presence.from_feature.clone(),
                            column: col.name.clone(),
                            source: source.clone(),
                            mode,
                            reverse: presence.reverse.clone(),
                            default: declared_default,
                        });
                    }
                    // A group member's backfill is the group's, pushed once all are read.
                    let grouped = local_groups.iter().any(|g| g.new.contains(&col.name));
                    if let (false, Some(source), Some(feature)) =
                        (grouped, &presence.backfill, &presence.from_feature)
                    {
                        self.backfills.push(Backfill {
                            feature: feature.clone(),
                            table: name.clone(),
                            column: col.name.clone(),
                            source: source.clone(),
                            batch_size: presence.batch_size,
                            across: None,
                            synced: presence.sync.is_some(),
                            group: Vec::new(),
                        });
                    }
                    // `tighten` on a column `replaces` adds: its fill runs after the copy (a
                    // group member's after the group's backfill, pushed below).
                    if let Some((feature, Some(fill), batch_size)) = &presence.tighten_fill {
                        let fills = if grouped { &mut group_fills } else { &mut self.backfills };
                        fills.push(Backfill {
                            feature: feature.clone(),
                            table: name.clone(),
                            column: col.name.clone(),
                            source: fill.clone(),
                            batch_size: *batch_size,
                            across: None,
                            // Not a copy the triggers keep current: rows an old app version
                            // writes during the rollout need the catch-up at migrate.
                            synced: false,
                            group: Vec::new(),
                        });
                    }
                    if table.columns.insert(col.name.clone(), col).is_some() {
                        return Err(invalid(format!("{ctx}: column `{child_name}` defined twice")));
                    }
                }
                other => return Err(invalid(format!("{ctx}: unknown block `{other}`"))),
            }
        }
        self.pending_syncs.extend(pending_syncs.into_iter().map(|p| (name.clone(), ctx.clone(), p)));
        // Groups whose new columns are all present and still filled at this stage.
        for group in local_groups {
            if group.members.is_empty() || group.members.len() != group.new.len() {
                continue;
            }
            if group.backfill {
                let (first, using, _) = &group.members[0];
                self.backfills.push(Backfill {
                    feature: group.feature.clone(),
                    table: name.clone(),
                    column: first.clone(),
                    source: BackfillSource::Sql(using.clone()),
                    batch_size: group.batch_size,
                    across: None,
                    synced: group.mode.is_some(),
                    group: group
                        .members
                        .iter()
                        .map(|(c, u, _)| (c.clone(), BackfillSource::Sql(u.clone())))
                        .collect(),
                });
            }
            if group.mode.is_some() {
                self.pending_groups.push((name.clone(), group));
            }
        }
        self.backfills.extend(group_fills);
        let table = self.table_rebuild(block, table, &presence, &ctx)?;
        self.schema.tables.insert(name, table);
        Ok(())
    }

    /// `rebuild { feature = f, batch_size = n, before { ... } }` on `table` (as declared): the
    /// table copied into its declared shape through lifecycle feature `f`, swapped in at contract
    /// (see `ruin_core::table_copy`). Returns the table the stage has: until contract, `before`
    /// applied to the declared one.
    fn table_rebuild(
        &mut self,
        block: &Block,
        table: Table,
        presence: &Presence,
        ctx: &str,
    ) -> Result<Table> {
        let mut blocks = block.body.blocks().filter(|b| b.identifier.as_str() == "rebuild");
        let Some(rb) = blocks.next() else { return Ok(table) };
        let rctx = format!("{ctx}, rebuild");
        if blocks.next().is_some() {
            return Err(invalid(format!(
                "{ctx}: more than one `rebuild`; a table is rebuilt once at a time"
            )));
        }
        check_attrs(&rb.body, &rctx, &["feature", "batch_size"])?;
        let feature = self.features.shorthand_feature(&rb.body, &rctx)?;
        let Some(stage) = self.features.stage(&feature) else {
            return Err(invalid(format!("{rctx}: feature `{feature}` is not a lifecycle feature")));
        };
        let batch_size = features::batch_size(&rb.body, &rctx)?;
        if !presence.bound_by.is_empty() || attr(&block.body, "renamed_from").is_some() {
            return Err(invalid(format!(
                "{rctx}: a table created, removed or renamed by a feature (`from`, `until`, `renamed_from`) can't be rebuilt in the same rollout; rebuild it in a feature of its own"
            )));
        }
        if block.body.blocks().any(|b| b.identifier.as_str() == "replaces") {
            return Err(invalid(format!(
                "{rctx}: a table renamed (table-level `replaces`) can't be rebuilt until the rename is finished: rename it first, run `feature finish` on that feature (which removes the `replaces`), then rebuild it in a feature of its own"
            )));
        }
        if let Some(group) = self.groups.iter().find(|g| g.table == table.name && g.feature == feature) {
            return Err(invalid(format!(
                "{rctx}: feature {feature} also splits or merges columns of {} ({} -> {}); a column group and a rebuild in one feature isn't supported (the swap would have to follow the group's stages): put the group in a feature of its own, run one after the other (requires = [feature.<first>.contract] on the later one, and finish the rebuild before the next change)",
                table.name,
                group.old.join(", "),
                group.new.join(", ")
            )));
        }
        let mut old = table.clone();
        let mut changed = false;
        for child in rb.body.blocks() {
            let kind = child.identifier.as_str();
            if kind != "before" {
                return Err(invalid(format!(
                    "{rctx}: unexpected block `{kind}`; the earlier shape goes in `before`"
                )));
            }
            let bctx = format!("{rctx}, before");
            check_attrs(&child.body, &bctx, &[])?;
            for el in child.body.blocks() {
                let kind = el.identifier.as_str();
                let ectx = format!("{bctx}, {kind}");
                match kind {
                    "column" => {
                        let col = parse_column(el, &bctx)?;
                        let Some(new) = table.columns.get(&col.name) else {
                            return Err(invalid(format!(
                                "{ectx} {}: the table declares no such column; `before` re-declares columns the rebuild changes (a rebuild keeps the column names: rename in a feature of its own)",
                                col.name
                            )));
                        };
                        let mut same = col.clone();
                        same.ty = new.ty.clone();
                        same.renamed_from = new.renamed_from.clone();
                        if same != *new {
                            return Err(invalid(format!(
                                "{ectx} {}: `before` may change a column's type only (to one the declared type widens); declare its nullability, default and the rest as the table does",
                                col.name
                            )));
                        }
                        if col.ty != new.ty {
                            if !matches!(
                                ruin_core::casts::classify_cast(&col.ty, &new.ty),
                                ruin_core::casts::CastSafety::Safe
                            ) {
                                return Err(invalid(format!(
                                    "{ectx} {}: {} to {} is not a widening, which is all a rebuild does to a type; to convert or narrow a column use a column-level `replaces` with `using`",
                                    col.name, col.ty, new.ty
                                )));
                            }
                            changed = true;
                        }
                        old.columns.insert(col.name.clone(), Column { renamed_from: Vec::new(), ..col });
                    }
                    "primary_key" => {
                        check_attrs(&el.body, &ectx, &["columns"])?;
                        let pk = PrimaryKey { columns: column_list(&el.body, &ectx)? };
                        changed |= table.primary_key.as_ref() != Some(&pk);
                        old.primary_key = Some(pk);
                    }
                    "unique" | "index" => {
                        let name = label(el)?;
                        let c = parse_constraint(el, kind, &name, &bctx)?;
                        match c {
                            TableConstraint::Index(i) => {
                                changed |= table.indexes.get(&name) != Some(&i);
                                old.indexes.insert(name, i);
                            }
                            TableConstraint::Unique(u) => {
                                changed |= table.uniques.get(&name) != Some(&u);
                                old.uniques.insert(name, u);
                            }
                            _ => unreachable!("index or unique"),
                        }
                    }
                    other => {
                        return Err(invalid(format!(
                            "{bctx}: unexpected block `{other}`; `before` holds `column`, `primary_key`, `unique` and `index` blocks"
                        )));
                    }
                }
            }
        }
        if !changed {
            return Err(invalid(format!(
                "{rctx}: `before` changes nothing, so there is nothing to rebuild; give it the earlier shape of what changes (column types, the primary key, unique constraints, indexes)"
            )));
        }
        if old.primary_key.is_none() {
            return Err(invalid(format!(
                "{rctx}: the table has no primary key before the rebuild; the copy walks rows and the triggers match them by it. Declare one first"
            )));
        }
        // A column joining the primary key holds no NULLs in the new shape: the old table must
        // refuse them too, or a row the old app writes there fails the copy and its own write.
        if let Some(pk) = &table.primary_key {
            let old_pk = old.primary_key.as_ref().map(|p| p.columns.clone()).unwrap_or_default();
            if let Some(c) = pk
                .columns
                .iter()
                .find(|c| !old_pk.contains(c) && old.columns.get(*c).is_some_and(|col| col.nullable))
            {
                return Err(invalid(format!(
                    "{rctx}: column {c} joins the primary key but is nullable in the table as it is: a NULL there can't be copied, and the old app could keep writing them. Declare it `null = false` (the table as it is gets NOT NULL in the next plan, whatever the stage, checked against its rows) or make it NOT NULL in an earlier change"
                )));
            }
        }
        let name = table.name.clone();
        self.table_rebuilds.push((
            ruin_core::table_copy::TableRebuild {
                feature,
                table: name,
                stage,
                batch_size,
                old: old.clone(),
                new: table.clone(),
            },
            rctx,
        ));
        Ok(if stage < Stage::Contract { old } else { table })
    }

    /// `replaces { table = table.<old>, feature = f }` on table `name`: the table is renamed from
    /// `old` through lifecycle feature `f`, with a compatibility view under the old name from
    /// expand until contract (see `ruin_core::table_replaces`).
    fn table_replace(&mut self, block: &Block, name: &str, ctx: &str) -> Result<()> {
        let mut blocks = block.body.blocks().filter(|b| b.identifier.as_str() == "replaces");
        let Some(rep) = blocks.next() else { return Ok(()) };
        let rctx = format!("{ctx}, replaces");
        if blocks.next().is_some() {
            return Err(invalid(format!(
                "{ctx}: more than one table-level `replaces`; a table replaces one table"
            )));
        }
        if attr(&rep.body, "column").is_some() {
            return Err(invalid(format!(
                "{rctx}: a table-level `replaces` names a table (`table = table.<name>`); to replace a column, put \
                 the `replaces` block in the new column"
            )));
        }
        if attr(&rep.body, "mode").is_some() {
            return Err(invalid(format!(
                "{rctx}: `replaces` always renames the table and takes no `mode`; rebuilding a table under the same \
                 name is a separate `rebuild` block"
            )));
        }
        check_attrs(&rep.body, &rctx, &["table", "feature"])?;
        if let Some(nested) = rep.body.blocks().next() {
            return Err(invalid(format!("{rctx}: unexpected block `{}`", nested.identifier.as_str())));
        }
        let Some(old) = attr(&rep.body, "table").and_then(|e| single_ref(e, "table")) else {
            return Err(invalid(format!(
                "{rctx}: `table` must be table.<name>, the table this one replaces"
            )));
        };
        if old == name {
            return Err(invalid(format!("{rctx}: a table cannot replace itself")));
        }
        if attr(&block.body, "renamed_from").is_some() {
            return Err(invalid(format!(
                "{ctx}: `renamed_from` and a table-level `replaces` both rename the table; keep one (`replaces` for a \
                 rename old and new app versions run through, `renamed_from` for an instant one)"
            )));
        }
        let feature = self.features.shorthand_feature(&rep.body, &rctx)?;
        let Some(stage) = self.features.stage(&feature) else {
            return Err(invalid(format!("{rctx}: feature `{feature}` is not a lifecycle feature")));
        };
        if let Some((other, octx)) = self.table_replaces.iter().find(|(r, _)| r.old == old) {
            return Err(invalid(format!(
                "{rctx}: table `{old}` is already replaced by {} ({octx}); a table can be replaced once",
                other.new
            )));
        }
        self.bindings
            .push(Binding { feature: feature.clone(), element: Element::View { view: old.clone() } });
        self.table_replaces.push((
            ruin_core::table_replaces::TableReplace { feature, old, new: name.to_string(), stage },
            rctx,
        ));
        Ok(())
    }

    /// Checks each rebuild against the other lifecycle features: none may change the table while
    /// the rebuild is in flight (from its expand until `feature finish`, its reverse triggers
    /// running until then), and a table-level `replaces` or a column moving to or from it
    /// neither.
    fn check_rebuilds(&mut self) -> Result<()> {
        use ruin_core::lifecycle::Stage::{Expand, Migrate, Off};
        for (r, rctx) in &self.table_rebuilds {
            let rebuilding = r.stage != Off;
            let in_flight = |f: &str| self.features.stage(f).is_some_and(|s| matches!(s, Expand | Migrate));
            let mut others: BTreeSet<String> = self
                .bindings
                .iter()
                .filter(|b| b.feature != r.feature)
                .filter(|b| match &b.element {
                    Element::Table { table }
                    | Element::Column { table, .. }
                    | Element::Constraint { table, .. } => *table == r.table,
                    _ => false,
                })
                .map(|b| b.feature.clone())
                .collect();
            others.extend(
                self.table_replaces
                    .iter()
                    .filter(|(t, _)| t.old == r.table || t.new == r.table)
                    .map(|(t, _)| t.feature.clone()),
            );
            others.extend(
                self.moves.iter().filter(|m| m.from == r.table || m.to == r.table).map(|m| m.feature.clone()),
            );
            others.remove(&r.feature);
            let clash = others.iter().find(|f| rebuilding && in_flight(f));
            if let Some(other) = clash {
                return Err(invalid(format!(
                    "{rctx}: feature {other} changes table {} while feature {} rebuilds it (in flight until `feature finish`: the shadow and the triggers would have to follow its stages); run one after the other (requires = [feature.<first>.contract] on the later one, and finish the rebuild before the next change)",
                    r.table, r.feature
                )));
            }
        }
        // Two rebuilds in flight where one table references the other: each swap moves the keys
        // of the tables it knows to the table moving in, not those of the other's shadow.
        for (a, actx) in &self.table_rebuilds {
            for (b, _) in &self.table_rebuilds {
                if a.table == b.table || a.stage == Off || b.stage == Off {
                    continue;
                }
                let references =
                    a.new.foreign_keys.iter().chain(&a.old.foreign_keys).any(|fk| fk.ref_table == b.table);
                if references {
                    return Err(invalid(format!(
                        "{actx}: table {} references table {}, which is rebuilt too (feature {}); rebuilding both at \
                         once isn't supported. Rebuild {} first, in a feature of its own, and `feature finish` it \
                         before the rebuild of {} starts (or the other way round)",
                        a.table, b.table, b.feature, b.table, a.table
                    )));
                }
            }
        }
        self.schema.table_rebuilds = self.table_rebuilds.iter().map(|(r, _)| r.clone()).collect();
        Ok(())
    }

    /// Views still written against a table's old name read it under its new one from its
    /// feature's expand on (the old name kept as alias): the compatibility view goes at contract,
    /// and a MySQL view names its table by name. Before the views are switched to the columns of
    /// the stage, so a column another `replaces` retires is switched as for any view.
    fn map_old_form_views(&mut self) -> Result<()> {
        use ruin_core::lifecycle::Stage::Off;
        for (r, _) in self.table_replaces.clone().iter().filter(|(r, _)| r.stage != Off) {
            for view in self.schema.views.values_mut() {
                let hint =
                    format!("write it against {}, the name the table has from {}'s expand", r.new, r.feature);
                if map_view(view, &r.old, &r.new, &r.feature, &hint)? {
                    // `feature finish` writes the rewritten query into the file.
                    self.bindings.push(Binding {
                        feature: r.feature.clone(),
                        element: Element::View { view: view.name.clone() },
                    });
                }
                for dep in view.depends_on.iter_mut().filter(|d| d.eq_ignore_ascii_case(&r.old)) {
                    *dep = r.new.clone();
                }
            }
        }
        Ok(())
    }

    /// Checks each table-level `replaces`, and before its feature's expand gives the table its old
    /// name back, in everything that names it: foreign keys, views (reading it under the new
    /// name as alias), grants, data blocks, sync triggers, and what planning is told about it.
    fn rename_replaced_tables(&mut self) -> Result<()> {
        use ruin_core::lifecycle::Stage::{Expand, Migrate, Off};
        let replaces = self.table_replaces.clone();
        for (r, rctx) in &replaces {
            if self.schema.tables.contains_key(&r.old) || self.disabled.contains_key(&r.old) {
                return Err(invalid(format!(
                    "{rctx}: table `{}` is still declared; the table being replaced is not (it goes at contract, \
                     and before expand it is this table under its old name)",
                    r.old
                )));
            }
            if self.schema.views.contains_key(&r.old) {
                return Err(invalid(format!(
                    "{rctx}: view `{}` is declared, but the compatibility view of feature {} takes that name; rename \
                     the view",
                    r.old, r.feature
                )));
            }
            let in_flight = |stage: Stage| matches!(stage, Expand | Migrate);
            if in_flight(r.stage)
                && let Some(m) = self.moves.iter().find(|m| {
                    [&m.from, &m.to].iter().any(|t| **t == r.new || **t == r.old)
                        && self.features.stage(&m.feature).is_some_and(in_flight)
                })
            {
                return Err(invalid(format!(
                    "{rctx}: feature {} renames table {} while feature {} moves {}.{} to {}.{}; run one after the \
                     other (requires = [feature.<first>.contract] on the later one)",
                    r.feature, r.old, m.feature, m.from, m.from_column, m.to, m.to_column
                )));
            }
            if r.stage != Off {
                continue;
            }
            if !self.schema.tables.contains_key(&r.new) {
                continue;
            }
            let (new, old) = (r.new.as_str(), r.old.as_str());
            ruin_core::renames::rename_table(&mut self.schema, new, old);
            for sync in self.schema.syncs.values_mut() {
                if let Some(link) = &mut sync.link {
                    for t in [&mut link.from, &mut link.to] {
                        if t == new {
                            *t = old.to_string();
                        }
                    }
                }
            }
            for view in self.schema.views.values_mut() {
                let hint = format!(
                    "before {}'s expand ruin reads it under its old name, {old}; give the view a `before {{ feature \
                     = {}.expand, sql = \"<the query reading {old}>\" }}` block",
                    r.feature, r.feature
                );
                map_view(view, new, old, &r.feature, &hint)?;
            }
            if let Some(mut set) = self.schema.data.remove(new) {
                set.table = old.to_string();
                self.schema.data.insert(old.to_string(), set);
            }
            // `ref(table.<new>, ...)` in any data block.
            for set in self.schema.data.values_mut() {
                for row in &mut set.rows {
                    for lit in row.values_mut() {
                        if let ruin_core::data::Literal::Ref { table, .. } = lit
                            && table == new
                        {
                            *table = old.to_string();
                        }
                    }
                }
            }
            let rename = |t: &mut String| {
                if t == new {
                    *t = old.to_string();
                }
            };
            for b in &mut self.bindings {
                match &mut b.element {
                    Element::Table { table }
                    | Element::Column { table, .. }
                    | Element::Constraint { table, .. } => rename(table),
                    _ => {}
                }
            }
            for b in &mut self.backfills {
                rename(&mut b.table);
                // A column moving to or from the table (a split or merge ahead of the rename).
                if let Some(link) = &mut b.across {
                    rename(&mut link.from);
                    rename(&mut link.to);
                }
            }
            for c in &mut self.existing_columns {
                rename(&mut c.table);
                rename(&mut c.new_table);
            }
        }
        self.schema.table_replaces = replaces.into_iter().map(|(r, _)| r).collect();
        Ok(())
    }

    /// The sibling `replaces` blocks naming one old column (a split): each needs `using`, and
    /// they must agree on `feature`, `sync`, `reverse` and `batch_size` (given on one block, or
    /// the same on each).
    fn split_group(&self, ctx: &str, old: &str, blocks: &[(String, &Block)]) -> Result<PendingGroup> {
        let names: Vec<String> = blocks.iter().map(|(n, _)| n.clone()).collect();
        let listed = names.join(", ");
        if let Some((new, _)) = blocks.iter().find(|(_, rep)| attr(&rep.body, "using").is_none()) {
            return Err(invalid(format!(
                "{ctx}: column `{old}` is replaced by more than one column ({listed}); a split needs `using` on \
                 every column ({new} has none)"
            )));
        }
        let text = |rep: &Block, key: &str| -> Option<String> {
            attr(&rep.body, key).map(|e| {
                let t = match e {
                    Expression::FuncCall(call) => match call.args.as_slice() {
                        [Expression::String(s)] => s.clone(),
                        _ => hcl::format::to_string(e).unwrap_or_default(),
                    },
                    Expression::String(s) => s.clone(),
                    _ => hcl::format::to_string(e).unwrap_or_default(),
                };
                t.split_whitespace().collect::<Vec<_>>().join(" ")
            })
        };
        let mut feature = None;
        for (new, rep) in blocks {
            let rctx = format!("{ctx}, column {new}, replaces");
            if matches!(attr(&rep.body, "carry_constraints"), Some(Expression::Bool(true))) {
                return Err(invalid(format!(
                    "{rctx}: `carry_constraints` can't apply to a split (a constraint on {old} has no equivalent on \
                     the new columns); declare the constraints the new columns should have"
                )));
            }
            let f = self.features.shorthand_feature(&rep.body, &rctx)?;
            if feature.get_or_insert_with(|| f.clone()) != &f {
                return Err(invalid(format!(
                    "{ctx}: the replaces blocks splitting `{old}` ({listed}) name different features; a split is \
                     one feature"
                )));
            }
        }
        for key in ["sync", "reverse"] {
            let first = text(blocks[0].1, key);
            if let Some((new, _)) = blocks.iter().find(|(_, rep)| text(rep, key) != first) {
                return Err(invalid(format!(
                    "{ctx}: the replaces blocks splitting `{old}` disagree on `{key}` ({} and {new}); every block of \
                     a split gives the same `{key}`",
                    blocks[0].0
                )));
            }
        }
        let sizes: BTreeSet<String> = blocks.iter().filter_map(|(_, rep)| text(rep, "batch_size")).collect();
        if sizes.len() > 1 {
            return Err(invalid(format!(
                "{ctx}: the replaces blocks splitting `{old}` ({listed}) give different `batch_size`s; give it on one \
                 block, or the same on each"
            )));
        }
        Ok(PendingGroup {
            feature: feature.expect("two blocks or more"),
            old: vec![old.to_string()],
            new: names,
            members: Vec::new(),
            reverse: Vec::new(),
            mode: None,
            backfill: false,
            batch_size: None,
            ctx: format!("{ctx}, split of {old}"),
        })
    }

    /// A merge's old columns, as its `replaces` declares them in `before`: present until the
    /// feature's contract, like a column marked `until`.
    fn merge_before(
        &mut self,
        table: &mut Table,
        new: &Block,
        olds: &[String],
        feature: &str,
        ctx: &str,
    ) -> Result<()> {
        let new_name = label(new)?;
        let rctx = format!("{ctx}, column {new_name}, replaces");
        let rep = new.body.blocks().find(|b| b.identifier.as_str() == "replaces").expect("a merge");
        let befores: Vec<&Block> = rep.body.blocks().filter(|b| b.identifier.as_str() == "before").collect();
        let [before] = befores.as_slice() else {
            return Err(invalid(format!(
                "{rctx}: a merge declares its old columns in one `before {{ column \"<name>\" {{ ... }} }}` block \
                 ({})",
                olds.join(", ")
            )));
        };
        let bctx = format!("{rctx}, before");
        check_attrs(&before.body, &bctx, &[])?;
        let mut seen = Vec::new();
        for column in before.body.blocks() {
            if column.identifier.as_str() != "column" {
                return Err(invalid(format!(
                    "{bctx}: unexpected block `{}`; `before` holds only the old columns",
                    column.identifier.as_str()
                )));
            }
            let old = label(column)?;
            if !olds.contains(&old) {
                return Err(invalid(format!(
                    "{bctx}: column `{old}` is not one of `columns` ({})",
                    olds.join(", ")
                )));
            }
            if seen.contains(&old) {
                return Err(invalid(format!("{bctx}: column `{old}` declared twice")));
            }
            if let Some(nested) = column.body.blocks().next() {
                return Err(invalid(format!(
                    "{bctx}, column {old}: unexpected block `{}`; an old column of a merge is removed at the \
                     feature's contract",
                    nested.identifier.as_str()
                )));
            }
            for key in ["enabled", "until", "generated"] {
                if attr(&column.body, key).is_some() {
                    return Err(invalid(format!(
                        "{bctx}, column {old}: `{key}` does not apply here; an old column of a merge is removed at \
                         the feature's contract"
                    )));
                }
            }
            seen.push(old.clone());
            let t = table.name.clone();
            let presence = self.features.until_presence(feature);
            self.declared_columns.insert((t.clone(), old.clone()));
            self.retired.insert((feature.to_string(), t.clone(), old.clone()));
            self.bind(&presence, Element::Column { table: t.clone(), column: old.clone() });
            self.column_features.insert(format!("{t}.{old}"), presence.bound_by.clone());
            self.changed_tables.entry(t.clone()).or_default().insert(feature.to_string());
            let mut col = parse_column(column, ctx)?;
            self.declared_defaults.insert((t.clone(), old.clone()), col.default.clone());
            self.declared_types.insert((t.clone(), old.clone()), col.ty.clone());
            if !self.admit(&presence, format!("{t}.{old}"), &column.body) {
                continue;
            }
            if presence.relax_not_null && !col.identity {
                col.nullable = true;
            }
            if table.columns.insert(col.name.clone(), col).is_some() {
                return Err(invalid(format!("{ctx}: column `{old}` defined twice")));
            }
        }
        if let Some(missing) = olds.iter().find(|o| !seen.contains(o)) {
            return Err(invalid(format!(
                "{bctx}: no column block for `{missing}`; `before` declares each old column of the merge"
            )));
        }
        Ok(())
    }

    /// The old column of a `replaces` that the schema does not declare: the new column's
    /// definition under the old name, removed at contract. Only for plain copies; with `using`
    /// the old column's definition differs and must be declared.
    fn synthesize_replaced(
        &mut self,
        table: &mut Table,
        new: &Block,
        old: &str,
        feature: &str,
        plain_copy: bool,
        ctx: &str,
    ) -> Result<()> {
        if !plain_copy {
            return Err(invalid(format!(
                "{ctx}: declare column `{old}`: with `using`, its definition differs from the new column's"
            )));
        }
        let presence = self.features.until_presence(feature);
        let t = table.name.clone();
        self.retired.insert((feature.to_string(), t.clone(), old.to_string()));
        self.bind(&presence, Element::Column { table: t.clone(), column: old.to_string() });
        self.column_features.insert(format!("{t}.{old}"), presence.bound_by.clone());
        if !self.admit(&presence, format!("{t}.{old}"), &new.body) {
            return Ok(());
        }
        let mut col = parse_column(new, ctx)?;
        self.existing_columns.push(ruin_core::ExistingColumn {
            feature: feature.to_string(),
            table: t.clone(),
            column: old.to_string(),
            new_table: t.clone(),
            new_column: col.name.clone(),
        });
        col.name = old.to_string();
        col.renamed_from.clear();
        if presence.relax_not_null && !col.identity {
            col.nullable = true;
        }
        table.columns.insert(col.name.clone(), col);
        Ok(())
    }

    /// Columns moving between tables (`replaces { column = table.<t>.column.<c> }`, see
    /// `ruin_core::table_moves`): the old column of each is derived from the new one when not
    /// declared (and goes at contract like any replaced column); while both copies exist, the
    /// tables' key is worked out, and the rows are copied across and kept in step.
    fn resolve_moves(&mut self) -> Result<()> {
        let moves = self.moves.clone();
        for m in &moves {
            self.pairs.push(Pair {
                feature: m.feature.clone(),
                what: format!("{}.{} -> {}.{}", m.from, m.from_column, m.to, m.to_column),
                sync: pair_sync(m.sync),
                refuses_expand: None,
            });
        }
        // One feature and one direction per pair of tables, with one sync and batch size.
        for m in &moves {
            for other in &moves {
                if other.from == m.to && other.to == m.from {
                    return Err(invalid(format!(
                        "{}: columns move both from {} to {} and back; move them one way at a time",
                        m.ctx, m.from, m.to
                    )));
                }
                if other.from == m.from && other.to == m.to {
                    if other.feature != m.feature {
                        return Err(invalid(format!(
                            "{}: columns moving from {} to {} belong to {} and {}; move them with one feature (or \
                             one after the other)",
                            m.ctx, m.from, m.to, m.feature, other.feature
                        )));
                    }
                    if other.sync != m.sync || other.batch_size != m.batch_size {
                        return Err(invalid(format!(
                            "{}: every column moving from {} to {} needs the same `sync` and `batch_size` (the rows \
                             move together)",
                            m.ctx, m.from, m.to
                        )));
                    }
                }
            }
        }
        let declared_table = |p: &Self, t: &str| {
            p.schema.tables.contains_key(t) || p.lifecycle_absent.contains(t) || p.disabled.contains_key(t)
        };
        for m in &moves {
            if !declared_table(self, &m.from) {
                return Err(invalid(format!(
                    "{}: table {} is not declared; declare it (with until = {} if it goes once the columns have \
                     moved)",
                    m.ctx, m.from, m.feature
                )));
            }
            if let Some(pk) = self.schema.tables.get(&m.from).and_then(|t| t.primary_key.as_ref())
                && pk.columns.contains(&m.from_column)
            {
                return Err(invalid(format!(
                    "{}: {}.{} is part of {}'s primary key, which stays; only other columns can move",
                    m.ctx, m.from, m.from_column, m.from
                )));
            }
            // The old column, derived from the new one when the files do not declare it.
            if !self.declared_columns.contains(&(m.from.clone(), m.from_column.clone())) {
                let presence = self.features.until_presence(&m.feature);
                let element = Element::Column { table: m.from.clone(), column: m.from_column.clone() };
                self.bind(&presence, element);
                let key = format!("{}.{}", m.from, m.from_column);
                self.column_features.insert(key.clone(), presence.bound_by.clone());
                if presence.present {
                    if let Some(table) = self.schema.tables.get_mut(&m.from) {
                        let mut col = m.column.clone();
                        col.name = m.from_column.clone();
                        col.renamed_from.clear();
                        if presence.relax_not_null && !col.identity {
                            col.nullable = true;
                        }
                        table.columns.insert(col.name.clone(), col);
                        self.existing_columns.push(ruin_core::ExistingColumn {
                            feature: m.feature.clone(),
                            table: m.from.clone(),
                            column: m.from_column.clone(),
                            new_table: m.to.clone(),
                            new_column: m.to_column.clone(),
                        });
                    }
                } else {
                    self.lifecycle_absent.insert(key);
                }
            }
        }
        // Tables keyed one to one wherever both exist; copies and triggers while both copies of
        // the columns do.
        let mut pairs: Vec<(String, String)> = moves.iter().map(|m| (m.from.clone(), m.to.clone())).collect();
        pairs.sort();
        pairs.dedup();
        for (from, to) in pairs {
            let group: Vec<&MoveDecl> = moves.iter().filter(|m| m.from == from && m.to == to).collect();
            let first = group[0];
            if !(self.schema.tables.contains_key(&from) && self.schema.tables.contains_key(&to)) {
                continue;
            }
            let both: Vec<(String, String)> = group
                .iter()
                .filter(|m| {
                    self.schema.tables[&from].columns.contains_key(&m.from_column)
                        && self.schema.tables[&to].columns.contains_key(&m.to_column)
                })
                .map(|m| (m.from_column.clone(), m.to_column.clone()))
                .collect();
            let mut link =
                ruin_core::table_moves::link(&self.schema, &first.feature, &from, &to, both.clone())
                    .map_err(|e| invalid(format!("{}: {e}", first.ctx)))?;
            // The new copies' declared defaults, for an insert leaving a pair unset where both
            // rows exist, and for the rows the triggers insert (rule 3 of #27; the copy leaves
            // existing rows as they are): only into a table that has rows (one the feature creates
            // gets its columns with their defaults), where the old column has no default (a NULL
            // in one with a default was written on purpose) and no unique key covers either
            // column at any stage (every such row would get the same value).
            let created = self.bindings.iter().any(|b| {
                b.feature == first.feature && matches!(&b.element, Element::Table { table } if *table == to)
            });
            // The moved columns' defaults, held back while the copy runs into a table that has
            // rows (#27): until contract with two-way sync, and for a merge whatever the sync
            // (the parent's default would read as a value the new version wrote, and win over
            // the old version's inserts of the child row); a split with one-way sync gets it at
            // migrate, after the catch-up, as its new side has no trigger to fill inserts.
            let stage = self.features.stage(&first.feature).unwrap_or(Stage::Off);
            let until = if first.sync == Some(SyncMode::Bidirectional) || !link.to_child {
                Stage::Contract
            } else {
                Stage::Migrate
            };
            if !created && stage < until {
                let table = self.schema.tables.get_mut(&to).expect("both tables exist");
                for (_, t) in &both {
                    if let Some(c) = table.columns.get_mut(t) {
                        c.default = None;
                    }
                }
            }
            let unique = |t: &str, c: &str| self.declared_unique(t, c);
            let old_default =
                |c: &str| self.schema.tables[&from].columns.get(c).is_some_and(|c| c.default.is_some());
            let defaults: Vec<Option<String>> = both
                .iter()
                .map(|(f, t)| {
                    let declared =
                        group.iter().find(|m| m.from_column == *f).and_then(|m| m.column.default.clone());
                    declared.filter(|_| !created && !old_default(f) && !unique(&from, f) && !unique(&to, t))
                })
                .collect();
            if defaults.iter().any(Option::is_some) {
                link.defaults = defaults;
            }
            // A split into a table that already exists (one the feature does not create): the copy
            // and the triggers would insert rows into a table the old app version writes, so its
            // own inserts there would collide with them, and a rollback would leave them behind
            // (#54). Refused on leaving off (by the transition rules, which know the recorded
            // stage), so a feature already past off keeps loading.
            if link.to_child && !created {
                let why = format!(
                    "{}: feature {} would move columns from {from} into {to}, which already exists. Splitting into an \
                     existing table is not supported: the rows ruin would insert into {to} collide with the old app \
                     version's own inserts there, and rolling back would leave them behind. Move the columns into a \
                     new table instead (with `from {{ feature = {} }}`), or drop or rework {to} before the split",
                    first.ctx, first.feature, first.feature
                );
                for m in &group {
                    let what = format!("{}.{} -> {}.{}", m.from, m.from_column, m.to, m.to_column);
                    for p in self.pairs.iter_mut().filter(|p| p.feature == m.feature && p.what == what) {
                        p.refuses_expand = Some(why.clone());
                    }
                }
                // A feature already past off: the rows the copy and the triggers insert carry only
                // the key and the moved columns, so another required column would fail them.
                let stage = self.features.stage(&first.feature).unwrap_or(Stage::Off);
                let child = &self.schema.tables[&to];
                let keys: Vec<&String> = link.key.iter().map(|(_, k)| k).collect();
                let required: Vec<&String> = child
                    .columns
                    .values()
                    .filter(|c| !c.nullable && c.default.is_none() && !c.identity)
                    .map(|c| &c.name)
                    .filter(|c| !keys.contains(c) && !both.iter().any(|(_, t)| t == *c))
                    .collect();
                if (Stage::Expand..Stage::Contract).contains(&stage)
                    && !both.is_empty()
                    && !required.is_empty()
                {
                    return Err(invalid(format!(
                        "{}: moving columns into {to}, which already exists, means inserting {to} rows for the {from} rows \
                         that have none (with only the key and the moved columns), but {} {} NOT NULL without a default; \
                         give {} a default, or make the column{} nullable while {} is in progress",
                        first.ctx,
                        required.iter().map(|c| c.as_str()).collect::<Vec<_>>().join(", "),
                        if required.len() == 1 { "is" } else { "are" },
                        if required.len() == 1 { "it" } else { "them" },
                        if required.len() == 1 { "" } else { "s" },
                        first.feature
                    )));
                }
            }
            if both.is_empty() {
                continue;
            }
            let stage = self.features.stage(&first.feature).unwrap_or(Stage::Off);
            if !(Stage::Expand..Stage::Contract).contains(&stage) {
                continue;
            }
            if let Some(mode) = first.sync {
                for sync in ruin_core::table_moves::syncs(&link, mode == SyncMode::Bidirectional) {
                    insert_sync(&mut self.schema.syncs, sync)?;
                }
            }
            self.backfills.push(Backfill {
                feature: first.feature.clone(),
                table: to.clone(),
                column: both[0].1.clone(),
                source: BackfillSource::Column(both[0].0.clone()),
                batch_size: first.batch_size,
                across: Some(link),
                synced: first.sync.is_some(),
                group: Vec::new(),
            });
        }
        self.warn_moved_constraints(&moves);
        Ok(())
    }

    /// Whether a unique key covers `table.column` at any stage (a primary key, a unique
    /// constraint or index), not counting those switched off by a flag.
    fn declared_unique(&self, table: &str, column: &str) -> bool {
        let pk = self.schema.tables.get(table).and_then(|t| t.primary_key.as_ref());
        pk.is_some_and(|pk| pk.columns.iter().any(|c| c == column))
            || self.constraint_sources.get(table).into_iter().flatten().any(|c| match c {
                TableConstraint::Index(i) => i.unique && i.referenced_columns().iter().any(|c| c == column),
                TableConstraint::Unique(u) => u.columns.iter().any(|c| c == column),
                _ => false,
            })
    }

    /// A copy pair whose defaults differ (#27). Where the old column has one the new one does not
    /// share, an insert omitting either column looks the same to the copy triggers, so the new
    /// version's inserts omitting the new column get the old default copied. Where only the new
    /// column has one, inserts leaving both NULL get it in both, the old column included. Plain
    /// copies and moved columns (with `using` the values differ by design); only before contract.
    fn warn_differing_defaults(&mut self) {
        // (feature, old (table, column), new (table, column))
        type TableColumn = (String, String);
        let mut pairs: Vec<(String, TableColumn, TableColumn)> = self
            .column_copies
            .iter()
            .map(|(f, t, new, old)| (f.clone(), (t.clone(), old.clone()), (t.clone(), new.clone())))
            .collect();
        for m in &self.moves {
            pairs.push((
                m.feature.clone(),
                (m.from.clone(), m.from_column.clone()),
                (m.to.clone(), m.to_column.clone()),
            ));
        }
        for (feature, old, new) in pairs {
            if self.features.stage(&feature).unwrap_or(Stage::Off) >= Stage::Contract {
                continue;
            }
            // An undeclared old column is derived from the new one, default included.
            let (Some(old_default), Some(new_default)) =
                (self.declared_defaults.get(&old).cloned(), self.declared_defaults.get(&new).cloned())
            else {
                continue;
            };
            let warning = match (old_default, new_default) {
                (Some(old_default), new_default) if new_default.as_deref() != Some(old_default.as_str()) => {
                    let new_says = match new_default {
                        Some(d) => format!("{}.{} declares {d}", new.0, new.1),
                        None => format!("{}.{} declares none", new.0, new.1),
                    };
                    format!(
                        "table {}: column {} has default {old_default} and {new_says}: while {feature} copies \
                         {}.{} to {}.{}, an insert by the new version that omits {} gets {old_default} copied from {} \
                         (a trigger cannot tell it from an old-version insert omitting {}); give both the same \
                         default, or have the new version write {}",
                        old.0, old.1, old.0, old.1, new.0, new.1, new.1, old.1, old.1, new.1
                    )
                }
                (None, Some(new_default)) => format!(
                    "table {}: column {} has no default and {}.{} declares {new_default}: while {feature} copies {}.{} \
                     to {}.{}, rows inserted with neither set (the old version's inserts with {} NULL included) get \
                     {new_default} in both, so the old version reads {new_default} where it wrote NULL (a trigger \
                     cannot tell an omitted column from NULL); rows from before expand keep NULL, and with a unique \
                     key on either column or a transform, inserts keep NULL too",
                    old.0, old.1, new.0, new.1, old.0, old.1, new.0, new.1, old.1
                ),
                _ => continue,
            };
            if !self.warnings.contains(&warning) {
                self.warnings.push(warning);
            }
        }
    }

    /// Constraints do not follow a column to another table: those on (or referencing) a moving
    /// column go with it at contract. Warns about each with no equivalent on the new column.
    fn warn_moved_constraints(&mut self, moves: &[MoveDecl]) {
        for m in moves {
            let targets = self.constraint_sources.get(&m.to).cloned().unwrap_or_default();
            for c in self.constraint_sources.get(&m.from).cloned().unwrap_or_default() {
                if !c.columns().contains(&m.from_column) {
                    continue;
                }
                let equivalent = c.columns().len() == 1
                    && c.moved(&m.from_column, &m.to_column)
                        .is_some_and(|moved| targets.iter().any(|t| t.equivalent(&moved)));
                if !equivalent {
                    self.warnings.push(format!(
                        "table {}: {} {} on column {} is removed with it when {} reaches contract ({0}.{3} moves to \
                         {}.{}), and constraints do not follow a column to another table; declare one on {5}.{6} if it \
                         should stay",
                        m.from,
                        c.kind(),
                        c.name(&m.from),
                        m.from_column,
                        m.feature,
                        m.to,
                        m.to_column
                    ));
                }
            }
            for table in self.schema.tables.values() {
                for fk in table
                    .foreign_keys
                    .iter()
                    .filter(|fk| fk.ref_table == m.from && fk.ref_columns.contains(&m.from_column))
                {
                    self.warnings.push(format!(
                        "table {}: foreign_key {} references {}.{}, which moves to {}.{} and is removed when {} reaches \
                         contract; the foreign key is dropped with it",
                        table.name,
                        fk.display_name(&table.name),
                        m.from,
                        m.from_column,
                        m.to,
                        m.to_column,
                        m.feature
                    ));
                }
            }
        }
    }

    /// `replaces` carries the old column's constraints to the new one (unless
    /// `carry_constraints = false`): each unique constraint, index, check (its expression
    /// rewritten) and foreign key using the old column gets an equivalent using the new column,
    /// unless one is declared already. They follow the new column's lifecycle like any other
    /// constraint on it (see [`Parser::inherit_lifecycle`]); the old ones leave with the old
    /// column. Names come from [`ruin_core::lifecycle::carried_name`]. Foreign keys *referencing*
    /// the old column move to the new one at contract (see [`retarget_foreign_key`]), which the
    /// carried unique key makes possible.
    fn carry_constraints(&mut self) {
        for r in self.replacements.clone() {
            if !r.carry || self.disabled.contains_key(&format!("{}.{}", r.table, r.new)) {
                continue;
            }
            let sources = self.constraint_sources.get(&r.table).cloned().unwrap_or_default();
            let mut names: BTreeSet<String> =
                self.constraint_names.get(&r.table).into_iter().flatten().map(|n| n.to_lowercase()).collect();
            let mut carried: Vec<(String, TableConstraint)> = Vec::new();
            for source in &sources {
                let cols = source.columns();
                if !cols.contains(&r.old) || cols.contains(&r.new) {
                    continue;
                }
                let source_name = source.name(&r.table);
                let Some(mut moved) = source.moved(&r.old, &r.new) else {
                    self.warnings.push(format!(
                        "table {}: {} {source_name} on column {} cannot be carried to {} (its expression could \
                         not be parsed to rewrite); declare one on column.{} if it should stay",
                        r.table,
                        source.kind(),
                        r.old,
                        r.new,
                        r.new
                    ));
                    continue;
                };
                if sources.iter().chain(carried.iter().map(|(_, c)| c)).any(|other| other.equivalent(&moved))
                {
                    continue; // declared already
                }
                let name = ruin_core::lifecycle::carried_name(&source_name, &r.old, &r.new, |n| {
                    names.contains(&n.to_lowercase())
                });
                names.insert(name.to_lowercase());
                moved.set_name(name);
                carried.push((source_name, moved));
            }
            for (source, c) in carried {
                self.carried.push(CarriedConstraint {
                    feature: r.feature.clone(),
                    table: r.table.clone(),
                    kind: c.kind(),
                    name: c.name(&r.table),
                    source,
                    hcl: c.hcl(&r.table),
                });
                // Declared as far as later passes are concerned (another `replaces` on the same
                // table, unique keys a foreign key can move to).
                self.constraint_sources.entry(r.table.clone()).or_default().push(c.clone());
                if let Some(table) = self.schema.tables.get_mut(&r.table) {
                    let ctx = format!("table {}", r.table);
                    c.insert_into(table, &ctx).expect("carried names are free");
                }
            }
        }
    }

    /// Constraints follow the lifecycle of the columns they reference: those on a column absent
    /// at this stage leave with it, and those on a lifecycle column are labelled with its feature.
    /// They stay enforced while present: unique, check and foreign key constraints all accept
    /// NULL, which is how not-yet-backfilled rows look, so only NOT NULL needs relaxing.
    fn inherit_lifecycle(&mut self) {
        self.warn_unmatched_constraints();
        let absent = &self.lifecycle_absent;
        let column_features = &self.column_features;
        let copies = &self.column_copies;
        // Column lists each table can be referenced by (primary key, unique constraints and
        // indexes), to know whether a foreign key can point at a pair's other column.
        let keys: BTreeMap<String, Vec<Vec<String>>> = self
            .schema
            .tables
            .values()
            .map(|t| {
                let mut keys: Vec<Vec<String>> = t.primary_key.iter().map(|pk| pk.columns.clone()).collect();
                keys.extend(t.uniques.values().map(|u| u.columns.clone()));
                keys.extend(t.indexes.values().filter(|i| i.is_unique_key()).map(|i| i.columns()));
                (t.name.clone(), keys)
            })
            .collect();
        let mut bindings = Vec::new();
        let mut fk_bindings = Vec::new();
        for table in self.schema.tables.values_mut() {
            let t = table.name.clone();
            let gone = |cols: &[String]| cols.iter().any(|c| absent.contains(&format!("{t}.{c}")));
            let mut tag = |name: &str, cols: &[String]| {
                let element = Element::Constraint { table: t.clone(), name: name.to_string() };
                for c in cols {
                    for feature in column_features.get(&format!("{t}.{c}")).into_iter().flatten() {
                        bindings.push(Binding { feature: feature.clone(), element: element.clone() });
                    }
                }
            };

            table.indexes.retain(|name, index| {
                let cols = index.referenced_columns();
                tag(name, &cols);
                !gone(&cols)
            });
            table.uniques.retain(|name, unique| {
                tag(name, &unique.columns);
                !gone(&unique.columns)
            });
            table.checks.retain(|name, check| {
                let cols: Vec<String> =
                    ruin_core::views::referenced_columns(&check.expr).into_iter().collect();
                tag(name, &cols);
                !gone(&cols)
            });
            table.foreign_keys.retain_mut(|fk| {
                tag(&fk.display_name(&t), &fk.columns);
                retarget_foreign_key(fk, copies, absent, &keys);
                let element = Element::Constraint { table: t.clone(), name: fk.display_name(&t) };
                for c in &fk.ref_columns {
                    for feature in column_features.get(&format!("{}.{c}", fk.ref_table)).into_iter().flatten()
                    {
                        fk_bindings.push(Binding { feature: feature.clone(), element: element.clone() });
                    }
                }
                let target_gone = absent.contains(&fk.ref_table)
                    || fk.ref_columns.iter().any(|c| absent.contains(&format!("{}.{c}", fk.ref_table)));
                !gone(&fk.columns) && !target_gone
            });
        }
        self.bindings.extend(bindings);
        self.bindings.extend(fk_bindings);
        self.bindings.sort_by(|a, b| (&a.feature, &a.element).cmp(&(&b.feature, &b.element)));
        self.bindings.dedup();
    }

    /// Constraints on the old column of a column-copy pair leave with it at contract. Warns about
    /// those with no counterpart on the new column, which would otherwise vanish silently.
    fn warn_unmatched_constraints(&mut self) {
        let carrying = |table: &str, old: &str| {
            self.replacements.iter().any(|r| r.carry && r.table == table && r.old == old)
        };
        for table in self.schema.tables.values() {
            let pairs: Vec<(&String, &String, &String)> = self
                .column_copies
                .iter()
                .filter(|(_, t, _, old)| *t == table.name && !carrying(t, old))
                .map(|(f, _, new, old)| (f, new, old))
                .collect();
            let mut lists: Vec<(&str, String, Vec<String>)> = Vec::new();
            for i in table.indexes.values() {
                lists.push(("index", i.name.clone(), i.referenced_columns()));
            }
            for u in table.uniques.values() {
                lists.push(("unique", u.name.clone(), u.columns.clone()));
            }
            for c in table.checks.values() {
                lists.push((
                    "check",
                    c.name.clone(),
                    ruin_core::views::referenced_columns(&c.expr).into_iter().collect(),
                ));
            }
            for fk in &table.foreign_keys {
                lists.push(("foreign_key", fk.display_name(&table.name), fk.columns.clone()));
            }
            let sorted = |cols: &[String]| {
                let mut cols = cols.to_vec();
                cols.sort();
                cols
            };
            for (kind, name, cols) in &lists {
                for (feature, new, old) in &pairs {
                    if !cols.contains(old) || cols.contains(new) {
                        continue;
                    }
                    let mapped: Vec<String> =
                        cols.iter().map(|c| if c == *old { (*new).clone() } else { c.clone() }).collect();
                    let matched =
                        lists.iter().any(|(k, _, other)| k == kind && sorted(other) == sorted(&mapped));
                    if !matched {
                        self.warnings.push(format!(
                            "table {}: {kind} {name} on column {old} is removed with it when {feature} reaches \
                             contract, and no {kind} on {new} replaces it; declare one on column.{new} if it \
                             should stay",
                            table.name
                        ));
                    }
                }
            }
        }
        self.warn_group_constraints();
        self.warn_stranded_references();
    }

    /// Nothing is carried across a split or merge (a constraint on `name` is not one on `first`
    /// and `last`): each constraint on an old column leaves with it at contract. Warns about
    /// those with no counterpart on the new side (the same kind over the new columns in place of
    /// the old ones).
    fn warn_group_constraints(&mut self) {
        let mut warnings = Vec::new();
        for g in &self.groups {
            let Some(table) = self.schema.tables.get(&g.table) else { continue };
            let mut lists: Vec<(&str, String, Vec<String>)> = Vec::new();
            lists.extend(table.indexes.values().map(|i| ("index", i.name.clone(), i.referenced_columns())));
            lists.extend(table.uniques.values().map(|u| ("unique", u.name.clone(), u.columns.clone())));
            lists.extend(table.checks.values().map(|c| {
                ("check", c.name.clone(), ruin_core::views::referenced_columns(&c.expr).into_iter().collect())
            }));
            lists.extend(
                table
                    .foreign_keys
                    .iter()
                    .map(|fk| ("foreign_key", fk.display_name(&table.name), fk.columns.clone())),
            );
            let sorted = |cols: Vec<String>| {
                let mut cols = cols;
                cols.sort();
                cols.dedup();
                cols
            };
            for (kind, name, cols) in &lists {
                let Some(old) = cols.iter().find(|c| g.old.contains(c)) else { continue };
                if cols.iter().any(|c| g.new.contains(c)) {
                    continue;
                }
                let mapped =
                    sorted(cols.iter().filter(|c| !g.old.contains(c)).chain(&g.new).cloned().collect());
                if lists.iter().any(|(k, _, other)| k == kind && sorted(other.clone()) == mapped) {
                    continue;
                }
                warnings.push(format!(
                    "table {}: {kind} {name} on column {old} is removed with it when {} reaches contract, and \
                     constraints are not carried across a split or merge; declare the ones {} should have",
                    g.table,
                    g.feature,
                    g.new.join(", ")
                ));
            }
        }
        self.warnings.extend(warnings);
    }

    /// A foreign key referencing an old column moves to the new one at contract only if the
    /// values are the same (a plain copy) and a unique key covers the new column; otherwise it is
    /// dropped then. Warns about those.
    fn warn_stranded_references(&mut self) {
        let mut pairs: Vec<(String, String, String, String, bool)> = self
            .column_copies
            .iter()
            .map(|(f, t, new, old)| (f.clone(), t.clone(), new.clone(), old.clone(), true))
            .collect();
        for r in self.replacements.iter().filter(|r| !r.copy) {
            pairs.push((r.feature.clone(), r.table.clone(), r.new.clone(), r.old.clone(), false));
        }
        let mut warnings = Vec::new();
        for (feature, target, new, old, copy) in &pairs {
            // Unique keys the target table has at contract: declared at any stage, or carried.
            let mut keys: Vec<Vec<String>> = self
                .constraint_sources
                .get(target)
                .into_iter()
                .flatten()
                .filter_map(|c| c.unique_key())
                .collect();
            if let Some(pk) = self.schema.tables.get(target).and_then(|t| t.primary_key.as_ref()) {
                keys.push(pk.columns.clone());
            }
            for table in self.schema.tables.values() {
                for fk in table
                    .foreign_keys
                    .iter()
                    .filter(|fk| fk.ref_table == *target && fk.ref_columns.contains(old))
                {
                    let moved: Vec<String> = fk
                        .ref_columns
                        .iter()
                        .map(|c| if c == old { new.clone() } else { c.clone() })
                        .collect();
                    let why = if !copy {
                        format!("its values change (`using`), so the foreign key cannot follow it to {new}")
                    } else if !keys.contains(&moved) {
                        format!(
                            "{new} has no unique key for the foreign key to move to; declare unique on column.{new}"
                        )
                    } else {
                        continue;
                    };
                    warnings.push(format!(
                        "table {}: foreign_key {} references {target}.{old}, which is removed when {feature} \
                         reaches contract, and is dropped with it: {why}",
                        table.name,
                        fk.display_name(&table.name)
                    ));
                }
            }
        }
        self.warnings.extend(warnings);
    }

    /// Views reading a column that is absent at this stage are switched to a stand-in for it,
    /// keeping their output names (see docs/design/view-switching.md): the other column of a
    /// plain copy (old <-> new), the `using` (`reverse`) expression cast to the declared type of
    /// the column it stands in for, or, for a column moving to another table (a split or merge),
    /// a correlated scalar subquery reading the other table's copy on the one-to-one key.
    /// References to an absent column with no stand-in are errors: the view would break. So is
    /// `*` over a table a lifecycle feature changes. A view with `before` is used as written.
    fn switch_views(&mut self) -> Result<()> {
        use ruin_core::views::{ColumnSwap, StandIn, swap_columns};

        // `*` reads whichever columns exist, so a view's output columns would change between
        // stages instead of being switched. A warning here; planning refuses to move a feature
        // out of off over it (`lifecycle::refuse_star_views`).
        // A table-level `replaces` changes a table's name, not its columns: no gate of its own.
        // But `*` over the old name reads the same table, whose columns another feature may change.
        let renamed: Vec<(String, String)> =
            self.table_replaces.iter().map(|(r, _)| (r.old.to_lowercase(), r.new.to_lowercase())).collect();
        let mut star_warnings = Vec::new();
        for view in self.schema.views.values() {
            let (mut starred, unparsed) = match ruin_core::views::output_wildcard_tables(&view.sql) {
                Some(starred) => (starred, false),
                // SQL the parser doesn't take (`TABLE ONLY t`, ...): any changed table it names.
                None => (
                    self.changed_tables
                        .keys()
                        .filter(|t| ruin_core::views::names_word(&view.sql, t))
                        .map(|t| t.to_lowercase())
                        .collect(),
                    true,
                ),
            };
            // The name the view reads it under, for the message.
            let mut written: BTreeMap<String, String> = BTreeMap::new();
            for (old, new) in &renamed {
                if starred.contains(old) && starred.insert(new.clone()) {
                    written.insert(new.clone(), old.clone());
                }
            }
            for (table, features) in &self.changed_tables {
                if !starred.contains(&table.to_lowercase()) {
                    continue;
                }
                let star = StarView {
                    view: view.name.clone(),
                    table: written.get(&table.to_lowercase()).cloned().unwrap_or_else(|| table.clone()),
                    features: features.iter().cloned().collect(),
                    columns: self.final_columns.get(table).cloned().unwrap_or_default(),
                    unparsed,
                };
                star_warnings.push(format!(
                    "{}\n(ruin refuses to move {} out of off while the view does)",
                    star.problem(),
                    star.features.join(", ")
                ));
                self.star_views.push(star);
            }
        }
        self.warnings.extend(star_warnings);

        self.check_befores()?;

        // A view reading a table or view absent at this stage (`until`, `from`) would break.
        for view in self.schema.views.values() {
            for read in ruin_core::views::unqualified_relations(&view.sql).unwrap_or_default() {
                let present = self
                    .schema
                    .tables
                    .keys()
                    .chain(self.schema.views.keys())
                    .any(|n| n.eq_ignore_ascii_case(&read));
                let absent = self
                    .lifecycle_absent
                    .iter()
                    .find(|k| !k.contains(['.', '#']) && k.eq_ignore_ascii_case(&read));
                if let (false, Some(name)) = (present, absent) {
                    let text = match self.befores.get(&view.name) {
                        Some(b) if b.active => "its `before.sql` ",
                        Some(_) => "its `sql` ",
                        None => "",
                    };
                    return Err(invalid(format!(
                        "view {}: {text}reads {name}, which is absent at this stage (a lifecycle feature's from or \
                         until leaves it out), so the view would break; give the view the same from or until, have \
                         it read what exists at every stage, or give it a `before {{ feature = <feature>, sql = \
                         \"...\" }}` block with the SQL for the stages before",
                        view.name
                    )));
                }
            }
        }

        let absent = |table: &str, column: &str| self.lifecycle_absent.contains(&format!("{table}.{column}"));
        let declared =
            |table: &str, column: &str| self.declared_types.get(&(table.to_string(), column.to_string()));
        let mut swaps = Vec::new();
        let mut sources: BTreeMap<(String, String), SwapSource> = BTreeMap::new();
        let reads = |sql: &str, table: &str| {
            ruin_core::row_scope::row_columns(sql, table, &self.schema)
                .map(|r| r.into_iter().collect::<Vec<_>>().join(", "))
                .unwrap_or_default()
        };
        for (feature, table, new_column, old) in &self.column_copies {
            let pair = match (absent(table, old), absent(table, new_column)) {
                (true, false) => Some((old, new_column)),
                (false, true) => Some((new_column, old)),
                _ => None,
            };
            let Some((gone, standin)) = pair else { continue };
            // The bare column, never cast, even where its type differs: a cast to the narrower
            // type could fail (`integer out of range`) or truncate, and the column stays
            // writable. Where the type differs, Postgres then drops and creates the view on the
            // switch, rather than replacing it in place.
            let new = StandIn::Column(standin.clone());
            swaps.push(ColumnSwap { table: table.clone(), old: gone.clone(), new: Some(new) });
            let source = SwapSource {
                feature: feature.clone(),
                derived: None,
                final_view: gone == new_column,
                final_shape: format!("{table}.{new_column}"),
            };
            sources.insert((table.clone(), gone.clone()), source);
        }
        for d in &self.derivations {
            // Only where the expression's columns are all there at this stage.
            let readable = |expr: &str| {
                ruin_core::row_scope::row_columns(expr, &d.table, &self.schema)
                    .is_ok_and(|reads| !reads.is_empty())
            };
            let (gone, sql, ty) = if absent(&d.table, &d.column) && readable(&d.using) {
                (d.column.clone(), d.using.clone(), d.ty.clone())
            } else if let (Some(old), Some(reverse)) = (&d.old, &d.reverse)
                && absent(&d.table, old)
                && readable(reverse)
                && let Some(ty) = declared(&d.table, old)
            {
                (old.clone(), reverse.clone(), ty.clone())
            } else {
                continue;
            };
            if swaps.iter().any(|s: &ColumnSwap| s.table == d.table && s.old == gone) {
                continue;
            }
            // An expression that is just a column of the same type is that column: no cast, and
            // it stays writable.
            let bare = sql.trim();
            let same_column = bare.chars().all(|c| c.is_alphanumeric() || c == '_')
                && declared(&d.table, bare) == Some(&ty);
            let (new, derived) = if same_column {
                (StandIn::Column(bare.to_string()), None)
            } else {
                let reads = reads(&sql, &d.table);
                let derived = Derived {
                    expr: sql.clone(),
                    from: format!("{}.{{{reads}}}", d.table),
                    write: d.table.clone(),
                };
                (StandIn::Expr { sql: sql.clone(), ty }, Some(derived))
            };
            let source = SwapSource {
                feature: d.feature.clone(),
                derived,
                final_view: gone == d.column,
                final_shape: format!("{}.{}", d.table, d.column),
            };
            sources.insert((d.table.clone(), gone.clone()), source);
            swaps.push(ColumnSwap { table: d.table.clone(), old: gone, new: Some(new) });
        }
        // A column moving to another table: read from the copy that exists, by a correlated scalar
        // subquery on the one-to-one key the move requires (so at most one row, and a missing row
        // reads as NULL, as during the move).
        for m in &self.moves {
            let has = |table: &str, column: &str| {
                self.schema.tables.get(table).is_some_and(|t| t.columns.contains_key(column))
            };
            // (row table, absent column, other table, its copy, the row is the move's source)
            let (row, gone, other, copy, row_is_from) =
                if absent(&m.from, &m.from_column) && self.schema.tables.contains_key(&m.from) {
                    (&m.from, &m.from_column, &m.to, &m.to_column, true)
                } else if absent(&m.to, &m.to_column) && self.schema.tables.contains_key(&m.to) {
                    (&m.to, &m.to_column, &m.from, &m.from_column, false)
                } else {
                    continue;
                };
            if !has(other, copy) || swaps.iter().any(|s: &ColumnSwap| s.table == *row && s.old == *gone) {
                continue;
            }
            let Ok(link) = ruin_core::table_moves::link(&self.schema, &m.feature, &m.from, &m.to, Vec::new())
            else {
                continue;
            };
            // `link.key` pairs (from column, to column).
            let on: Vec<String> =
                link.key
                    .iter()
                    .map(|(f, t)| {
                        if row_is_from {
                            format!("_m.{t} = {row}.{f}")
                        } else {
                            format!("_m.{f} = {row}.{t}")
                        }
                    })
                    .collect();
            let sql = format!("(SELECT _m.{copy} FROM {other} _m WHERE {})", on.join(" AND "));
            // The copy's own type: never narrowed to the absent column's (a `varchar(100)` view
            // column over a `text` copy would truncate). Where they differ, Postgres drops and
            // creates the view on the switch instead of replacing it in place, as for a plain
            // copy (#74).
            let ty = declared(other, copy).or_else(|| declared(row, gone)).unwrap_or(&m.column.ty).clone();
            let derived = Derived {
                expr: sql.clone(),
                from: format!("{other}.{copy} (a subquery on the key)"),
                write: format!("{other}.{copy}"),
            };
            let source = SwapSource {
                feature: m.feature.clone(),
                derived: Some(derived),
                final_view: !row_is_from,
                final_shape: format!("{}.{}", m.to, m.to_column),
            };
            sources.insert((row.clone(), gone.clone()), source);
            swaps.push(ColumnSwap {
                table: row.clone(),
                old: gone.clone(),
                new: Some(StandIn::Expr { sql, ty }),
            });
        }
        for key in self.lifecycle_absent.iter().filter(|k| !k.contains('#')) {
            if let Some((table, column)) = key.split_once('.')
                && !swaps.iter().any(|s| s.table == table && s.old == column)
            {
                swaps.push(ColumnSwap { table: table.to_string(), old: column.to_string(), new: None });
            }
        }
        if swaps.is_empty() {
            return Ok(());
        }

        let columns: BTreeMap<String, Vec<String>> = self
            .schema
            .tables
            .values()
            .map(|t| (t.name.clone(), t.columns.keys().cloned().collect()))
            .collect();
        let mut warnings = Vec::new();
        for view in self.schema.views.values_mut() {
            let Some(out) = swap_columns(&view.sql, &swaps, &columns) else { continue };
            if let Some(before) = self.befores.get(&view.name) {
                // Used as written: say which column its text reads that this stage lacks.
                let read = out
                    .used
                    .iter()
                    .chain(&out.ambiguous)
                    .map(|s| format!("{}.{}", s.table, s.old))
                    .chain(out.unresolved.iter().cloned())
                    .next();
                if let Some(read) = read {
                    let (text, when) = if before.active {
                        ("before.sql", format!("while {} is below {}", before.feature, before.stage))
                    } else {
                        ("sql", format!("once {} reaches {}", before.feature, before.stage))
                    };
                    return Err(invalid(format!(
                        "view {}: its `{text}` reads {read}, which is absent at this stage; with `before`, ruin uses \
                         the view's two texts as written (`before.sql` while {} is below {}, `sql` from then on), so \
                         `{text}` must read what exists {when}",
                        view.name, before.feature, before.stage
                    )));
                }
                continue;
            }
            if let Some(swap) = out.ambiguous.first() {
                return Err(invalid(format!(
                    "view {}: `{}` is ambiguous: {}.{1} is absent at this stage, and another table the view reads \
                     also has `{1}`, so the view would silently read that one instead. Qualify the reference \
                     ({2}.{1}) so ruin can switch it",
                    view.name, swap.old, swap.table
                )));
            }
            if let Some(e) = out.errors.first() {
                return Err(invalid(format!("view {}: cannot derive it at this stage: {e}", view.name)));
            }
            if let Some((m, read)) = out.unresolved.iter().find_map(|u| {
                self.moves
                    .iter()
                    .find(|m| {
                        *u == format!("{}.{}", m.from, m.from_column)
                            || *u == format!("{}.{}", m.to, m.to_column)
                    })
                    .map(|m| (m, u))
            }) {
                let other = if *read == format!("{}.{}", m.from, m.from_column) {
                    format!("{}.{}", m.to, m.to_column)
                } else {
                    format!("{}.{}", m.from, m.from_column)
                };
                return Err(invalid(format!(
                    "view {}: reads {read}, which is absent at this stage: {}.{} moves to {}.{} ({}), and {other} \
                     doesn't exist at this stage either, so ruin can't read it from there. Give the view a `before` \
                     block with the SQL for the stages before {5}'s contract:\n  before {{\n    feature = {5}\n    \
                     sql     = \"...\"\n  }}",
                    view.name, m.from, m.from_column, m.to, m.to_column, m.feature
                )));
            }
            if let Some((d, read)) = out.unresolved.iter().find_map(|u| {
                self.derivations
                    .iter()
                    .find(|d| d.old.as_ref().is_some_and(|old| *u == format!("{}.{old}", d.table)))
                    .map(|d| (d, u))
            }) {
                return Err(invalid(format!(
                    "view {}: reads {read}, which is absent at this stage: {}.{} replaces it with `using` and no \
                     `reverse`, so there is nothing to derive the old value from. Write the view against {1}.{2} \
                     (its final shape: ruin derives it at the stages before), give the replaces a `reverse`, or \
                     give the view a `before {{ feature = {3}, sql = \"...\" }}` block with the SQL for the stages \
                     before",
                    view.name, d.table, d.column, d.feature
                )));
            }
            if !out.unresolved.is_empty() {
                return Err(invalid(format!(
                    "view {}: reads {}, which is absent at this stage and has nothing to stand in for it; \
                     update the view",
                    view.name,
                    out.unresolved.join(", ")
                )));
            }
            for used in &out.used {
                let Some(source) = sources.get(&(used.table.clone(), used.old.clone())) else { continue };
                let SwapSource { feature, derived, final_view, final_shape } = source;
                self.bindings.push(Binding {
                    feature: feature.clone(),
                    element: Element::View { view: view.name.clone() },
                });
                // A derived (cast) output column can't be written through the view; a plain column
                // copy can, and so can one the view only filters or sorts by.
                let Some(Derived { expr, from, write }) = derived else { continue };
                if !out.projected.contains(used) {
                    continue;
                }
                let mysql = if ruin_core::row_scope::has_subquery(expr) {
                    " (on mysql the whole view, since the derived value has a subquery)"
                } else {
                    ""
                };
                let (window, fix) = if *final_view {
                    (
                        format!("until {feature} reaches expand (it switches after expand's backfill)"),
                        format!("or advance {feature} to shorten the window"),
                    )
                } else {
                    (
                        format!("from {feature}'s contract on"),
                        format!("or write the view against {final_shape}"),
                    )
                };
                warnings.push(format!(
                    "view {}: {} is read-only through the view on postgres and mysql{mysql} {window}, where it \
                     is derived from {from}; write {write} directly meanwhile, {fix}",
                    view.name, used.old
                ));
            }
            view.sql = out.sql;
            view.casts = out.casts;
        }
        self.warnings.extend(warnings);
        self.bindings.sort_by(|a, b| (&a.feature, &a.element).cmp(&(&b.feature, &b.element)));
        self.bindings.dedup();
        Ok(())
    }

    /// A view with `before` follows one lifecycle feature: refused where either of its texts reads
    /// a column or table another feature adds or removes, at any stage (it would have to be
    /// derived for that one, and `before` takes the view out of derivation).
    fn check_befores(&self) -> Result<()> {
        let mut changed: Vec<(&str, &str, Option<&str>)> = self
            .reshaped
            .iter()
            .chain(&self.retired)
            .map(|(f, t, c)| (f.as_str(), t.as_str(), Some(c.as_str())))
            .collect();
        for m in &self.moves {
            changed.push((&m.feature, &m.from, Some(&m.from_column)));
            changed.push((&m.feature, &m.to, Some(&m.to_column)));
        }
        for b in &self.bindings {
            if let Element::Table { table } = &b.element {
                changed.push((&b.feature, table, None));
            }
        }
        for (view, before) in &self.befores {
            for text in &before.texts {
                let relations = ruin_core::views::referenced_relations(text);
                let reads = |t: &str, c: Option<&str>| {
                    relations.iter().any(|r| r.eq_ignore_ascii_case(t))
                        && c.is_none_or(|c| ruin_core::views::may_read_column_of(text, t, c))
                };
                if let Some((other, t, c)) =
                    changed.iter().find(|(f, t, c)| *f != before.feature && reads(t, *c))
                {
                    let what = match c {
                        Some(c) => format!("{t}.{c}"),
                        None => format!("table {t}"),
                    };
                    return Err(invalid(format!(
                        "view {view}: has `before` for {}, and also reads {what}, which lifecycle feature {other} \
                         changes; a view with `before` follows one feature, so ruin won't derive it for {other}. \
                         Declare a new view for {other} (or finish {0} first)",
                        before.feature
                    )));
                }
            }
        }
        Ok(())
    }

    /// Keeps the same-table column pairs whose source the feature itself retires: only then does
    /// the old app version depend on the source staying current. A column derived from one that
    /// stays (`backfill = sql("lower(email)")`, `email` kept) loses nothing on a rollback.
    fn settle_pairs(&mut self) {
        for (pair, table, source) in std::mem::take(&mut self.column_pairs) {
            let retired = |column: &str| {
                self.retired.contains(&(pair.feature.clone(), table.clone(), column.to_string()))
            };
            let retires = match &source {
                BackfillSource::Column(old) => retired(old),
                BackfillSource::Sql(expr) => expr
                    .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .any(|word| !word.is_empty() && retired(word)),
            };
            if retires {
                self.pairs.push(pair);
            } else if pair.refuses_expand.is_some() {
                // Kept only for the leaving-off check: as one that keeps writes, so it adds no
                // lossy-rollback refusal the feature did not have.
                self.pairs.push(Pair { sync: PairSync::Bidirectional, ..pair });
            }
        }
    }

    /// Two lifecycle features touching one column must be ordered by `requires`, the later one
    /// waiting for the earlier one's contract (directly or through others): otherwise each
    /// environment could run them in either order, or both at once, and one would find the column
    /// shaped by the other's stage (the later one's contract dropping a column the earlier one's
    /// new app version still uses, say).
    fn check_overlaps(&self) -> Result<()> {
        let mut by_column: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::new();
        for b in &self.bindings {
            if let Element::Column { table, column } = &b.element {
                by_column.entry((table, column)).or_default().insert(&b.feature);
            }
        }
        for ((table, column), features) in by_column {
            let features: Vec<&str> = features.into_iter().collect();
            for (i, a) in features.iter().enumerate() {
                for b in &features[i + 1..] {
                    if !self.features.after_contract_of(a, b) && !self.features.after_contract_of(b, a) {
                        return Err(invalid(format!(
                            "table {table}, column {column}: lifecycle features {a} and {b} both change it, and \
                             neither waits for the other's contract. Declare which comes first: add requires = \
                             [feature.{a}.contract] to feature \"{b}\" (or the other way round); an earlier stage \
                             would let both change the column at once"
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// The sync triggers of every table's synced columns, once all tables are known.
    ///
    /// A lookup in `using` or `reverse` that may match several rows (see
    /// `row_scope::multi_row_lookups`) stops its feature leaving off; a feature already past off
    /// (it was planned before the rule) keeps loading, with a warning.
    fn build_syncs(&mut self) -> Result<()> {
        // Lookups are checked against tables absent at this stage too, as declared.
        let mut lookups = Schema { tables: self.schema.tables.clone(), ..Schema::default() };
        for (name, table) in &self.absent_tables {
            lookups.tables.entry(name.clone()).or_insert_with(|| table.clone());
        }
        let mut built = Vec::new();
        let mut refused = Vec::new();
        for (name, ctx, pending) in std::mem::take(&mut self.pending_syncs) {
            let table = &self.schema.tables[&name];
            let cctx = format!("{ctx}, column {}", pending.column);
            let transforms = [source_sql(&pending.source), pending.reverse.as_deref()];
            if let Some(problem) =
                transforms.into_iter().flatten().find_map(|e| row_scope_problem(e, &lookups))
            {
                let why = format!(
                    "{cctx}: {problem}. A lookup in `using` or `reverse` runs inside the app's writes, where a second \
                     match fails the write (Postgres, MySQL) or picks a row arbitrarily (SQLite)"
                );
                let Some(feature) = pending.feature.clone() else { return Err(invalid(why)) };
                refused.push((feature, name.clone(), pending.column.clone(), why));
            }
            // A pair reading a column group's column (of another feature) needs them ordered, as
            // a group reading another pair's does (see `build_group_sync`).
            if let Some(feature) = &pending.feature {
                let reads: BTreeSet<String> = transforms
                    .into_iter()
                    .flatten()
                    .flat_map(|e| ruin_core::row_scope::row_columns(e, &name, &lookups).unwrap_or_default())
                    .collect();
                for g in self.groups.iter().filter(|g| g.table == name) {
                    let Some(c) = reads.iter().find(|c| g.old.contains(c) || g.new.contains(c)) else {
                        continue;
                    };
                    if g.feature == *feature {
                        return Err(invalid(format!(
                            "{cctx}: reads {c}, which a split or merge of the same feature {feature} fills or replaces \
                             too; their triggers would run in no set order. Make it a separate feature, ordered with \
                             requires = [feature.{feature}.contract]"
                        )));
                    }
                    if !self.ordered(&g.feature, feature) {
                        return Err(invalid(format!(
                            "{cctx}: reads {c}, which feature {} splits or merges, and neither feature waits for the \
                             other's contract. Declare which comes first: add requires = [feature.{0}.contract] to \
                             feature \"{feature}\" (or the other way round)",
                            g.feature
                        )));
                    }
                }
            }
            let unique = |c: &str| self.declared_unique(&name, c);
            built.push(build_sync(table, &lookups, pending, &unique, &ctx)?);
        }
        for (name, group) in std::mem::take(&mut self.pending_groups) {
            let table = &self.schema.tables[&name];
            let transforms: Vec<&str> = group
                .members
                .iter()
                .map(|(_, u, _)| u.as_str())
                .chain(group.reverse.iter().map(|(_, r)| r.as_str()))
                .collect();
            if let Some(problem) = transforms.into_iter().find_map(|e| row_scope_problem(e, &lookups)) {
                let why = format!(
                    "{}: {problem}. A lookup in `using` or `reverse` runs inside the app's writes, where a second \
                     match fails the write (Postgres, MySQL) or picks a row arbitrarily (SQLite)",
                    group.ctx
                );
                refused.push((group.feature.clone(), name.clone(), group.new[0].clone(), why));
            }
            for (old, rev) in &group.reverse {
                let lower = rev.to_lowercase();
                let reads = ruin_core::row_scope::row_columns(rev, &name, &lookups).unwrap_or_default();
                if reads.len() > 1 && !["coalesce", "concat_ws", "ifnull"].iter().any(|f| lower.contains(f)) {
                    self.warnings.push(format!(
                        "{}: the `reverse` for {old} reads {}, and a new app version that writes only some of them \
                         leaves the others NULL; write it to tolerate NULLs (coalesce, concat_ws, ifnull)",
                        group.ctx,
                        reads.into_iter().collect::<Vec<_>>().join(", ")
                    ));
                }
            }
            let sync = self.build_group_sync(table, &lookups, group)?;
            built.push(sync);
        }
        for sync in built {
            insert_sync(&mut self.schema.syncs, sync)?;
        }
        for (feature, table, column, why) in refused {
            let target = format!(" -> {table}.{column}");
            let mut marked = false;
            for (pair, t, _) in &mut self.column_pairs {
                if pair.feature == feature && *t == table && pair.what.ends_with(&target) {
                    pair.refuses_expand = Some(why.clone());
                    marked = true;
                }
            }
            if !marked {
                return Err(invalid(why));
            }
            // The target stage, not the recorded one (which loading does not know): a move off
            // the feature's `off` is refused by the transition rules, with `why`.
            if self.features.stage(&feature).unwrap_or(Stage::Off) > Stage::Off {
                self.warnings.push(format!(
                    "{why}. Feature {feature} may not leave off with this lookup; if it is already past off (planned \
                     before this rule), it keeps moving: match on a unique key before the old app version writes a \
                     value that matches twice"
                ));
            }
        }
        Ok(())
    }

    /// The trigger of a column group (a split or merge, see `ruin_core::schema::SyncGroup`),
    /// checking what its expressions read: each `using` reads the old side and not the new one,
    /// each `reverse` the new side and not the old one, so one pass makes every assignment
    /// without temporaries; and nothing they read may be another feature's pair unless
    /// `requires` orders the two.
    fn build_group_sync(
        &self,
        table: &Table,
        schema: &Schema,
        group: PendingGroup,
    ) -> Result<ruin_core::SyncTrigger> {
        use ruin_core::row_scope::{self, RowScope};
        let gctx = &group.ctx;
        let columns: Vec<String> = table.columns.keys().cloned().collect();
        let tables = row_scope::schema_columns(schema);
        let scope = RowScope { table: &table.name, columns: &columns, tables: Some(&tables) };
        let own = |s: &str| -> Result<String> {
            match row_scope::normalize_row(s, &scope) {
                Ok(normal) => Ok(normal),
                Err(_) if ruin_core::views::canonical_expr(s).is_none() => Ok(s.to_string()),
                Err(e) => Err(invalid(format!("{gctx}: {e}"))),
            }
        };
        let stored = RowScope::stored(&table.name, &columns);
        let reads = |e: &str| -> Result<BTreeSet<String>> {
            row_scope::row_columns_in(e, &stored).map_err(|m| invalid(format!("{gctx}: {m}")))
        };
        let new = group.new.clone();
        let pk: Vec<String> = table.primary_key.as_ref().map(|pk| pk.columns.clone()).unwrap_or_default();
        for c in group.old.iter().chain(&new) {
            if !table.columns.contains_key(c) {
                return Err(invalid(format!("{gctx}: column `{c}` does not exist at this stage")));
            }
            if pk.contains(c) {
                return Err(invalid(format!(
                    "{gctx}: column `{c}` is in the primary key, so it can't be in a split or merge: contract would \
                     drop or rewrite the key while rows reference it"
                )));
            }
        }
        let forward: Vec<(String, String)> =
            group.members.iter().map(|(c, u, _)| Ok((c.clone(), own(u)?))).collect::<Result<_>>()?;
        let reverse: Vec<(String, String)> = match group.mode {
            Some(SyncMode::Bidirectional) => {
                group.reverse.iter().map(|(c, r)| Ok((c.clone(), own(r)?))).collect::<Result<_>>()?
            }
            _ => Vec::new(),
        };
        if group.mode == Some(SyncMode::Bidirectional) && reverse.is_empty() {
            return Err(invalid(format!(
                "{gctx}: bidirectional sync needs `reverse` (the old side's value), or use sync = \"forward\""
            )));
        }
        let names = |cols: &[String]| cols.join(", ");
        let mut read = BTreeSet::new();
        for (c, using) in &forward {
            let r = reads(using)?;
            if !r.iter().any(|x| group.old.contains(x)) {
                return Err(invalid(format!(
                    "{gctx}: the `using` of {c} must read {} (the old side)",
                    if group.old.len() == 1 {
                        group.old[0].clone()
                    } else {
                        format!("one of {}", names(&group.old))
                    }
                )));
            }
            if let Some(x) = r.iter().find(|x| new.contains(x)) {
                return Err(invalid(format!(
                    "{gctx}: the `using` of {c} reads {x}, a new column of the same group; `using` reads the old side \
                     only (with other columns of the row)"
                )));
            }
            read.extend(r);
        }
        for (c, rev) in &reverse {
            let r = reads(rev)?;
            let ok = if new.len() == 1 { r.contains(&new[0]) } else { r.iter().any(|x| new.contains(x)) };
            if !ok {
                return Err(invalid(format!(
                    "{gctx}: the `reverse` for {c} must read {} (the new side)",
                    if new.len() == 1 { new[0].clone() } else { format!("one of {}", names(&new)) }
                )));
            }
            if let Some(x) = r.iter().find(|x| group.old.contains(x)) {
                return Err(invalid(format!(
                    "{gctx}: the `reverse` for {c} reads {x}, an old column of the same group; `reverse` reads the new \
                     side only (with other columns of the row)"
                )));
            }
            read.extend(r);
        }
        // Another pair's columns: of another feature unordered with this one, its trigger would
        // read a column the other is rewriting; of the same feature, the two triggers would run
        // in no set order (Postgres fires BEFORE triggers by name), so one could read a column
        // before the other has filled or written it back.
        for c in read.iter().filter(|c| !group.old.contains(c) && !new.contains(c)) {
            let others = self.pair_features(&table.name, c);
            if others.contains(&group.feature) {
                return Err(invalid(format!(
                    "{gctx}: reads {c}, which another replaces of feature {} fills or replaces too; their triggers \
                     would run in no set order. Make it a separate feature, ordered with requires = \
                     [feature.{0}.contract]",
                    group.feature
                )));
            }
            if let Some(other) = others.into_iter().find(|f| !self.ordered(f, &group.feature)) {
                return Err(invalid(format!(
                    "{gctx}: reads {c}, which feature {other} replaces, and neither feature waits for the other's \
                     contract. Declare which comes first: add requires = [feature.{other}.contract] to feature \
                     \"{}\" (or the other way round)",
                    group.feature
                )));
            }
        }
        // Rule 3: only where a new column declares a default, no old column has one of its own (a
        // NULL there was written on purpose), and no unique key covers either side.
        let old_default = group.old.iter().any(|c| table.columns.get(c).is_some_and(|c| c.default.is_some()));
        let unique = group.old.iter().chain(&new).any(|c| self.declared_unique(&table.name, c));
        let defaults: Vec<(String, String)> = if old_default || unique {
            Vec::new()
        } else {
            group.members.iter().filter_map(|(c, _, d)| d.clone().map(|d| (c.clone(), d))).collect()
        };
        let sql = |pairs: Vec<(String, String)>| -> Vec<(String, BackfillSource)> {
            pairs.into_iter().map(|(c, v)| (c, BackfillSource::Sql(v))).collect()
        };
        let sync_group = ruin_core::SyncGroup {
            feature: group.feature.clone(),
            old: group.old.clone(),
            forward: sql(forward),
            reverse: sql(reverse),
            defaults,
        };
        let name = ruin_core::lifecycle::group_sync_name(&table.name, &new[0], &sync_group);
        Ok(ruin_core::SyncTrigger {
            name,
            table: table.name.clone(),
            column: new[0].clone(),
            source: None,
            reverse: None,
            default: None,
            key: pk,
            columns,
            rewrite: None,
            link: None,
            group: Some(sync_group),
            copy: None,
            on_delete: false,
            incomplete: false,
        })
    }

    /// The features whose pairs (`replaces` of this table, or columns moving to or from it) have
    /// `column` on either side.
    fn pair_features(&self, table: &str, column: &str) -> Vec<String> {
        self.replacements
            .iter()
            .filter(|r| r.table == table && (r.old == column || r.new == column))
            .map(|r| r.feature.clone())
            .chain(
                self.moves
                    .iter()
                    .filter(|m| {
                        (m.from == table && m.from_column == column)
                            || (m.to == table && m.to_column == column)
                    })
                    .map(|m| m.feature.clone()),
            )
            .collect()
    }

    /// Whether `requires` orders two features, one waiting for the other's contract.
    fn ordered(&self, a: &str, b: &str) -> bool {
        a == b || self.features.after_contract_of(a, b) || self.features.after_contract_of(b, a)
    }

    fn check_backfills(&self) -> Result<()> {
        for b in self.backfills.iter().filter(|b| b.across.is_none()) {
            if let BackfillSource::Column(source) = &b.source {
                let table = &self.schema.tables[&b.table];
                if !table.columns.contains_key(source) {
                    return Err(invalid(format!(
                        "table {}, column {}: backfill source column `{source}` does not exist at this stage",
                        b.table, b.column
                    )));
                }
            }
        }
        Ok(())
    }

    /// `enum "post_status" { values = ["draft", "published"] }`
    fn enumeration(&mut self, block: &Block, file: &str) -> Result<()> {
        let name = label(block)?;
        let ctx = format!("enum {name}");
        if let Some(key) =
            ["replaces_values", "rename_values"].into_iter().find(|k| attr(&block.body, k).is_some())
        {
            return Err(invalid(format!(
                "{ctx}: `{key}` is a block (a lifecycle rename): replaces_values {{ feature = <f>, values = \
                 {{ old = \"new\" }} }}. For a one-shot rename, use the attribute renamed_values = {{ old = \"new\" }}"
            )));
        }
        check_attrs(&block.body, &ctx, &["values", "enabled", "from", "until", "renamed_values"])?;
        if let Some(nested) = block.body.blocks().find(|b| {
            !["from", LIFECYCLE_VALUE_RENAME, DEPRECATED_VALUE_RENAME].contains(&b.identifier.as_str())
        }) {
            return Err(invalid(match nested.identifier.as_str() {
                "renamed_values" => format!(
                    "{ctx}: `renamed_values` is an attribute (a one-shot rename): renamed_values = {{ old = \"new\" }}. \
                     For a rename old and new app versions run through, use replaces_values {{ feature = <f>, \
                     values = {{ old = \"new\" }} }}"
                ),
                other => format!("{ctx}: unexpected block `{other}`"),
            }));
        }
        let presence = self.features.presence(&block.body, &ctx, None)?;
        self.bind(&presence, Element::Enum { name: name.clone() });
        let renames = enum_renames(&block.body, &ctx, self.features, &mut self.warnings)?;
        for r in &renames {
            if let Some(feature) = &r.feature {
                self.pairs.push(Pair {
                    feature: feature.clone(),
                    what: format!("enum {name}: {} -> {}", r.from, r.to),
                    sync: PairSync::Rewrite,
                    refuses_expand: None,
                });
            }
        }
        if let Some(feature) = renames.iter().find_map(|r| r.feature.clone())
            && !presence.bound_by.contains(&feature)
        {
            self.bindings.push(Binding { feature, element: Element::Enum { name: name.clone() } });
        }
        if !self.admit(&presence, name.clone(), &block.body) {
            return Ok(());
        }
        let values = match attr(&block.body, "values") {
            Some(Expression::Array(_)) => string_list_attr(&block.body, "values", &ctx)?,
            _ => return Err(invalid(format!("{ctx}: `values` must be a list of strings"))),
        };
        check_renames(&values, &renames, &ctx)?;
        let values = match renames.iter().find_map(|r| r.feature.as_deref()) {
            Some(feature) => {
                values_at_stage(&values, &renames, self.features.stage(feature).unwrap_or(Stage::Off))
            }
            None => values,
        };
        let e = Enum { name: name.clone(), values, renamed_values: renames };
        if self.schema.enums.insert(name.clone(), e).is_some() {
            return Err(invalid(format!("{file}: enum `{name}` defined twice")));
        }
        Ok(())
    }

    /// For enums with `replaces_values` (a lifecycle rename), what the stage needs of the columns
    /// using them: until contract, a default naming a new value names the old one (app versions
    /// that know only the old value may insert relying on it); at migrate, a trigger on each
    /// column turns writes of an old value into the new one (see `ruin_core::enum_renames`).
    fn enum_rename_columns(&mut self) -> Result<()> {
        for e in self.schema.enums.clone().values() {
            let Some(feature) = e.renamed_values.iter().find_map(|r| r.feature.as_deref()) else { continue };
            let stage = self.features.stage(feature).unwrap_or(Stage::Off);
            // Engines without enum types change each column's generated check at expand and
            // contract: those changes belong to the feature too.
            for table in self.schema.tables.values() {
                for col in table.columns.values() {
                    if matches!(&col.ty, LogicalType::Enum { name } if *name == e.name) {
                        for check in [
                            ruin_core::planner::enum_check_name(&table.name, &col.name),
                            ruin_core::planner::legacy_enum_check_name(&table.name, &col.name),
                        ] {
                            self.bindings.push(Binding {
                                feature: feature.to_string(),
                                element: Element::Constraint { table: table.name.clone(), name: check },
                            });
                        }
                    }
                }
            }
            if stage == Stage::Contract {
                continue;
            }
            for table in self.schema.tables.values_mut() {
                let key = table.primary_key.as_ref().map(|pk| pk.columns.clone()).unwrap_or_default();
                let columns: Vec<String> = table.columns.keys().cloned().collect();
                for col in table.columns.values_mut() {
                    if !matches!(&col.ty, LogicalType::Enum { name } if *name == e.name) {
                        continue;
                    }
                    for r in &e.renamed_values {
                        if col.default.as_deref() == Some(sql_string(&r.to).as_str()) {
                            col.default = Some(sql_string(&r.from));
                        }
                    }
                    if stage == Stage::Migrate {
                        let values: Vec<(String, String)> =
                            e.renamed_values.iter().map(|r| (r.from.clone(), r.to.clone())).collect();
                        let name = ruin_core::lifecycle::rewrite_sync_name(&table.name, &col.name, &values);
                        let sync = ruin_core::SyncTrigger {
                            column: col.name.clone(),
                            key: key.clone(),
                            columns: columns.clone(),
                            rewrite: Some(ruin_core::ValueRewrite { r#enum: e.name.clone(), values }),
                            ..ruin_core::SyncTrigger::named(name, table.name.clone())
                        };
                        insert_sync(&mut self.schema.syncs, sync)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// `role "status_page" { login = true }`
    fn role(&mut self, block: &Block, file: &str) -> Result<()> {
        let name = label(block)?;
        let ctx = format!("role {name}");
        check_attrs(&block.body, &ctx, &["login"])?;
        if let Some(inner) = block.body.blocks().next() {
            return Err(invalid(format!("{ctx}: unexpected block `{}`", inner.identifier.as_str())));
        }
        let login = bool_attr(&block.body, "login", false, &ctx)?;
        if self.schema.roles.insert(name.clone(), Role::new(name.clone(), login)).is_some() {
            return Err(invalid(format!("{file}: role `{name}` defined twice")));
        }
        Ok(())
    }

    /// `grant { role = role.x, privileges = ["select"], on = [table.a, view.b] }`. Tables and
    /// views switched off by a flag or absent at this lifecycle stage are left out: the privilege
    /// follows the object.
    fn grant(&mut self, block: &Block, file: &str) -> Result<()> {
        let ctx = format!("{file}: grant");
        check_attrs(&block.body, &ctx, &["role", "privileges", "on"])?;
        if !block.labels.is_empty() {
            return Err(invalid(format!("{ctx}: a grant block takes no label")));
        }
        let role = match attr(&block.body, "role") {
            Some(Expression::String(s)) => s.clone(),
            Some(expr) => {
                single_ref(expr, "role").ok_or_else(|| invalid(format!("{ctx}: expected role.<name>")))?
            }
            None => return Err(invalid(format!("{ctx}: missing `role`"))),
        };
        let ctx = format!("{ctx} to {role}");
        if !self.schema.roles.contains_key(&role) {
            return Err(invalid(format!("{ctx}: role {role} is not declared")));
        }
        let privileges: Vec<String> = string_list_attr(&block.body, "privileges", &ctx)?
            .iter()
            .map(|p| p.trim().to_ascii_lowercase())
            .collect();
        if privileges.is_empty() {
            return Err(invalid(format!("{ctx}: `privileges` is empty")));
        }
        if let Some(p) = privileges.iter().find(|p| !ruin_core::roles::PRIVILEGES.contains(&p.as_str())) {
            return Err(invalid(format!(
                "{ctx}: unknown privilege {p:?} (one of {})",
                ruin_core::roles::PRIVILEGES.join(", ")
            )));
        }
        let Some(Expression::Array(items)) = attr(&block.body, "on") else {
            return Err(invalid(format!("{ctx}: `on` must be a list of table.<name> or view.<name>")));
        };
        for item in items {
            let object = single_ref(item, "table").or_else(|| single_ref(item, "view")).ok_or_else(|| {
                invalid(format!("{ctx}: `on` must be a list of table.<name> or view.<name>"))
            })?;
            if !self.schema.tables.contains_key(&object) && !self.schema.views.contains_key(&object) {
                if self.disabled.contains_key(&object) || self.lifecycle_absent.contains(&object) {
                    continue;
                }
                return Err(invalid(format!("{ctx}: no table or view `{object}`")));
            }
            for privilege in &privileges {
                self.schema.grants.insert(Grant {
                    role: role.clone(),
                    object: object.clone(),
                    privilege: privilege.clone(),
                });
            }
        }
        Ok(())
    }

    fn view(&mut self, block: &Block, file: &str) -> Result<()> {
        let name = label(block)?;
        let ctx = format!("view {name}");
        check_attrs(&block.body, &ctx, &["sql", "depends_on", "enabled", "from", "until"])?;
        if let Some(nested) =
            block.body.blocks().find(|b| !["from", "before"].contains(&b.identifier.as_str()))
        {
            return Err(invalid(format!("{ctx}: unexpected block `{}`", nested.identifier.as_str())));
        }
        let presence = self.features.presence(&block.body, &ctx, None)?;
        let before = self.view_before(&block.body, &ctx)?;
        if let Some((feature, ..)) = &before
            && let Some(other) = presence.bound_by.iter().find(|f| *f != feature)
        {
            return Err(invalid(format!(
                "{ctx}: its `before` follows {feature}, and its from / until follows {other}; a view with \
                 `before` follows one lifecycle feature. Declare a new view for {other} instead"
            )));
        }
        self.bind(&presence, Element::View { view: name.clone() });
        if let Some((feature, ..)) = &before
            && !presence.bound_by.contains(feature)
        {
            self.bindings
                .push(Binding { feature: feature.clone(), element: Element::View { view: name.clone() } });
        }
        if !self.admit(&presence, name.clone(), &block.body) {
            return Ok(());
        }
        if self.schema.views.contains_key(&name) {
            return Err(invalid(format!("{file}: view `{name}` defined twice")));
        }
        let sql = match attr(&block.body, "sql") {
            Some(expr) => string_value(expr).map_err(|e| invalid(format!("{ctx}: `sql` {e}")))?,
            None => return Err(invalid(format!("{ctx}: missing `sql`"))),
        };
        let depends_on = match attr(&block.body, "depends_on") {
            None => Vec::new(),
            Some(Expression::Array(items)) => items
                .iter()
                .map(|item| {
                    single_ref(item, "table")
                        .or_else(|| single_ref(item, "view"))
                        .ok_or_else(|| invalid(format!("{ctx}: expected table.<name> or view.<name>")))
                })
                .collect::<Result<_>>()?,
            Some(_) => return Err(invalid(format!("{ctx}: `depends_on` must be a list"))),
        };
        let sql = match before {
            Some((feature, stage, before_sql)) => {
                let active = self.features.stage(&feature).unwrap_or(Stage::Off) < stage;
                let texts = [sql.clone(), before_sql.clone()];
                self.befores.insert(name.clone(), ViewBefore { feature, stage, active, texts });
                if active { before_sql } else { sql }
            }
            None => sql,
        };
        self.schema.views.insert(name.clone(), View::new(name, sql, depends_on));
        Ok(())
    }

    /// A view's `before { feature = f[.stage], sql = "..." }`, as (feature, stage, SQL): at most
    /// one per view (see [`ViewBefore`]).
    fn view_before(&self, body: &Body, ctx: &str) -> Result<Option<(String, Stage, String)>> {
        let mut blocks = body.blocks().filter(|b| b.identifier.as_str() == "before");
        let Some(block) = blocks.next() else { return Ok(None) };
        let bctx = format!("{ctx}, before");
        if blocks.next().is_some() {
            return Err(invalid(format!(
                "{bctx}: a view has at most one `before`, for one lifecycle feature; declare a new view for the \
                 other feature instead"
            )));
        }
        check_attrs(&block.body, &bctx, &["feature", "sql"])?;
        if let Some(nested) = block.body.blocks().next() {
            return Err(invalid(format!("{bctx}: unexpected block `{}`", nested.identifier.as_str())));
        }
        let Some(expr) = attr(&block.body, "feature") else {
            return Err(invalid(format!("{bctx}: missing `feature`")));
        };
        let (feature, stage) = self.features.stage_ref(expr, Stage::Contract, &bctx)?;
        let sql = match attr(&block.body, "sql") {
            Some(expr) => string_value(expr).map_err(|e| invalid(format!("{bctx}: `sql` {e}")))?,
            None => return Err(invalid(format!("{bctx}: missing `sql`"))),
        };
        Ok(Some((feature, stage, sql)))
    }

    /// `virtual_table "name" { using = "fts5"  args = "..." }`: passed through as written.
    fn virtual_table(&mut self, block: &Block, file: &str) -> Result<()> {
        let name = label(block)?;
        let ctx = format!("virtual_table {name}");
        check_attrs(&block.body, &ctx, &["using", "args"])?;
        if self.schema.virtual_tables.contains_key(&name) {
            return Err(invalid(format!("{file}: virtual_table `{name}` defined twice")));
        }
        let text = |key: &str| -> Result<String> {
            match attr(&block.body, key) {
                Some(expr) => string_value(expr).map_err(|e| invalid(format!("{ctx}: `{key}` {e}"))),
                None => Err(invalid(format!("{ctx}: missing `{key}`"))),
            }
        };
        let (module, args) = (text("using")?, text("args")?);
        self.schema.virtual_tables.insert(name.clone(), ruin_core::VirtualTable { name, module, args });
        Ok(())
    }

    /// Data blocks may only use tables and columns present at this stage and with these flags;
    /// one data block per table. A data block on a table a lifecycle feature adds or removes
    /// follows the table: while the table is absent, the block manages nothing.
    fn check_data(&mut self, sets: Vec<ruin_core::data::DataSet>) -> Result<()> {
        // Blocks on tables absent at this stage, by table: still one per table, naming columns
        // the table declares, so a mistake shows at every stage, not only once the table exists.
        let mut absent: BTreeMap<String, String> = BTreeMap::new();
        for set in sets {
            let ctx = format!("data {}", set.name);
            if self.lifecycle_absent.contains(&set.table) {
                if let Some(other) = absent.insert(set.table.clone(), set.name.clone()) {
                    return Err(invalid(format!(
                        "{ctx}: table {} already has data block {other}; declare its rows in one block",
                        set.table
                    )));
                }
                let declared =
                    |c: &String| self.absent_table_columns.contains(&(set.table.clone(), c.clone()));
                if let Some(c) =
                    set.key.iter().chain(set.rows.iter().flat_map(|r| r.keys())).find(|c| !declared(c))
                {
                    return Err(invalid(format!("{ctx}: table {} has no column {c}", set.table)));
                }
                continue;
            }
            let mut columns: Vec<&String> = set.key.iter().collect();
            for row in &set.rows {
                columns.extend(row.keys().filter(|c| !set.key.contains(c)));
            }
            columns.sort();
            columns.dedup();
            let subjects = std::iter::once((set.table.clone(), format!("table {}", set.table))).chain(
                columns.iter().map(|c| (format!("{}.{c}", set.table), format!("column {}.{c}", set.table))),
            );
            for (key, what) in subjects {
                if let Some(reason) = self.disabled.get(&key) {
                    return Err(invalid(format!(
                        "{ctx}: {what} is disabled ({reason}); gate the data block with the same `enabled`, or \
                         leave that column out of its rows"
                    )));
                }
                if self.lifecycle_absent.contains(&key) {
                    let features: Vec<String> = self
                        .bindings
                        .iter()
                        .filter(|b| match &b.element {
                            Element::Table { table } => *table == key,
                            Element::Column { table, column } => format!("{table}.{column}") == key,
                            _ => false,
                        })
                        .map(|b| {
                            let stage =
                                self.features.stage(&b.feature).unwrap_or(ruin_core::lifecycle::Stage::Off);
                            format!("{} is at {stage}", b.feature)
                        })
                        .collect();
                    return Err(invalid(format!(
                        "{ctx}: {what} does not exist at this lifecycle stage ({}), so its rows cannot be \
                         written. Leave it out of the rows until the stage that has it",
                        features.join(", ")
                    )));
                }
            }
            if let Some(other) = self.schema.data.get(&set.table) {
                return Err(invalid(format!(
                    "{ctx}: table {} already has data block {}; declare its rows in one block",
                    set.table, other.name
                )));
            }
            self.schema.data.insert(set.table.clone(), set);
        }
        Ok(())
    }

    /// A primary key naming a column absent at this stage would surface as a bare "unknown
    /// column" from validation; say which lifecycle feature removes it, and why.
    fn check_primary_key_lifecycle(&self) -> Result<()> {
        let mut problems = Vec::new();
        for table in self.schema.tables.values() {
            let t = &table.name;
            for col in table.primary_key.iter().flat_map(|pk| &pk.columns) {
                let key = format!("{t}.{col}");
                if !self.lifecycle_absent.contains(&key) {
                    continue;
                }
                let stage_of = |f: &str| self.features.stage(f).unwrap_or(Stage::Off);
                let why = if let Some(r) = self.replacements.iter().find(|r| r.table == *t && r.new == *col) {
                    format!(
                        "it `replaces` `{}`, so it only exists from {}'s expand stage (now {})",
                        r.old,
                        r.feature,
                        stage_of(&r.feature)
                    )
                } else if let Some(r) = self.replacements.iter().find(|r| r.table == *t && r.old == *col) {
                    format!(
                        "`{}` `replaces` it, so it is dropped at {}'s contract stage (now {})",
                        r.new,
                        r.feature,
                        stage_of(&r.feature)
                    )
                } else {
                    let features: Vec<String> = self
                        .column_features
                        .get(&key)
                        .into_iter()
                        .flatten()
                        .map(|f| format!("{f} (now {})", stage_of(f)))
                        .collect();
                    format!("its `from` / `until` leaves it out at this stage of {}", features.join(", "))
                };
                problems.push(format!(
                    "table {t}, primary_key: column `{col}` does not exist at this stage: {why}. A primary key \
                     cannot follow a column's lifecycle; name columns that exist at every stage"
                ));
            }
        }
        if problems.is_empty() { Ok(()) } else { Err(invalid(problems.join("\n"))) }
    }

    fn check_disabled_references(&self) -> Result<()> {
        let mut problems = BTreeSet::new();
        let mut check = |owner: &str, what: &str, key: String| {
            if let Some(reason) = self.disabled.get(&key) {
                problems.insert(format!("{owner}: {what} `{key}` is disabled ({reason})"));
            }
        };
        for view in self.schema.views.values() {
            for dep in &view.depends_on {
                check(&format!("view {}", view.name), "dependency", dep.clone());
            }
        }
        for table in self.schema.tables.values() {
            let t = &table.name;
            let pk_cols = table.primary_key.iter().flat_map(|pk| &pk.columns);
            for col in pk_cols {
                check(&format!("table {t}, primary_key"), "column", format!("{t}.{col}"));
            }
            for unique in table.uniques.values() {
                for col in &unique.columns {
                    check(&format!("table {t}, unique {}", unique.name), "column", format!("{t}.{col}"));
                }
            }
            for index in table.indexes.values() {
                for col in &index.referenced_columns() {
                    check(&format!("table {t}, index {}", index.name), "column", format!("{t}.{col}"));
                }
            }
            for fk in &table.foreign_keys {
                let owner = format!("table {t}, foreign_key {}", fk.display_name(t));
                for col in &fk.columns {
                    check(&owner, "column", format!("{t}.{col}"));
                }
                check(&owner, "referenced table", fk.ref_table.clone());
                for col in &fk.ref_columns {
                    check(&owner, "referenced column", format!("{}.{col}", fk.ref_table));
                }
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(invalid(problems.into_iter().collect::<Vec<_>>().join("\n")))
        }
    }
}

/// A plain string, or a template/heredoc evaluated with no variables (`<<-SQL ... SQL`).
/// Makes `view` read table `to` where it reads `from` (keeping `from` as alias), for a table
/// renamed by `feature`. Whether it changed; an error where the view may read `from` but its SQL
/// can't be parsed to rewrite (left as it is, it would break once the table's name changes).
fn map_view(view: &mut View, from: &str, to: &str, feature: &str, hint: &str) -> Result<bool> {
    match ruin_core::views::rename_table_in_view(&view.sql, from, to, ruin_core::views::InSchema::Unknown) {
        Some(sql) if sql != view.sql => {
            view.sql = sql;
            Ok(true)
        }
        Some(_) => Ok(false),
        None if ruin_core::views::names_word(&view.sql, from) => Err(invalid(format!(
            "view {}: may read table {from}, which feature {feature} renames to {to}, but ruin can't parse its \
             SQL to rewrite it, and it would break when the name changes: {hint} (unparseable SQL is matched by \
             word, so a column alias or string spelled like the table counts too)",
            view.name
        ))),
        None => Ok(false),
    }
}

fn string_value(expr: &Expression) -> std::result::Result<String, String> {
    match expr {
        Expression::String(s) => Ok(s.clone()),
        Expression::TemplateExpr(_) => match expr.evaluate(&Context::new()) {
            Ok(hcl::Value::String(s)) => Ok(s),
            Ok(_) => Err("must be a string".into()),
            Err(e) => Err(format!("cannot be evaluated: {e}")),
        },
        _ => Err("must be a string or heredoc".into()),
    }
}

fn label(block: &Block) -> Result<String> {
    match block.labels.as_slice() {
        [l] => Ok(match l {
            BlockLabel::String(s) => s.clone(),
            BlockLabel::Identifier(i) => i.as_str().to_string(),
        }),
        _ => Err(invalid(format!("`{}` block needs exactly one label", block.identifier.as_str()))),
    }
}

/// Rejects attributes outside `allowed`, so typos fail loudly.
fn check_attrs(body: &Body, ctx: &str, allowed: &[&str]) -> Result<()> {
    for attr in body.attributes() {
        if !allowed.contains(&attr.key.as_str()) {
            return Err(invalid(format!("{ctx}: unknown attribute `{}`", attr.key.as_str())));
        }
    }
    Ok(())
}

/// How a declared sync mode keeps a pair in step.
fn pair_sync(sync: Option<SyncMode>) -> PairSync {
    match sync {
        Some(SyncMode::Bidirectional) => PairSync::Bidirectional,
        Some(SyncMode::Forward) => PairSync::Forward,
        None => PairSync::None,
    }
}

/// The block naming an enum's lifecycle value renames, as `replaces` names a column's.
pub(crate) const LIFECYCLE_VALUE_RENAME: &str = "replaces_values";
/// Its former name, one letter from the one-shot `renamed_values`: still read, with a warning.
pub(crate) const DEPRECATED_VALUE_RENAME: &str = "rename_values";

/// An enum's renamed values: `renamed_values = { old = "new" }` (one-shot, like `renamed_from`),
/// or `replaces_values { feature = f, values = { old = "new" }, batch_size = n }` (a lifecycle
/// change, like `replaces`; formerly `rename_values`). Old values are object keys, bare or quoted.
fn enum_renames(
    body: &Body,
    ctx: &str,
    features: &Features,
    warnings: &mut Vec<String>,
) -> Result<Vec<ValueRename>> {
    let blocks: Vec<&Block> = body
        .blocks()
        .filter(|b| [LIFECYCLE_VALUE_RENAME, DEPRECATED_VALUE_RENAME].contains(&b.identifier.as_str()))
        .collect();
    if blocks.len() > 1 {
        let names: BTreeSet<&str> = blocks.iter().map(|b| b.identifier.as_str()).collect();
        return Err(invalid(if names.len() > 1 {
            format!(
                "{ctx}: `{DEPRECATED_VALUE_RENAME}` is the deprecated name of `{LIFECYCLE_VALUE_RENAME}`; keep \
                 one block, named `{LIFECYCLE_VALUE_RENAME}`, listing every renamed value"
            )
        } else {
            format!("{ctx}: more than one `{}` block", blocks[0].identifier.as_str())
        }));
    }
    let block = blocks.first().copied();
    if block.is_some_and(|b| b.identifier.as_str() == DEPRECATED_VALUE_RENAME) {
        warnings.push(format!(
            "{ctx}: `{DEPRECATED_VALUE_RENAME}` is deprecated; rename the block to `{LIFECYCLE_VALUE_RENAME}` \
             (same contents), which reads apart from the one-shot `renamed_values`"
        ));
    }
    match (attr(body, "renamed_values"), block) {
        (Some(_), Some(_)) => Err(invalid(format!(
            "{ctx}: use either `renamed_values` (one-shot) or `replaces_values {{ feature = ... }}` (a lifecycle \
             change), not both"
        ))),
        (Some(expr), None) => Ok(value_map(expr, &format!("{ctx}, renamed_values"))?
            .into_iter()
            .map(|(from, to)| ValueRename { from, to, feature: None, batch_size: None })
            .collect()),
        (None, Some(block)) => {
            let bctx = format!("{ctx}, {}", block.identifier.as_str());
            check_attrs(&block.body, &bctx, &["feature", "values", "batch_size"])?;
            if let Some(nested) = block.body.blocks().next() {
                return Err(invalid(format!("{bctx}: unexpected block `{}`", nested.identifier.as_str())));
            }
            let feature = features.shorthand_feature(&block.body, &bctx)?;
            let batch_size = features::batch_size(&block.body, &bctx)?;
            let Some(expr) = attr(&block.body, "values") else {
                return Err(invalid(format!(
                    "{bctx}: missing `values` (old = \"new\" for each renamed value)"
                )));
            };
            Ok(value_map(expr, &format!("{bctx}, values"))?
                .into_iter()
                .map(|(from, to)| ValueRename { from, to, feature: Some(feature.clone()), batch_size })
                .collect())
        }
        (None, None) => Ok(Vec::new()),
    }
}

/// `{ old = "new", "old value" = "new value" }`, in the order written.
fn value_map(expr: &Expression, ctx: &str) -> Result<Vec<(String, String)>> {
    let err = || {
        invalid(format!("{ctx}: expected an object of old = \"new\" values, e.g. {{ active = \"enabled\" }}"))
    };
    let Expression::Object(object) = expr else { return Err(err()) };
    let mut pairs: Vec<(String, String)> = Vec::new();
    for (key, value) in object {
        let from = match key {
            hcl::ObjectKey::Identifier(id) => id.to_string(),
            hcl::ObjectKey::Expression(Expression::String(s)) => s.clone(),
            hcl::ObjectKey::Expression(Expression::Variable(v)) => v.to_string(),
            _ => return Err(err()),
        };
        let Expression::String(to) = value else {
            return Err(invalid(format!("{ctx}: the new name of {from:?} must be a string")));
        };
        if pairs.iter().any(|(f, _)| *f == from) {
            return Err(invalid(format!("{ctx}: {from:?} is renamed twice")));
        }
        pairs.push((from, to.clone()));
    }
    if pairs.is_empty() {
        return Err(err());
    }
    Ok(pairs)
}

/// Renames must make sense against the values as written (the final ones): each new value is
/// one of them, each old value is not, and no value is both renamed and the new name of another
/// (a chain, or a swap) or the new name of two (a merge).
fn check_renames(values: &[String], renames: &[ValueRename], ctx: &str) -> Result<()> {
    for r in renames {
        if r.from == r.to {
            return Err(invalid(format!("{ctx}: {:?} is renamed to itself", r.from)));
        }
        if let Some(other) = renames.iter().find(|o| o.from == r.to) {
            return Err(invalid(format!(
                "{ctx}: {:?} is renamed to {:?}, which is itself renamed to {:?}; rename each value once, to \
                 its final name (a chain or a swap needs two separate changes)",
                r.from, r.to, other.to
            )));
        }
        if let Some(other) = renames.iter().find(|o| o.to == r.to && o.from != r.from) {
            return Err(invalid(format!(
                "{ctx}: {:?} and {:?} are both renamed to {:?}; a rename gives one value a new name. To merge \
                 values, rewrite the rows with a data step and remove the old value",
                other.from, r.from, r.to
            )));
        }
        if !values.contains(&r.to) {
            return Err(invalid(format!(
                "{ctx}: {:?} is renamed to {:?}, which is not one of the values; list the new name in `values` \
                 where the old one was",
                r.from, r.to
            )));
        }
        if values.contains(&r.from) {
            return Err(invalid(format!(
                "{ctx}: {:?} is renamed to {:?} but is also still one of the values; a renamed value goes, \
                 its new name takes its place",
                r.from, r.to
            )));
        }
    }
    Ok(())
}

/// An enum's values at a stage of its lifecycle rename: the old values before expand, both
/// (each new value right after its old one) at expand and migrate, the final ones at contract.
fn values_at_stage(values: &[String], renames: &[ValueRename], stage: Stage) -> Vec<String> {
    let old_of = |v: &String| renames.iter().find(|r| r.to == *v).map(|r| r.from.clone());
    let mut out = Vec::new();
    for v in values {
        match (stage, old_of(v)) {
            (Stage::Contract, _) | (_, None) => out.push(v.clone()),
            (Stage::Off, Some(old)) => out.push(old),
            (_, Some(old)) => {
                out.push(old);
                out.push(v.clone());
            }
        }
    }
    out
}

/// A string as an SQL literal, as `default = "..."` stores it.
fn sql_string(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn attr<'a>(body: &'a Body, key: &str) -> Option<&'a Expression> {
    body.attributes().find(|a| a.key.as_str() == key).map(|a| &a.expr)
}

/// `key = "a"` or `key = ["a", "b"]`; absent means empty.
fn string_list_attr(body: &Body, key: &str, ctx: &str) -> Result<Vec<String>> {
    let err = || invalid(format!("{ctx}: `{key}` must be a string or a list of strings"));
    match attr(body, key) {
        None => Ok(Vec::new()),
        Some(Expression::String(s)) => Ok(vec![s.clone()]),
        Some(Expression::Array(items)) => items
            .iter()
            .map(|i| match i {
                Expression::String(s) => Ok(s.clone()),
                _ => Err(err()),
            })
            .collect(),
        Some(_) => Err(err()),
    }
}

fn bool_attr(body: &Body, key: &str, default: bool, ctx: &str) -> Result<bool> {
    match attr(body, key) {
        None => Ok(default),
        Some(Expression::Bool(b)) => Ok(*b),
        Some(_) => Err(invalid(format!("{ctx}: `{key}` must be true or false"))),
    }
}

fn parse_column(block: &Block, table_ctx: &str) -> Result<Column> {
    let name = label(block)?;
    let ctx = format!("{table_ctx}, column {name}");
    check_attrs(
        &block.body,
        &ctx,
        &[
            "type",
            "null",
            "default",
            "identity",
            "generated",
            "virtual",
            "enabled",
            "renamed_from",
            "from",
            "until",
        ],
    )?;

    let ty = match attr(&block.body, "type") {
        Some(expr) => parse_type(expr).map_err(|e| invalid(format!("{ctx}: {e}")))?,
        None => return Err(invalid(format!("{ctx}: missing `type`"))),
    };
    let default = match attr(&block.body, "default") {
        None | Some(Expression::Null) => None,
        Some(expr) => Some(parse_default(expr).map_err(|e| invalid(format!("{ctx}: {e}")))?),
    };

    let generated = match attr(&block.body, "generated") {
        None | Some(Expression::Null) => None,
        Some(expr) => Some(Generated {
            expr: sql_text(expr, "generated", &ctx)?,
            stored: !bool_attr(&block.body, "virtual", false, &ctx)?,
        }),
    };
    if generated.is_none() && attr(&block.body, "virtual").is_some() {
        return Err(invalid(format!(
            "{ctx}: `virtual` is for generated columns; add `generated = sql(\"...\")`"
        )));
    }

    Ok(Column {
        nullable: bool_attr(&block.body, "null", true, &ctx)?,
        default,
        identity: bool_attr(&block.body, "identity", false, &ctx)?,
        renamed_from: string_list_attr(&block.body, "renamed_from", &ctx)?,
        generated,
        ..Column::new(name, ty)
    })
}

/// While both columns of a copy pair exist, a foreign key keeps referencing the old one (the
/// new one is not backfilled yet, so pointing at it would reject existing rows); once the old one
/// is gone it references the new one. Only where the other column can be referenced (a primary
/// key, unique constraint or unique index covers it).
fn retarget_foreign_key(
    fk: &mut ForeignKey,
    copies: &[(String, String, String, String)],
    absent: &BTreeSet<String>,
    keys: &BTreeMap<String, Vec<Vec<String>>>,
) {
    let gone = |c: &str| absent.contains(&format!("{}.{c}", fk.ref_table));
    let mut cols = fk.ref_columns.clone();
    for col in &mut cols {
        for (_, _, new, old) in copies.iter().filter(|(_, t, _, _)| *t == fk.ref_table) {
            if *col == *new && !gone(old) {
                *col = old.clone();
                break;
            }
            if *col == *old && gone(old) && !gone(new) {
                *col = new.clone();
                break;
            }
        }
    }
    let referenceable = keys.get(&fk.ref_table).is_some_and(|k| k.contains(&cols));
    if cols != fk.ref_columns && referenceable {
        fk.ref_columns = cols;
    }
}

/// A synced column of a table being read: its trigger is built once every column is known.
struct PendingSync {
    /// The feature whose `replaces` it is.
    feature: Option<String>,
    column: String,
    source: BackfillSource,
    mode: SyncMode,
    reverse: Option<String>,
    /// The column's declared default (it has none in the schema until contract).
    default: Option<String>,
}

/// The dual-write trigger for a synced column. Column copies sync both ways; a `sql()` backfill
/// syncs back only with `reverse`, into the one column it reads.
/// `unique` says whether a unique key covers a column at any stage.
fn build_sync(
    table: &Table,
    schema: &Schema,
    pending: PendingSync,
    unique: &dyn Fn(&str) -> bool,
    ctx: &str,
) -> Result<ruin_core::SyncTrigger> {
    use ruin_core::row_scope::{self, RowScope};
    let PendingSync { feature: _, column, source, mode, reverse, default } = pending;
    let cctx = format!("{ctx}, column {column}");
    let columns: Vec<String> = table.columns.keys().cloned().collect();
    let tables = row_scope::schema_columns(schema);
    let scope = RowScope { table: &table.name, columns: &columns, tables: Some(&tables) };
    // Trigger bodies see the row as NEW, not under the table's name: `p.price` -> `price`. In
    // the stored form the dialects resolve without the schema, a lookup's own names that the row
    // also has are qualified with the lookup's alias, and the row's keep the table's name only
    // where the lookup table has a column of that name too (see `ruin_core::row_scope`).
    let own = |s: String| -> Result<String> {
        match row_scope::normalize_row(&s, &scope) {
            Ok(normal) => Ok(normal),
            Err(_) if ruin_core::views::canonical_expr(&s).is_none() => Ok(s),
            Err(e) => Err(invalid(format!("{cctx}: {e}"))),
        }
    };
    let source = match source {
        BackfillSource::Sql(s) => BackfillSource::Sql(own(s)?),
        other => other,
    };
    let reverse = reverse.map(own).transpose()?;
    let reverse = match (mode, &source, reverse) {
        (SyncMode::Forward, _, _) => None,
        (SyncMode::Bidirectional, BackfillSource::Column(old), None) => {
            Some((old.clone(), BackfillSource::Column(column.clone())))
        }
        (SyncMode::Bidirectional, BackfillSource::Column(_), Some(_)) => {
            return Err(invalid(format!("{cctx}: `reverse` is automatic for column backfills; remove it")));
        }
        (SyncMode::Bidirectional, BackfillSource::Sql(_), None) => {
            return Err(invalid(format!(
                "{cctx}: bidirectional sync of a sql() backfill needs reverse = sql(\"...\") (the old column's value), \
                 or use sync = \"forward\""
            )));
        }
        (SyncMode::Bidirectional, BackfillSource::Sql(expr), Some(rev)) => {
            // The row's own columns only: a lookup's (`s.code`) are another table's.
            let reads: Vec<String> =
                row_scope::row_columns_in(expr, &RowScope::stored(&table.name, &columns))
                    .map_err(|e| invalid(format!("{cctx}: {e}")))?
                    .into_iter()
                    .filter(|c| *c != column)
                    .collect();
            let [target] = reads.as_slice() else {
                return Err(invalid(format!(
                    "{cctx}: `reverse` needs a backfill that reads exactly one column of this table (it writes that column); \
                     it reads {}",
                    if reads.is_empty() { "none".to_string() } else { reads.join(", ") }
                )));
            };
            Some((target.clone(), BackfillSource::Sql(rev)))
        }
    };
    if let Some((target, _)) = &reverse
        && !table.columns.contains_key(target)
    {
        return Err(invalid(format!("{cctx}: sync source column `{target}` does not exist at this stage")));
    }
    let default = both_unset_default(table, &column, &source, default, unique);
    let name =
        ruin_core::lifecycle::sync_name(&table.name, &column, &source, reverse.as_ref(), default.as_deref());
    Ok(ruin_core::SyncTrigger {
        name,
        table: table.name.clone(),
        column,
        source: Some(source),
        reverse: reverse.map(|(column, value)| ruin_core::SyncReverse { column, value }),
        default,
        key: table.primary_key.as_ref().map(|pk| pk.columns.clone()).unwrap_or_default(),
        columns: table.columns.keys().cloned().collect(),
        rewrite: None,
        link: None,
        group: None,
        copy: None,
        on_delete: false,
        incomplete: false,
    })
}

/// Why a lookup in `expr` may match more than one row, if it may.
fn row_scope_problem(expr: &str, lookups: &Schema) -> Option<String> {
    ruin_core::row_scope::multi_row_lookups(expr, lookups).into_iter().next()
}

/// A sketch of a table absent at this stage from its declaration: its columns (typed as text),
/// primary key, unique constraints and unique indexes, whatever their own lifecycle blocks say.
/// Parts that do not parse are left out (they are reported when the table is present).
fn declared_keys(block: &Block, name: &str, ctx: &str) -> Table {
    let mut table = Table::new(name);
    for child in block.body.blocks() {
        let Ok(label) = label(child) else {
            if child.identifier.as_str() == "primary_key"
                && let Ok(columns) = column_list(&child.body, ctx)
            {
                table.primary_key = Some(PrimaryKey { columns });
            }
            continue;
        };
        match child.identifier.as_str() {
            "column" => {
                table.columns.insert(label.clone(), Column::new(label, LogicalType::Text));
            }
            kind @ ("unique" | "index") => {
                if let Ok(c) = parse_constraint(child, kind, &label, ctx) {
                    let _ = c.insert_into(&mut table, ctx);
                }
            }
            _ => {}
        }
    }
    table
}

fn source_sql(source: &BackfillSource) -> Option<&str> {
    match source {
        BackfillSource::Sql(s) => Some(s),
        BackfillSource::Column(_) => None,
    }
}

/// The default an insert leaving both columns of a copy pair unset gets (rule 3 of #27); rows
/// that existed before expand are copied as they are. Only for a plain copy (with a transform, a
/// NULL result need not mean a NULL source), whose old column has no default (a NULL in one with
/// a default was written on purpose), and where no unique key covers either column at any stage
/// (every such row would get the same value).
fn both_unset_default(
    table: &Table,
    column: &str,
    source: &BackfillSource,
    default: Option<String>,
    unique: &dyn Fn(&str) -> bool,
) -> Option<String> {
    let BackfillSource::Column(old) = source else { return None };
    let old_default = table.columns.get(old).is_some_and(|c| c.default.is_some());
    default.filter(|_| !old_default && !unique(old) && !unique(column))
}

/// `column.<name>` or `sql("...")`.
fn backfill_source(expr: &Expression, ctx: &str) -> Result<BackfillSource> {
    let err = || invalid(format!("{ctx}: `backfill` must be column.<name> or sql(\"...\")"));
    match expr {
        Expression::Traversal(_) => single_ref(expr, "column").map(BackfillSource::Column).ok_or_else(err),
        Expression::FuncCall(call) if call.name.name.as_str() == "sql" => match call.args.as_slice() {
            [Expression::String(s)] => Ok(BackfillSource::Sql(s.clone())),
            _ => Err(err()),
        },
        _ => Err(err()),
    }
}

/// Accepts `bigint`, `varchar(255)`, `decimal(10, 2)`, `native("citext")`, or a quoted
/// `"varchar(255)"`.
fn parse_type(expr: &Expression) -> Result<LogicalType, String> {
    let neutral = |name: &str, args: &[u32]| {
        let family = lookup_alias(NEUTRAL_ALIASES, name).ok_or_else(|| {
            format!("unknown type `{name}` (use native(\"...\") for engine-specific types)")
        })?;
        // Decimal precision and scale are stored as u8.
        if family == Family::Decimal && args.iter().any(|a| *a > u8::MAX as u32) {
            return Err(format!("`{name}` precision and scale must be at most {}", u8::MAX));
        }
        Ok(family.with_args(args))
    };
    match expr {
        Expression::Variable(v) => neutral(v.as_str(), &[]),
        Expression::Traversal(_) => single_ref(expr, "enum")
            .map(|name| LogicalType::Enum { name })
            .ok_or_else(|| "expected enum.<name>".into()),
        Expression::String(s) => {
            let (base, args) = split_type_name(s);
            neutral(&base, &args)
        }
        Expression::FuncCall(call) => {
            let fname = call.name.name.as_str();
            if fname == "native" {
                return match call.args.as_slice() {
                    [Expression::String(s)] => Ok(LogicalType::Native(s.clone())),
                    _ => Err("native() takes one string argument".into()),
                };
            }
            let args = call
                .args
                .iter()
                .map(|a| match a {
                    Expression::Number(n) => n.as_u64().map(|v| v as u32).ok_or(()),
                    _ => Err(()),
                })
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| format!("arguments to `{fname}` must be whole numbers"))?;
            neutral(fname, &args)
        }
        _ => Err("`type` must be a type name such as bigint or varchar(255)".into()),
    }
}

/// Literals become SQL literals; `sql("...")` passes an expression through verbatim.
fn parse_default(expr: &Expression) -> Result<String, String> {
    match expr {
        Expression::Number(n) => Ok(n.to_string()),
        Expression::Bool(true) => Ok("TRUE".into()),
        Expression::Bool(false) => Ok("FALSE".into()),
        Expression::String(s) => Ok(format!("'{}'", s.replace('\'', "''"))),
        Expression::FuncCall(call) if call.name.name.as_str() == "sql" => match call.args.as_slice() {
            [Expression::String(s)] => Ok(s.clone()),
            _ => Err("sql() takes one string argument".into()),
        },
        _ => Err("`default` must be a number, string, bool, or sql(\"...\")".into()),
    }
}

/// The names along a reference such as `table.users.column.id`, starting at variable `root`.
/// Each step is an attribute (`.name`) or a string index (`["Order Items"]`), the latter for
/// names that are not HCL identifiers.
pub(crate) fn ref_path(expr: &Expression, root: &str) -> Option<Vec<String>> {
    let Expression::Traversal(t) = expr else { return None };
    let Expression::Variable(v) = &t.expr else { return None };
    if v.as_str() != root {
        return None;
    }
    t.operators
        .iter()
        .map(|op| match op {
            TraversalOperator::GetAttr(id) => Some(id.as_str().to_string()),
            TraversalOperator::Index(Expression::String(s)) => Some(s.clone()),
            _ => None,
        })
        .collect()
}

/// `root.<name>` or `root["<name>"]`: the name.
pub(crate) fn single_ref(expr: &Expression, root: &str) -> Option<String> {
    match ref_path(expr, root)?.as_mut_slice() {
        [name] => Some(std::mem::take(name)),
        _ => None,
    }
}

/// `columns = [column.a, column.b]` or `columns = ["a", "b"]`.
pub(crate) fn column_list(body: &Body, ctx: &str) -> Result<Vec<String>> {
    let Some(Expression::Array(items)) = attr(body, "columns") else {
        return Err(invalid(format!("{ctx}: `columns` must be a list")));
    };
    items
        .iter()
        .map(|item| match item {
            Expression::String(s) => Ok(s.clone()),
            _ => single_ref(item, "column").ok_or_else(|| invalid(format!("{ctx}: expected column.<name>"))),
        })
        .collect()
}

/// `references = [table.users.column.id]` or `references = ["users.id"]`.
pub(crate) fn reference_list(body: &Body, ctx: &str) -> Result<(String, Vec<String>)> {
    let Some(Expression::Array(items)) = attr(body, "references") else {
        return Err(invalid(format!("{ctx}: `references` must be a list")));
    };
    let mut table: Option<String> = None;
    let mut columns = Vec::new();
    for item in items {
        let (t, c) = match item {
            Expression::String(s) => match s.split('.').collect::<Vec<_>>().as_slice() {
                [t, c] => (t.to_string(), c.to_string()),
                [_] => return Err(invalid(format!("{ctx}: expected \"table.column\", got {s:?}"))),
                _ => {
                    return Err(invalid(format!(
                        "{ctx}: {s:?} is ambiguous: a name in it contains a dot; write \
                         table[\"<table>\"].column[\"<column>\"] instead"
                    )));
                }
            },
            _ => match ref_path(item, "table").as_deref() {
                Some([t, kw, c]) if kw == "column" => (t.clone(), c.clone()),
                _ => return Err(invalid(format!("{ctx}: expected table.<table>.column.<column>"))),
            },
        };
        match &table {
            Some(existing) if *existing != t => {
                return Err(invalid(format!("{ctx}: all references must point at one table")));
            }
            _ => table = Some(t),
        }
        columns.push(c);
    }
    let table = table.ok_or_else(|| invalid(format!("{ctx}: `references` is empty")))?;
    Ok((table, columns))
}

fn parse_action(body: &Body, key: &str, ctx: &str) -> Result<ReferentialAction> {
    let word = match attr(body, key) {
        None => return Ok(ReferentialAction::NoAction),
        Some(Expression::Variable(v)) => v.as_str().to_string(),
        Some(Expression::String(s)) => s.clone(),
        Some(_) => return Err(invalid(format!("{ctx}: `{key}` must be an action name"))),
    };
    match word.as_str() {
        "no_action" => Ok(ReferentialAction::NoAction),
        "restrict" => Ok(ReferentialAction::Restrict),
        "cascade" => Ok(ReferentialAction::Cascade),
        "set_null" => Ok(ReferentialAction::SetNull),
        "set_default" => Ok(ReferentialAction::SetDefault),
        other => Err(invalid(format!(
            "{ctx}: unknown action `{other}` (no_action, restrict, cascade, set_null, set_default)"
        ))),
    }
}

/// An `index`, `unique`, `check` or `foreign_key` block of a table.
fn parse_constraint(block: &Block, kind: &str, name: &str, table_ctx: &str) -> Result<TableConstraint> {
    Ok(match kind {
        "index" => TableConstraint::Index(parse_index(block, name, table_ctx)?),
        "unique" => {
            let uctx = format!("{table_ctx}, unique {name}");
            check_attrs(&block.body, &uctx, &["columns", "enabled", "from", "until"])?;
            TableConstraint::Unique(Unique {
                name: name.to_string(),
                columns: column_list(&block.body, &uctx)?,
            })
        }
        "check" => TableConstraint::Check(parse_check(block, table_ctx)?),
        "foreign_key" => TableConstraint::ForeignKey(parse_foreign_key(block, table_ctx)?),
        other => return Err(invalid(format!("{table_ctx}: unknown block `{other}`"))),
    })
}

/// `check "name" { expr = sql("balance >= 0") }`; a plain string works too.
/// `index "name" { columns = [...] }`, or with `key { ... }` blocks, `using`, `include`,
/// `where` and `nulls_distinct` (see docs/design/rich-indexes.md).
fn parse_index(block: &Block, name: &str, table_ctx: &str) -> Result<Index> {
    let ctx = format!("{table_ctx}, index {name}");
    check_attrs(
        &block.body,
        &ctx,
        &["columns", "unique", "using", "include", "where", "nulls_distinct", "enabled", "from", "until"],
    )?;
    // `from` and `until` blocks (lifecycle presence) are read by the caller.
    let key_blocks: Vec<&Block> = block.body.blocks().filter(|b| b.identifier.as_str() == "key").collect();
    let keys = match (attr(&block.body, "columns"), key_blocks.is_empty()) {
        (Some(_), false) => {
            return Err(invalid(format!("{ctx}: use either `columns` or `key` blocks, not both")));
        }
        (Some(_), true) => column_list(&block.body, &ctx)?.into_iter().map(IndexKey::on_column).collect(),
        (None, false) => key_blocks
            .iter()
            .enumerate()
            .map(|(n, b)| parse_index_key(b, &format!("{ctx}, key {}", n + 1)))
            .collect::<Result<Vec<_>>>()?,
        (None, true) => return Err(invalid(format!("{ctx}: needs `columns` or `key` blocks"))),
    };
    let using = match attr(&block.body, "using") {
        None => IndexMethod::BTree,
        Some(expr) => {
            let word = match expr {
                Expression::Variable(v) => v.as_str().to_string(),
                Expression::String(s) => s.clone(),
                _ => return Err(invalid(format!("{ctx}: `using` must be a method name"))),
            };
            IndexMethod::from_keyword(&word).ok_or_else(|| {
                let all: Vec<&str> = IndexMethod::ALL.iter().map(|m| m.keyword()).collect();
                invalid(format!("{ctx}: unknown index method `{word}` ({})", all.join(", ")))
            })?
        }
    };
    let include = match attr(&block.body, "include") {
        None => Vec::new(),
        Some(Expression::Array(items)) => items
            .iter()
            .map(|item| match item {
                Expression::String(s) => Ok(s.clone()),
                _ => single_ref(item, "column")
                    .ok_or_else(|| invalid(format!("{ctx}: `include` expects column.<name>"))),
            })
            .collect::<Result<Vec<_>>>()?,
        Some(_) => return Err(invalid(format!("{ctx}: `include` must be a list"))),
    };
    let predicate = attr(&block.body, "where").map(|e| sql_text(e, "where", &ctx)).transpose()?;
    let mut keys = keys;
    for k in &mut keys {
        k.normalize_nulls();
    }
    Ok(Index {
        name: name.to_string(),
        unique: bool_attr(&block.body, "unique", false, &ctx)?,
        keys,
        using,
        include,
        predicate,
        nulls_distinct: bool_attr(&block.body, "nulls_distinct", true, &ctx)?,
    })
}

/// One `key { column = column.x | expr = sql("...") ... }` block of an index.
fn parse_index_key(block: &Block, ctx: &str) -> Result<IndexKey> {
    if !block.labels.is_empty() {
        return Err(invalid(format!("{ctx}: `key` takes no label")));
    }
    check_attrs(&block.body, ctx, &["column", "expr", "desc", "nulls", "opclass", "collation", "prefix"])?;
    let mut key = match (attr(&block.body, "column"), attr(&block.body, "expr")) {
        (Some(_), Some(_)) => return Err(invalid(format!("{ctx}: use either `column` or `expr`, not both"))),
        (Some(Expression::String(s)), None) => IndexKey::on_column(s.clone()),
        (Some(e), None) => IndexKey::on_column(
            single_ref(e, "column")
                .ok_or_else(|| invalid(format!("{ctx}: `column` expects column.<name>")))?,
        ),
        (None, Some(e)) => IndexKey::on_expr(sql_text(e, "expr", ctx)?),
        (None, None) => return Err(invalid(format!("{ctx}: needs `column` or `expr`"))),
    };
    key.desc = bool_attr(&block.body, "desc", false, ctx)?;
    key.nulls = match attr(&block.body, "nulls") {
        None => None,
        Some(e) => match word(e).as_deref() {
            Some("first") => Some(NullsOrder::First),
            Some("last") => Some(NullsOrder::Last),
            _ => return Err(invalid(format!("{ctx}: `nulls` must be first or last"))),
        },
    };
    let text = |k: &str| -> Result<Option<String>> {
        match attr(&block.body, k) {
            None => Ok(None),
            Some(Expression::String(s)) if !s.is_empty() => Ok(Some(s.clone())),
            Some(_) => Err(invalid(format!("{ctx}: `{k}` must be a non-empty string"))),
        }
    };
    key.opclass = text("opclass")?;
    key.collation = text("collation")?;
    key.prefix = match attr(&block.body, "prefix") {
        None => None,
        Some(Expression::Number(n)) => match n.as_u64() {
            Some(v) if v > 0 && v <= u32::MAX as u64 => Some(v as u32),
            _ => return Err(invalid(format!("{ctx}: `prefix` must be a positive whole number"))),
        },
        Some(_) => return Err(invalid(format!("{ctx}: `prefix` must be a number"))),
    };
    Ok(key)
}

/// `sql("...")` or a plain string, for SQL text attributes.
fn sql_text(expr: &Expression, key: &str, ctx: &str) -> Result<String> {
    match expr {
        Expression::String(s) => Ok(s.clone()),
        Expression::FuncCall(call) if call.name.name.as_str() == "sql" => match call.args.as_slice() {
            [Expression::String(s)] => Ok(s.clone()),
            _ => Err(invalid(format!("{ctx}: sql() takes one string argument"))),
        },
        _ => Err(invalid(format!("{ctx}: `{key}` must be sql(\"...\") or a string"))),
    }
}

/// A bare word or string.
fn word(expr: &Expression) -> Option<String> {
    match expr {
        Expression::Variable(v) => Some(v.as_str().to_string()),
        Expression::String(s) => Some(s.clone()),
        _ => None,
    }
}

fn parse_check(block: &Block, table_ctx: &str) -> Result<Check> {
    let name = label(block)?;
    let ctx = format!("{table_ctx}, check {name}");
    check_attrs(&block.body, &ctx, &["expr", "enabled", "from", "until"])?;
    let expr = match attr(&block.body, "expr") {
        Some(Expression::String(s)) => s.clone(),
        Some(Expression::FuncCall(call)) if call.name.name.as_str() == "sql" => match call.args.as_slice() {
            [Expression::String(s)] => s.clone(),
            _ => return Err(invalid(format!("{ctx}: sql() takes one string argument"))),
        },
        Some(_) => return Err(invalid(format!("{ctx}: `expr` must be sql(\"...\") or a string"))),
        None => return Err(invalid(format!("{ctx}: missing `expr`"))),
    };
    Ok(Check { name, expr })
}

/// `ignore { tables = [...], columns = ["t.c"], ... }`: objects ruin leaves unmanaged. Several
/// blocks (in any files) add up.
fn parse_ignore(block: &Block, file: &str, into: &mut Ignore) -> Result<()> {
    let ctx = format!("{file}: ignore");
    if !block.labels.is_empty() {
        return Err(invalid(format!("{ctx}: the `ignore` block takes no label")));
    }
    if let Some(child) = block.body.blocks().next() {
        return Err(invalid(format!("{ctx}: unexpected block `{}`", child.identifier.as_str())));
    }
    let kinds: Vec<&str> = ObjectKind::ALL.iter().map(|k| k.attribute()).collect();
    check_attrs(&block.body, &ctx, &kinds)?;
    for kind in ObjectKind::ALL {
        for pattern in string_list_attr(&block.body, kind.attribute(), &ctx)? {
            if kind.is_child() && !pattern.contains('.') {
                return Err(invalid(format!(
                    "{ctx}: {} entry {pattern:?} must name its table too: \"<table>.{pattern}\" \
                     (a glob like \"*.{pattern}\" matches it on any table)",
                    kind.attribute()
                )));
            }
            let list = into.patterns_mut(kind);
            if !list.contains(&pattern) {
                list.push(pattern);
            }
        }
    }
    Ok(())
}

fn parse_foreign_key(block: &Block, table_ctx: &str) -> Result<ForeignKey> {
    let name = label(block)?;
    let ctx = format!("{table_ctx}, foreign_key {name}");
    check_attrs(
        &block.body,
        &ctx,
        &["columns", "references", "on_delete", "on_update", "enabled", "from", "until"],
    )?;
    let (ref_table, ref_columns) = reference_list(&block.body, &ctx)?;
    Ok(ForeignKey {
        name: Some(name),
        columns: column_list(&block.body, &ctx)?,
        ref_table,
        ref_columns,
        on_delete: parse_action(&block.body, "on_delete", &ctx)?,
        on_update: parse_action(&block.body, "on_update", &ctx)?,
    })
}

// ---------------------------------------------------------------------------------------------
// Dump
// ---------------------------------------------------------------------------------------------

/// Renders a schema as HCL that [`parse_str`] reads back to the same schema.
///
/// Names that are not HCL identifiers are written as quoted labels and, in references, with
/// index syntax: `table["Order Items"].column["ID"]`.
pub fn to_hcl(schema: &Schema) -> String {
    let mut out = String::new();
    for e in schema.enums.values() {
        let values: Vec<String> = e.values.iter().map(|v| quote(v)).collect();
        writeln!(out, "enum {} {{\n  values = [{}]\n}}\n", quote(&e.name), values.join(", ")).unwrap();
    }
    for (i, table) in schema.tables.values().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        writeln!(out, "table {} {{", quote(&table.name)).unwrap();
        let in_pk = |c: &str| table.primary_key.as_ref().is_some_and(|pk| pk.columns.iter().any(|p| p == c));
        for col in table.columns.values() {
            writeln!(out, "  column {} {{", quote(&col.name)).unwrap();
            writeln!(out, "    type = {}", type_to_hcl(&col.ty)).unwrap();
            // Identity and primary key columns are implicitly NOT NULL.
            if !col.nullable && !col.identity && !in_pk(&col.name) {
                out.push_str("    null = false\n");
            }
            if let Some(d) = &col.default {
                writeln!(out, "    default = {}", default_to_hcl(d)).unwrap();
            }
            if col.identity {
                out.push_str("    identity = true\n");
            }
            if let Some(g) = &col.generated {
                writeln!(out, "    generated = sql({})", quote(&g.expr)).unwrap();
                if !g.stored {
                    out.push_str("    virtual = true\n");
                }
            }
            out.push_str("  }\n");
        }
        if let Some(pk) = &table.primary_key {
            writeln!(out, "\n  primary_key {{\n    columns = {}\n  }}", column_refs(&pk.columns)).unwrap();
        }
        let blocks = table
            .indexes
            .values()
            .map(index_hcl)
            .chain(table.uniques.values().map(unique_hcl))
            .chain(table.checks.values().map(check_hcl))
            .chain(table.foreign_keys.iter().map(|fk| foreign_key_hcl(&table.name, fk)));
        for block in blocks {
            out.push('\n');
            out.push_str(&block);
        }
        out.push_str("}\n");
    }
    for view in schema.views.values() {
        if !out.is_empty() {
            out.push('\n');
        }
        writeln!(out, "view {} {{", quote(&view.name)).unwrap();
        out.push_str("  sql = <<-SQL\n");
        for line in view.sql.trim().replace("${", "$${").replace("%{", "%%{").lines() {
            writeln!(out, "    {}", line.trim_end()).unwrap();
        }
        out.push_str("  SQL\n");
        if !view.depends_on.is_empty() {
            let deps: Vec<String> = view
                .depends_on
                .iter()
                .map(|d| name_ref(if schema.views.contains_key(d) { "view" } else { "table" }, &[d]))
                .collect();
            writeln!(out, "  depends_on = [{}]", deps.join(", ")).unwrap();
        }
        out.push_str("}\n");
    }
    for vt in schema.virtual_tables.values() {
        if !out.is_empty() {
            out.push('\n');
        }
        writeln!(out, "virtual_table {} {{", quote(&vt.name)).unwrap();
        writeln!(out, "  using = {}", quote(&vt.module)).unwrap();
        writeln!(out, "  args  = {}", quote(&vt.arg_list().join(", "))).unwrap();
        out.push_str("}\n");
    }
    write_roles(&mut out, schema);
    write_ignore(&mut out, schema);
    out
}

/// The `role` and `grant` blocks of `schema` alone (for a file of their own).
pub fn roles_to_hcl(schema: &Schema) -> String {
    let mut out = String::new();
    write_roles(&mut out, schema);
    out
}

/// `role` blocks, then one `grant` block per role and set of privileges. Privileges on objects
/// the schema does not hold are left out.
fn write_roles(out: &mut String, schema: &Schema) {
    for role in schema.roles.values() {
        if !out.is_empty() {
            out.push('\n');
        }
        writeln!(out, "role {} {{\n  login = {}\n}}", quote(&role.name), role.login).unwrap();
        let mut by_privileges: BTreeMap<Vec<&str>, Vec<&str>> = BTreeMap::new();
        let mut objects: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for g in schema.grants.iter().filter(|g| g.role == role.name) {
            objects.entry(&g.object).or_default().push(&g.privilege);
        }
        for (object, mut privileges) in objects {
            if !schema.tables.contains_key(object) && !schema.views.contains_key(object) {
                continue;
            }
            let rank =
                |p: &&str| ruin_core::roles::PRIVILEGES.iter().position(|k| k == p).unwrap_or(usize::MAX);
            privileges.sort_by_key(rank);
            by_privileges.entry(privileges).or_default().push(object);
        }
        for (privileges, objects) in by_privileges {
            let privileges: Vec<String> = privileges.iter().map(|p| quote(p)).collect();
            let objects: Vec<String> = objects
                .iter()
                .map(|o| name_ref(if schema.views.contains_key(*o) { "view" } else { "table" }, &[o]))
                .collect();
            writeln!(
                out,
                "\ngrant {{\n  role       = {}\n  privileges = [{}]\n  on         = [{}]\n}}",
                name_ref("role", &[&role.name]),
                privileges.join(", "),
                objects.join(", ")
            )
            .unwrap();
        }
    }
}

/// `index "name" { ... }`, indented for a table body.
fn index_hcl(index: &Index) -> String {
    let mut out = format!("  index {} {{\n", quote(&index.name));
    let mut attrs: Vec<(&str, String)> = Vec::new();
    let plain_keys = index.keys.iter().all(|k| k.is_plain_column());
    if plain_keys {
        attrs.push(("columns", column_refs(&index.columns())));
    }
    if index.unique {
        attrs.push(("unique", "true".into()));
    }
    if !index.using.is_btree() {
        attrs.push(("using", index.using.keyword().into()));
    }
    if !index.include.is_empty() {
        attrs.push(("include", column_refs(&index.include)));
    }
    if let Some(p) = &index.predicate {
        attrs.push(("where", format!("sql({})", quote(p))));
    }
    if !index.nulls_distinct {
        attrs.push(("nulls_distinct", "false".into()));
    }
    let width = attrs.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    for (k, v) in &attrs {
        writeln!(out, "    {k:<width$} = {v}").unwrap();
    }
    if !plain_keys {
        for key in &index.keys {
            let mut kattrs: Vec<(&str, String)> = Vec::new();
            match &key.part {
                KeyPart::Column(c) => kattrs.push(("column", name_ref("column", &[c]))),
                KeyPart::Expr(e) => kattrs.push(("expr", format!("sql({})", quote(e)))),
            }
            if key.desc {
                kattrs.push(("desc", "true".into()));
            }
            if let Some(n) = key.nulls {
                kattrs.push(("nulls", n.keyword().into()));
            }
            if let Some(o) = &key.opclass {
                kattrs.push(("opclass", quote(o)));
            }
            if let Some(c) = &key.collation {
                kattrs.push(("collation", quote(c)));
            }
            if let Some(n) = key.prefix {
                kattrs.push(("prefix", n.to_string()));
            }
            if kattrs.len() == 1 {
                writeln!(out, "    key {{ {} = {} }}", kattrs[0].0, kattrs[0].1).unwrap();
            } else {
                let w = kattrs.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
                out.push_str("    key {\n");
                for (k, v) in &kattrs {
                    writeln!(out, "      {k:<w$} = {v}").unwrap();
                }
                out.push_str("    }\n");
            }
        }
    }
    out.push_str("  }\n");
    out
}

fn unique_hcl(unique: &Unique) -> String {
    format!("  unique {} {{\n    columns = {}\n  }}\n", quote(&unique.name), column_refs(&unique.columns))
}

fn check_hcl(check: &Check) -> String {
    format!("  check {} {{\n    expr = sql({})\n  }}\n", quote(&check.name), quote(&check.expr))
}

fn foreign_key_hcl(table: &str, fk: &ForeignKey) -> String {
    let mut out = format!("  foreign_key {} {{\n", quote(&fk.display_name(table)));
    writeln!(out, "    columns    = {}", column_refs(&fk.columns)).unwrap();
    writeln!(out, "    references = {}", references_hcl(fk)).unwrap();
    for (key, action) in [("on_delete", fk.on_delete), ("on_update", fk.on_update)] {
        if action != ReferentialAction::NoAction {
            writeln!(out, "    {key:<10} = {}", action_word(action)).unwrap();
        }
    }
    out.push_str("  }\n");
    out
}

/// `[table.orgs.column.id]`: what a foreign key references.
pub(crate) fn references_hcl(fk: &ForeignKey) -> String {
    let refs: Vec<_> =
        fk.ref_columns.iter().map(|c| name_ref("table", &[&fk.ref_table, "column", c])).collect();
    format!("[{}]", refs.join(", "))
}

/// The `ignore` block of a dump: every rule, each with a comment saying why when the database
/// says (what ruin could not model), then what is left unmanaged as a consequence.
fn write_ignore(out: &mut String, schema: &Schema) {
    if schema.ignore.is_empty() {
        return;
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(
        "# Objects ruin leaves unmanaged: it never creates, changes or drops them, and refuses plans\n\
         # that would drop them as a side effect. Most are things ruin does not model yet.\n",
    );
    out.push_str("ignore {\n");
    let mut first = true;
    for kind in ObjectKind::ALL {
        let patterns = schema.ignore.patterns(kind);
        if patterns.is_empty() {
            continue;
        }
        if !first {
            out.push('\n');
        }
        first = false;
        writeln!(out, "  {} = [", kind.attribute()).unwrap();
        for pattern in patterns {
            let reason = schema
                .unmanaged
                .iter()
                .find(|u| u.kind == kind && u.key() == *pattern)
                .and_then(|u| u.reason.as_deref());
            if let Some(reason) = reason {
                writeln!(out, "    # {}", reason.replace('\n', " ")).unwrap();
            }
            writeln!(out, "    {},", quote(pattern)).unwrap();
        }
        out.push_str("  ]\n");
    }
    out.push_str("}\n");
    let implied: Vec<String> = schema
        .unmanaged
        .iter()
        .filter(|u| !u.refused && u.reason.is_some() && !schema.ignore.matches(u.kind, &u.key()))
        .map(|u| format!("#   {u}"))
        .collect();
    if !implied.is_empty() {
        writeln!(out, "# Also unmanaged, as a consequence:\n{}", implied.join("\n")).unwrap();
    }
}

/// An HCL quoted string holding exactly `s`: escapes, plus `$${` and `%%{` so template
/// sequences stay literal. (Rust's `{:?}` is not HCL: it writes `\u{..}` and leaves `${` alone.)
pub(crate) fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '$' | '%' if chars.peek() == Some(&'{') => {
                out.push(c);
                out.push(c);
            }
            c if c.is_control() => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    write!(out, "\\u{unit:04x}").unwrap();
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A reference such as `table.users.column.id`. Names that are not HCL identifiers use index
/// syntax: `table["Order Items"].column["ID"]`.
fn name_ref(root: &str, names: &[&str]) -> String {
    let mut out = root.to_string();
    for name in names {
        if hcl_edit::Ident::try_new(*name).is_ok() {
            write!(out, ".{name}").unwrap();
        } else {
            write!(out, "[{}]", quote(name)).unwrap();
        }
    }
    out
}

fn type_to_hcl(ty: &LogicalType) -> String {
    match ty {
        LogicalType::Enum { name } => name_ref("enum", &[name]),
        LogicalType::Native(native) => format!("native({})", quote(native)),
        other => other.to_string(),
    }
}

fn column_refs(cols: &[String]) -> String {
    let refs: Vec<_> = cols.iter().map(|c| name_ref("column", &[c])).collect();
    format!("[{}]", refs.join(", "))
}

fn action_word(action: ReferentialAction) -> &'static str {
    match action {
        ReferentialAction::NoAction => "no_action",
        ReferentialAction::Restrict => "restrict",
        ReferentialAction::Cascade => "cascade",
        ReferentialAction::SetNull => "set_null",
        ReferentialAction::SetDefault => "set_default",
    }
}

fn default_to_hcl(sql: &str) -> String {
    let s = sql.trim();
    if is_number_literal(s) {
        return s.to_string();
    }
    match s.to_ascii_uppercase().as_str() {
        "TRUE" => return "true".into(),
        "FALSE" => return "false".into(),
        _ => {}
    }
    if let Some(inner) = s.strip_prefix('\'').and_then(|r| r.strip_suffix('\''))
        && !inner.replace("''", "").contains('\'')
    {
        return quote(&inner.replace("''", "'"));
    }
    format!("sql({})", quote(s))
}

/// A number HCL and SQL both read the same way: `-12`, `3.50`, `1e-3` (not `inf`, `.5`, `0x1f`).
pub(crate) fn is_number_literal(s: &str) -> bool {
    let s = s.strip_prefix('-').unwrap_or(s);
    let (mantissa, exponent) = match s.find(['e', 'E']) {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let digits = |d: &str| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit());
    let mantissa_ok = match mantissa.split_once('.') {
        Some((int, frac)) => digits(int) && digits(frac),
        None => digits(mantissa),
    };
    let exponent_ok = exponent.is_none_or(|e| digits(e.strip_prefix(['+', '-']).unwrap_or(e)));
    mantissa_ok && exponent_ok
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A lookup into a table the feature adds only later is checked against that table's
    /// declaration, so a missing unique key stops the feature leaving off now, not mid-feature.
    #[test]
    fn lookups_into_later_tables_are_checked_against_their_declaration() {
        let src = |key: &str| {
            format!(
                r#"
feature "f" {{ lifecycle = true }}
table "codes" {{
  from {{ feature = f.migrate }}
  column "id" {{ type = int }}
  column "code" {{ type = varchar(20) }}
  primary_key {{ columns = [column.id] }}
  {key}
}}
table "items" {{
  column "id" {{ type = int }}
  column "code" {{ type = varchar(20) }}
  column "code_id" {{
    type = int
    replaces {{
      column  = column.code
      feature = f
      using   = sql("(SELECT c.id FROM codes c WHERE c.code = items.code)")
    }}
  }}
  primary_key {{ columns = [column.id] }}
}}
"#
            )
        };
        let expand: FeatureOverrides = [("f".to_string(), "expand".to_string())].into_iter().collect();
        let refused = |key: &str| {
            parse_str_with(&src(key), &expand).unwrap().pairs.iter().find_map(|p| p.refuses_expand.clone())
        };
        let why = refused("").expect("no unique key on codes.code");
        assert!(why.contains("may match more than one row") && why.contains("(id)"), "{why}");
        assert_eq!(refused(r#"unique "codes_code_key" { columns = [column.code] }"#), None);
    }

    #[test]
    fn pairs_count_where_the_feature_retires_the_source() {
        let src = |sync: &str| {
            format!(
                r#"feature "f" {{ lifecycle = true }}
table "users" {{
  column "id" {{ type = int }}
  column "email" {{ type = text }}
  column "old_name" {{
    type  = text
    until = f
  }}
  column "email_lower" {{
    type = text
    from {{
      feature  = f
      backfill = sql("lower(email)")
    }}
  }}
  column "name" {{
    type = text
    from {{
      feature  = f
      backfill = sql("upper(old_name)")
      {sync}
    }}
  }}
  primary_key {{ columns = [column.id] }}
}}
"#
            )
        };
        // email stays, so email_lower loses nothing on a rollback; old_name goes with f.
        let loaded = parse_str_with(&src(""), &FeatureOverrides::new()).unwrap();
        let what: Vec<&str> = loaded.pairs.iter().map(|p| p.what.as_str()).collect();
        assert_eq!(what, ["sql(upper(old_name)) -> users.name"]);
        assert_eq!(loaded.pairs[0].sync, PairSync::None);
        let loaded = parse_str_with(&src("sync = \"forward\""), &FeatureOverrides::new()).unwrap();
        assert_eq!(loaded.pairs[0].sync, PairSync::Forward);
    }

    #[test]
    fn generated_columns_parse_and_write_back() {
        let src = r#"
table "lines" {
  column "price" { type = int }
  column "total" {
    type      = int
    generated = sql("price * 2")
  }
  column "half" {
    type      = int
    null      = false
    generated = "price / 2"
    virtual   = true
  }
}
"#;
        let schema = parse_str(src).unwrap();
        let t = &schema.tables["lines"];
        assert_eq!(t.columns["total"].generated, Some(Generated { expr: "price * 2".into(), stored: true }));
        assert_eq!(t.columns["half"].generated, Some(Generated { expr: "price / 2".into(), stored: false }));
        assert!(!t.columns["half"].nullable);
        let written = to_hcl(&schema);
        assert!(written.contains("generated = sql(\"price * 2\")\n  }"), "{written}");
        assert!(written.contains("generated = sql(\"price / 2\")\n    virtual = true\n"), "{written}");
        assert_eq!(parse_str(&written).unwrap(), schema);

        let err = parse_str("table \"t\" {\n  column \"a\" {\n    type = int\n    virtual = true\n  }\n}\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("`virtual` is for generated columns"), "{err}");
    }

    const BLOG: &str = r#"
table "users" {
  column "id" {
    type     = bigint
    identity = true
  }
  column "email" {
    type = varchar(255)
    null = false
  }
  column "status" {
    type    = text
    default = "active"
  }
  column "balance" {
    type    = decimal(10, 2)
    default = 0
  }
  column "created_at" {
    type    = timestamp
    default = sql("CURRENT_TIMESTAMP")
  }

  primary_key { columns = [column.id] }

  index "users_email_uq" {
    columns = [column.email]
    unique  = true
  }
}

table "posts" {
  column "id"      { type = bigint }
  column "user_id" { type = bigint }
  column "meta"    { type = native("citext") }
  column "status" {
    type    = enum.post_status
    default = "draft"
  }

  primary_key { columns = [column.id] }

  foreign_key "posts_user_fk" {
    columns    = [column.user_id]
    references = [table.users.column.id]
    on_delete  = cascade
  }

  check "posts_id_positive" {
    expr = sql("id > 0")
  }

  unique "posts_user_meta_key" {
    columns = [column.user_id, column.meta]
  }
}

enum "post_status" {
  values = ["draft", "published"]
}

view "user_posts" {
  sql = <<-SQL
    SELECT u.email, p.id
    FROM users u
    JOIN posts p ON p.user_id = u.id
  SQL
  depends_on = [table.users, table.posts]
}
"#;

    #[test]
    fn parses_blog_schema() {
        let schema = parse_str(BLOG).unwrap();
        let users = &schema.tables["users"];
        assert_eq!(users.columns["id"].ty, LogicalType::Int { bits: 64 });
        assert!(users.columns["id"].identity);
        assert_eq!(users.columns["email"].ty, LogicalType::Varchar { len: Some(255) });
        assert!(!users.columns["email"].nullable);
        assert_eq!(users.columns["status"].default.as_deref(), Some("'active'"));
        assert_eq!(users.columns["created_at"].default.as_deref(), Some("CURRENT_TIMESTAMP"));
        assert!(users.indexes["users_email_uq"].unique);

        let posts = &schema.tables["posts"];
        assert_eq!(posts.columns["meta"].ty, LogicalType::Native("citext".into()));
        let fk = &posts.foreign_keys[0];
        assert_eq!(fk.ref_table, "users");
        assert_eq!(fk.ref_columns, vec!["id"]);
        assert_eq!(fk.on_delete, ReferentialAction::Cascade);
        assert_eq!(posts.checks["posts_id_positive"].expr, "id > 0");
        assert_eq!(posts.uniques["posts_user_meta_key"].columns, ["user_id", "meta"]);
        assert_eq!(posts.columns["status"].ty, LogicalType::Enum { name: "post_status".into() });
        assert_eq!(schema.enums["post_status"].values, ["draft", "published"]);
        let view = &schema.views["user_posts"];
        assert_eq!(view.sql, "SELECT u.email, p.id\nFROM users u\nJOIN posts p ON p.user_id = u.id\n");
        assert_eq!(view.depends_on, ["users", "posts"]);
        schema.validate().unwrap();
    }

    #[test]
    fn dump_round_trips() {
        let schema = parse_str(BLOG).unwrap();
        let dumped = to_hcl(&schema);
        let reparsed = parse_str(&dumped).unwrap_or_else(|e| panic!("{e}\n---\n{dumped}"));
        assert_eq!(schema, reparsed, "\n{dumped}");
    }

    #[test]
    fn rejects_typos() {
        let err = parse_str("table \"t\" {\n  column \"a\" { tpye = int }\n}").unwrap_err();
        assert!(err.to_string().contains("unknown attribute `tpye`"), "{err}");
        let err = parse_str("table \"t\" {\n  column \"a\" { type = intt }\n}").unwrap_err();
        assert!(err.to_string().contains("unknown type `intt`"), "{err}");
        // An attribute inside a nested block names that block, not just the table.
        let err = parse_str(
            "table \"t\" {\n  column \"id\" { type = int }\n  primary_key {\n    columns = [column.id]\n    until = f\n  }\n}",
        )
        .unwrap_err();
        assert!(err.to_string().contains("table t, primary_key: unknown attribute `until`"), "{err}");
    }

    const FLAGGED: &str = r#"
feature "billing_v2" { default = false }
feature "audit" { default = true }

table "users" {
  column "id" { type = bigint }
  column "plan_tier" {
    type    = text
    enabled = feature.billing_v2
  }
  column "legacy_plan" {
    type    = text
    enabled = !feature.billing_v2
  }
  column "audited_at" {
    type    = timestamp
    enabled = feature.audit && feature.billing_v2
  }

  index "users_tier_idx" {
    columns = [column.plan_tier]
    enabled = feature.billing_v2
  }
}

table "invoices" {
  enabled = feature.billing_v2
  column "id" { type = bigint }
}
"#;

    fn flags(pairs: &[(&str, &str)]) -> FeatureOverrides {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn flags_default_off() {
        let loaded = parse_str_with(FLAGGED, &FeatureOverrides::new()).unwrap();
        let users = &loaded.schema.tables["users"];
        assert!(!loaded.schema.tables.contains_key("invoices"));
        assert!(users.columns.contains_key("legacy_plan"));
        assert!(!users.columns.contains_key("plan_tier"));
        assert!(!users.columns.contains_key("audited_at"));
        assert!(users.indexes.is_empty());
        assert_eq!(loaded.features["audit"], FeatureValue::Flag(true));
        assert_eq!(loaded.features["billing_v2"], FeatureValue::Flag(false));
    }

    #[test]
    fn flags_override_on() {
        let loaded = parse_str_with(FLAGGED, &flags(&[("billing_v2", "on")])).unwrap();
        let users = &loaded.schema.tables["users"];
        assert!(loaded.schema.tables.contains_key("invoices"));
        assert!(users.columns.contains_key("plan_tier"));
        assert!(users.columns.contains_key("audited_at"));
        assert!(!users.columns.contains_key("legacy_plan"));
        assert!(users.indexes.contains_key("users_tier_idx"));
    }

    #[test]
    fn unknown_flags_are_errors() {
        let err = parse_str_with(FLAGGED, &flags(&[("nope", "on")])).unwrap_err();
        assert!(err.to_string().contains("unknown feature `nope`"), "{err}");

        let src = "table \"t\" {\n  enabled = feature.missing\n  column \"a\" { type = int }\n}";
        let err = parse_str(src).unwrap_err();
        assert!(err.to_string().contains("unknown feature `missing`"), "{err}");
    }

    #[test]
    fn references_to_disabled_elements_explain_why() {
        let src = r#"
feature "billing_v2" {}

table "invoices" {
  enabled = feature.billing_v2
  column "id" { type = bigint }
}

table "payments" {
  column "invoice_id" { type = bigint }
  foreign_key "payments_invoice_fk" {
    columns    = [column.invoice_id]
    references = [table.invoices.column.id]
  }
}
"#;
        let err = parse_str(src).unwrap_err().to_string();
        assert!(err.contains("referenced table `invoices` is disabled (billing_v2=off)"), "{err}");
    }

    #[test]
    fn parses_cli_flags() {
        assert_eq!(parse_flag("billing_v2=on").unwrap(), ("billing_v2".into(), "on".into()));
        assert_eq!(parse_flag("email_rename=migrate").unwrap(), ("email_rename".into(), "migrate".into()));
        assert!(parse_flag("x").is_err());
        let err = parse_str_with(FLAGGED, &flags(&[("billing_v2", "maybe")])).unwrap_err();
        assert!(err.to_string().contains("expected on or off"), "{err}");
    }

    const LIFECYCLE: &str = r#"
feature "email_rename" { lifecycle = true }
feature "audit" { default = true }

table "users" {
  column "id" { type = int }
  column "email" {
    type  = text
    null  = false
    until = email_rename
  }
  column "email_address" {
    type = text
    null = false
    from {
      feature  = email_rename.expand
      backfill = column.email
    }
  }

  primary_key { columns = [column.id] }

  unique "users_email_key" { columns = [column.email] }
  unique "users_email_address_key" { columns = [column.email_address] }
  check "email_address_has_at" {
    expr = sql("email_address LIKE '%@%'")
  }
}
"#;

    fn at(stage: &str) -> Loaded {
        parse_str_with(LIFECYCLE, &flags(&[("email_rename", stage)]))
            .unwrap_or_else(|e| panic!("{stage}: {e}"))
    }

    #[test]
    fn lifecycle_off_has_only_the_old_shape() {
        let loaded = at("off");
        let users = &loaded.schema.tables["users"];
        assert!(!users.columns["email"].nullable);
        assert!(!users.columns.contains_key("email_address"));
        assert!(users.uniques.contains_key("users_email_key"));
        // Constraints on a column absent at this stage follow it out.
        assert!(!users.uniques.contains_key("users_email_address_key"));
        assert!(!users.checks.contains_key("email_address_has_at"));
        assert!(loaded.backfills.is_empty());
        assert_eq!(loaded.stages["email_rename"], ruin_core::lifecycle::Stage::Off);
    }

    #[test]
    fn lifecycle_expand_has_both_with_not_null_relaxed_and_constraints_enforced() {
        let loaded = at("expand");
        let users = &loaded.schema.tables["users"];
        assert!(users.columns["email"].nullable, "old column relaxed: the new app stops writing it");
        assert!(users.columns["email_address"].nullable, "new column relaxed: rows are not filled yet");
        assert!(users.uniques.contains_key("users_email_key"));
        assert!(users.uniques.contains_key("users_email_address_key"));
        assert!(users.checks.contains_key("email_address_has_at"));
        assert_eq!(
            loaded.backfills,
            [Backfill {
                feature: "email_rename".into(),
                table: "users".into(),
                column: "email_address".into(),
                source: BackfillSource::Column("email".into()),
                batch_size: None,
                across: None,
                synced: false,
                group: Vec::new(),
            }]
        );
        let constraint =
            Element::Constraint { table: "users".into(), name: "users_email_address_key".into() };
        assert!(loaded.bindings.iter().any(|b| b.feature == "email_rename" && b.element == constraint));
    }

    #[test]
    fn lifecycle_contract_has_only_the_new_shape_tightened() {
        let loaded = at("contract");
        let users = &loaded.schema.tables["users"];
        assert!(!users.columns.contains_key("email"));
        assert!(!users.uniques.contains_key("users_email_key"));
        assert!(!users.columns["email_address"].nullable);
        assert!(users.uniques.contains_key("users_email_address_key"));
        // The removed column is still bound, so its drop can be labelled.
        let column = Element::Column { table: "users".into(), column: "email".into() };
        assert!(loaded.bindings.iter().any(|b| b.element == column));
    }

    #[test]
    fn plain_flags_and_lifecycle_flags_do_not_mix() {
        let lifecycle_with_enabled =
            LIFECYCLE.replace("until = email_rename", "enabled = feature.email_rename");
        let err = parse_str(&lifecycle_with_enabled).unwrap_err().to_string();
        assert!(err.contains("is a lifecycle feature"), "{err}");

        let flag_with_from = LIFECYCLE.replace("until = email_rename", "until = audit");
        let err = parse_str(&flag_with_from).unwrap_err().to_string();
        assert!(err.contains("is an on/off feature"), "{err}");

        let err = parse_str_with(LIFECYCLE, &flags(&[("email_rename", "on")])).unwrap_err().to_string();
        assert!(err.contains("lifecycle feature"), "{err}");

        let bad_stage = LIFECYCLE.replace("until = email_rename", "until = email_rename.off");
        assert!(parse_str(&bad_stage).is_err());
    }

    #[test]
    fn from_is_a_block_and_until_an_attribute() {
        let from_attr = LIFECYCLE.replace("until = email_rename", "from = email_rename.migrate");
        let err = parse_str(&from_attr).unwrap_err().to_string();
        assert!(err.contains("`from` is a block: from { feature = email_rename.migrate }"), "{err}");

        let until_block = LIFECYCLE.replace("until = email_rename", "until { feature = email_rename }");
        let err = parse_str(&until_block).unwrap_err().to_string();
        assert!(err.contains("`until` is an attribute"), "{err}");

        let via = REPLACES.replace("feature = email_rename", "via = email_rename");
        let err = parse_str(&via).unwrap_err().to_string();
        assert!(err.contains("unknown attribute `via`"), "{err}");
    }

    fn synced(extra: &str) -> String {
        LIFECYCLE.replace("backfill = column.email", &format!("backfill = column.email\n      {extra}"))
    }

    #[test]
    fn sync_builds_two_way_triggers_during_the_migration_only() {
        let src = synced("sync     = \"bidirectional\"");
        let expand = parse_str_with(&src, &flags(&[("email_rename", "expand")])).unwrap();
        let sync = expand.schema.syncs.values().next().expect("sync trigger at expand");
        assert_eq!((sync.table.as_str(), sync.column.as_str()), ("users", "email_address"));
        assert_eq!(sync.source, Some(BackfillSource::Column("email".into())));
        let reverse = sync.reverse.as_ref().expect("column copies sync back automatically");
        assert_eq!(reverse.column, "email");
        assert_eq!(sync.key, ["id"]);

        for stage in ["off", "contract"] {
            let loaded = parse_str_with(&src, &flags(&[("email_rename", stage)])).unwrap();
            assert!(loaded.schema.syncs.is_empty(), "no triggers at {stage}");
        }
    }

    #[test]
    fn sync_rules() {
        let at_expand = |src: &str| parse_str_with(src, &flags(&[("email_rename", "expand")]));

        let forward = at_expand(&synced("sync     = \"forward\"")).unwrap();
        assert!(forward.schema.syncs.values().next().unwrap().reverse.is_none(), "forward never writes back");

        let sql_backfill = LIFECYCLE.replace(
            "backfill = column.email",
            "backfill = sql(\"lower(email)\")\n      sync     = \"bidirectional\"",
        );
        let err = at_expand(&sql_backfill).unwrap_err().to_string();
        assert!(err.contains("needs reverse"), "{err}");
        let with_reverse = sql_backfill.replace(
            "sync     = \"bidirectional\"",
            "sync     = \"bidirectional\"\n      reverse  = sql(\"email_address\")",
        );
        let rev =
            at_expand(&with_reverse).unwrap().schema.syncs.into_values().next().unwrap().reverse.unwrap();
        assert_eq!(rev.column, "email", "reverse writes the column the backfill reads");

        let err = at_expand(&synced("sync     = true")).unwrap_err().to_string();
        assert!(err.contains("must be \"bidirectional\""), "{err}");
        let err = at_expand(&synced("sync     = \"forward\"\n      reverse  = sql(\"x\")"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("only applies with sync = \"bidirectional\""), "{err}");
        let err = at_expand(&synced("sync     = \"bidirectional\"\n      reverse  = sql(\"x\")"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("automatic for column backfills"), "{err}");
        let no_backfill = LIFECYCLE.replace("backfill = column.email", "sync     = \"bidirectional\"");
        let err = at_expand(&no_backfill).unwrap_err().to_string();
        assert!(err.contains("`sync` needs `backfill`"), "{err}");
    }

    fn with_view(sql: &str) -> String {
        format!("{LIFECYCLE}\nview \"user_emails\" {{\n  sql = \"{sql}\"\n}}\n")
    }

    #[test]
    fn views_switch_to_the_column_that_exists() {
        let at = |src: &str, stage| parse_str_with(src, &flags(&[("email_rename", stage)])).unwrap();

        // Written against the old column: unchanged until contract, then switched, keeping its
        // output name.
        let old = with_view("SELECT id, email FROM users");
        assert_eq!(at(&old, "migrate").schema.views["user_emails"].sql, "SELECT id, email FROM users");
        let contract = at(&old, "contract");
        assert_eq!(contract.schema.views["user_emails"].sql, "SELECT id, email_address AS email FROM users");
        let view = Element::View { view: "user_emails".into() };
        assert!(contract.bindings.iter().any(|b| b.feature == "email_rename" && b.element == view));

        // Written against the new column: reads the old one before it exists.
        let new = with_view("SELECT id, email_address FROM users");
        assert_eq!(
            at(&new, "off").schema.views["user_emails"].sql,
            "SELECT id, email AS email_address FROM users"
        );
        assert_eq!(at(&new, "expand").schema.views["user_emails"].sql, "SELECT id, email_address FROM users");
    }

    const USING: &str = r#"
feature "f" { lifecycle = true }
table "statuses" {
  column "id" { type = int }
  column "code" { type = text }
  primary_key { columns = [column.id] }
}
table "items" {
  column "id" { type = int }
  column "cents" { type = int }
  column "price" {
    type = decimal(10,2)
    replaces {
      column  = column.cents
      feature = f
      using   = sql("cents / 100.0")
      reverse = sql("CAST(price * 100 AS integer)")
    }
  }
  column "status_id" { type = int }
  column "status" {
    type = text
    replaces {
      column  = column.status_id
      feature = f
      using   = sql("(SELECT s.code FROM statuses s WHERE s.id = status_id)")
    }
  }
  primary_key { columns = [column.id] }
}
"#;

    fn using_view(sql: &str) -> String {
        format!("{USING}\nview \"v\" {{\n  sql = \"{sql}\"\n}}\n")
    }

    #[test]
    fn views_read_a_cast_using_before_the_column_exists() {
        let at = |src: &str, stage| parse_str_with(src, &flags(&[("f", stage)])).unwrap();
        let src =
            using_view("SELECT i.id, i.price, i.status FROM items i WHERE i.price > 1 ORDER BY i.status");
        let off = at(&src, "off");
        let view = &off.schema.views["v"];
        assert_eq!(
            view.sql,
            "SELECT i.id, CAST((i.cents / 100.0) AS ruin_cast_0) AS price, \
             CAST(((SELECT s.code FROM statuses s WHERE s.id = i.status_id)) AS ruin_cast_1) AS status FROM items i \
             WHERE CAST((i.cents / 100.0) AS ruin_cast_2) > 1 ORDER BY CAST(((SELECT s.code FROM statuses s \
             WHERE s.id = i.status_id)) AS ruin_cast_3)"
        );
        assert_eq!(view.casts.len(), 4);
        assert_eq!(view.casts[0].ty, LogicalType::Decimal { precision: Some(10), scale: Some(2) });
        assert_eq!(
            (view.casts[0].column.as_str(), view.casts[0].reads.as_slice()),
            ("price", &["cents".to_string()][..])
        );
        assert_eq!(view.casts[1].reads, ["status_id"]);
        assert_eq!(
            ruin_core::views::rendered_sql(view, &|e, ty, c| Some(ruin_core::views::collated_cast(
                e,
                &ty.to_string(),
                ty,
                c
            )))
            .unwrap(),
            "SELECT i.id, CAST((i.cents / 100.0) AS DECIMAL(10,2)) AS price, \
             CAST(((SELECT s.code FROM statuses s WHERE s.id = i.status_id)) AS TEXT) COLLATE \"default\" AS status FROM items i \
             WHERE CAST((i.cents / 100.0) AS DECIMAL(10,2)) > 1 ORDER BY CAST(((SELECT s.code FROM statuses s \
             WHERE s.id = i.status_id)) AS TEXT) COLLATE \"default\""
        );
        assert!(
            off.bindings.iter().any(|b| b.feature == "f" && b.element == Element::View { view: "v".into() })
        );
        // Read-only while derived: just the column on Postgres, the whole view on MySQL with a
        // subquery.
        let warned = |column: &str| {
            off.warnings.iter().find(|w| w.starts_with(&format!("view v: {column} is read-only")))
        };
        let price = warned("price").expect("warned");
        assert!(price.contains("until f reaches expand") && price.contains("items.{cents}"), "{price}");
        assert!(price.contains("on postgres and mysql") && !price.contains("whole view"), "{price}");
        assert!(warned("status").expect("warned").contains("on mysql the whole view"));
        // Unqualified, through the table's own name.
        let plain = at(&using_view("SELECT id, price FROM items"), "off");
        assert_eq!(
            plain.schema.views["v"].sql,
            "SELECT id, CAST((items.cents / 100.0) AS ruin_cast_0) AS price FROM items"
        );
        // From expand on, as written.
        let expand = at(&src, "expand");
        assert_eq!(
            expand.schema.views["v"].sql,
            src.lines().find_map(|l| l.strip_prefix("  sql = \"")).unwrap().trim_end_matches('"')
        );
        assert!(expand.schema.views["v"].casts.is_empty());
        assert!(!expand.warnings.iter().any(|w| w.contains("read-only")), "{:?}", expand.warnings);
    }

    #[test]
    fn old_form_views_read_the_cast_reverse_after_contract() {
        let at = |src: &str, stage| parse_str_with(src, &flags(&[("f", stage)]));
        let src = using_view("SELECT id, cents FROM items");
        assert_eq!(at(&src, "migrate").unwrap().schema.views["v"].sql, "SELECT id, cents FROM items");
        let contract = at(&src, "contract").unwrap();
        let view = &contract.schema.views["v"];
        assert_eq!(
            ruin_core::views::rendered_sql(view, &|e, ty, c| Some(ruin_core::views::collated_cast(
                e,
                &ty.to_string(),
                ty,
                c
            )))
            .unwrap(),
            "SELECT id, CAST((CAST(items.price * 100 AS INTEGER)) AS INT) AS cents FROM items"
        );
        let w =
            contract.warnings.iter().find(|w| w.starts_with("view v: cents is read-only")).expect("warned");
        assert!(
            w.contains("from f's contract on") && w.contains("write the view against items.price"),
            "{w}"
        );

        // No `reverse`: nothing to derive the old value from.
        let err = at(&using_view("SELECT id, status_id FROM items"), "contract").unwrap_err().to_string();
        assert!(
            err.contains(
                "view v: reads items.status_id, which is absent at this stage: items.status replaces it \
                          with `using` and no `reverse`"
            ),
            "{err}"
        );
    }

    #[test]
    fn lookup_aliases_dont_capture_the_view_qualifier() {
        // The view reads items as `s`, which the lookup also uses for statuses.
        let src = using_view("SELECT s.id, s.status FROM items s");
        let off = parse_str_with(&src, &flags(&[("f", "off")])).unwrap();
        assert_eq!(
            off.schema.views["v"].sql,
            "SELECT s.id, CAST(((SELECT _ruin_s.code FROM statuses _ruin_s WHERE _ruin_s.id = s.status_id)) AS \
             ruin_cast_0) AS status FROM items s"
        );
    }

    #[test]
    fn lookup_aliases_get_a_name_the_expression_doesnt_use() {
        let src = using_view("SELECT s.id, s.status FROM items s")
            .replace(
                "SELECT s.code FROM statuses s WHERE s.id = status_id",
                "SELECT _ruin_s FROM statuses s WHERE s.id = status_id",
            )
            .replace(
                "  column \"code\" { type = text }",
                "  column \"code\" { type = text }\n  column \"_ruin_s\" { type = text }",
            );
        let off = parse_str_with(&src, &flags(&[("f", "off")])).unwrap();
        assert!(
            off.schema.views["v"]
                .sql
                .contains("(SELECT _ruin_s FROM statuses _ruin_s_1 WHERE _ruin_s_1.id = s.status_id)"),
            "{}",
            off.schema.views["v"].sql
        );
    }

    #[test]
    fn read_only_warnings_only_for_derived_output() {
        let at = |src: &str, stage| parse_str_with(src, &flags(&[("f", stage)])).unwrap();
        // Only filtered on: writable, no warning.
        let filtered = at(&using_view("SELECT id, cents FROM items WHERE price > 1"), "off");
        assert!(!filtered.warnings.iter().any(|w| w.contains("read-only")), "{:?}", filtered.warnings);
        // A `reverse` that is just a column of the old one's type: read as that column.
        let src = using_view("SELECT id, cents FROM items")
            .replace("CAST(price * 100 AS integer)", "cents_copy")
            .replace(
                "  column \"status_id\"",
                "  column \"cents_copy\" { type = int }\n  column \"status_id\"",
            );
        let contract = at(&src, "contract");
        assert_eq!(contract.schema.views["v"].sql, "SELECT id, cents_copy AS cents FROM items");
        assert!(contract.schema.views["v"].casts.is_empty());
        assert!(!contract.warnings.iter().any(|w| w.contains("read-only")), "{:?}", contract.warnings);
    }

    #[test]
    fn copies_of_another_type_read_the_bare_column() {
        let src = with_view("SELECT id, email_address FROM users").replacen(
            "    type = text",
            "    type = varchar(50)",
            1,
        );
        let off = parse_str_with(&src, &flags(&[("email_rename", "off")])).unwrap();
        let view = &off.schema.views["user_emails"];
        assert_eq!(view.sql, "SELECT id, email AS email_address FROM users");
        assert!(view.casts.is_empty());
        assert!(!off.warnings.iter().any(|w| w.contains("read-only")), "{:?}", off.warnings);
    }

    #[test]
    fn views_reading_absent_relations_are_errors() {
        let src = format!(
            "{REPLACED}\nview \"a\" {{\n  sql   = \"SELECT id FROM users\"\n  until = f\n}}\n\
             view \"b\" {{\n  sql = \"SELECT id FROM a\"\n}}\n"
        );
        parse_str_with(&src, &flags(&[("f", "migrate")])).unwrap();
        let err = parse_str_with(&src, &flags(&[("f", "contract")])).unwrap_err().to_string();
        assert!(err.contains("view b: reads a, which is absent at this stage"), "{err}");
        // A CTE of that name, or another schema's table: not it.
        for sql in ["WITH a AS (SELECT id FROM users) SELECT id FROM a", "SELECT id FROM archive.a"] {
            let src = src.replace("SELECT id FROM a", sql);
            parse_str_with(&src, &flags(&[("f", "contract")])).unwrap();
        }
    }

    #[test]
    fn final_shape_aliases_read_as_the_view_was_before() {
        // `email_address AS email` at off is `email`: the view the database already has.
        let src = with_view("SELECT id, email_address AS email FROM users");
        let off = parse_str_with(&src, &flags(&[("email_rename", "off")])).unwrap();
        assert_eq!(off.schema.views["user_emails"].sql, "SELECT id, email FROM users");
        let src = with_view("SELECT u.id, u.email_address AS mail FROM users u");
        let off = parse_str_with(&src, &flags(&[("email_rename", "off")])).unwrap();
        assert_eq!(off.schema.views["user_emails"].sql, "SELECT u.id, u.email AS mail FROM users u");
    }

    #[test]
    fn views_reading_a_column_with_no_replacement_are_errors() {
        // A sql() backfill is not a plain copy, so there is nothing to switch to.
        let src = with_view("SELECT id, email FROM users")
            .replace("backfill = column.email", "backfill = sql(\"lower(email)\")");
        let err = parse_str_with(&src, &flags(&[("email_rename", "contract")])).unwrap_err().to_string();
        assert!(err.contains("view user_emails: reads users.email"), "{err}");
    }

    #[test]
    fn primary_key_on_a_replacing_column_names_the_lifecycle() {
        let src = REPLACES.replace("columns = [column.id]", "columns = [column.email_address]");
        let err = parse_str_with(&src, &flags(&[("email_rename", "off")])).unwrap_err().to_string();
        assert!(
            err.contains(
                "table users, primary_key: column `email_address` does not exist at this stage: it `replaces` \
                 `email`, so it only exists from email_rename's expand stage (now off)"
            ),
            "{err}"
        );
        let src = REPLACES.replace("columns = [column.id]", "columns = [column.email]");
        let err = parse_str_with(&src, &flags(&[("email_rename", "contract")])).unwrap_err().to_string();
        assert!(
            err.contains("`email_address` `replaces` it, so it is dropped at email_rename's contract"),
            "{err}"
        );
    }

    const REPLACES: &str = r#"
feature "email_rename" { lifecycle = true }

table "users" {
  column "id" { type = int }
  column "email_address" {
    type = text
    null = false
    replaces {
      column  = column.email
      feature = email_rename
    }
  }

  primary_key { columns = [column.id] }
}
"#;

    #[test]
    fn replaces_expands_to_a_full_lifecycle_rename() {
        let at = |stage| parse_str_with(REPLACES, &flags(&[("email_rename", stage)])).unwrap();

        let off = at("off");
        let users = &off.schema.tables["users"];
        assert_eq!(
            users.columns.keys().collect::<Vec<_>>(),
            ["id", "email"],
            "old column made from the new one"
        );
        assert!(!users.columns["email"].nullable);

        let expand = at("expand");
        let users = &expand.schema.tables["users"];
        assert!(users.columns["email"].nullable && users.columns["email_address"].nullable);
        assert_eq!(expand.backfills[0].source, BackfillSource::Column("email".into()));
        let sync = expand.schema.syncs.values().next().expect("plain copies sync both ways by default");
        assert!(sync.reverse.is_some());

        let contract = at("contract");
        let users = &contract.schema.tables["users"];
        assert_eq!(users.columns.keys().collect::<Vec<_>>(), ["id", "email_address"]);
        assert!(!users.columns["email_address"].nullable);
    }

    #[test]
    fn replaces_with_a_transform_needs_the_old_column_declared() {
        let using = REPLACES.replace(
            "feature = email_rename",
            "feature = email_rename\n      using   = sql(\"lower(email)\")",
        );
        let err = parse_str_with(&using, &flags(&[("email_rename", "expand")])).unwrap_err().to_string();
        assert!(err.contains("declare column `email`"), "{err}");

        let declared = using.replace(
            "  column \"email_address\" {",
            "  column \"email\" {\n    type = text\n    null = false\n  }\n  column \"email_address\" {",
        );
        let expand = parse_str_with(&declared, &flags(&[("email_rename", "expand")])).unwrap();
        let sync = expand.schema.syncs.values().next().unwrap();
        assert!(sync.reverse.is_none(), "a transform without `reverse` syncs forward only");
        assert!(
            expand.schema.tables["users"].columns["email"].nullable,
            "declared old column is replaced at contract"
        );
        let contract = parse_str_with(&declared, &flags(&[("email_rename", "contract")])).unwrap();
        assert!(!contract.schema.tables["users"].columns.contains_key("email"));
    }

    const TIGHTEN: &str = r#"
feature "status_required" { lifecycle = true }

table "posts" {
  column "id" { type = int }
  column "status" {
    type = text
    null = false
    tighten {
      feature = status_required
      fill    = "draft"
    }
  }

  primary_key { columns = [column.id] }
}
"#;

    #[test]
    fn tighten_fills_then_adds_not_null_at_contract() {
        let at = |stage| parse_str_with(TIGHTEN, &flags(&[("status_required", stage)])).unwrap();
        assert!(at("off").schema.tables["posts"].columns["status"].nullable);
        let expand = at("expand");
        assert!(expand.schema.tables["posts"].columns["status"].nullable);
        assert_eq!(expand.backfills[0].source, BackfillSource::Sql("'draft'".into()));
        let contract = at("contract");
        assert!(!contract.schema.tables["posts"].columns["status"].nullable);
        let column = Element::Column { table: "posts".into(), column: "status".into() };
        assert!(contract.bindings.iter().any(|b| b.feature == "status_required" && b.element == column));
    }

    /// Names that are not HCL identifiers, or that HCL treats specially, everywhere a name can go.
    #[test]
    fn dump_round_trips_awkward_names() {
        let names = [
            "Order Items",
            "my.users",
            "we\"ird `t` it's",
            "back\\slash",
            "null",
            "true",
            "for",
            "select",
            "1st",
            "名前",
            "café",
            "a-b",
            "${x}",
            "%{y}",
            "tab\there",
            "line\nbreak",
            "bell\u{7}",
        ];
        let mut schema = Schema::default();
        for name in names {
            let e = format!("e {name}");
            schema.enums.insert(e.clone(), Enum::new(e, vec![name.into(), "plain".into()]));
        }
        for (i, name) in names.iter().enumerate() {
            let mut table = Table::new(*name);
            let mut id = Column::new(*name, LogicalType::Int { bits: 32 });
            id.nullable = false;
            table.columns.insert(name.to_string(), id);
            let mut other = Column::new(format!("{name}.x"), LogicalType::Enum { name: format!("e {name}") });
            other.default = Some(format!("'{}'", name.replace('\'', "''")));
            table.columns.insert(other.name.clone(), other);
            let native = Column::new("n", LogicalType::Native(format!("{name}(1)")));
            table.columns.insert("n".into(), native);
            table.primary_key = Some(PrimaryKey { columns: vec![name.to_string()] });
            let cols = vec![name.to_string(), format!("{name}.x")];
            let (i_name, u_name, c_name) = (format!("i {name}"), format!("u {name}"), format!("c {name}"));
            table.indexes.insert(i_name.clone(), Index::on_columns(i_name, cols.clone(), true));
            table.uniques.insert(u_name.clone(), Unique { name: u_name, columns: cols });
            table.checks.insert(c_name.clone(), Check { name: c_name, expr: format!("\"{name}\" > 0") });
            if i > 0 {
                let target = names[i - 1];
                table.foreign_keys.push(ForeignKey {
                    name: Some(format!("fk {name}")),
                    columns: vec![name.to_string()],
                    ref_table: target.into(),
                    ref_columns: vec![target.into()],
                    on_delete: ReferentialAction::Cascade,
                    on_update: ReferentialAction::NoAction,
                });
            }
            schema.tables.insert(name.to_string(), table);
            let v = format!("v {name}");
            schema.views.insert(v.clone(), View::new(v, "SELECT 1\n", vec![name.to_string()]));
        }
        let dumped = to_hcl(&schema);
        let mut reparsed = parse_str(&dumped).unwrap_or_else(|e| panic!("{e}\n---\n{dumped}"));
        reparsed.normalize(); // primary key columns are written without `null = false`
        assert_eq!(schema, reparsed, "\n{dumped}");
        assert!(dumped.contains(r#"references = [table["Order Items"].column["Order Items"]]"#), "{dumped}");
        assert!(dumped.contains(r#"columns = [column.null, column["null.x"]]"#), "{dumped}");
        assert!(dumped.contains(r#"type = enum["e my.users"]"#), "{dumped}");
    }

    #[test]
    fn string_references_with_dots_are_ambiguous() {
        let src = |reference: &str| {
            format!(
                "table \"my.users\" {{\n  column \"id\" {{\n    type = int\n  }}\n}}\n\
                 table \"t\" {{\n  column \"u\" {{\n    type = int\n  }}\n  foreign_key \"fk\" {{\n    \
                 columns    = [column.u]\n    references = [{reference}]\n  }}\n}}\n"
            )
        };
        let err = parse_str(&src(r#""my.users.id""#)).unwrap_err().to_string();
        assert!(err.contains("ambiguous") && err.contains(r#"table["<table>"]"#), "{err}");
        let schema = parse_str(&src(r#"table["my.users"].column["id"]"#)).unwrap();
        assert_eq!(schema.tables["t"].foreign_keys[0].ref_table, "my.users");
        // The plain two-part form still works.
        let schema = parse_str(&src(r#""t.u""#)).unwrap();
        assert_eq!(schema.tables["t"].foreign_keys[0].ref_columns, ["u"]);
    }

    #[test]
    fn numeric_defaults_keep_their_source_text() {
        let src = r#"
table "t" {
  column "a" {
    type    = decimal(38, 2)
    default = 123456789012345678.55
  }
  column "b" {
    type    = decimal(30, 0)
    default = 99999999999999999999
  }
  column "c" {
    type    = int
    default = -  5
  }
}
"#;
        let schema = parse_str(src).unwrap();
        let cols = &schema.tables["t"].columns;
        assert_eq!(cols["a"].default.as_deref(), Some("123456789012345678.55"));
        assert_eq!(cols["b"].default.as_deref(), Some("99999999999999999999"));
        assert_eq!(cols["c"].default.as_deref(), Some("-5"));
        let dumped = to_hcl(&schema);
        assert!(dumped.contains("default = 99999999999999999999\n"), "{dumped}");
        assert_eq!(parse_str(&dumped).unwrap(), schema);
        assert!(is_number_literal("1e-3") && is_number_literal("-0.50"));
        assert!(!is_number_literal("inf") && !is_number_literal(".5") && !is_number_literal("1."));
    }

    #[test]
    fn one_line_blocks_with_two_attributes_get_a_hint() {
        let err = parse_str("table \"t\" {\n  column \"id\" { type = int  null = false }\n}").unwrap_err();
        assert!(err.to_string().contains("one attribute per line"), "{err}");
        // Other block-body errors don't get the hint.
        let err = parse_str("table \"t\" {\n  column \"id\" {\n    = int\n  }\n}").unwrap_err();
        assert!(!err.to_string().contains("one attribute per line"), "{err}");
    }

    #[test]
    fn duplicate_columns_are_named() {
        let err = parse_str("table \"t\" {\n  column \"a\" { type = int }\n  column \"a\" { type = int }\n}")
            .unwrap_err();
        assert!(err.to_string().contains("column `a` defined twice"), "{err}");
    }

    const REPLACED: &str = r#"
feature "f" { lifecycle = true }
table "users" {
  column "id" { type = int }
  column "email_address" {
    type = text
    replaces {
      column  = column.email
      feature = f
    }
  }
  primary_key { columns = [column.id] }
}
"#;

    const COLUMN_SPLIT: &str = r#"
feature "f" { lifecycle = true }
table "people" {
  column "id" { type = int }
  column "name" { type = text }
  column "first" {
    type = text
    replaces {
      column  = column.name
      feature = f
      using   = sql("split_part(name, ' ', 1)")
      reverse = sql("concat_ws(' ', first, last)")
    }
  }
  column "last" {
    type = text
    replaces {
      column  = column.name
      feature = f
      using   = sql("split_part(name, ' ', 2)")
      reverse = sql("concat_ws(' ', first, last)")
    }
  }
  primary_key { columns = [column.id] }
  unique "people_name_key" { columns = [column.name] }
}
"#;

    const COLUMN_MERGE: &str = r#"
feature "f" { lifecycle = true }
table "users" {
  column "id" { type = int }
  column "full_name" {
    type = text
    null = false
    replaces {
      columns = [column.first, column.last]
      feature = f
      using   = sql("concat_ws(' ', first, last)")
      reverse = {
        first = sql("split_part(full_name, ' ', 1)")
        last  = sql("split_part(full_name, ' ', 2)")
      }
      before {
        column "first" { type = text }
        column "last"  {
          type = text
          null = false
        }
      }
    }
  }
  primary_key { columns = [column.id] }
}
"#;

    #[test]
    fn splits_build_one_trigger_and_one_backfill() {
        let loaded = parse_str_with(COLUMN_SPLIT, &flags(&[("f", "expand")])).unwrap();
        let syncs: Vec<&ruin_core::SyncTrigger> = loaded.schema.syncs.values().collect();
        let [sync] = syncs.as_slice() else { panic!("{syncs:?}") };
        let group = sync.group.as_ref().unwrap();
        assert_eq!(sync.column, "first");
        assert_eq!(group.old, ["name"]);
        assert_eq!(group.new_columns(), ["first", "last"]);
        assert_eq!(group.reverse.len(), 1);
        let [fill] = loaded.backfills.as_slice() else { panic!("{:?}", loaded.backfills) };
        assert_eq!(fill.group.len(), 2);
        assert!(fill.synced);
        // Nothing is carried; the unique on name is warned about.
        let people = &loaded.schema.tables["people"];
        assert_eq!(people.uniques.len(), 1);
        assert!(
            loaded.warnings.iter().any(|w| w.contains("people_name_key") && w.contains("split or merge")),
            "{:?}",
            loaded.warnings
        );
        // At contract the old column is gone and there is no trigger.
        let loaded = parse_str_with(COLUMN_SPLIT, &flags(&[("f", "contract")])).unwrap();
        assert!(loaded.schema.syncs.is_empty() && loaded.backfills.is_empty());
        assert!(!loaded.schema.tables["people"].columns.contains_key("name"));
    }

    #[test]
    fn merges_declare_their_old_columns_in_before() {
        let off = parse_str_with(COLUMN_MERGE, &flags(&[("f", "off")])).unwrap();
        let users = &off.schema.tables["users"];
        assert!(users.columns.contains_key("first") && !users.columns.contains_key("full_name"));
        assert!(!users.columns["last"].nullable, "as declared at off");
        let expand = parse_str_with(COLUMN_MERGE, &flags(&[("f", "expand")])).unwrap();
        let users = &expand.schema.tables["users"];
        assert!(users.columns["last"].nullable && users.columns["full_name"].nullable, "relaxed");
        let sync = expand.schema.syncs.values().next().unwrap();
        let group = sync.group.as_ref().unwrap();
        assert_eq!(group.old, ["first", "last"]);
        assert_eq!(group.reverse.iter().map(|(c, _)| c.as_str()).collect::<Vec<_>>(), ["first", "last"]);
        let contract = parse_str_with(COLUMN_MERGE, &flags(&[("f", "contract")])).unwrap();
        let users = &contract.schema.tables["users"];
        assert!(!users.columns.contains_key("first") && !users.columns["full_name"].nullable);
    }

    #[test]
    fn groups_must_make_sense() {
        let err = |src: &str| parse_str_with(src, &flags(&[("f", "expand")])).unwrap_err().to_string();
        let no_using = COLUMN_SPLIT.replacen("      using   = sql(\"split_part(name, ' ', 2)\")\n", "", 1);
        let e = err(&no_using);
        assert!(e.contains("replaced by more than one column") && e.contains("a split needs `using`"), "{e}");
        let disagree = COLUMN_SPLIT.replacen("concat_ws(' ', first, last)", "concat_ws('-', first, last)", 1);
        assert!(err(&disagree).contains("disagree on `reverse`"), "{}", err(&disagree));
        // Whitespace doesn't count.
        let spaced =
            COLUMN_SPLIT.replacen("concat_ws(' ', first, last)", "concat_ws(' ',  first,\n last)", 1);
        parse_str_with(&spaced, &flags(&[("f", "expand")])).unwrap();
        let carry = COLUMN_SPLIT.replacen(
            "      feature = f\n",
            "      feature = f\n      carry_constraints = true\n",
            1,
        );
        assert!(err(&carry).contains("`carry_constraints` can't apply to a split"), "{}", err(&carry));
        let reads_sibling = COLUMN_SPLIT.replacen("split_part(name, ' ', 2)", "coalesce(first, name)", 1);
        assert!(err(&reads_sibling).contains("a new column of the same group"), "{}", err(&reads_sibling));
        let reverse_reads_old =
            COLUMN_SPLIT.replace("concat_ws(' ', first, last)", "concat_ws(' ', name, last)");
        assert!(
            err(&reverse_reads_old).contains("an old column of the same group"),
            "{}",
            err(&reverse_reads_old)
        );
        let pk = COLUMN_SPLIT
            .replace("primary_key { columns = [column.id] }", "primary_key { columns = [column.name] }");
        assert!(err(&pk).contains("primary key"), "{}", err(&pk));

        let partial = COLUMN_MERGE.replace("        last  = sql(\"split_part(full_name, ' ', 2)\")\n", "");
        assert!(err(&partial).contains("`reverse` has no entry for last"), "{}", err(&partial));
        let no_using = COLUMN_MERGE.replace("      using   = sql(\"concat_ws(' ', first, last)\")\n", "");
        assert!(err(&no_using).contains("a merge needs `using`"), "{}", err(&no_using));
        let missing = COLUMN_MERGE.replace("        column \"first\" { type = text }\n", "");
        assert!(err(&missing).contains("no column block for `first`"), "{}", err(&missing));
        let declared =
            COLUMN_MERGE.replace("  primary_key", "  column \"first\" { type = text }\n  primary_key");
        assert!(err(&declared).contains("declared in the replaces' `before` block"), "{}", err(&declared));
        let both = COLUMN_MERGE.replace("      columns =", "      column = column.first\n      columns =");
        assert!(err(&both).contains("not both"), "{}", err(&both));
        let one = COLUMN_MERGE.replace("[column.first, column.last]", "[column.first]");
        assert!(err(&one).contains("for one, write column"), "{}", err(&one));
        let reads_new =
            COLUMN_MERGE.replace("concat_ws(' ', first, last)", "concat_ws(' ', first, full_name)");
        assert!(err(&reads_new).contains("a new column of the same group"), "{}", err(&reads_new));
        let before_without_columns = REPLACED.replace(
            "      feature = f\n",
            "      feature = f\n      before {\n        column \"email\" { type = text }\n      }\n",
        );
        assert!(err(&before_without_columns).contains("`before` declares the old columns of a merge"));
        // Forward only: no `reverse`.
        let forward = COLUMN_MERGE
            .replace("      reverse = {\n", "      __r = {\n")
            .lines()
            .filter(|l| !l.contains("__r") && !l.contains("split_part"))
            .collect::<Vec<_>>()
            .join("\n");
        let forward = forward.replacen("      }\n      before", "      before", 1);
        let loaded =
            parse_str_with(&forward, &flags(&[("f", "expand")])).unwrap_or_else(|e| panic!("{e}\n{forward}"));
        assert!(loaded.schema.syncs.values().next().unwrap().group.as_ref().unwrap().reverse.is_empty());
    }

    #[test]
    fn group_views_derive_beside_view_before() {
        // A view written in its final shape is derived from the group; one with `before` uses
        // its own SQL until the feature's contract, and is not derived.
        let src = format!(
            "{COLUMN_MERGE}\nview \"v_final\" {{\n  sql = \"SELECT u.id, u.full_name FROM users u\"\n}}\n\
             view \"v_own\" {{\n  sql = \"SELECT id, full_name FROM users\"\n  before {{\n    feature = f\n    \
             sql     = \"SELECT id, first FROM users\"\n  }}\n}}\n\
             view \"v_old\" {{\n  sql = \"SELECT id, first, last FROM users\"\n}}\n"
        );
        for stage in ["off", "expand", "migrate", "contract"] {
            let loaded =
                parse_str_with(&src, &flags(&[("f", stage)])).unwrap_or_else(|e| panic!("{stage}: {e}"));
            let views = &loaded.schema.views;
            let own = &views["v_own"].sql;
            if stage == "contract" {
                assert_eq!(own, "SELECT id, full_name FROM users", "{stage}");
                assert!(views["v_old"].sql.contains("split_part"), "{stage}: {}", views["v_old"].sql);
                assert!(!views["v_final"].sql.contains("concat_ws"), "{stage}");
            } else {
                assert_eq!(own, "SELECT id, first FROM users", "{stage}");
                assert!(views["v_own"].casts.is_empty(), "{stage}: not derived");
            }
            if stage == "off" {
                assert!(views["v_final"].sql.contains("concat_ws"), "{stage}: {}", views["v_final"].sql);
            }
        }
    }

    #[test]
    fn groups_and_other_pairs_must_be_ordered() {
        let src = |extra_feature: &str, reads: &str| {
            format!(
                r#"
feature "f" {{ lifecycle = true }}
{extra_feature}
table "t" {{
  column "id" {{ type = int }}
  column "m" {{ type = int }}
  column "mid" {{
    type = int
    replaces {{
      column  = column.m
      feature = g
      using   = sql("m * 2")
      reverse = sql("mid / 2")
    }}
  }}
  column "total" {{
    type = int
    replaces {{
      columns = [column.tens, column.units]
      feature = f
      using   = sql("coalesce(tens, 0) + coalesce(units, 0) + coalesce({reads}, 0)")
      reverse = {{
        tens  = sql("total - total % 10")
        units = sql("total % 10")
      }}
      before {{
        column "tens" {{ type = int }}
        column "units" {{ type = int }}
      }}
    }}
  }}
  primary_key {{ columns = [column.id] }}
}}
"#
            )
        };
        let at = |s: &str| parse_str_with(s, &flags(&[("f", "expand"), ("g", "expand")]));
        // Another feature, unordered: refused; ordered: fine.
        let e = at(&src("feature \"g\" { lifecycle = true }", "mid")).unwrap_err().to_string();
        assert!(e.contains("neither feature waits"), "{e}");
        at(&src("feature \"g\" {\n  lifecycle = true\n  requires = [feature.f.contract]\n}", "mid")).unwrap();
        // The same feature: refused (the triggers would run in no set order).
        let same = src("", "mid").replace("feature = g", "feature = f");
        let e = parse_str_with(&same, &flags(&[("f", "expand")])).unwrap_err().to_string();
        assert!(e.contains("no set order"), "{e}");
        // A pair reading a group's column: the other way round, also refused unordered.
        let reverse =
            src("feature \"g\" { lifecycle = true }", "id").replace("m * 2", "m * 2 + coalesce(tens, 0)");
        let e = at(&reverse).unwrap_err().to_string();
        assert!(e.contains("splits or merges") && e.contains("neither feature waits"), "{e}");
        // ...and in the same feature, refused as the group reading the pair's column is.
        let same = reverse.replace("feature = g", "feature = f");
        let e = parse_str_with(&same, &flags(&[("f", "expand")])).unwrap_err().to_string();
        assert!(e.contains("no set order"), "{e}");
    }

    #[test]
    fn replaces_targets_must_make_sense() {
        let own = REPLACED.replace("column  = column.email", "column  = column.email_address");
        let err = parse_str(&own).unwrap_err().to_string();
        assert!(err.contains("cannot replace itself"), "{err}");

        let twice = REPLACED.replace(
            "  primary_key",
            "  column \"mail\" {\n    type = text\n    replaces {\n      column  = column.email\n      feature = f\n    }\n  }\n  primary_key",
        );
        let err = parse_str(&twice).unwrap_err().to_string();
        assert!(err.contains("replaced by more than one column"), "{err}");

        let own_backfill = LIFECYCLE.replace("backfill = column.email", "backfill = column.email_address");
        let err = parse_str(&own_backfill).unwrap_err().to_string();
        assert!(err.contains("cannot be backfilled from itself"), "{err}");

        // A derived old column must already exist; the planner checks against the database.
        let loaded = parse_str_with(REPLACED, &flags(&[("f", "expand")])).unwrap();
        let existing: Vec<_> = loaded
            .existing_columns
            .iter()
            .map(|e| (&*e.table, &*e.column, &*e.new_table, &*e.new_column))
            .collect();
        assert_eq!(existing, [("users", "email", "users", "email_address")]);
        assert_eq!(loaded.existing_columns[0].feature, "f");
        let loaded = parse_str_with(REPLACED, &flags(&[("f", "contract")])).unwrap();
        assert!(loaded.existing_columns.is_empty());
    }

    #[test]
    fn constraints_left_without_a_counterpart_are_warned_about() {
        // Only when `replaces` does not carry them over.
        let src = REPLACED
            .replace(
                "  primary_key { columns = [column.id] }",
                "  primary_key { columns = [column.id] }\n  unique \"users_email_key\" { columns = [column.email] }",
            )
            .replace("feature = f\n", "feature = f\n      carry_constraints = false\n");
        let loaded = parse_str_with(&src, &flags(&[("f", "off")])).unwrap();
        assert_eq!(loaded.warnings.len(), 1, "{:?}", loaded.warnings);
        assert!(
            loaded.warnings[0].contains("unique users_email_key on column email"),
            "{:?}",
            loaded.warnings
        );
        assert!(loaded.carried.is_empty());

        let matched = src.replace(
            "  unique \"users_email_key\" { columns = [column.email] }",
            "  unique \"users_email_key\" { columns = [column.email] }\n  unique \"users_email_address_key\" { columns = [column.email_address] }",
        );
        assert!(parse_str_with(&matched, &flags(&[("f", "off")])).unwrap().warnings.is_empty());

        let carried = src.replace("      carry_constraints = false\n", "");
        assert!(parse_str_with(&carried, &flags(&[("f", "off")])).unwrap().warnings.is_empty());
    }

    const CARRY: &str = r#"
feature "f" { lifecycle = true }
table "allowed" {
  column "addr" { type = text }
  primary_key { columns = [column.addr] }
}
table "users" {
  column "id" { type = int }
  column "team" { type = text }
  column "email_address" {
    type = text
    null = false
    replaces {
      column  = column.email
      feature = f
    }
  }
  primary_key { columns = [column.id] }
  unique "users_email_key" { columns = [column.email] }
  index "users_team_email_idx" { columns = [column.team, column.email] }
  index "by_email" {
    columns = [column.email]
    unique  = true
  }
  check "email_has_at" { expr = sql("email LIKE '%@%'") }
  check "teams_differ" { expr = sql("team <> email") }
  foreign_key "users_email_fk" {
    columns    = [column.email]
    references = [table.allowed.column.addr]
  }
}
table "invites" {
  column "id" { type = int }
  column "user_email" { type = text }
  primary_key { columns = [column.id] }
  foreign_key "invites_user_fk" {
    columns    = [column.user_email]
    references = [table.users.column.email]
  }
}
"#;

    #[test]
    fn replaces_carries_constraints_to_the_new_column() {
        let at =
            |stage: &str| parse_str_with(CARRY, &flags(&[("f", stage)])).unwrap_or_else(|e| panic!("{e}"));

        let off = at("off");
        assert!(off.warnings.is_empty(), "{:?}", off.warnings);
        let users = &off.schema.tables["users"];
        assert!(users.uniques.contains_key("users_email_key"));
        assert!(!users.uniques.contains_key("users_email_address_key"), "absent with the new column");
        // The carried constraints are known at every stage, for `feature finish`.
        let mut names: Vec<(&str, &str)> = off.carried.iter().map(|c| (c.kind, c.name.as_str())).collect();
        names.sort();
        assert_eq!(
            names,
            [
                ("check", "email_address_has_at"),
                ("check", "teams_differ_email_address"),
                ("foreign_key", "users_email_address_fk"),
                ("index", "users_team_email_address_idx"),
                ("unique", "users_email_address_key"),
            ],
            "the unique index duplicates the unique constraint once carried: carried once"
        );
        assert_eq!(off.carried, at("contract").carried);

        // Expand: old and new constraints side by side, both enforced, labelled with the feature.
        let expand = at("expand");
        let users = &expand.schema.tables["users"];
        assert_eq!(users.uniques["users_email_address_key"].columns, ["email_address"]);
        assert!(users.uniques.contains_key("users_email_key"));
        assert_eq!(users.indexes["users_team_email_address_idx"].columns(), ["team", "email_address"]);
        assert_eq!(users.checks["email_address_has_at"].expr, "email_address LIKE '%@%'");
        assert_eq!(users.checks["teams_differ_email_address"].expr, "team <> email_address");
        let fk = users
            .foreign_keys
            .iter()
            .find(|fk| fk.name.as_deref() == Some("users_email_address_fk"))
            .unwrap();
        assert_eq!(
            (fk.columns.as_slice(), fk.ref_table.as_str()),
            (["email_address".to_string()].as_slice(), "allowed")
        );
        let labelled = Element::Constraint { table: "users".into(), name: "users_email_address_key".into() };
        assert!(expand.bindings.iter().any(|b| b.feature == "f" && b.element == labelled));
        // A foreign key referencing the old column keeps it while it is filled.
        assert_eq!(expand.schema.tables["invites"].foreign_keys[0].ref_columns, ["email"]);

        // Contract: only the carried ones, and the referencing key moved to the new column.
        let contract = at("contract");
        let users = &contract.schema.tables["users"];
        let mut uniques: Vec<&String> = users.uniques.keys().collect();
        uniques.sort();
        assert_eq!(uniques, ["users_email_address_key"]);
        assert!(!users.indexes.contains_key("by_email") && !users.checks.contains_key("email_has_at"));
        assert_eq!(users.foreign_keys.len(), 1);
        assert_eq!(contract.schema.tables["invites"].foreign_keys[0].ref_columns, ["email_address"]);
    }

    #[test]
    fn carried_constraints_respect_declared_ones_and_name_limits() {
        // Declared already: not carried again.
        let declared = CARRY.replace(
            "  unique \"users_email_key\" { columns = [column.email] }",
            "  unique \"users_email_key\" { columns = [column.email] }\n  unique \"uq_new\" { columns = [column.email_address] }",
        );
        let loaded = parse_str_with(&declared, &flags(&[("f", "expand")])).unwrap();
        assert!(!loaded.carried.iter().any(|c| c.kind == "unique"), "{:?}", loaded.carried);
        assert!(!loaded.schema.tables["users"].uniques.contains_key("users_email_address_key"));

        // A long name is cut, with a hash, within the identifier limit.
        let long = format!("users_email_{}", "x".repeat(50));
        let src = CARRY.replace("users_email_key", &long);
        let loaded = parse_str_with(&src, &flags(&[("f", "expand")])).unwrap();
        let unique = loaded.carried.iter().find(|c| c.kind == "unique").unwrap();
        assert!(
            unique.name.len() <= 63 && unique.name.starts_with("users_email_address_x"),
            "{}",
            unique.name
        );
        let check = ruin_core::validate::rule_problems(
            &loaded.schema,
            &ruin_core::validate::Rules { max_identifier_bytes: Some(63), ..Default::default() },
            "postgres",
        );
        assert!(check.is_empty(), "{check:?}");

        // A carried name that clashes with a declared one (at any stage) gets a hash.
        let clash = CARRY.replace("\"by_email\"", "\"users_email_address_key\"");
        let loaded = parse_str_with(&clash, &flags(&[("f", "contract")])).unwrap();
        let unique = loaded.carried.iter().find(|c| c.kind == "unique").unwrap();
        assert!(unique.name.starts_with("users_email_address_key_"), "{}", unique.name);
    }

    #[test]
    fn foreign_keys_that_cannot_follow_are_warned_about() {
        let src = CARRY.replace("feature = f\n", "feature = f\n      carry_constraints = false\n");
        let loaded = parse_str_with(&src, &flags(&[("f", "expand")])).unwrap();
        assert!(
            loaded.warnings.iter().any(|w| w.contains("foreign_key invites_user_fk references users.email")
                && w.contains("no unique key")),
            "{:?}",
            loaded.warnings
        );
        let contract = parse_str_with(&src, &flags(&[("f", "contract")])).unwrap();
        assert!(contract.schema.tables["invites"].foreign_keys.is_empty());
    }

    #[test]
    fn views_over_lifecycle_columns_must_be_unambiguous() {
        // `*` over a table a feature changes: a warning with the columns to list, at every
        // stage; planning refuses moving the feature out of off over it
        // (`lifecycle::refuse_star_views`).
        let star = format!("{REPLACED}\nview \"v\" {{\n  sql = \"SELECT * FROM users\"\n}}\n");
        let starred = |src: &str| -> Vec<ruin_core::lifecycle::StarView> {
            parse_str_with(src, &flags(&[("f", "off")])).unwrap().star_views
        };
        for stage in ["off", "expand", "contract"] {
            let loaded = parse_str_with(&star, &flags(&[("f", stage)])).unwrap();
            let w =
                loaded.warnings.iter().find(|w| w.contains("view v: selects * from users")).expect("warned");
            assert!(
                w.contains("lifecycle feature f changes") && w.contains("\n  id, email_address\n"),
                "{w}"
            );
            assert_eq!(loaded.star_views.len(), 1);
        }
        let star_view = &starred(&star)[0];
        assert_eq!(
            (star_view.table.as_str(), star_view.features.as_slice()),
            ("users", &["f".to_string()][..])
        );
        for sql in [
            "SELECT u.* FROM users u",
            "TABLE users",
            "/* c */ TABLE users",
            "TABLE ONLY users",
            "TABLE public.users",
            "(TABLE users)",
            "SELECT * FROM (TABLE users) x",
            "SELECT x.* FROM (SELECT * FROM users) x",
            "WITH c AS (SELECT * FROM users) SELECT * FROM c",
        ] {
            let src = star.replace("SELECT * FROM users", sql);
            assert_eq!(starred(&src).len(), 1, "{sql}");
        }
        // Over a table no feature changes, or a `*` that isn't the view's output: nothing.
        let other = format!(
            "{REPLACED}\ntable \"t\" {{\n  column \"id\" {{ type = int }}\n}}\n\
             view \"v\" {{\n  sql = \"SELECT * FROM t\"\n}}\n"
        );
        assert!(starred(&other).is_empty());
        let exists = star.replace(
            "SELECT * FROM users",
            "SELECT u.id FROM users u WHERE EXISTS (SELECT * FROM users o WHERE o.id = u.id)",
        );
        assert!(starred(&exists).is_empty());
        // A feature that only tightens a column doesn't change the table's columns.
        let tighten = r#"
feature "f" { lifecycle = true }
table "users" {
  column "id" { type = int }
  column "email" {
    type = text
    tighten {
      feature = f
      fill    = "x"
    }
  }
}
view "v" {
  sql = "SELECT * FROM users"
}
"#;
        assert!(starred(tighten).is_empty());

        let joined = format!(
            "{REPLACED}\ntable \"contacts\" {{\n  column \"id\" {{ type = int }}\n  column \"email\" {{ type = text }}\n}}\n\
             view \"v\" {{\n  sql = \"SELECT users.id, email FROM users JOIN contacts ON contacts.id = users.id\"\n}}\n"
        );
        let err = parse_str_with(&joined, &flags(&[("f", "contract")])).unwrap_err().to_string();
        assert!(err.contains("`email` is ambiguous"), "{err}");
    }

    #[test]
    fn foreign_keys_reference_the_filled_column_of_a_pair() {
        let src = r#"
feature "f" { lifecycle = true }
table "orgs" {
  column "id" { type = int }
  column "slug" {
    type = text
    replaces {
      column  = column.code
      feature = f
    }
  }
  primary_key { columns = [column.id] }
  unique "orgs_code_key" { columns = [column.code] }
  unique "orgs_slug_key" { columns = [column.slug] }
}
table "users" {
  column "id" { type = int }
  column "org_code" { type = text }
  foreign_key "users_org_fk" {
    columns    = [column.org_code]
    references = [table.orgs.column.slug]
  }
}
"#;
        let target = |stage: &str| {
            let loaded = parse_str_with(src, &flags(&[("f", stage)])).unwrap();
            let fk = loaded.schema.tables["users"].foreign_keys.first().cloned().expect("foreign key kept");
            let labelled = loaded.bindings.iter().any(|b| {
                b.feature == "f"
                    && b.element == Element::Constraint { table: "users".into(), name: "users_org_fk".into() }
            });
            assert!(labelled, "{stage}: foreign key not labelled with the feature");
            fk.ref_columns
        };
        assert_eq!(target("off"), ["code"]);
        assert_eq!(target("expand"), ["code"]);
        assert_eq!(target("migrate"), ["code"]);
        assert_eq!(target("contract"), ["slug"]);
    }

    #[test]
    fn sync_expressions_lose_their_own_table_qualifier() {
        let src = LIFECYCLE.replace(
            "backfill = column.email",
            "backfill = sql(\"lower(users.email)\")\n      sync     = \"forward\"",
        );
        let loaded = parse_str_with(&src, &flags(&[("email_rename", "expand")])).unwrap();
        let sync = loaded.schema.syncs.values().next().unwrap();
        assert_eq!(sync.source, Some(BackfillSource::Sql("lower(email)".into())));
    }

    #[test]
    fn ignore_blocks_add_up() {
        let schema = parse_str(
            r#"
ignore {
  tables  = ["measurements", "audit_*"]
  indexes = ["shops.shops_name_hash"]
}
ignore {
  tables      = ["audit_*"]
  constraints = ["*.shops_region_fk"]
}
"#,
        )
        .unwrap();
        assert_eq!(schema.ignore.tables, ["measurements", "audit_*"]);
        assert_eq!(schema.ignore.indexes, ["shops.shops_name_hash"]);
        assert_eq!(schema.ignore.constraints, ["*.shops_region_fk"]);
    }

    #[test]
    fn ignore_blocks_are_checked() {
        let err = |src: &str| parse_str(src).unwrap_err().to_string();
        assert!(err("ignore {\n  index = [\"a.b\"]\n}").contains("unknown attribute `index`"));
        let bare = err("ignore {\n  indexes = [\"shops_name_hash\"]\n}");
        assert!(bare.contains("must name its table too") && bare.contains("\"*.shops_name_hash\""), "{bare}");
        assert!(err("ignore \"x\" {\n  tables = [\"a\"]\n}").contains("takes no label"));
    }

    const ENUM_RENAME: &str = r#"
feature "status_rename" { lifecycle = true }

enum "account_status" {
  values = ["pending", "enabled", "closed"]
  replaces_values {
    feature    = status_rename
    values     = { active = "enabled" }
    batch_size = 50
  }
}

table "accounts" {
  column "id" { type = int }
  column "status" {
    type    = enum.account_status
    default = "enabled"
  }
  primary_key { columns = [column.id] }
}
"#;

    #[test]
    fn one_shot_value_renames_are_hints() {
        let schema = parse_str(
            "enum \"s\" {\n  values = [\"a\", \"enabled\", \"in progress\"]\n  renamed_values = { active = \"enabled\", \"started\" = \"in progress\" }\n}\n",
        )
        .unwrap();
        let renames: Vec<(&str, &str, Option<&str>)> = schema.enums["s"]
            .renamed_values
            .iter()
            .map(|r| (r.from.as_str(), r.to.as_str(), r.feature.as_deref()))
            .collect();
        assert_eq!(renames, [("active", "enabled", None), ("started", "in progress", None)]);
        assert_eq!(schema.enums["s"].values, ["a", "enabled", "in progress"], "values as written");
        // A hint, not state: dumps never write it.
        assert!(!to_hcl(&schema).contains("renamed"), "{}", to_hcl(&schema));
    }

    #[test]
    fn lifecycle_value_renames_follow_the_stage() {
        let at = |stage: &str| {
            let overrides = [("status_rename".to_string(), stage.to_string())].into_iter().collect();
            parse_str_with(ENUM_RENAME, &overrides).unwrap()
        };
        let default = |l: &Loaded| l.schema.tables["accounts"].columns["status"].default.clone().unwrap();

        let off = at("off");
        assert_eq!(off.schema.enums["account_status"].values, ["pending", "active", "closed"]);
        assert_eq!(default(&off), "'active'", "the default is the old value until contract");
        assert!(off.schema.syncs.is_empty());
        assert!(
            off.bindings.iter().any(|b| b.feature == "status_rename"
                && b.element == Element::Enum { name: "account_status".into() })
        );

        let expand = at("expand");
        assert_eq!(expand.schema.enums["account_status"].values, ["pending", "active", "enabled", "closed"]);
        assert_eq!(default(&expand), "'active'");
        assert!(expand.schema.syncs.is_empty(), "expand rewrites nothing");

        let migrate = at("migrate");
        assert_eq!(migrate.schema.enums["account_status"].values, ["pending", "active", "enabled", "closed"]);
        let syncs: Vec<&ruin_core::SyncTrigger> = migrate.schema.syncs.values().collect();
        assert_eq!(syncs.len(), 1);
        assert_eq!((syncs[0].table.as_str(), syncs[0].column.as_str()), ("accounts", "status"));
        let rewrite = syncs[0].rewrite.as_ref().unwrap();
        assert_eq!(rewrite.values, [("active".to_string(), "enabled".to_string())]);
        assert_eq!(syncs[0].key, ["id"]);

        let contract = at("contract");
        assert_eq!(contract.schema.enums["account_status"].values, ["pending", "enabled", "closed"]);
        assert_eq!(default(&contract), "'enabled'");
        assert!(contract.schema.syncs.is_empty());
        let r = &contract.schema.enums["account_status"].renamed_values[0];
        assert_eq!((r.feature.as_deref(), r.batch_size), (Some("status_rename"), Some(50)));
    }

    #[test]
    fn value_renames_must_make_sense() {
        let err = |values: &str, renames: &str| {
            parse_str(&format!("enum \"s\" {{\n  values = [{values}]\n  renamed_values = {renames}\n}}\n"))
                .unwrap_err()
                .to_string()
        };
        let e = err("\"a\", \"b\"", "{ x = \"c\" }");
        assert!(e.contains("\"x\" is renamed to \"c\", which is not one of the values"), "{e}");
        let e = err("\"a\", \"b\"", "{ a = \"b\" }");
        assert!(e.contains("is also still one of the values"), "{e}");
        let e = err("\"c\", \"z\"", "{ a = \"b\", b = \"c\" }");
        assert!(e.contains("\"a\" is renamed to \"b\", which is itself renamed to \"c\""), "{e}");
        let e = err("\"c\"", "{ a = \"c\", b = \"c\" }");
        assert!(e.contains("are both renamed to \"c\""), "{e}");
        let e = err("\"a\"", "{ a = \"a\" }");
        assert!(e.contains("renamed to itself"), "{e}");
        let e = err("\"a\"", "[\"x\"]");
        assert!(e.contains("expected an object of old = \"new\" values"), "{e}");
        let e = err("\"a\"", "{ x = 1 }");
        assert!(e.contains("new name of \"x\" must be a string"), "{e}");

        // A chain or swap: a new name that is itself renamed.
        let e = parse_str(
            "enum \"s\" {\n  values = [\"b\", \"a\"]\n  renamed_values = { a = \"b\", b = \"a\" }\n}\n",
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("which is itself renamed"), "{e}");

        let wrong_form = ENUM_RENAME.replace("replaces_values {", "renamed_values {");
        let e = parse_str(&wrong_form).unwrap_err().to_string();
        assert!(e.contains("`renamed_values` is an attribute"), "{e}");
        let wrong_form = "enum \"s\" {\n  values = [\"b\"]\n  rename_values = { a = \"b\" }\n}\n";
        let e = parse_str(wrong_form).unwrap_err().to_string();
        assert!(e.contains("`rename_values` is a block") && e.contains("replaces_values {"), "{e}");
        // The former block name still works, with a deprecation warning.
        let old_name = ENUM_RENAME.replace("replaces_values {", "rename_values {");
        let loaded = parse_str_with(&old_name, &flags(&[("status_rename", "expand")])).unwrap();
        assert!(
            loaded
                .warnings
                .iter()
                .any(|w| w.contains("`rename_values` is deprecated; rename the block to `replaces_values`")),
            "{:?}",
            loaded.warnings
        );
        assert_eq!(
            loaded.schema.enums["account_status"].renamed_values[0].feature.as_deref(),
            Some("status_rename")
        );
        let twice = ENUM_RENAME.replace("replaces_values {", "rename_values {\n    feature = status_rename\n    values = { a = \"closed\" }\n  }\n  replaces_values {");
        let e = parse_str(&twice).unwrap_err().to_string();
        assert!(
            e.contains("`rename_values` is the deprecated name of `replaces_values`; keep one block"),
            "{e}"
        );
        let twice = ENUM_RENAME.replace(
            "replaces_values {",
            "replaces_values {\n    feature = status_rename\n    values = { a = \"closed\" }\n  }\n  replaces_values {",
        );
        let e = parse_str(&twice).unwrap_err().to_string();
        assert!(e.contains("more than one `replaces_values` block"), "{e}");
        let both = ENUM_RENAME
            .replace("replaces_values {", "renamed_values = { x = \"enabled\" }\n  replaces_values {");
        let e = parse_str(&both).unwrap_err().to_string();
        assert!(e.contains("not both"), "{e}");
        let flag = ENUM_RENAME.replace("lifecycle = true", "default = false");
        let e = parse_str(&flag).unwrap_err().to_string();
        assert!(e.contains("is an on/off feature"), "{e}");
    }

    const REBUILD: &str = r#"
feature "widen" { lifecycle = true }

table "users" {
  rebuild {
    feature    = widen
    batch_size = 500
    before {
      column "id" { type = int }
      primary_key { columns = [column.id] }
    }
  }
  column "org" {
    type    = int
    null    = false
    default = 0
  }
  column "id" { type = bigint }
  primary_key { columns = [column.org, column.id] }
}
"#;

    #[test]
    fn rebuild_has_the_before_shape_until_contract() {
        let at = |stage: &str| {
            let overrides = [("widen".to_string(), stage.to_string())].into_iter().collect();
            parse_str_with(REBUILD, &overrides).unwrap()
        };
        for stage in ["off", "expand", "migrate"] {
            let loaded = at(stage);
            let users = &loaded.schema.tables["users"];
            assert_eq!(users.columns["id"].ty.to_string(), "int", "{stage}");
            assert_eq!(users.primary_key.as_ref().unwrap().columns, ["id"], "{stage}");
            assert_eq!(loaded.schema.table_rebuilds.len(), 1);
        }
        let loaded = at("contract");
        let users = &loaded.schema.tables["users"];
        assert_eq!(users.columns["id"].ty.to_string(), "bigint");
        assert_eq!(users.primary_key.as_ref().unwrap().columns, ["org", "id"]);
        let r = &loaded.schema.table_rebuilds[0];
        assert_eq!((r.feature.as_str(), r.batch_size), ("widen", Some(500)));
        assert_eq!(r.old_key(), ["id"]);
    }

    #[test]
    fn rebuild_is_checked() {
        let err = |src: &str| parse_str(src).unwrap_err().to_string();
        let nothing = REBUILD
            .replace("      column \"id\" { type = int }\n", "")
            .replace("      primary_key { columns = [column.id] }\n", "");
        assert!(err(&nothing).contains("changes nothing"), "{}", err(&nothing));
        let narrowing =
            REBUILD.replace("column \"id\" { type = bigint }", "column \"id\" { type = smallint }");
        assert!(err(&narrowing).contains("is not a widening"), "{}", err(&narrowing));
        let other =
            REBUILD.replace("      column \"id\" { type = int }\n", "      column \"nope\" { type = int }\n");
        assert!(err(&other).contains("no such column"), "{}", err(&other));
        let default = REBUILD.replace(
            "      column \"id\" { type = int }\n",
            "      column \"id\" {\n        type    = int\n        default = 1\n      }\n",
        );
        assert!(err(&default).contains("type only"), "{}", err(&default));
        let flag = REBUILD.replace("lifecycle = true", "default = false");
        assert!(err(&flag).contains("is an on/off feature"), "{}", err(&flag));
        let renamed =
            REBUILD.replace("table \"users\" {", "table \"users\" {\n  renamed_from = [\"people\"]");
        assert!(err(&renamed).contains("can't be rebuilt in the same rollout"), "{}", err(&renamed));
        // Another feature changing the table while the rebuild is in flight.
        let both = REBUILD.replace("feature \"widen\" { lifecycle = true }", "feature \"widen\" { lifecycle = true }\nfeature \"bio\" { lifecycle = true }")
            .replace("  column \"id\" { type = bigint }", "  column \"id\" { type = bigint }\n  column \"bio\" {\n    type = text\n    from { feature = bio }\n  }");
        let overrides =
            [("widen".to_string(), "contract".to_string()), ("bio".to_string(), "expand".to_string())]
                .into_iter()
                .collect();
        let e = parse_str_with(&both, &overrides).unwrap_err().to_string();
        assert!(e.contains("feature bio changes table users while feature widen rebuilds it"), "{e}");
        // One after the other is fine: the column at off while the rebuild runs, or the rebuild
        // at off while the column feature runs.
        let overrides =
            [("widen".to_string(), "contract".to_string()), ("bio".to_string(), "off".to_string())]
                .into_iter()
                .collect();
        parse_str_with(&both, &overrides).unwrap();
        let overrides = [("widen".to_string(), "off".to_string()), ("bio".to_string(), "expand".to_string())]
            .into_iter()
            .collect();
        parse_str_with(&both, &overrides).unwrap();
        // Parent and child rebuilt together, in one feature or two.
        for feature in ["widen", "widen2"] {
            let both = format!(
                "{}\nfeature \"widen2\" {{ lifecycle = true }}\ntable \"orders\" {{\n  rebuild {{\n    feature = {feature}\n    \
                 before {{\n      column \"user_id\" {{ type = int }}\n    }}\n  }}\n  column \"id\" {{ type = int }}\n  \
                 column \"org\" {{\n    type = int\n    null = false\n  }}\n  column \"user_id\" {{ type = bigint }}\n  primary_key {{ columns = [column.id] }}\n  \
                 foreign_key \"orders_user_fk\" {{\n    columns    = [column.org, column.user_id]\n    references = \
                 [table.users.column.org, table.users.column.id]\n  }}\n}}\n",
                REBUILD
            );
            let overrides =
                [("widen".to_string(), "expand".to_string()), ("widen2".to_string(), "expand".to_string())]
                    .into_iter()
                    .collect();
            let e = parse_str_with(&both, &overrides).unwrap_err().to_string();
            assert!(
                e.contains("table orders references table users, which is rebuilt too"),
                "{feature}: {e}"
            );
        }
        // A nullable column joining the primary key.
        let nullable = REBUILD.replace("    null    = false\n    default = 0\n", "    default = 0\n");
        assert!(
            err(&nullable).contains("column org joins the primary key but is nullable"),
            "{}",
            err(&nullable)
        );
        // A table rename (table-level `replaces`) in the same block, whatever its feature.
        for feature in ["widen", "ren"] {
            let renamed = REBUILD
                .replace("feature \"widen\" { lifecycle = true }", "feature \"widen\" { lifecycle = true }\nfeature \"ren\" { lifecycle = true }")
                .replace("table \"users\" {", &format!("table \"users\" {{\n  replaces {{\n    table   = table.people\n    feature = {feature}\n  }}"));
            assert!(
                err(&renamed).contains("can't be rebuilt until the rename is finished"),
                "{}",
                err(&renamed)
            );
        }
        // A column group (#67) on the table: in the rebuild's feature, refused at any stage; in
        // another feature, refused while both are in flight.
        let grouped = |feature: &str| {
            REBUILD
                .replace("feature \"widen\" { lifecycle = true }", "feature \"widen\" { lifecycle = true }\nfeature \"grp\" { lifecycle = true }")
                .replace(
                    "  column \"id\" { type = bigint }",
                    &format!(
                        "  column \"id\" {{ type = bigint }}\n  column \"b\" {{\n    type = int\n    replaces {{\n      columns = [column.x, column.y]\n      feature = {feature}\n      using   = sql(\"coalesce(x, 0) + coalesce(y, 0)\")\n      reverse = {{\n        x = sql(\"b\")\n        y = sql(\"b - b\")\n      }}\n      before {{\n        column \"x\" {{ type = int }}\n        column \"y\" {{ type = int }}\n      }}\n    }}\n  }}"
                    ),
                )
        };
        for stage in ["off", "expand", "contract"] {
            let overrides = [("widen".to_string(), stage.to_string())].into_iter().collect();
            let e = parse_str_with(&grouped("widen"), &overrides).unwrap_err().to_string();
            assert!(e.contains("feature widen also splits or merges columns of users (x, y -> b)"), "{e}");
        }
        let overrides =
            [("widen".to_string(), "expand".to_string()), ("grp".to_string(), "expand".to_string())]
                .into_iter()
                .collect();
        let e = parse_str_with(&grouped("grp"), &overrides).unwrap_err().to_string();
        assert!(e.contains("feature grp changes table users while feature widen rebuilds it"), "{e}");
        let overrides = [("widen".to_string(), "off".to_string()), ("grp".to_string(), "expand".to_string())]
            .into_iter()
            .collect();
        parse_str_with(&grouped("grp"), &overrides).unwrap();
    }

    #[test]
    fn dumped_ignore_blocks_parse_back_with_their_comments() {
        use ruin_core::{ObjectKind, Unmanaged};
        let mut schema = Schema::default();
        let partitioned = Unmanaged::refused(ObjectKind::Table, None, "measurements", "is partitioned");
        let hash = Unmanaged::refused(ObjectKind::Index, Some("Odd \"t\""), "i", "uses hash");
        schema.ignore = Ignore::for_refused([&partitioned, &hash]);
        schema.unmanaged = vec![partitioned, hash];
        let hcl = to_hcl(&schema);
        assert!(hcl.contains("    # is partitioned\n    \"measurements\",\n"), "{hcl}");
        assert_eq!(parse_str(&hcl).unwrap().ignore, schema.ignore, "{hcl}");
    }

    const ROLES: &str = r#"
feature "billing" {
  default = false
}
table "calls" {
  column "id" { type = int }
}
table "invoices" {
  enabled = feature.billing
  column "id" { type = int }
}
view "slow_calls" {
  sql = "SELECT id FROM calls"
}
role "status_page" {
  login = true
}
role "Reports" {}
grant {
  role       = role.status_page
  privileges = ["SELECT", "insert"]
  on         = [table.calls, view.slow_calls, table.invoices]
}
grant {
  role       = role["Reports"]
  privileges = ["select"]
  on         = [table.calls]
}
"#;

    #[test]
    fn roles_and_grants_parse() {
        let schema = parse_str(ROLES).unwrap();
        assert_eq!(schema.roles["status_page"], Role::new("status_page", true));
        assert_eq!(schema.roles["Reports"], Role::new("Reports", false));
        let grants: Vec<String> =
            schema.grants.iter().map(|g| format!("{} {} {}", g.role, g.privilege, g.object)).collect();
        // A table switched off by a flag takes its privileges with it.
        assert_eq!(
            grants,
            [
                "Reports select calls",
                "status_page insert calls",
                "status_page select calls",
                "status_page insert slow_calls",
                "status_page select slow_calls",
            ]
        );
    }

    #[test]
    fn roles_and_grants_round_trip() {
        let schema = parse_str(ROLES).unwrap();
        let hcl = to_hcl(&schema);
        assert!(
            hcl.contains(
                "grant {\n  role       = role.status_page\n  privileges = [\"select\", \"insert\"]\n  on         = \
                 [table.calls, view.slow_calls]\n}"
            ),
            "{hcl}"
        );
        assert!(hcl.contains("role \"Reports\" {\n  login = false\n}"), "{hcl}");
        assert!(hcl.contains("role       = role.Reports"), "{hcl}");
        let back = parse_str(&hcl).unwrap();
        assert_eq!((back.roles, back.grants), (schema.roles, schema.grants), "{hcl}");
    }

    #[test]
    fn grant_blocks_are_checked() {
        let base = "table \"t\" {\n  column \"id\" { type = int }\n}\nrole \"r\" {}\n";
        let err = |src: &str| parse_str(&format!("{base}{src}")).unwrap_err().to_string();
        assert!(
            err("grant \"x\" {\n  role = role.r\n  privileges = [\"select\"]\n  on = [table.t]\n}")
                .contains("takes no label")
        );
        assert!(
            err("grant {\n  role = role.r\n  privileges = []\n  on = [table.t]\n}")
                .contains("`privileges` is empty")
        );
        assert!(
            err("grant {\n  role = role.r\n  privileges = [\"select\"]\n  on = [table.nope]\n}")
                .contains("no table or view `nope`")
        );
        assert!(
            err("grant {\n  role = role.r\n  privileges = [\"select\"]\n  on = table.t\n}")
                .contains("must be a list")
        );
        assert!(
            err("grant {\n  role = role.ghost\n  privileges = [\"select\"]\n  on = [table.t]\n}")
                .contains("role ghost is not declared")
        );
        assert!(
            err("grant {\n  role = role.r\n  privileges = [\"drop\"]\n  on = [table.t]\n}")
                .contains("unknown privilege \"drop\"")
        );
        assert!(err("role \"r\" {}\n").contains("role `r` defined twice"));
        assert!(err("role \"q\" {\n  password = \"x\"\n}\n").contains("unknown attribute `password`"));
    }

    const SPLIT: &str = r#"
feature "profile_split" { lifecycle = true }

table "users" {
  column "id" { type = bigint }
  column "email" { type = text }
  primary_key { columns = [column.id] }
  index "users_bio_idx" { columns = [column.bio] }
}

table "user_profiles" {
  from { feature = profile_split }
  column "user_id" { type = bigint }
  column "bio" {
    type = text
    null = false
    replaces {
      column  = table.users.column.bio
      feature = profile_split
    }
  }
  primary_key { columns = [column.user_id] }
  foreign_key "user_profiles_user_id_fkey" {
    columns    = [column.user_id]
    references = [table.users.column.id]
    on_delete  = cascade
  }
}
"#;

    const TABLE_RENAME: &str = r#"
feature "rename_users" { lifecycle = true }

table "accounts" {
  replaces {
    table   = table.users
    feature = rename_users
  }
  column "id" { type = int }
  primary_key { columns = [column.id] }
}

table "posts" {
  column "id" { type = int }
  column "user_id" { type = int }
  primary_key { columns = [column.id] }
  foreign_key "posts_user_fk" {
    columns    = [column.user_id]
    references = [table.accounts.column.id]
  }
}

view "account_ids" {
  sql = "SELECT accounts.id FROM accounts"
}

role "app" {
  login = true
}

grant {
  role       = role.app
  privileges = ["select"]
  on         = [table.accounts]
}
"#;

    #[test]
    fn a_table_rename_has_the_old_name_before_expand() {
        let at = |stage: &str| parse_str_with(TABLE_RENAME, &flags(&[("rename_users", stage)])).unwrap();
        let off = at("off");
        assert!(off.schema.tables.contains_key("users") && !off.schema.tables.contains_key("accounts"));
        assert_eq!(off.schema.tables["posts"].foreign_keys[0].ref_table, "users");
        assert_eq!(off.schema.views["account_ids"].sql, "SELECT accounts.id FROM users AS accounts");
        assert!(off.schema.grants.iter().all(|g| g.object == "users"));
        for stage in ["expand", "migrate", "contract"] {
            let loaded = at(stage);
            assert!(loaded.schema.tables.contains_key("accounts"), "{stage}");
            assert_eq!(loaded.schema.tables["posts"].foreign_keys[0].ref_table, "accounts");
            assert_eq!(loaded.schema.table_replaces.len(), 1);
            assert_eq!(loaded.schema.table_replaces[0].old, "users");
        }
        assert!(off.bindings.iter().any(|b| b.element == Element::View { view: "users".into() }));
        // No pairs: every rollback keeps every write (one table, two names).
        assert!(off.pairs.is_empty());
    }

    #[test]
    fn unparseable_views_naming_a_renamed_table_are_refused() {
        let src = format!(
            "{TABLE_RENAME}\nview \"odd\" {{\n  sql = \"SELECT id FROM users WHERE id = ??? 1\"\n}}\n"
        );
        // Off: the view reads the table as it is named.
        assert!(parse_str_with(&src, &flags(&[("rename_users", "off")])).is_ok());
        let e = parse_str_with(&src, &flags(&[("rename_users", "expand")])).unwrap_err().to_string();
        assert!(
            e.contains("view odd: may read table users") && e.contains("write it against accounts"),
            "{e}"
        );
        // Written against the new name, it can't be read under the old one before expand.
        let new_form = src.replace("FROM users WHERE", "FROM accounts WHERE");
        let e = parse_str_with(&new_form, &flags(&[("rename_users", "off")])).unwrap_err().to_string();
        assert!(e.contains("view odd: may read table accounts"), "{e}");
    }

    #[test]
    fn star_views_over_a_renamed_table() {
        // The rename alone changes no columns: `*` over the table is fine.
        let star =
            format!("{TABLE_RENAME}\nview \"everything\" {{\n  sql = \"SELECT * FROM accounts\"\n}}\n");
        let loaded = parse_str_with(&star, &flags(&[("rename_users", "off")])).unwrap();
        assert!(loaded.star_views.is_empty(), "{:?}", loaded.warnings);
        // `*` under the old name, over a table another feature adds a column to, is caught.
        let src = TABLE_RENAME
            .replace(
                "feature \"rename_users\" { lifecycle = true }",
                "feature \"rename_users\" { lifecycle = true }\nfeature \"add_bio\" { lifecycle = true }",
            )
            .replace(
                "  column \"id\" { type = int }\n  primary_key { columns = [column.id] }\n}\n\ntable \"posts\"",
                "  column \"id\" { type = int }\n  column \"bio\" {\n    type = text\n    from { feature = add_bio }\n  }\n  primary_key { columns = [column.id] }\n}\n\ntable \"posts\"",
            );
        assert!(src.contains("add_bio }"), "{src}");
        let old_form = format!("{src}\nview \"everything\" {{\n  sql = \"SELECT * FROM users\"\n}}\n");
        let loaded = parse_str_with(&old_form, &flags(&[("rename_users", "off")])).unwrap();
        assert!(
            loaded.star_views.iter().any(|s| s.features.contains(&"add_bio".to_string())),
            "{:?}",
            loaded.warnings
        );
    }

    #[test]
    fn table_renames_must_make_sense() {
        let err =
            |src: &str| parse_str_with(src, &flags(&[("rename_users", "expand")])).unwrap_err().to_string();
        let e = err(&format!("{TABLE_RENAME}\ntable \"users\" {{\n  column \"id\" {{ type = int }}\n}}\n"));
        assert!(e.contains("table `users` is still declared"), "{e}");
        let e = err(&TABLE_RENAME.replace("  replaces {", "  renamed_from = \"people\"\n  replaces {"));
        assert!(e.contains("`renamed_from` and a table-level `replaces`"), "{e}");
        let e = err(&TABLE_RENAME
            .replace("feature = rename_users\n  }", "feature = rename_users\n    mode = \"copy\"\n  }"));
        assert!(e.contains("takes no `mode`"), "{e}");
        let e = err(&TABLE_RENAME.replace("table   = table.users", "table   = table.accounts"));
        assert!(e.contains("cannot replace itself"), "{e}");
        let e = err(&TABLE_RENAME.replace("table   = table.users", "column  = column.id"));
        assert!(e.contains("names a table"), "{e}");
        let e = err(&format!("{TABLE_RENAME}\nview \"users\" {{\n  sql = \"SELECT 1\"\n}}\n"));
        assert!(e.contains("compatibility view"), "{e}");
        let twice = TABLE_RENAME.replace(
            "table \"posts\" {",
            "table \"people\" {\n  replaces {\n    table   = table.users\n    feature = rename_users\n  }\n  column \"id\" { type = int }\n}\n\ntable \"posts\" {",
        );
        assert!(err(&twice).contains("already replaced"), "{}", err(&twice));
        let plain = TABLE_RENAME.replace("{ lifecycle = true }", "{ default = false }");
        let e = parse_str(&plain).unwrap_err().to_string();
        assert!(e.contains("lifecycle"), "{e}");
    }

    fn split_at(src: &str, stage: &str) -> Loaded {
        parse_str_with(src, &flags(&[("profile_split", stage)])).unwrap_or_else(|e| panic!("{stage}: {e}"))
    }

    #[test]
    fn a_split_moves_columns_through_the_stages() {
        let off = split_at(SPLIT, "off");
        assert!(off.schema.tables["users"].columns.contains_key("bio"));
        assert!(!off.schema.tables["users"].columns["bio"].nullable, "the derived old column as declared");
        assert!(!off.schema.tables.contains_key("user_profiles"));
        assert!(off.schema.syncs.is_empty() && off.backfills.is_empty());

        let expand = split_at(SPLIT, "expand");
        assert!(expand.schema.tables["users"].columns["bio"].nullable);
        assert!(expand.schema.tables["user_profiles"].columns["bio"].nullable);
        assert_eq!(expand.schema.syncs.len(), 2, "both ways by default");
        let link = expand.backfills[0].across.as_ref().expect("a copy across");
        assert!(link.to_child);
        assert_eq!(link.key, vec![("id".to_string(), "user_id".to_string())]);
        let existing = &expand.existing_columns;
        assert_eq!(existing.len(), 1);
        assert_eq!(
            (&*existing[0].feature, &*existing[0].table, &*existing[0].column),
            ("profile_split", "users", "bio")
        );
        assert_eq!((&*existing[0].new_table, &*existing[0].new_column), ("user_profiles", "bio"));
        assert!(
            expand.warnings.iter().any(|w| w.contains("users_bio_idx") && w.contains("another table")),
            "{:?}",
            expand.warnings
        );

        let contract = split_at(SPLIT, "contract");
        assert!(!contract.schema.tables["users"].columns.contains_key("bio"));
        assert!(!contract.schema.tables["users"].indexes.contains_key("users_bio_idx"));
        assert!(!contract.schema.tables["user_profiles"].columns["bio"].nullable);
        assert!(contract.schema.syncs.is_empty() && contract.backfills.is_empty());
        assert!(
            contract
                .bindings
                .iter()
                .any(|b| b.element == Element::Column { table: "users".into(), column: "bio".into() })
        );
    }

    #[test]
    fn a_merge_is_a_move_into_the_parent() {
        let merge = r#"
feature "profile_merge" { lifecycle = true }
table "users" {
  column "id" { type = bigint }
  column "bio" {
    type = text
    replaces {
      column  = table.user_profiles.column.bio
      feature = profile_merge
      sync    = "forward"
    }
  }
  primary_key { columns = [column.id] }
}
table "user_profiles" {
  until = profile_merge
  column "user_id" { type = bigint }
  primary_key { columns = [column.user_id] }
  foreign_key "fk" {
    columns    = [column.user_id]
    references = [table.users.column.id]
    on_delete  = cascade
  }
}
"#;
        let expand = split_at(&merge.replace("profile_merge", "profile_split"), "expand");
        assert_eq!(expand.schema.syncs.len(), 1);
        let sync = expand.schema.syncs.values().next().unwrap();
        assert_eq!(sync.table, "user_profiles");
        assert!(!sync.link.as_ref().unwrap().to_child);
        let contract = split_at(&merge.replace("profile_merge", "profile_split"), "contract");
        assert!(!contract.schema.tables.contains_key("user_profiles"));
        assert!(contract.schema.tables["users"].columns.contains_key("bio"));
    }

    #[test]
    fn moves_must_make_sense() {
        let err = |src: String| {
            parse_str_with(&src, &flags(&[("profile_split", "expand")])).unwrap_err().to_string()
        };
        let e = err(SPLIT.replace("on_delete  = cascade", "on_delete  = restrict"));
        assert!(e.contains("on_delete = cascade"), "{e}");
        let e = err(SPLIT.replace("  primary_key { columns = [column.user_id] }\n", ""));
        assert!(e.contains("keyed one to one"), "{e}");
        let e = err(SPLIT.replace(
            "feature = profile_split\n    }",
            "feature = profile_split\n      using = sql(\"x\")\n    }",
        ));
        assert!(e.contains("`using` does not apply"), "{e}");
        let e = err(SPLIT.replace("table.users.column.bio", "table.users.column.id"));
        assert!(e.contains("primary key"), "{e}");
        let e = err(SPLIT.replace("table.users.column.bio", "table.accounts.column.bio"));
        assert!(e.contains("table accounts is not declared"), "{e}");
    }

    fn view_at(src: &str, feature: &str, stage: &str, view: &str) -> Result<View> {
        parse_str_with(src, &flags(&[(feature, stage)])).map(|l| l.schema.views[view].clone())
    }

    const MERGE: &str = r#"
feature "profile_merge" { lifecycle = true }
table "users" {
  column "id" { type = bigint }
  column "bio" {
    type = text
    replaces {
      column  = table.user_profiles.column.bio
      feature = profile_merge
      sync    = "forward"
    }
  }
  primary_key { columns = [column.id] }
}
table "user_profiles" {
  until = profile_merge
  column "user_id" { type = bigint }
  primary_key { columns = [column.user_id] }
  foreign_key "fk" {
    columns    = [column.user_id]
    references = [table.users.column.id]
    on_delete  = cascade
  }
}
"#;

    /// A view reading a column that moves to another table reads the other table's copy, by a
    /// correlated scalar subquery on the one-to-one key, at the stages its own copy is absent
    /// (#68): an old-form view over a split's parent from contract, a final-shape view over a
    /// merge's parent before expand.
    #[test]
    fn views_read_moved_columns_from_the_other_table() {
        let split = format!(
            "{SPLIT}\nview \"bios\" {{\n  sql = \"SELECT u.id, u.bio FROM users u WHERE u.bio IS NOT NULL\"\n}}\n"
        );
        for stage in ["off", "expand", "migrate"] {
            let v = view_at(&split, "profile_split", stage, "bios").unwrap();
            assert_eq!(v.sql, "SELECT u.id, u.bio FROM users u WHERE u.bio IS NOT NULL", "{stage}");
        }
        let loaded = split_at(&split, "contract");
        let v = &loaded.schema.views["bios"];
        let read = "(SELECT _m.bio FROM user_profiles _m WHERE _m.user_id = u.id)";
        assert!(v.sql.contains(&format!("CAST(({read}) AS ruin_cast_0) AS bio")), "{}", v.sql);
        assert!(v.sql.contains(&format!("WHERE CAST(({read}) AS ruin_cast_1) IS NOT NULL")), "{}", v.sql);
        assert_eq!(v.casts.len(), 2);
        assert_eq!((v.casts[0].table.as_str(), v.casts[0].column.as_str()), ("users", "bio"));
        assert!(
            loaded
                .bindings
                .iter()
                .any(|b| b.feature == "profile_split" && b.element == Element::View { view: "bios".into() })
        );
        let warning =
            loaded.warnings.iter().find(|w| w.starts_with("view bios:")).expect("a read-only warning");
        assert!(
            warning.contains("on mysql the whole view")
                && warning.contains("from profile_split's contract on")
                && warning.contains("derived from user_profiles.bio (a subquery on the key)")
                && warning.contains("write user_profiles.bio directly")
                && warning.contains("against user_profiles.bio"),
            "{warning}"
        );

        // The view's own `_m` doesn't capture the subquery's.
        let taken =
            format!("{SPLIT}\nview \"bios\" {{\n  sql = \"SELECT _m.id, _m.bio FROM users _m\"\n}}\n");
        let v = view_at(&taken, "profile_split", "contract", "bios").unwrap();
        assert!(
            v.sql
                .contains("(SELECT _ruin__m.bio FROM user_profiles _ruin__m WHERE _ruin__m.user_id = _m.id)"),
            "{}",
            v.sql
        );

        // A merge: the final-shape view reads the child's copy before expand.
        let merge = format!("{MERGE}\nview \"bios\" {{\n  sql = \"SELECT id, bio FROM users\"\n}}\n");
        let v = view_at(&merge, "profile_merge", "off", "bios").unwrap();
        assert!(
            v.sql.contains("CAST(((SELECT _m.bio FROM user_profiles _m WHERE _m.user_id = users.id)) AS ruin_cast_0) AS bio"),
            "{}",
            v.sql
        );
        for stage in ["expand", "migrate", "contract"] {
            let v = view_at(&merge, "profile_merge", stage, "bios").unwrap();
            assert_eq!(v.sql, "SELECT id, bio FROM users", "{stage}");
        }
        let loaded = parse_str_with(&merge, &flags(&[("profile_merge", "off")])).unwrap();
        let warning =
            loaded.warnings.iter().find(|w| w.starts_with("view bios:")).expect("a read-only warning");
        assert!(warning.contains("until profile_merge reaches expand"), "{warning}");

        // An old-form view over the merged child has nowhere to read from once it goes: `before`.
        let child =
            format!("{MERGE}\nview \"bios\" {{\n  sql = \"SELECT user_id, bio FROM user_profiles\"\n}}\n");
        assert!(view_at(&child, "profile_merge", "migrate", "bios").is_ok());
        let e = view_at(&child, "profile_merge", "contract", "bios").unwrap_err().to_string();
        assert!(e.contains("reads user_profiles, which is absent") && e.contains("`before"), "{e}");
        // Nor a final-shape view over a split's new child before it exists.
        let new_child =
            format!("{SPLIT}\nview \"bios\" {{\n  sql = \"SELECT user_id, bio FROM user_profiles\"\n}}\n");
        let e = view_at(&new_child, "profile_split", "off", "bios").unwrap_err().to_string();
        assert!(e.contains("reads user_profiles, which is absent") && e.contains("`before"), "{e}");
    }

    const BEFORE: &str = r#"
view "user_bios" {
  sql = "SELECT u.id, p.bio FROM users u LEFT JOIN user_profiles p ON p.user_id = u.id"
  before {
    feature = profile_split
    sql     = "SELECT id, bio FROM users"
  }
}
"#;

    /// `before { feature = f[.stage], sql }`: `before.sql` while the feature is below the stage
    /// (contract by default), `sql` from then on, neither derived (#68).
    #[test]
    fn before_overrides_a_view_for_one_feature() {
        let src = format!("{SPLIT}{BEFORE}");
        let final_sql = "SELECT u.id, p.bio FROM users u LEFT JOIN user_profiles p ON p.user_id = u.id";
        for (stage, sql) in [
            ("off", "SELECT id, bio FROM users"),
            ("expand", "SELECT id, bio FROM users"),
            ("migrate", "SELECT id, bio FROM users"),
            ("contract", final_sql),
        ] {
            let loaded = split_at(&src, stage);
            assert_eq!(loaded.schema.views["user_bios"].sql, sql, "{stage}");
            assert!(loaded.schema.views["user_bios"].casts.is_empty());
            assert_eq!(loaded.befores.get("user_bios").map(String::as_str), Some("profile_split"));
            let bound = Binding {
                feature: "profile_split".into(),
                element: Element::View { view: "user_bios".into() },
            };
            assert!(loaded.bindings.contains(&bound), "{stage}");
        }
        // With a stage.
        let at_migrate =
            src.replace("feature = profile_split\n    sql", "feature = profile_split.migrate\n    sql");
        assert_eq!(
            view_at(&at_migrate, "profile_split", "expand", "user_bios").unwrap().sql,
            "SELECT id, bio FROM users"
        );
        assert_eq!(view_at(&at_migrate, "profile_split", "migrate", "user_bios").unwrap().sql, final_sql);
        // `off` is not a stage to switch at.
        let at_off = src.replace("feature = profile_split\n    sql", "feature = profile_split.off\n    sql");
        assert!(
            view_at(&at_off, "profile_split", "off", "user_bios").unwrap_err().to_string().contains("before")
        );

        // Each text must read what exists where it is used.
        let stale = src.replace(final_sql, "SELECT id, bio FROM users");
        assert!(view_at(&stale, "profile_split", "migrate", "user_bios").is_ok());
        let e = view_at(&stale, "profile_split", "contract", "user_bios").unwrap_err().to_string();
        assert!(e.contains("its `sql` reads users.bio, which is absent at this stage"), "{e}");
        let wrong =
            src.replace("\"SELECT id, bio FROM users\"", "\"SELECT user_id, bio FROM user_profiles\"");
        let e = view_at(&wrong, "profile_split", "off", "user_bios").unwrap_err().to_string();
        assert!(e.contains("its `before.sql` reads user_profiles, which is absent"), "{e}");

        let err = |src: &str| view_at(src, "profile_split", "off", "user_bios").unwrap_err().to_string();
        let two = src.replace(
            "  before {",
            "  before {\n    feature = profile_split\n    sql     = \"SELECT 1\"\n  }\n  before {",
        );
        assert!(err(&two).contains("at most one `before`"), "{}", err(&two));
        assert!(
            err(&src.replace("    sql     = \"SELECT id, bio FROM users\"\n", "")).contains("missing `sql`")
        );
        assert!(
            err(&src.replace("    feature = profile_split\n    sql", "    sql"))
                .contains("missing `feature`")
        );
        assert!(err(&src.replace("  before {", "  after {")).contains("unexpected block `after`"));

        // A second feature: refused at every stage, with the suggestion of a new view.
        let rename = r#"
feature "email_rename" { lifecycle = true }
"#;
        let second = format!("{SPLIT}{rename}{}", BEFORE.replace("SELECT id, bio FROM users", "SELECT id, bio, email FROM users"))
            .replace(
                "  column \"email\" { type = text }",
                "  column \"email\" { type = text }\n  column \"email_address\" {\n    type = text\n    replaces {\n      column  = column.email\n      feature = email_rename\n    }\n  }",
            );
        let e = parse_str_with(&second, &flags(&[("profile_split", "off"), ("email_rename", "off")]))
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("view user_bios: has `before` for profile_split, and also reads users.email")
                && e.contains("Declare a new view for email_rename"),
            "{e}"
        );
        let until =
            format!("{SPLIT}{rename}{}", BEFORE.replace("  before {", "  until = email_rename\n  before {"));
        let e = parse_str_with(&until, &flags(&[("profile_split", "off")])).unwrap_err().to_string();
        assert!(
            e.contains("follows one lifecycle feature") && e.contains("new view for email_rename"),
            "{e}"
        );
    }

    /// The two-blocks-one-name pattern is an error, showing the `before` block that reads the
    /// same at every stage (#68).
    #[test]
    fn two_view_blocks_under_one_name_point_at_before() {
        let two = format!(
            r#"{SPLIT}
view "user_bios" {{
  sql   = "SELECT id, bio FROM users"
  until = profile_split
}}
view "user_bios" {{
  sql = "SELECT u.id, p.bio FROM users u LEFT JOIN user_profiles p ON p.user_id = u.id"
  from {{ feature = profile_split.contract }}
}}
"#
        );
        for stage in ["off", "contract"] {
            let e = parse_str_with(&two, &flags(&[("profile_split", stage)])).unwrap_err().to_string();
            assert!(e.contains("view `user_bios` is declared 2 times"), "{e}");
            let block = e.split_once("plans no changes):\n").expect("the equivalent block").1;
            assert_eq!(block, BEFORE.trim(), "{e}");
        }
        // With a stage, and the dependencies kept.
        let at_migrate = two
            .replace("until = profile_split", "until = profile_split.migrate")
            .replace("profile_split.contract }", "profile_split.migrate }\n  depends_on = [table.users]")
            .replace(
                "  until = profile_split.migrate\n",
                "  until = profile_split.migrate\n  depends_on = [table.users, view.x]\n",
            );
        let e = parse_str_with(&at_migrate, &flags(&[("profile_split", "off")])).unwrap_err().to_string();
        assert!(
            e.contains(
                "  depends_on = [table.users, view.x]\n  before {\n    feature = profile_split.migrate\n"
            ),
            "{e}"
        );
        // Anything else: the shape of the fix.
        let other = two.replace("  until = profile_split\n", "  enabled = false\n");
        let e = parse_str_with(&other, &flags(&[("profile_split", "off")])).unwrap_err().to_string();
        assert!(e.contains("declared 2 times") && e.contains("feature = <feature>"), "{e}");
        // On/off variants are one view at a time, as before; both on at once is an error.
        let on_off = |second: &str| {
            format!(
                "feature \"v2\" {{ default = false }}\ntable \"t\" {{\n  column \"id\" {{ type = int }}\n}}\n\
                 view \"v\" {{\n  enabled = !feature.v2\n  sql     = \"SELECT id FROM t\"\n}}\n\
                 view \"v\" {{\n  enabled = {second}\n  sql     = \"SELECT id + 1 AS id FROM t\"\n}}\n"
            )
        };
        for v2 in ["off", "on"] {
            let loaded = parse_str_with(&on_off("feature.v2"), &flags(&[("v2", v2)])).unwrap();
            assert_eq!(loaded.schema.views["v"].sql.contains("+ 1"), v2 == "on");
        }
        let e = parse_str_with(&on_off("true"), &flags(&[("v2", "off")])).unwrap_err().to_string();
        assert!(e.contains("defined twice"), "{e}");
    }

    /// A column filled by copying has no default until contract (#21, #27); the sync knows the
    /// declared one. Differing defaults on a copy pair are warned about.
    #[test]
    fn copied_columns_get_their_default_at_contract() {
        let src = |old_default: &str| {
            format!(
                r#"
feature "f" {{ lifecycle = true }}
table "t" {{
  column "id" {{ type = int }}
  column "a" {{
    type = text
    {old_default}
  }}
  column "b" {{
    type    = text
    default = "d"
    replaces {{
      column  = column.a
      feature = f
    }}
  }}
  primary_key {{ columns = [column.id] }}
}}
"#
            )
        };
        let same = src("default = \"d\"");
        for stage in ["expand", "migrate"] {
            let loaded = parse_str_with(&same, &flags(&[("f", stage)])).unwrap();
            let t = &loaded.schema.tables["t"];
            assert_eq!(t.columns["b"].default, None, "{stage}");
            assert_eq!(t.columns["a"].default.as_deref(), Some("'d'"), "{stage}: the old column keeps it");
            // a has a default, so a NULL in it was written on purpose: no default for both-unset.
            let sync = loaded.schema.syncs.values().next().unwrap();
            assert_eq!(sync.default, None);
            assert!(loaded.backfills.iter().all(|b| b.synced));
            assert!(loaded.warnings.iter().all(|w| !w.contains("has default")), "{:?}", loaded.warnings);
        }
        let contract = parse_str_with(&same, &flags(&[("f", "contract")])).unwrap();
        assert_eq!(contract.schema.tables["t"].columns["b"].default.as_deref(), Some("'d'"));

        let differ = parse_str_with(&src("default = \"x\""), &flags(&[("f", "expand")])).unwrap();
        let warning = differ.warnings.iter().find(|w| w.contains("has default")).expect("warned");
        assert!(warning.contains("column a has default 'x' and t.b declares 'd'"), "{warning}");
        assert!(!warning.contains("  "), "{warning}");
        // No default on the old column: an insert leaving both unset gets the new one's.
        let none = parse_str_with(&src(""), &flags(&[("f", "expand")])).unwrap();
        assert!(none.warnings.iter().all(|w| !w.contains("has default")), "{:?}", none.warnings);
        let warning = none.warnings.iter().find(|w| w.contains("has no default")).expect("warned");
        assert!(warning.contains("column a has no default and t.b declares 'd'"), "{warning}");
        assert!(!warning.contains("  "), "{warning}");
        assert_eq!(none.schema.syncs.values().next().unwrap().default.as_deref(), Some("'d'"));
    }

    /// A split into a table that already exists (#54): its pairs refuse leaving off (the
    /// transition rules do it), and a feature already past off is still refused while a column
    /// of the table would block the rows the copy inserts.
    #[test]
    fn splits_into_existing_tables_are_checked() {
        let src = |extra: &str| {
            format!(
                r#"
feature "f" {{ lifecycle = true }}
table "users" {{
  column "id" {{ type = int }}
  primary_key {{ columns = [column.id] }}
}}
table "profiles" {{
  column "user_id" {{ type = int }}
  {extra}
  column "bio" {{
    type = text
    replaces {{
      column  = table.users.column.bio
      feature = f
    }}
  }}
  primary_key {{ columns = [column.user_id] }}
  foreign_key "profiles_user_fk" {{
    columns    = [column.user_id]
    references = [table.users.column.id]
    on_delete  = cascade
  }}
}}
"#
            )
        };
        let required = src("column \"avatar\" {\n    type = text\n    null = false\n  }");
        let e = parse_str_with(&required, &flags(&[("f", "expand")])).unwrap_err().to_string();
        assert!(e.contains("avatar is NOT NULL without a default"), "{e}");
        for stage in ["off", "expand", "contract"] {
            let loaded =
                parse_str_with(&src("column \"avatar\" { type = text }"), &flags(&[("f", stage)])).unwrap();
            let why = loaded.pairs.iter().find_map(|p| p.refuses_expand.clone()).expect(stage);
            assert!(why.contains("into profiles, which already exists"), "{why}");
            assert!(why.contains("new table instead") && !why.contains("  "), "{why}");
            assert!(loaded.warnings.iter().all(|w| !w.contains("already exists")), "{:?}", loaded.warnings);
        }
        // A table the feature creates is no existing table.
        let created =
            src("").replace("table \"profiles\" {\n", "table \"profiles\" {\n  from { feature = f }\n");
        let loaded = parse_str_with(&created, &flags(&[("f", "off")])).unwrap();
        assert!(loaded.pairs.iter().all(|p| p.refuses_expand.is_none()));
    }
}
