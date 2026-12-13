//! Format-preserving edits to schema files.

use std::collections::{BTreeMap, BTreeSet};

use hcl_edit::Decorate;
use hcl_edit::structure::Body;

use crate::{Error, Loaded, Result, single_ref};

/// What finishing a feature writes besides removing its bindings, worked out from the schema at
/// contract (see [`finish_inputs`]).
#[derive(Debug, Default, Clone)]
pub struct FinishInputs {
    /// Views to rewrite with this SQL: their contract-stage form, switched to the new columns.
    pub view_sql: BTreeMap<String, String>,
    /// Constraints `replaces` carried to new columns. Finishing writes them into their tables,
    /// in place of the constraint each was carried from, since afterwards nothing derives them.
    pub carried: Vec<crate::CarriedConstraint>,
    /// Columns the feature removes, as `(table, column)`.
    pub removed_columns: BTreeSet<(String, String)>,
    /// Every foreign key at contract, by `(table, name)`, with its `references` as HCL. A foreign
    /// key referencing a removed column is rewritten to this, or deleted if it is not here (it
    /// was dropped at contract, having nowhere to move to).
    pub foreign_keys: BTreeMap<(String, String), String>,
    /// Data steps attached to the feature: finishing deletes them (they have run everywhere; their
    /// records stay in the databases) and drops them from other steps' `after`.
    pub steps: BTreeSet<String>,
    /// Columns the feature moves to another table, as `(table, column)`: finishing deletes their
    /// old declarations (and the constraints on them), as for a column a `replaces` replaced.
    pub moved_out: BTreeSet<(String, String)>,
    /// Views whose derived SQL (in `view_sql`) has casts, spelled as the engine given spells them.
    pub cast_views: BTreeSet<String>,
    /// Views with a `before` block for the feature: finishing deletes the block, and leaves
    /// `sql` (the final shape) as it is.
    pub befores: BTreeSet<String>,
    /// Views in `view_sql` that read a moved column from the other table by a subquery: better
    /// rewritten as a join.
    pub cross_table_views: BTreeSet<String>,
}

/// How `feature finish` spells a derived view's casts: the engine's (`Dialect::view_cast`), so
/// the SQL it writes is the SQL the database has.
pub type CastType<'a> = ruin_core::views::CastStandIn<'a>;

/// [`FinishInputs`] for `feature`, from the schema files loaded with it at contract. Derived
/// views are written with their casts as `cast_type` spells them (`|_, _, _| None`: uncast, which
/// every engine accepts); [`FinishInputs::cast_views`] lists the views that had casts.
pub fn finish_inputs(
    at_contract: &Loaded,
    feature: &str,
    cast_type: CastType,
) -> std::result::Result<FinishInputs, String> {
    use ruin_core::lifecycle::Element;
    let schema = &at_contract.schema;
    let mut inputs = FinishInputs::default();
    for binding in at_contract.bindings.iter().filter(|b| b.feature == feature) {
        match &binding.element {
            // A view `until` the feature is absent at contract: finishing deletes it instead.
            Element::View { view } if at_contract.befores.get(view).is_some_and(|f| f == feature) => {
                inputs.befores.insert(view.clone());
            }
            Element::View { view } => {
                if let Some(v) = schema.views.get(view) {
                    let moved = |c: &ruin_core::schema::ViewCast| {
                        at_contract.moves.iter().any(|m| {
                            m.feature == feature && m.from_table == c.table && m.from_column == c.column
                        })
                    };
                    if v.casts.iter().any(moved) {
                        inputs.cross_table_views.insert(view.clone());
                    }
                    if !v.casts.is_empty() {
                        inputs.cast_views.insert(view.clone());
                    }
                    inputs.view_sql.insert(view.clone(), ruin_core::views::rendered_sql(v, cast_type)?);
                }
            }
            Element::Column { table, column }
                if schema.tables.get(table).is_some_and(|t| !t.columns.contains_key(column)) =>
            {
                inputs.removed_columns.insert((table.clone(), column.clone()));
            }
            _ => {}
        }
    }
    inputs.moved_out = at_contract
        .moves
        .iter()
        .filter(|m| m.feature == feature)
        .map(|m| (m.from_table.clone(), m.from_column.clone()))
        .collect();
    inputs.carried = at_contract.carried.iter().filter(|c| c.feature == feature).cloned().collect();
    inputs.steps = schema
        .steps
        .values()
        .filter(|s| s.when.as_ref().is_some_and(|w| w.feature() == feature))
        .map(|s| s.name.clone())
        .collect();
    for table in schema.tables.values() {
        for fk in &table.foreign_keys {
            inputs
                .foreign_keys
                .insert((table.name.clone(), fk.display_name(&table.name)), crate::references_hcl(fk));
        }
    }
    Ok(inputs)
}

/// Adds to `inputs` the views that still read a table `feature` (a table-level `replaces`)
/// renamed under its old name qualified with the managed schema (`main.users`, `public.users`):
/// loading rewrote the unqualified names, but only the database knows which qualifier is its
/// schema. `namespace`: that schema, where known (every environment agreeing on it). Where it
/// isn't, a view qualifying the old name at all is refused, named, rather than left to break once
/// nothing maps the name any more.
pub fn finish_qualified_views(
    at_contract: &Loaded,
    feature: &str,
    inputs: &mut FinishInputs,
    namespace: ruin_core::views::InSchema<'_>,
) -> std::result::Result<(), String> {
    use ruin_core::views::{InSchema, reads_table, rename_table_in_view};
    let schema = &at_contract.schema;
    let mut unknown = Vec::new();
    for r in schema.table_replaces.iter().filter(|r| r.feature == feature) {
        for view in schema.views.values() {
            let sql = inputs.view_sql.get(&view.name).cloned().unwrap_or_else(|| view.sql.clone());
            if namespace == InSchema::Unknown {
                if reads_table(&sql, &r.old, InSchema::Any) == Some(true) {
                    unknown.push(view.name.clone());
                }
                continue;
            }
            if let Some(new) = rename_table_in_view(&sql, &r.old, &r.new, namespace)
                && new != sql
            {
                inputs.view_sql.insert(view.name.clone(), new);
            }
        }
    }
    if unknown.is_empty() {
        return Ok(());
    }
    Err(format!(
        "view {} names the table {feature} renamed with a schema qualifier, and ruin can't tell which schema the \
         databases use (give --url, or a url for every environment, all of one schema), so it can't rewrite \
         {} to the new name; write {} against the new name, then finish",
        unknown.join(", view "),
        if unknown.len() == 1 { "it" } else { "them" },
        if unknown.len() == 1 { "it" } else { "them" },
    ))
}

/// What [`finish_feature`] changed in one file.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct FinishReport {
    /// Elements deleted because they were `until` the feature (the old structures).
    pub removed: Vec<String>,
    /// Elements whose `from` binding was dropped (the new structures, now permanent).
    pub made_permanent: Vec<String>,
    /// Views whose SQL was rewritten to read the new columns (ruin switched them at contract;
    /// after finishing there is no mapping left, so the switch is written into the file).
    pub switched_views: Vec<String>,
    /// Views whose `before` block for the feature was deleted (their `sql` stays).
    pub removed_befores: Vec<String>,
    /// Constraints `replaces` carried to the new columns, now written out.
    pub carried: Vec<String>,
    /// Foreign keys whose `references` moved from a removed column to its replacement.
    pub retargeted: Vec<String>,
    /// Data steps attached to the feature, deleted.
    pub removed_steps: Vec<String>,
    pub removed_declaration: bool,
}

impl FinishReport {
    pub fn is_empty(&self) -> bool {
        self.removed.is_empty()
            && self.made_permanent.is_empty()
            && self.switched_views.is_empty()
            && self.removed_befores.is_empty()
            && self.carried.is_empty()
            && self.retargeted.is_empty()
            && self.removed_steps.is_empty()
            && !self.removed_declaration
    }
}

/// Cleans up after a lifecycle feature has reached `contract` everywhere: deletes elements
/// marked `until` it, drops `from` bindings to it (backfill included) and its shorthand blocks,
/// and removes its `feature` block. From `inputs`: views get their contract-stage SQL, constraints
/// `replaces` carried are written into their tables, and foreign keys referencing a removed
/// column reference its replacement (or are deleted, as at contract). Comments and formatting
/// elsewhere are kept.
pub fn finish_feature(src: &str, feature: &str, inputs: &FinishInputs) -> Result<(String, FinishReport)> {
    let mut body = hcl_edit::parser::parse_body(src).map_err(|e| Error::Invalid(e.to_string()))?;
    let mut report = FinishReport::default();

    let mut remove = Vec::new();
    for (i, mut structure) in body.iter_mut().enumerate() {
        let Some(block) = structure.as_block_mut() else { continue };
        let kind = block.ident.as_str().to_string();
        let name = block.labels.first().map(|l| l.as_str().to_string()).unwrap_or_default();
        if kind == "feature" && name == feature {
            report.removed_declaration = true;
            remove.push(i);
            continue;
        }
        if kind == "feature" {
            // A requirement on the finished feature always holds now.
            drop_requirement(&mut block.body, feature);
            continue;
        }
        let path = format!("{kind} {name}");
        if kind == "step" {
            if inputs.steps.contains(&name) {
                report.removed_steps.push(name);
                remove.push(i);
            } else {
                drop_finished_steps(&mut block.body, &inputs.steps);
            }
            continue;
        }
        if kind == "table" {
            let carried: Vec<&crate::CarriedConstraint> =
                inputs.carried.iter().filter(|c| c.table == name).collect();
            write_carried(&mut block.body, &carried, &path, &mut report)?;
        }
        // (A view `until` the feature goes whole, below: not counted twice.)
        if kind == "view"
            && shorthand_binds(&block.body, "before", feature)
            && !binds(&block.body, "until", feature)
        {
            block.body.remove_blocks("before");
            report.removed_befores.push(path.clone());
        }
        if kind == "view"
            && let Some(sql) = inputs.view_sql.get(&name)
            && let Some(mut attr) = block.body.get_attribute_mut("sql")
        {
            *attr.value_mut() = heredoc(sql)?;
            report.switched_views.push(path.clone());
        }
        let moved_out: Vec<String> = inputs
            .moved_out
            .iter()
            .filter(|(t, _)| kind == "table" && *t == name)
            .map(|(_, c)| c.clone())
            .collect();
        if clean(&mut block.body, feature, &path, &moved_out, &mut report) {
            remove.push(i);
            continue;
        }
        if kind == "table" {
            follow_references(&mut block.body, &name, inputs, &path, &mut report)?;
        }
    }
    remove_keeping_headers(&mut body, remove, true);
    // Don't leave the file starting with a blank line where a removed block was.
    if let Some(mut first) = body.iter_mut().next() {
        let prefix = first.decor().prefix().map(|p| p.to_string()).unwrap_or_default();
        first.decor_mut().set_prefix(prefix.trim_start_matches('\n').to_string());
    }
    Ok((body.to_string(), report))
}

/// Removes `feature` from another feature's `requires` list (and the list, once empty).
fn drop_requirement(body: &mut Body, feature: &str) {
    use hcl_edit::expr::Expression;
    let Some(attr) = body.get_attribute("requires") else { return };
    let Expression::Array(items) = &attr.value else { return };
    // Compared as parsed, so comments around an entry don't hide it.
    let names = |item: &Expression| {
        crate::features::requirement(&hcl::Expression::from(item.clone()), "").ok().map(|(name, _)| name)
    };
    let mut array = items.clone();
    let mut i = 0;
    while i < array.len() {
        if names(array.get(i).expect("in range")).as_deref() != Some(feature) {
            i += 1;
            continue;
        }
        // An entry's line comes from the one after it (`a, # about b` puts the comment before
        // b): the next entry takes the removed one's place and leading whitespace.
        let removed = array.remove(i);
        let prefix = removed.decor().prefix().cloned();
        if let (Some(next), Some(prefix)) = (array.get_mut(i), prefix) {
            next.decor_mut().set_prefix(prefix);
        }
    }
    if array.len() == items.len() {
        return;
    }
    if array.is_empty() {
        body.remove_attribute("requires");
        return;
    }
    if let Some(mut attr) = body.get_attribute_mut("requires") {
        *attr.value_mut() = Expression::Array(array);
    }
}

/// Removes finished steps from a remaining step's `after` list (and the list, once empty).
fn drop_finished_steps(body: &mut Body, finished: &BTreeSet<String>) {
    use hcl_edit::expr::{Array, Expression};
    let Some(attr) = body.get_attribute("after") else { return };
    let Expression::Array(items) = &attr.value else { return };
    let keep: Vec<Expression> = items
        .iter()
        .filter(|item| {
            let name = match hcl::Expression::from((*item).clone()) {
                hcl::Expression::String(s) => Some(s),
                other => single_ref(&other, "step"),
            };
            !name.is_some_and(|n| finished.contains(&n))
        })
        .cloned()
        .collect();
    if keep.len() == items.len() {
        return;
    }
    if keep.is_empty() {
        body.remove_attribute("after");
        return;
    }
    let mut array = Array::new();
    for item in keep {
        let mut item = item;
        item.decor_mut().clear();
        array.push(item);
    }
    if let Some(mut attr) = body.get_attribute_mut("after") {
        *attr.value_mut() = Expression::Array(array);
    }
}

/// Cleans one element's body; returns true if the element itself should be deleted.
/// `moved_out` names columns of this table that the feature moved to another table.
fn clean(
    body: &mut Body,
    feature: &str,
    path: &str,
    moved_out: &[String],
    report: &mut FinishReport,
) -> bool {
    if binds(body, "until", feature) {
        report.removed.push(path.to_string());
        return true;
    }
    if binds(body, "from", feature) {
        body.remove_attribute("from");
        body.remove_blocks("from");
        report.made_permanent.push(path.to_string());
    }
    // A table-level `replaces`: the table has its new name everywhere by now.
    if shorthand_binds(body, "replaces", feature) && replaced_columns(body).is_empty() {
        body.remove_blocks("replaces");
        report.made_permanent.push(path.to_string());
    }
    // A rebuild: the table is in its declared shape everywhere by now.
    if shorthand_binds(body, "rebuild", feature) {
        body.remove_blocks("rebuild");
        report.made_permanent.push(path.to_string());
    }
    if shorthand_binds(body, "tighten", feature) {
        body.remove_blocks("tighten");
        report.made_permanent.push(path.to_string());
    }
    // An enum's lifecycle rename: `values` already lists the new names.
    for block in [crate::LIFECYCLE_VALUE_RENAME, crate::DEPRECATED_VALUE_RENAME] {
        if shorthand_binds(body, block, feature) {
            body.remove_blocks(block);
            report.made_permanent.push(path.to_string());
        }
    }

    let mut remove = Vec::new();
    let mut removed_columns = Vec::new();
    // Old columns named by finished `replaces` blocks (declared ones are removed below).
    let mut replaced = moved_out.to_vec();
    for (i, mut structure) in body.iter_mut().enumerate() {
        let Some(child) = structure.as_block_mut() else { continue };
        let Some(label) = child.labels.first().map(|l| l.as_str().to_string()) else { continue };
        let child_path = format!("{path}, {} {label}", child.ident.as_str());
        if shorthand_binds(&child.body, "replaces", feature) {
            // A split's blocks each name the old column; a merge's `before` goes with its block.
            for old in replaced_columns(&child.body) {
                if !replaced.contains(&old) {
                    replaced.push(old);
                }
            }
            child.body.remove_blocks("replaces");
            report.made_permanent.push(child_path.clone());
        }
        if clean(&mut child.body, feature, &child_path, &[], report) {
            remove.push(i);
            if child.ident.as_str() == "column" {
                removed_columns.push(label);
            }
        }
    }
    for (i, structure) in body.iter().enumerate() {
        let Some(child) = structure.as_block() else { continue };
        let Some(label) = child.labels.first().map(|l| l.as_str().to_string()) else { continue };
        if child.ident.as_str() == "column" && replaced.contains(&label) && !remove.contains(&i) {
            report.removed.push(format!("{path}, column {label}"));
            remove.push(i);
            removed_columns.push(label);
        }
    }
    // An undeclared old column (derived by `replaces`) has no block to remove, but its
    // constraints are still declared and must go.
    for old in replaced {
        if !removed_columns.contains(&old) {
            removed_columns.push(old);
        }
    }
    remove.sort_unstable();
    // Constraints follow their columns: those on a removed column go too.
    if !removed_columns.is_empty() {
        for (i, structure) in body.iter().enumerate() {
            let Some(child) = structure.as_block() else { continue };
            if remove.contains(&i)
                || !matches!(child.ident.as_str(), "index" | "unique" | "foreign_key" | "check")
            {
                continue;
            }
            if constraint_columns(&child.body).iter().any(|c| removed_columns.contains(c)) {
                let label = child.labels.first().map(|l| l.as_str()).unwrap_or_default();
                report.removed.push(format!("{path}, {} {label}", child.ident.as_str()));
                remove.push(i);
            }
        }
        remove.sort_unstable();
    }
    remove_keeping_headers(body, remove, false);
    false
}

/// Foreign keys in a table referencing a column the feature removed: rewritten to what they
/// reference at contract, or deleted if they were dropped then.
fn follow_references(
    body: &mut Body,
    table: &str,
    inputs: &FinishInputs,
    path: &str,
    report: &mut FinishReport,
) -> Result<()> {
    let mut remove = Vec::new();
    for (i, mut structure) in body.iter_mut().enumerate() {
        let Some(child) = structure.as_block_mut() else { continue };
        if child.ident.as_str() != "foreign_key" {
            continue;
        }
        let Some(name) = child.labels.first().map(|l| l.as_str().to_string()) else { continue };
        let parsed: hcl::Body = child.body.clone().into();
        let Ok((ref_table, ref_columns)) = crate::reference_list(&parsed, "") else { continue };
        if !ref_columns.iter().any(|c| inputs.removed_columns.contains(&(ref_table.clone(), c.clone()))) {
            continue;
        }
        let child_path = format!("{path}, foreign_key {name}");
        match inputs.foreign_keys.get(&(table.to_string(), name.clone())) {
            Some(references) => {
                let snippet = format!("references = {references}\n");
                let parsed =
                    hcl_edit::parser::parse_body(&snippet).map_err(|e| Error::Invalid(e.to_string()))?;
                let value = parsed.get_attribute("references").expect("parsed above").value.clone();
                if let Some(mut attr) = child.body.get_attribute_mut("references") {
                    let decor = attr.value.decor().clone();
                    *attr.value_mut() = value;
                    *attr.value_mut().decor_mut() = decor;
                }
                report.retargeted.push(child_path);
            }
            None => {
                report.removed.push(child_path);
                remove.push(i);
            }
        }
    }
    remove_keeping_headers(body, remove, false);
    Ok(())
}

/// Writes carried constraints into a table body, each in the place of the constraint it was
/// carried from (keeping that one's leading comment; the old one goes with its column), or at the
/// end if that one is not found.
fn write_carried(
    body: &mut Body,
    carried: &[&crate::CarriedConstraint],
    path: &str,
    report: &mut FinishReport,
) -> Result<()> {
    for c in carried {
        let parsed = hcl_edit::parser::parse_body(&format!("\n{}", c.hcl))
            .map_err(|e| Error::Invalid(e.to_string()))?;
        let Some(mut block) = parsed.into_iter().next() else { continue };
        let source = body.iter().position(|s| {
            s.as_block().is_some_and(|b| {
                b.ident.as_str() == c.kind && b.labels.first().is_some_and(|l| l.as_str() == c.source)
            })
        });
        match source {
            Some(i) => {
                // Insert before the source: it still names the old column, and is removed with it.
                let prefix = body.iter().nth(i).and_then(|s| s.decor().prefix().map(|p| p.to_string()));
                let prefix = prefix.unwrap_or_default();
                let indent = prefix.rsplit('\n').next().unwrap_or_default().to_string();
                block.decor_mut().set_prefix(prefix.clone());
                if let Some(mut next) = body.iter_mut().nth(i) {
                    next.decor_mut().set_prefix(indent);
                }
                body.insert(i, block);
            }
            None => body.push(block),
        }
        report.carried.push(format!("{path}, {} {}", c.kind, c.name));
    }
    Ok(())
}

/// `<<-SQL` heredoc holding `sql`, indented for a top-level block's attribute.
fn heredoc(sql: &str) -> Result<hcl_edit::expr::Expression> {
    let lines: String = sql.trim().lines().map(|l| format!("    {}\n", l.trim_end())).collect();
    let snippet = format!("sql = <<-SQL\n{lines}  SQL\n");
    let body = hcl_edit::parser::parse_body(&snippet).map_err(|e| Error::Invalid(e.to_string()))?;
    Ok(body.get_attribute("sql").expect("parsed above").value.clone())
}

/// Columns a constraint block refers to: `columns = [column.a, "b"]` and `include = [...]`, the
/// identifiers in a check's `expr = sql("...")` or an index's `where = sql("...")`, and an
/// index's `key { column = ... }` and `key { expr = sql("...") }` blocks.
fn constraint_columns(body: &Body) -> Vec<String> {
    let mut cols = Vec::new();
    for list in ["columns", "include"] {
        if let Some(attr) = body.get_attribute(list)
            && let hcl::Expression::Array(items) = hcl::Expression::from(attr.value.clone())
        {
            cols.extend(items.iter().filter_map(|item| match item {
                hcl::Expression::String(s) => Some(s.clone()),
                _ => single_ref(item, "column"),
            }));
        }
    }
    if let Some(attr) = body.get_attribute("column") {
        let expr = hcl::Expression::from(attr.value.clone());
        cols.extend(match &expr {
            hcl::Expression::String(s) => Some(s.clone()),
            _ => single_ref(&expr, "column"),
        });
    }
    for sql_attr in ["expr", "where"] {
        if let Some(attr) = body.get_attribute(sql_attr) {
            let sql = match hcl::Expression::from(attr.value.clone()) {
                hcl::Expression::FuncCall(call) => match call.args.first() {
                    Some(hcl::Expression::String(s)) => s.clone(),
                    Some(hcl::Expression::TemplateExpr(t)) => t.to_string(),
                    _ => attr.value.to_string(),
                },
                hcl::Expression::String(s) => s,
                _ => attr.value.to_string(),
            };
            cols.extend(ruin_core::views::referenced_columns(&sql));
        }
    }
    for key in body.blocks().filter(|b| b.ident.as_str() == "key") {
        cols.extend(constraint_columns(&key.body));
    }
    cols
}

/// Removes structures by index. A removed element's leading comment goes with it, except any
/// part separated from it by a blank line (a file or section header), which moves to the
/// following element. At the top of a file (`file_level` and the first element), the whole
/// comment is kept: a header written directly above the first block can't be told apart from
/// that block's own comment, and losing a hand-written header is worse than keeping a line.
fn remove_keeping_headers(body: &mut Body, indices: Vec<usize>, file_level: bool) {
    for i in indices.into_iter().rev() {
        let removed = body.remove(i);
        let mut prefix = removed.decor().prefix().map(|p| p.to_string()).unwrap_or_default();
        let Some(mut next) = body.iter_mut().nth(i) else { continue };
        let existing = next.decor().prefix().map(|p| p.to_string()).unwrap_or_default();
        if file_level && i == 0 && prefix.trim_start().starts_with('#') {
            if !prefix.ends_with("\n\n") {
                prefix = format!("{}\n\n", prefix.trim_end_matches('\n'));
            }
            next.decor_mut().set_prefix(format!("{prefix}{}", existing.trim_start_matches('\n')));
        } else if let Some(split) = prefix.rfind("\n\n") {
            let header = &prefix[..split + 2];
            next.decor_mut().set_prefix(format!("{header}{}", existing.trim_start_matches('\n')));
        } else if prefix.starts_with('\n') && !existing.starts_with('\n') {
            // Keep the blank line that separated the removed element from what came before.
            next.decor_mut().set_prefix(format!("\n{existing}"));
        }
    }
}

/// Whether a `replaces` / `tighten` block in `body` has `feature = <feature>`.
fn shorthand_binds(body: &Body, block: &str, feature: &str) -> bool {
    body.blocks()
        .filter(|b| b.ident.as_str() == block)
        .any(|b| b.body.get_attribute("feature").is_some_and(|a| refers_to(&a.value.to_string(), feature)))
}

/// The old columns a `replaces` block names: `column = column.<name>`, or a merge's `columns =
/// [...]`.
fn replaced_columns(body: &Body) -> Vec<String> {
    let Some(block) = body.blocks().find(|b| b.ident.as_str() == "replaces") else { return Vec::new() };
    if let Some(attr) = block.body.get_attribute("column") {
        let expr = hcl::Expression::from(attr.value.clone());
        return single_ref(&expr, "column").into_iter().collect();
    }
    let Some(attr) = block.body.get_attribute("columns") else { return Vec::new() };
    match hcl::Expression::from(attr.value.clone()) {
        hcl::Expression::Array(items) => items
            .iter()
            .filter_map(|item| match item {
                hcl::Expression::String(s) => Some(s.clone()),
                _ => single_ref(item, "column"),
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn refers_to(text: &str, feature: &str) -> bool {
    let text = text.trim();
    let text = text.strip_prefix("feature.").unwrap_or(text);
    text == feature || text.strip_prefix(feature).is_some_and(|rest| rest.starts_with('.'))
}

/// Whether `key = <ref>` or `key { feature = <ref> }` refers to `feature`.
fn binds(body: &Body, key: &str, feature: &str) -> bool {
    let refers = |text: &str| {
        let text = text.trim();
        let text = text.strip_prefix("feature.").unwrap_or(text);
        text == feature || text.strip_prefix(feature).is_some_and(|rest| rest.starts_with('.'))
    };
    if body.get_attribute(key).is_some_and(|a| refers(&a.value.to_string())) {
        return true;
    }
    body.blocks()
        .filter(|b| b.ident.as_str() == key)
        .any(|b| b.body.get_attribute("feature").is_some_and(|a| refers(&a.value.to_string())))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: &str = r#"# Users and their contact details.

feature "email_rename" { lifecycle = true }

feature "audit" { default = true }

table "users" {
  column "id" { type = int }

  # Old address column, being renamed.
  column "email" {
    type  = text
    null  = false
    until = email_rename
  }

  column "email_address" {
    type = text # canonical address
    null = false
    from {
      feature  = email_rename.expand
      backfill = column.email
    }
  }

  column "nickname" {
    type = text
    from { feature = email_rename }
  }

  unique "users_email_key" {
    columns = [column.email]
    until   = email_rename.contract
  }

  # Inherits the column's lifecycle: removed with it.
  check "email_has_at" {
    expr = sql("email LIKE '%@%'")
  }

  check "nickname_short" {
    expr = sql("length(nickname) < 30")
  }
}
"#;

    #[test]
    fn finishing_removes_the_features_steps() {
        let src = r#"feature "owners" { lifecycle = true }

table "accounts" {
  column "id" { type = int }
  primary_key { columns = [column.id] }
}

# Fills owners during the migration.
step "fill" {
  feature = owners.migrate
  sql     = "UPDATE accounts SET id = id"
}

step "audit" {
  after = [step.fill, step.other]
  sql   = "UPDATE accounts SET id = id"
}

step "other" {
  after = [step.fill]
  sql   = "UPDATE accounts SET id = id"
}
"#;
        let loaded = crate::parse_str_with(src, &[("owners".into(), "contract".into())].into()).unwrap();
        let inputs = finish_inputs(&loaded, "owners", &|_, _, _| None).unwrap();
        assert_eq!(inputs.steps, BTreeSet::from(["fill".to_string()]));
        let (out, report) = finish_feature(src, "owners", &inputs).unwrap();
        assert_eq!(report.removed_steps, ["fill"]);
        assert!(!out.contains("fill") && !out.contains("Fills") && !out.contains("owners"), "{out}");
        assert!(out.contains("step \"audit\" {\n  after = [step.other]\n"), "{out}");
        assert!(out.contains("step \"other\" {\n  sql "), "an emptied `after` goes: {out}");
        crate::parse_str(&out).unwrap();
    }

    #[test]
    fn finishing_keeps_a_file_header_written_directly_above_the_feature() {
        let src = r#"# Usage: one row per metered request. Owner: backend-2.
# Writes stay compatible with the previous binary.
feature "latency_rename" { lifecycle = true }

table "calls" {
  column "id" { type = bigint }
  column "duration_ms" {
    type = int
    replaces {
      column  = column.total_latency_ms
      feature = latency_rename
    }
  }
  primary_key { columns = [column.id] }
}
"#;
        let (out, report) = finish_feature(src, "latency_rename", &FinishInputs::default()).unwrap();
        assert!(report.removed_declaration);
        assert!(!out.contains("latency_rename"), "{out}");
        assert!(
            out.starts_with("# Usage: one row per metered request. Owner: backend-2.\n# Writes stay"),
            "{out}"
        );
        assert!(out.contains("previous binary.\n\ntable \"calls\""), "header kept, then a blank line: {out}");
        crate::parse_str(&out).unwrap();
    }

    #[test]
    fn finishing_removes_old_structures_and_bindings_but_keeps_formatting() {
        let (out, report) = finish_feature(SRC, "email_rename", &FinishInputs::default()).unwrap();
        assert_eq!(
            report,
            FinishReport {
                removed: vec![
                    "table users, column email".into(),
                    "table users, unique users_email_key".into(),
                    "table users, check email_has_at".into(),
                ],
                made_permanent: vec![
                    "table users, column email_address".into(),
                    "table users, column nickname".into()
                ],
                switched_views: vec![],
                removed_befores: vec![],
                carried: vec![],
                retargeted: vec![],
                removed_steps: vec![],
                removed_declaration: true,
            }
        );
        assert!(!out.contains("email_rename"), "{out}");
        assert!(!out.contains("column \"email\""), "{out}");
        assert!(out.contains("# Users and their contact details."), "{out}");
        assert!(!out.contains("# Old address column"), "a removed element's comment goes with it");
        assert!(out.contains("type = text # canonical address"));
        assert!(out.contains("feature \"audit\""));

        // The result is still a valid schema, with the new shape permanent.
        let schema = crate::parse_str(&out).unwrap();
        let users = &schema.tables["users"];
        assert!(!users.columns["email_address"].nullable);
        assert!(users.columns.contains_key("nickname"));
        assert!(!users.uniques.contains_key("users_email_key"));
        assert!(!users.checks.contains_key("email_has_at"));
        assert!(users.checks.contains_key("nickname_short"));
    }

    #[test]
    fn finishing_a_table_rename_removes_its_block_and_rewrites_old_form_views() {
        let src = r#"feature "rename_users" { lifecycle = true }

table "accounts" {
  # The users table, renamed.
  replaces {
    table   = table.users
    feature = rename_users
  }
  column "id" { type = int }
  primary_key { columns = [column.id] }
}

view "old_form" {
  sql = "SELECT users.id FROM users"
}
"#;
        let overrides = [("rename_users".to_string(), "contract".to_string())].into_iter().collect();
        let loaded = crate::parse_str_with(src, &overrides).unwrap();
        let inputs = finish_inputs(&loaded, "rename_users", &|_, _, _| None).unwrap();
        let (out, report) = finish_feature(src, "rename_users", &inputs).unwrap();
        assert!(!out.contains("replaces") && !out.contains("feature \"rename_users\""), "{out}");
        assert!(out.contains("FROM accounts AS users"), "{out}");
        assert!(report.made_permanent.contains(&"table accounts".to_string()), "{report:?}");
        let after = crate::parse_str(&out).unwrap();
        assert!(after.table_replaces.is_empty() && after.tables.contains_key("accounts"));
    }

    #[test]
    fn finishing_a_rebuild_removes_its_block() {
        let src = r#"feature "widen" { lifecycle = true }

table "users" {
  # Widened to 64 bits.
  rebuild {
    feature = widen
    before {
      column "id" { type = int }
    }
  }
  column "id" { type = bigint }
  primary_key { columns = [column.id] }
}
"#;
        let overrides = [("widen".to_string(), "contract".to_string())].into_iter().collect();
        let loaded = crate::parse_str_with(src, &overrides).unwrap();
        let inputs = finish_inputs(&loaded, "widen", &|_, _, _| None).unwrap();
        let (out, report) = finish_feature(src, "widen", &inputs).unwrap();
        assert!(!out.contains("rebuild") && !out.contains("feature \"widen\""), "{out}");
        assert!(report.made_permanent.contains(&"table users".to_string()), "{report:?}");
        let after = crate::parse_str(&out).unwrap();
        assert!(after.table_rebuilds.is_empty());
        assert_eq!(after.tables["users"].columns["id"].ty.to_string(), "bigint");
    }

    #[test]
    fn other_features_are_untouched() {
        let (out, report) = finish_feature(SRC, "audit", &FinishInputs::default()).unwrap();
        assert!(report.removed.is_empty() && report.made_permanent.is_empty());
        assert!(report.removed_declaration);
        assert!(out.contains("email_rename"));
    }

    #[test]
    fn finishing_writes_switched_view_sql_into_the_file() {
        let src = format!("{SRC}\nview \"user_emails\" {{\n  sql = \"SELECT id, email FROM users\"\n}}\n");
        let views = BTreeMap::from([(
            "user_emails".to_string(),
            "SELECT id, email_address AS email FROM users".to_string(),
        )]);
        let (out, report) =
            finish_feature(&src, "email_rename", &FinishInputs { view_sql: views, ..Default::default() })
                .unwrap();
        assert_eq!(report.switched_views, ["view user_emails"]);
        let schema = crate::parse_str(&out).unwrap_or_else(|e| panic!("{e}\n{out}"));
        assert_eq!(schema.views["user_emails"].sql.trim(), "SELECT id, email_address AS email FROM users");
        assert!(out.contains("sql = <<-SQL"), "{out}");
    }

    /// `finish` deletes a view's `before` block for the feature and leaves `sql` as written; an
    /// old-form view over a split's parent gets the subquery reading the moved column (#68).
    #[test]
    fn finishing_deletes_before_and_writes_cross_table_views() {
        let src = r#"feature "profile_split" { lifecycle = true }

table "users" {
  column "id" { type = bigint }
  primary_key { columns = [column.id] }
}

table "user_profiles" {
  from { feature = profile_split }
  column "user_id" { type = bigint }
  column "bio" {
    type = text
    replaces {
      column  = table.users.column.bio
      feature = profile_split
    }
  }
  primary_key { columns = [column.user_id] }
  foreign_key "fk" {
    columns    = [column.user_id]
    references = [table.users.column.id]
    on_delete  = cascade
  }
}

# Joined, as the new version reads it.
view "user_bios" {
  # Final shape.
  sql = "SELECT u.id, p.bio FROM users u LEFT JOIN user_profiles p ON p.user_id = u.id"

  before {
    feature = profile_split
    sql     = "SELECT id, bio FROM users"
  }
}

view "bios" {
  sql = "SELECT id, bio FROM users"
}
"#;
        let loaded =
            crate::parse_str_with(src, &[("profile_split".into(), "contract".into())].into()).unwrap();
        let inputs = finish_inputs(&loaded, "profile_split", &|_, _, _| None).unwrap();
        assert_eq!(inputs.befores, BTreeSet::from(["user_bios".to_string()]));
        assert!(!inputs.view_sql.contains_key("user_bios"), "{:?}", inputs.view_sql);
        assert_eq!(inputs.cross_table_views, BTreeSet::from(["bios".to_string()]));
        let (out, report) = finish_feature(src, "profile_split", &inputs).unwrap();
        assert_eq!(report.removed_befores, ["view user_bios"]);
        assert_eq!(report.switched_views, ["view bios"]);
        assert!(
            out.contains(
                "# Joined, as the new version reads it.\nview \"user_bios\" {\n  # Final shape.\n  sql = \"SELECT u.id, \
                 p.bio FROM users u LEFT JOIN user_profiles p ON p.user_id = u.id\"\n}\n"
            ),
            "{out}"
        );
        let schema = crate::parse_str(&out).unwrap_or_else(|e| panic!("{e}\n{out}"));
        assert!(
            schema.views["bios"]
                .sql
                .contains("(SELECT _m.bio FROM user_profiles _m WHERE _m.user_id = users.id)"),
            "{out}"
        );

        // A view `until` the feature goes whole: its `before` isn't counted as well.
        let gone = src.replace(
            "  before {\n    feature = profile_split",
            "  until = profile_split\n  before {\n    feature = profile_split",
        );
        let loaded =
            crate::parse_str_with(&gone, &[("profile_split".into(), "contract".into())].into()).unwrap();
        let inputs = finish_inputs(&loaded, "profile_split", &|_, _, _| None).unwrap();
        let (out, report) = finish_feature(&gone, "profile_split", &inputs).unwrap();
        assert!(report.removed_befores.is_empty(), "{report:?}");
        assert!(report.removed.contains(&"view user_bios".to_string()), "{report:?}");
        assert!(!out.contains("user_bios"), "{out}");
    }

    #[test]
    fn finishing_shorthands_removes_their_blocks_and_the_replaced_column() {
        let src = r#"feature "email_rename" { lifecycle = true }
feature "status_required" { lifecycle = true }

table "users" {
  column "id" { type = int }

  column "email" {
    type = text
  }

  column "email_address" {
    type = text
    null = false
    replaces {
      column  = column.email
      feature = email_rename
    }
  }

  column "status" {
    type = text
    null = false
    tighten {
      feature = status_required
      fill    = "draft"
    }
  }

  unique "users_email_key" { columns = [column.email] }
}
"#;
        let (out, report) = finish_feature(src, "email_rename", &FinishInputs::default()).unwrap();
        assert_eq!(report.removed, ["table users, column email", "table users, unique users_email_key"]);
        assert!(!out.contains("replaces") && !out.contains("column \"email\""), "{out}");
        assert!(out.contains("tighten"), "other features untouched");

        let (out, _) = finish_feature(&out, "status_required", &FinishInputs::default()).unwrap();
        assert!(!out.contains("tighten"), "{out}");
        let schema = crate::parse_str(&out).unwrap_or_else(|e| panic!("{e}\n{out}"));
        assert!(!schema.tables["users"].columns["status"].nullable);
    }

    #[test]
    fn finishing_an_enum_value_rename_removes_its_block() {
        let src = r#"feature "status_rename" { lifecycle = true }

# Account states.
enum "account_status" {
  values = ["pending", "enabled", "closed"]
  replaces_values {
    feature = status_rename
    values  = { active = "enabled" }
  }
}
"#;
        let (out, report) = finish_feature(src, "status_rename", &FinishInputs::default()).unwrap();
        assert_eq!(report.made_permanent, ["enum account_status"]);
        assert!(!out.contains("replaces_values") && !out.contains("feature"), "{out}");
        // The deprecated name is finished the same way.
        let old_name = src.replace("replaces_values {", "rename_values {");
        let (out, _) = finish_feature(&old_name, "status_rename", &FinishInputs::default()).unwrap();
        assert!(!out.contains("rename_values") && !out.contains("feature"), "{out}");
        assert!(out.contains("# Account states.\nenum \"account_status\""), "{out}");
        let schema = crate::parse_str(&out).unwrap_or_else(|e| panic!("{e}\n{out}"));
        assert_eq!(schema.enums["account_status"].values, ["pending", "enabled", "closed"]);
        assert!(schema.enums["account_status"].renamed_values.is_empty());
    }

    #[test]
    fn finishing_drops_requirements_on_the_feature() {
        let src = r#"feature "f" { lifecycle = true }
feature "h" { lifecycle = true }
feature "g" {
  lifecycle = true
  requires  = [
    feature.f.contract, # the rename first
    feature.h.migrate,  # and h's copy
  ]
}
feature "k" {
  lifecycle = true
  requires  = [f]
}
"#;
        let (out, _) = finish_feature(src, "f", &FinishInputs::default()).unwrap();
        assert!(
            !out.contains("feature.f.contract") && out.contains("feature.h.migrate,  # and h's copy"),
            "{out}"
        );
        assert!(out.contains("feature \"k\" {\n  lifecycle = true\n}"), "{out}");
        crate::parse_str(&out).unwrap_or_else(|e| panic!("{e}\n{out}"));
    }

    #[test]
    fn finishing_understands_index_syntax_references() {
        let src = r#"feature "r" { lifecycle = true }

table "t" {
  column "id" { type = int }
  column "old name" { type = text }
  column "new name" {
    type = text
    replaces {
      column  = column["old name"]
      feature = r
    }
  }
  index "by old" { columns = [column["old name"]] }
}
"#;
        let (out, report) = finish_feature(src, "r", &FinishInputs::default()).unwrap();
        assert_eq!(report.removed, ["table t, column old name", "table t, index by old"]);
        crate::parse_str(&out).unwrap_or_else(|e| panic!("{e}\n{out}"));
    }

    #[test]
    fn finishing_removes_indexes_whose_keys_or_predicate_use_the_old_column() {
        let src = r#"feature "r" { lifecycle = true }

table "t" {
  column "id" { type = int }
  column "b" {
    type = text
    replaces {
      column  = column.a
      feature = r
    }
  }
  index "by_key" {
    key {
      column = column.a
      desc   = true
    }
  }
  index "by_expr" {
    key { expr = sql("lower(a)") }
  }
  index "partial" {
    columns = [column.id]
    where   = sql("a IS NOT NULL")
  }
  index "covering" {
    columns = [column.id]
    include = [column.a]
  }
  index "kept" {
    key { expr = sql("lower(b)") }
  }
}
"#;
        let (out, report) = finish_feature(src, "r", &FinishInputs::default()).unwrap();
        assert_eq!(
            report.removed,
            [
                "table t, index by_key",
                "table t, index by_expr",
                "table t, index partial",
                "table t, index covering",
            ]
        );
        let schema = crate::parse_str(&out).unwrap_or_else(|e| panic!("{e}\n{out}"));
        assert!(schema.tables["t"].indexes.contains_key("kept"), "{out}");
    }
}
