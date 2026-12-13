//! Lifecycle features (expand/migrate/contract) in the simulator. A migration starts on one
//! table or enum, written as a user would write it (`replaces`, `tighten`, `replaces_values` in
//! the HCL the model prints), and moves through its stages one apply at a time, as `ruin feature
//! advance` / `set` / `--walk` / `finish` would. Between stages, old and new versions of the
//! application write rows shaped as they know the schema (see `docs/design/simulation.md`).

use super::*;
use ruin_core::lifecycle::{self, Stage, Stages};

/// The change a lifecycle feature makes.
#[derive(Debug, Clone)]
pub(super) enum Change {
    /// `replaces`: `new` takes over from `old`, backfilled and synced both ways. `declared`: the
    /// old column stays declared (removed at contract all the same); otherwise it is derived.
    Replace { table: String, old: String, new: String, declared: bool },
    /// `tighten`: `column` becomes NOT NULL; NULLs are filled with `fill` (as read back).
    Tighten { table: String, column: String, fill: String },
    /// `replaces_values`: enum value `from` becomes `to`.
    RenameValue { name: String, from: String, to: String },
    /// A table split: `column` moves from `parent` to a `child` table keyed one to one (its `id`
    /// a foreign key to the parent's, `ON DELETE CASCADE`), with `replaces` naming the parent's
    /// column. `forward`: one-way sync (MySQL refuses two-way). `existing`: the child is a table
    /// the model already has (one an earlier split made), which is refused on leaving off (#54);
    /// otherwise it is new, appearing at expand.
    Split { parent: String, child: String, column: String, forward: bool, existing: bool },
    /// A table-level `replaces`: table `old` is renamed `new`, with a compatibility view under the
    /// old name from expand until contract, which the old app version writes through.
    RenameTable { old: String, new: String },
    /// A column group (#67), synced both ways, on integer columns of one type with no default,
    /// constraint or index: a split of `old[0]` into `new` (`a = c`, `b = c + 1`, reverse
    /// `coalesce(a, b - 1)`), or a merge of `old` into `new[0]` (`m = coalesce(x, y)`, reverse
    /// `x = m`, `y = m`), its old columns declared in the replaces' `before`.
    Group { table: String, old: Vec<String>, new: Vec<String> },
    /// A `rebuild`: `table` is copied into a shadow where `column` (an integer below 64 bits) is a
    /// `bigint`, kept in step by triggers while the workload writes, swapped in at contract, and
    /// its old copy kept current by reverse triggers until `feature finish` drops it.
    Rebuild { table: String, column: String },
}

/// A column group's `using` for each new column, as the model computes it from a row.
fn group_forward(old: &[String], new: &[String], row: &Row) -> Vec<(String, Option<String>)> {
    let int = |c: &str| row.get(c).cloned().flatten().and_then(|v| v.parse::<i64>().ok());
    if old.len() == 1 {
        let c = int(&old[0]);
        vec![(new[0].clone(), c.map(|v| v.to_string())), (new[1].clone(), c.map(|v| (v + 1).to_string()))]
    } else {
        let m = int(&old[0]).or(int(&old[1]));
        vec![(new[0].clone(), m.map(|v| v.to_string()))]
    }
}

/// A column group's `reverse` for each old column.
fn group_reverse(old: &[String], new: &[String], row: &Row) -> Vec<(String, Option<String>)> {
    let int = |c: &str| row.get(c).cloned().flatten().and_then(|v| v.parse::<i64>().ok());
    if old.len() == 1 {
        let c = int(&new[0]).or(int(&new[1]).map(|v| v - 1));
        vec![(old[0].clone(), c.map(|v| v.to_string()))]
    } else {
        let m = int(&new[0]).map(|v| v.to_string());
        old.iter().map(|o| (o.clone(), m.clone())).collect()
    }
}

impl Change {
    fn describe(&self) -> String {
        match self {
            Change::Replace { table, old, new, declared } => {
                let form = if *declared { "declared" } else { "derived" };
                format!("{table}.{new} replaces {old} ({form})")
            }
            Change::Tighten { table, column, fill } => format!("tighten {table}.{column} (fill {fill})"),
            Change::RenameValue { name, from, to } => format!("enum {name}: rename value {from} -> {to}"),
            Change::Split { parent, child, column, forward, existing } => {
                let sync = if *forward { "forward" } else { "two-way" };
                let into = if *existing { "existing " } else { "" };
                format!("split {parent}.{column} into {into}{child} ({sync})")
            }
            Change::RenameTable { old, new } => format!("rename table {old} -> {new}"),
            Change::Group { table, old, new } => {
                format!("{table}: group {{{}}} -> {{{}}}", old.join(", "), new.join(", "))
            }
            Change::Rebuild { table, column } => format!("rebuild {table}, {column} widened to bigint"),
        }
    }

    /// The table whose rows each app version writes in its own shape.
    fn shaped_table(&self) -> Option<&str> {
        match self {
            Change::Replace { table, .. } | Change::Tighten { table, .. } | Change::Group { table, .. } => {
                Some(table)
            }
            Change::Split { parent, .. } => Some(parent),
            Change::RenameValue { .. } | Change::RenameTable { .. } | Change::Rebuild { .. } => None,
        }
    }
}

pub(super) struct Migration {
    feature: String,
    change: Change,
    /// The schema files, as a user wrote them.
    src: String,
    stage: Stage,
    /// A replace's views over the table are written in their final shape (`new AS old`), read as
    /// the old column before expand; otherwise against the old column, switched at contract.
    final_shape: bool,
    /// The schema each application version knows: the one deployed before the feature (`off`)
    /// and the one written for it (`contract`).
    old_app: Schema,
    new_app: Schema,
}

/// Which application version writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Version {
    Old,
    New,
}

impl Migration {
    /// The versions running at the current stage (see `Stage::app_versions`): the old one until
    /// migrate, the new one from expand. A rollback from migrate brings the old one back.
    fn versions(&self) -> &'static [Version] {
        match self.stage {
            Stage::Off => &[Version::Old],
            Stage::Expand => &[Version::Old, Version::New],
            Stage::Migrate | Stage::Contract => &[Version::New],
        }
    }

    /// Whether rolling back from `from` to `to` keeps the new version's writes where the old one
    /// reads them, so `ruin feature set` allows it without --allow-backward: every pair synced both
    /// ways (a tighten has none), or an enum rename going to off (which rewrites rows back).
    fn rollback_allowed(&self, from: Stage, to: Stage) -> bool {
        match &self.change {
            // One table under two names: every write is kept whichever way it goes.
            Change::Replace { .. }
            | Change::Tighten { .. }
            | Change::RenameTable { .. }
            | Change::Group { .. }
            // A rebuild's shadow is derived: dropping it loses nothing.
            | Change::Rebuild { .. } => true,
            Change::Split { forward, .. } => !forward,
            Change::RenameValue { .. } => to == Stage::Off || from == Stage::Expand,
        }
    }

    fn app(&self, v: Version) -> &Schema {
        match v {
            Version::Old => &self.old_app,
            Version::New => &self.new_app,
        }
    }
}

impl Sim<'_> {
    /// Starts a migration, or moves the one in progress a stage.
    pub(super) fn lifecycle_round(&mut self) {
        let Some(m) = &self.migration else {
            self.start_migration();
            return;
        };
        let stage = m.stage;
        let feature = m.feature.clone();
        match stage {
            Stage::Off => unreachable!("a migration rolled back to off ends"),
            Stage::Expand => {
                if self.prng.chance(ratio(1, 6)) {
                    self.rollback(Stage::Expand, Stage::Off);
                } else if self.prng.chance(ratio(1, 8)) {
                    self.expect_refused(Stage::Contract);
                    self.walk(Stage::Contract);
                } else {
                    self.stage_apply(Stage::Migrate, "advance");
                }
            }
            Stage::Migrate => {
                if self.prng.chance(ratio(1, 8)) {
                    let back = if self.prng.boolean() { Stage::Expand } else { Stage::Off };
                    self.rollback(Stage::Migrate, back);
                } else {
                    self.stage_apply(Stage::Contract, "advance");
                }
            }
            Stage::Contract => self.finish(&feature),
        }
    }

    /// `ruin feature set f <to>` back from `from`: applied where the sync keeps every write
    /// (ending the migration at off), refused otherwise (the migration then goes on forward).
    fn rollback(&mut self, from: Stage, to: Stage) {
        let m = self.migration.as_ref().expect("a migration");
        if !m.rollback_allowed(from, to) {
            self.expect_refused(to);
            let next = from.next().expect("before contract");
            self.stage_apply(next, "advance");
            return;
        }
        self.stage_apply(to, "set");
        if to == Stage::Off {
            self.end_rolled_back();
        }
    }

    fn start_migration(&mut self) {
        let Some(change) = self.pick_change() else { return };
        let feature = self.fresh("f");
        let final_shape = matches!(change, Change::Replace { .. }) && self.prng.boolean();
        let src = self.lifecycle_src(&feature, &change, final_shape);
        let at = |stage: Stage| -> Stages { [(feature.clone(), stage)].into() };
        let loaded = |sim: &Sim, stage| sim.load_at(&src, &at(stage), &change);
        let old_app = loaded(self, Stage::Off).schema;
        let new_app = loaded(self, Stage::Contract).schema;
        self.migration = Some(Migration {
            feature: feature.clone(),
            change,
            src,
            stage: Stage::Off,
            final_shape,
            old_app,
            new_app,
        });

        // Declaring the feature, at off, changes nothing.
        let (_, p) = self.plan_stage(Stage::Off);
        if !p.is_empty() {
            let m = self.migration.as_ref().expect("started");
            fail(
                self.round,
                "a lifecycle feature at off plans no changes",
                format!("{}\n{}\n{}", m.change.describe(), p.logical.explain(), m.src),
            );
        }
        // A split into an existing table never leaves off (#54).
        if matches!(self.migration.as_ref().map(|m| &m.change), Some(Change::Split { existing: true, .. })) {
            self.expect_refused(Stage::Expand);
            self.migration = None;
            return;
        }
        if self.prng.chance(ratio(1, 5)) {
            self.walk(Stage::Contract);
        } else {
            self.stage_apply(Stage::Expand, "advance");
        }
    }

    /// A change to start: a column replaced, a column made NOT NULL, or an enum value renamed.
    fn pick_change(&mut self) -> Option<Change> {
        let model = self.model.clone();
        // Columns views read from the table a split moved them to: left alone, so a view reads a
        // moved column through one subquery, not one per move.
        let moved: BTreeSet<(String, String)> =
            model.views.values().flat_map(|v| v.moved.values().cloned()).collect();
        let read_moved = |t: &Table, c: &Column| moved.contains(&(t.name.clone(), c.name.clone()));
        for _ in 0..4 {
            let change = match self.prng.index(7) {
                6 => {
                    // An integer column below 64 bits (an identity column, or a key other tables
                    // reference, too) that isn't itself a foreign key, of a table with a primary
                    // key. On MySQL, without checks (their names can't move to the new table) and
                    // not referenced (the swap would rewrite the children, destructively).
                    let mysql = self.db.dialect().name() == "mysql";
                    let referenced: BTreeSet<(String, String)> = model
                        .schema
                        .tables
                        .values()
                        .flat_map(|t| {
                            t.foreign_keys.iter().flat_map(|fk| {
                                fk.ref_columns.iter().map(move |c| (fk.ref_table.clone(), c.clone()))
                            })
                        })
                        .collect();
                    let picks: Vec<(String, String)> = model
                        .schema
                        .tables
                        .values()
                        .filter(|t| !pk_columns(t).is_empty() && !(mysql && !t.checks.is_empty()))
                        .flat_map(|t| {
                            t.columns
                                .values()
                                .filter(|c| matches!(c.ty, LogicalType::Int { bits } if bits < 64))
                                .filter(|c| !c.is_generated())
                                .filter(|c| !t.foreign_keys.iter().any(|fk| fk.columns.contains(&c.name)))
                                .filter(|c| !mysql || !referenced.contains(&(t.name.clone(), c.name.clone())))
                                .map(|c| (t.name.clone(), c.name.clone()))
                                .collect::<Vec<_>>()
                        })
                        .collect();
                    let Some((table, column)) = self.prng.pick_opt(&picks).cloned() else { continue };
                    Change::Rebuild { table, column }
                }
                4 => {
                    // A table no view of the model reads (the model's views name their source, and
                    // the tables moved columns are read from).
                    let viewed: BTreeSet<String> = model
                        .views
                        .values()
                        .flat_map(|v| {
                            std::iter::once(v.source.clone()).chain(v.moved.values().map(|(t, _)| t.clone()))
                        })
                        .collect();
                    let names: Vec<String> = model
                        .schema
                        .tables
                        .values()
                        .filter(|t| !viewed.contains(&t.name) && !pk_columns(t).is_empty())
                        .map(|t| t.name.clone())
                        .collect();
                    let Some(old) = self.prng.pick_opt(&names).cloned() else { continue };
                    Change::RenameTable { old, new: self.fresh("t") }
                }
                0 => {
                    // Not a primary key column. Views over the table are written against the
                    // old column, and switched to the new one at contract (#65).
                    // Nor a unique one with a default: a new-version insert writing NULL into the
                    // new column gets the old one's default copied (indistinguishable from an
                    // old-version insert leaving it out), so two of them collide.
                    let (table, old) = self.pick_column(&model, |t, c| {
                        !pk_columns(t).contains(&c.name)
                            && !read_moved(t, c)
                            && !c.identity
                            && !(c.default.is_some()
                                && (t.uniques.values().any(|u| u.columns.contains(&c.name))
                                    || t.indexes
                                        .values()
                                        .any(|i| i.unique && i.referenced_columns().contains(&c.name))))
                    })?;
                    Change::Replace { table, old, new: self.fresh("c"), declared: self.prng.boolean() }
                }
                1 => {
                    let Some((table, column)) = self.pick_column(&model, |t, c| {
                        c.nullable
                            && !constrained(t, &c.name)
                            && !t
                                .indexes
                                .values()
                                .any(|i| i.unique && i.referenced_columns().contains(&c.name))
                    }) else {
                        continue;
                    };
                    let c = &model.schema.tables[&table].columns[&column];
                    let fill = match &c.ty {
                        LogicalType::Int { .. } => "7".to_string(),
                        LogicalType::Enum { name } => model.schema.enums[name].values[0].clone(),
                        _ => "f".to_string(),
                    };
                    Change::Tighten { table, column, fill }
                }
                5 => {
                    // Integer columns nothing else uses (constraints aren't carried across a
                    // group), with no default (rule 3 off), of a table no view reads.
                    let viewed: BTreeSet<String> = model.views.values().map(|v| v.source.clone()).collect();
                    let ok = |t: &Table, c: &Column| {
                        !viewed.contains(&t.name)
                            && !read_moved(t, c)
                            && !pk_columns(t).contains(&c.name)
                            && !c.identity
                            && c.default.is_none()
                            && matches!(c.ty, LogicalType::Int { .. })
                            && !constrained(t, &c.name)
                            && !t.indexes.values().any(|i| i.referenced_columns().contains(&c.name))
                            && !t.columns.values().any(|g| {
                                g.generated.as_ref().is_some_and(|expr| {
                                    ruin_core::views::referenced_columns(&expr.expr).contains(&c.name)
                                })
                            })
                    };
                    let Some((table, first)) = self.pick_column(&model, ok) else { continue };
                    let t = &model.schema.tables[&table];
                    let ty = t.columns[&first].ty.clone();
                    let partners: Vec<String> = t
                        .columns
                        .values()
                        .filter(|c| {
                            c.name != first && c.name != "id" && c.ty == ty && !c.is_generated() && ok(t, c)
                        })
                        .map(|c| c.name.clone())
                        .collect();
                    match self.prng.pick_opt(&partners).cloned() {
                        Some(second) if self.prng.boolean() => {
                            Change::Group { table, old: vec![first, second], new: vec![self.fresh("c")] }
                        }
                        _ => Change::Group {
                            table,
                            old: vec![first],
                            new: vec![self.fresh("c"), self.fresh("c")],
                        },
                    }
                }
                3 => {
                    // A column nothing else uses (constraints don't follow it to the other table),
                    // of a table keyed by `id` alone. Views over the table that read it read the
                    // child's copy from contract (#68).
                    let Some((parent, column)) = self.pick_column(&model, |t, c| {
                        !read_moved(t, c)
                            && pk_columns(t) == ["id"]
                            && !c.identity
                            && !constrained(t, &c.name)
                            && !t.indexes.values().any(|i| i.referenced_columns().contains(&c.name))
                    }) else {
                        continue;
                    };
                    let forward = self.db.dialect().name() == "mysql";
                    // Into a table keyed by the parent's id already (an earlier split's), now and
                    // then, to check that it is refused (#54): one without the column, whose
                    // other columns a row inserted with only the key and the moved column can
                    // leave NULL or default (else loading refuses it for that).
                    let existing: Vec<String> = model
                        .schema
                        .tables
                        .values()
                        .filter(|t| {
                            t.name != parent
                                && pk_columns(t) == ["id"]
                                && !t.columns.contains_key(&column)
                                && t.foreign_keys.iter().any(|fk| {
                                    fk.columns == ["id"]
                                        && fk.ref_table == parent
                                        && fk.ref_columns == ["id"]
                                        && fk.on_delete == ReferentialAction::Cascade
                                })
                                && t.columns.values().filter(|c| c.name != "id").all(|c| {
                                    c.nullable
                                        && (c.default.is_none()
                                            || (!constrained(t, &c.name)
                                                && !t.indexes.values().any(|i| {
                                                    i.unique && i.referenced_columns().contains(&c.name)
                                                })))
                                })
                        })
                        .map(|t| t.name.clone())
                        .collect();
                    match self.prng.pick_opt(&existing).cloned() {
                        Some(child) if self.prng.boolean() => {
                            Change::Split { parent, child, column, forward, existing: true }
                        }
                        _ => {
                            Change::Split { parent, child: self.fresh("t"), column, forward, existing: false }
                        }
                    }
                }
                _ => {
                    let used: Vec<String> = model
                        .schema
                        .enums
                        .keys()
                        .filter(|n| !model.enum_columns(n).is_empty())
                        .cloned()
                        .collect();
                    let Some(name) = self.prng.pick_opt(&used).cloned() else { continue };
                    let from = self.prng.pick(&model.schema.enums[&name].values).clone();
                    Change::RenameValue { name, from, to: self.fresh("x") }
                }
            };
            return Some(change);
        }
        None
    }

    /// The model's schema as HCL, with the feature written in as a user would.
    fn lifecycle_src(&mut self, feature: &str, change: &Change, final_shape: bool) -> String {
        let mut schema = self.model.schema.clone();
        if let (true, Change::Replace { table, old, new, .. }) = (final_shape, change) {
            // The views over the table as a user writes them for the new version.
            let mut views = self.model.views.clone();
            for v in views.values_mut().filter(|v| v.source == *table) {
                switch_view_reads(v, old, new, true);
            }
            for (name, v) in &views {
                schema.views.insert(name.clone(), ruin_core::View::new(name.clone(), v.sql(), Vec::new()));
            }
        }
        let batch = match self.prng.index(3) {
            0 => format!("\n{{indent}}batch_size = {}", self.prng.range_inclusive(1, 3)),
            _ => String::new(),
        };
        let batch_at = |indent: &str| batch.replace("{indent}", indent);
        let text = match change {
            Change::Replace { table, old, new, declared } => {
                let hcl = ruin_hcl::to_hcl(&schema);
                let (ts, te) = block_range(&hcl, "", &format!("table \"{table}\"")).expect("table printed");
                let tbl = &hcl[ts..te];
                let (cs, ce) = block_range(tbl, "  ", &format!("column \"{old}\"")).expect("column printed");
                let old_block = &tbl[cs..ce];
                let body = old_block.strip_suffix("  }\n").expect("block ends");
                let new_block = format!(
                    "{}    replaces {{\n      column  = column.{old}\n      feature = {feature}{}\n    }}\n  }}\n",
                    body.replacen(&format!("column \"{old}\""), &format!("column \"{new}\""), 1),
                    batch_at("      "),
                );
                let blocks = if *declared { format!("{old_block}{new_block}") } else { new_block };
                let tbl = format!("{}{blocks}{}", &tbl[..cs], &tbl[ce..]);
                format!("{}{tbl}{}", &hcl[..ts], &hcl[te..])
            }
            Change::Tighten { table, column, fill } => {
                schema
                    .tables
                    .get_mut(table)
                    .expect("picked")
                    .columns
                    .get_mut(column)
                    .expect("picked")
                    .nullable = false;
                let hcl = ruin_hcl::to_hcl(&schema);
                let (ts, te) = block_range(&hcl, "", &format!("table \"{table}\"")).expect("table printed");
                let tbl = &hcl[ts..te];
                let (cs, ce) =
                    block_range(tbl, "  ", &format!("column \"{column}\"")).expect("column printed");
                let is_int = matches!(schema.tables[table].columns[column].ty, LogicalType::Int { .. });
                let fill = if is_int { fill.clone() } else { format!("\"{fill}\"") };
                let block = format!(
                    "{}    tighten {{\n      feature = {feature}\n      fill    = {fill}{}\n    }}\n  }}\n",
                    tbl[cs..ce].strip_suffix("  }\n").expect("block ends"),
                    batch_at("      "),
                );
                let tbl = format!("{}{block}{}", &tbl[..cs], &tbl[ce..]);
                format!("{}{tbl}{}", &hcl[..ts], &hcl[te..])
            }
            Change::RenameValue { name, from, to } => {
                // The files show the final values; defaults naming the old value name the new one.
                let e = schema.enums.get_mut(name).expect("picked");
                for v in &mut e.values {
                    if v == from {
                        *v = to.clone();
                    }
                }
                let old_default = format!("'{from}'");
                for t in schema.tables.values_mut() {
                    for c in t.columns.values_mut() {
                        if matches!(&c.ty, LogicalType::Enum { name: n } if n == name)
                            && c.default.as_deref() == Some(&old_default)
                        {
                            c.default = Some(format!("'{to}'"));
                        }
                    }
                }
                let hcl = ruin_hcl::to_hcl(&schema);
                let (s, e) = block_range(&hcl, "", &format!("enum \"{name}\"")).expect("enum printed");
                let block = format!(
                    "{}  replaces_values {{\n    feature = {feature}\n    values  = {{ \"{from}\" = \"{to}\" }}{}\n  }}\n}}\n",
                    hcl[s..e].strip_suffix("}\n").expect("block ends"),
                    batch_at("    "),
                );
                format!("{}{block}{}", &hcl[..s], &hcl[e..])
            }
            Change::RenameTable { old, new } => {
                // The files show the final shape: the new name everywhere.
                ruin_core::renames::rename_table(&mut schema, old, new);
                let hcl = ruin_hcl::to_hcl(&schema);
                let header = format!("table \"{new}\" {{\n");
                let at = hcl.find(&header).expect("table printed") + header.len();
                format!(
                    "{}  replaces {{\n    table   = table.{old}\n    feature = {feature}\n  }}\n{}",
                    &hcl[..at],
                    &hcl[at..]
                )
            }
            Change::Rebuild { table, column } => {
                // The files show the new shape; `before` the column as it was.
                let old = ruin_hcl::to_hcl(&schema);
                let (ts, te) = block_range(&old, "", &format!("table \"{table}\"")).expect("table printed");
                let tbl = &old[ts..te];
                let (cs, ce) =
                    block_range(tbl, "  ", &format!("column \"{column}\"")).expect("column printed");
                let before: String = tbl[cs..ce].lines().map(|l| format!("    {l}\n")).collect();
                schema.tables.get_mut(table).expect("picked").columns.get_mut(column).expect("picked").ty =
                    LogicalType::Int { bits: 64 };
                let hcl = ruin_hcl::to_hcl(&schema);
                let header = format!("table \"{table}\" {{\n");
                let at = hcl.find(&header).expect("table printed") + header.len();
                format!(
                    "{}  rebuild {{\n    feature = {feature}{}\n    before {{\n{before}    }}\n  }}\n{}",
                    &hcl[..at],
                    batch_at("    "),
                    &hcl[at..]
                )
            }
            Change::Split { parent, child, column, forward, existing } => {
                let hcl = ruin_hcl::to_hcl(&schema);
                let (ts, te) = block_range(&hcl, "", &format!("table \"{parent}\"")).expect("table printed");
                let tbl = &hcl[ts..te];
                let (cs, ce) =
                    block_range(tbl, "  ", &format!("column \"{column}\"")).expect("column printed");
                let body = tbl[cs..ce].strip_suffix("  }\n").expect("block ends");
                let tbl = format!("{}{}", &tbl[..cs], &tbl[ce..]);
                let sync = if *forward { "\n      sync    = \"forward\"" } else { "" };
                let moved = format!(
                    "{body}    replaces {{\n      column  = table.{parent}.column.{column}\n      feature = {feature}{sync}{}\n    }}\n  }}\n",
                    batch_at("      "),
                );
                if *existing {
                    // The column block goes into the child's block.
                    let hcl = format!("{}{tbl}{}", &hcl[..ts], &hcl[te..]);
                    let (cs, _) =
                        block_range(&hcl, "", &format!("table \"{child}\"")).expect("child printed");
                    let open = cs + hcl[cs..].find('\n').expect("block opens") + 1;
                    format!("{}{moved}{}", &hcl[..open], &hcl[open..])
                } else {
                    let fk = self.fresh("fk");
                    let child_block = format!(
                        "table \"{child}\" {{\n  from {{ feature = {feature} }}\n  column \"id\" {{\n    type = bigint\n  }}\n\
                         {moved}\n\
                         \x20 primary_key {{\n    columns = [column.id]\n  }}\n\n\
                         \x20 foreign_key \"{fk}\" {{\n    columns    = [column.id]\n    references = [table.{parent}.column.id]\n    on_delete  = cascade\n  }}\n}}\n",
                    );
                    format!("{}{tbl}{}\n{child_block}", &hcl[..ts], &hcl[te..])
                }
            }
            Change::Group { table, old, new } => {
                let hcl = ruin_hcl::to_hcl(&schema);
                let (ts, te) = block_range(&hcl, "", &format!("table \"{table}\"")).expect("table printed");
                let mut tbl = hcl[ts..te].to_string();
                let ty = match schema.tables[table].columns[&old[0]].ty {
                    LogicalType::Int { bits: 64 } => "bigint",
                    _ => "int",
                };
                let column = |name: &str, replaces: String| {
                    format!(
                        "  column \"{name}\" {{\n    type = {ty}\n    replaces {{\n{replaces}    }}\n  }}\n"
                    )
                };
                if let [c] = old.as_slice() {
                    let (a, b) = (&new[0], &new[1]);
                    let block = |using: &str| {
                        column(
                            if using == c.as_str() { a } else { b },
                            format!(
                                "      column  = column.{c}\n      feature = {feature}\n      using   = sql(\"{using}\")\n      \
                                 reverse = sql(\"coalesce({a}, {b} - 1)\"){}\n",
                                batch_at("      ")
                            ),
                        )
                    };
                    let (_, ce) =
                        block_range(&tbl, "  ", &format!("column \"{c}\"")).expect("column printed");
                    tbl.insert_str(ce, &format!("{}{}", block(c), block(&format!("{c} + 1"))));
                } else {
                    let mut before = String::new();
                    for o in old {
                        let (cs, ce) =
                            block_range(&tbl, "  ", &format!("column \"{o}\"")).expect("column printed");
                        for line in tbl[cs..ce].lines() {
                            before.push_str(&format!("      {line}\n"));
                        }
                        tbl.replace_range(cs..ce, "");
                    }
                    let (x, y, m) = (&old[0], &old[1], &new[0]);
                    let block = column(
                        m,
                        format!(
                            "      columns = [column.{x}, column.{y}]\n      feature = {feature}\n      using   = sql(\"coalesce({x}, {y})\")\n      \
                             reverse = {{\n        {x} = sql(\"{m}\")\n        {y} = sql(\"{m}\")\n      }}{}\n      before {{\n{before}      }}\n",
                            batch_at("      ")
                        ),
                    );
                    let open = tbl.find('\n').expect("block opens") + 1;
                    tbl.insert_str(open, &block);
                }
                format!("{}{tbl}{}", &hcl[..ts], &hcl[te..])
            }
        };
        format!("feature \"{feature}\" {{\n  lifecycle = true\n}}\n\n{text}")
    }

    fn load_at(&self, src: &str, stages: &Stages, change: &Change) -> ruin_hcl::Loaded {
        let overrides = stages.iter().map(|(f, s)| (f.clone(), s.to_string())).collect();
        let mut loaded = ruin_hcl::parse_str_with(src, &overrides).unwrap_or_else(|e| {
            fail(self.round, "lifecycle schema files load", format!("{}\n{e}\n{src}", change.describe()))
        });
        pk_not_null(&mut loaded.schema);
        loaded
    }

    fn stages_at(&self, stage: Stage) -> Stages {
        let m = self.migration.as_ref().expect("a migration");
        [(m.feature.clone(), stage)].into()
    }

    /// Planning at a stage as `ruin apply` does it (see the CLI's `plan_options`).
    fn plan_stage(&mut self, stage: Stage) -> (Schema, ruin_core::Plan) {
        let m = self.migration.as_ref().expect("a migration");
        let loaded = self.load_at(&m.src, &self.stages_at(stage), &m.change);
        let describe = m.change.describe();
        let check = "planning a lifecycle stage";
        let current = current_state(self.db).unwrap_or_else(|e| fail(self.round, check, e.to_string()));
        let recorded = ruin_core::state::read_feature_stages(self.db)
            .unwrap_or_else(|e| fail(self.round, check, e.to_string()));
        let transitions = lifecycle::transitions(
            &recorded,
            &loaded.stages,
            &loaded.pairs,
            &loaded.requires,
            current.tables.is_empty(),
            false,
        )
        .unwrap_or_else(|e| fail(self.round, check, format!("{describe} -> {stage}: {e}")));
        let options = PlanOptions {
            defer_destructive: false,
            backfills: lifecycle::due_backfills(&transitions, &loaded.backfills)
                .into_iter()
                .cloned()
                .collect(),
            verifications: lifecycle::due_verifications(&transitions, &loaded.schema, &loaded.bindings),
            bindings: loaded.bindings.clone(),
            feature_stages: loaded.stages.clone(),
            recorded_stages: recorded,
            existing_columns: loaded.existing_columns.clone(),
            flags: Default::default(),
            uncast_derived_views: false,
        };
        let p = plan(&current, &loaded.schema, self.db.dialect(), &options).unwrap_or_else(|e| {
            fail(self.round, check, format!("{describe} -> {stage}: planning refused: {e}\n{}", m.src))
        });
        (current, p)
    }

    /// A move the transition rules refuse: a skip, a rollback the feature's sync does not make
    /// safe, or leaving off with a split into an existing table (#54).
    fn expect_refused(&mut self, target: Stage) {
        let m = self.migration.as_ref().expect("a migration");
        let recorded = ruin_core::state::read_feature_stages(self.db)
            .unwrap_or_else(|e| fail(self.round, "read stages", e.to_string()));
        let target_stages = self.stages_at(target);
        let loaded = self.load_at(&m.src, &target_stages, &m.change);
        if lifecycle::transitions(&recorded, &target_stages, &loaded.pairs, &loaded.requires, false, false)
            .is_ok()
        {
            fail(
                self.round,
                "stages move one at a time",
                format!("{}: {} -> {target} was allowed", m.change.describe(), m.stage),
            );
        }
        self.log(format!("r{:<5} lifecycle {}: {} -> {target} refused", self.round, m.feature, m.stage));
    }

    /// `--walk`: each stage up to `target` applied in turn.
    fn walk(&mut self, target: Stage) {
        let m = self.migration.as_ref().expect("a migration");
        let recorded = ruin_core::state::read_feature_stages(self.db)
            .unwrap_or_else(|e| fail(self.round, "read stages", e.to_string()));
        let requires = self.load_at(&m.src, &self.stages_at(target), &m.change).requires;
        let steps = lifecycle::walk(&recorded, &self.stages_at(target), &requires).unwrap_or_else(|| {
            fail(self.round, "a walk is planned", format!("{}: {} -> {target}", m.change.describe(), m.stage))
        });
        let feature = m.feature.clone();
        for step in steps {
            self.stage_apply(step[&feature], "walk");
        }
    }

    /// Moves the migration to `target` in one apply (`how`: advance, set, walk), checking it as
    /// an edit round does, with crash injection; then the rows the stage implies.
    fn stage_apply(&mut self, target: Stage, how: &str) {
        let m = self.migration.as_ref().expect("a migration");
        let from = m.stage;
        let description = format!("{} [{} {from} -> {target}, {how}]", m.change.describe(), m.feature);
        let (current, mut p) = self.plan_stage(target);

        // Contract tightens the new structures, a rollback the old ones; NULL rows (written by
        // the version that didn't know the column) stop it, in the pre-checks and in the plan.
        let nulls = self.unfilled(target);
        let report = ruin_core::prechecks::run(self.db, &p.logical, &current, 5)
            .unwrap_or_else(|e| fail(self.round, "prechecks", e.to_string()));
        if report.has_violations() == nulls.is_empty() {
            fail(
                self.round,
                "prechecks agree with the model",
                format!("{description}\nmodel expects NULLs in {nulls:?}; pre-checks report:\n{report}"),
            );
        }
        if !nulls.is_empty() {
            for (_, column, _) in &nulls {
                if !mentions(&report.to_string(), column) {
                    fail(
                        self.round,
                        "prechecks name the column",
                        format!("{column} missing from:\n{report}"),
                    );
                }
            }
            if apply(self.db, &p).is_ok() {
                fail(
                    self.round,
                    "a stage refuses NULLs in a column it tightens",
                    format!("{description}\n{nulls:?} hold NULLs; the apply succeeded"),
                );
            }
            self.check_stage(from, &description);
            self.check_converged(&format!("{description}\nafter NULLs stopped the apply"));
            self.check_rows("after NULLs stopped the apply");
        }
        for (table, column, fill) in nulls.clone() {
            // The user fills them, and applies again.
            let value =
                if matches!(self.model.schema.tables[&table].columns[&column].ty, LogicalType::Int { .. }) {
                    fill.clone()
                } else {
                    format!("'{fill}'")
                };
            let sql = format!("UPDATE {table} SET {column} = {value} WHERE {column} IS NULL");
            self.db.execute_script(&sql).unwrap_or_else(|e| fail(self.round, "fill", format!("{sql}: {e}")));
            // An application-style write: the triggers act on it.
            let ids: Vec<i64> = self.model.rows.get(&table).map_or_else(Vec::new, |rows| {
                rows.iter()
                    .filter(|(_, r)| r.get(&column).is_none_or(Option::is_none))
                    .map(|(i, _)| *i)
                    .collect()
            });
            for id in ids {
                let mut written = Row::new();
                written.insert(column.clone(), Some(fill.clone()));
                let stored = self.stored(&table, id, written, false);
                let row = self.model.rows.get_mut(&table).and_then(|r| r.get_mut(&id)).expect("listed");
                row.extend(stored);
            }
            self.log(format!(
                "r{:<5} lifecycle {description} -> refused: NULLs in {table}.{column}; filled",
                self.round
            ));
        }
        if !nulls.is_empty() {
            p = self.plan_stage(target).1;
        }

        let change = &self.migration.as_ref().expect("a migration").change;
        let moves = matches!(change, Change::Replace { .. } | Change::Split { .. } | Change::Group { .. });
        let renames = matches!(change, Change::RenameTable { .. });
        // A rebuild drops nothing until the feature is finished: the shadow is derived, and the
        // swap keeps the old table.
        let checked = moves || renames || matches!(change, Change::Tighten { .. } | Change::Rebuild { .. });
        // A rename's contract drops the compatibility view: no data lost, but destructive all
        // the same (it breaks readers of the old name).
        let drops = moves && (target == Stage::Contract || target == Stage::Off)
            || renames && target == Stage::Contract && from < Stage::Contract;
        if checked && p.is_destructive() != drops {
            fail(
                self.round,
                "data loss is flagged exactly when data is lost",
                format!("{description}\nmodel drops a column: {drops}; plan:\n{}", p.logical.explain()),
            );
        }

        let crashed = if self.prng.chance(ratio(self.swarm.crash_percent, 100)) {
            self.lifecycle_crash(&p, &description)
        } else {
            None
        };
        let p = if crashed.is_some() { self.plan_stage(target).1 } else { p };
        let mut rec = Recorder::new(&mut *self.db, None);
        let result = apply(&mut rec, &p);
        let executed = std::mem::take(&mut rec.executed);
        drop(rec);
        if let Err(e) = result {
            fail(self.round, "apply", format!("{description}\n{e}\n{}", p.logical.explain()));
        }
        let planned: Vec<String> = p
            .physical
            .steps
            .iter()
            .filter(|s| !matches!(s.kind, StepKind::Data { .. }))
            .map(|s| s.sql.clone())
            .collect();
        if executed != planned {
            fail(
                self.round,
                "the SQL run is the SQL shown",
                format!("planned {planned:#?}\nexecuted {executed:#?}"),
            );
        }
        self.summary.applies += 1;
        self.summary.statements += planned.len() as u64;

        self.move_rows(from, target);
        let m = self.migration.as_mut().expect("a migration");
        m.stage = target;
        let loaded = {
            let m = self.migration.as_ref().expect("a migration");
            self.load_at(&m.src, &self.stages_at(target), &m.change)
        };
        self.model.schema = loaded.schema;
        // Views over a replaced column read the new one under the old name from contract on
        // (derived, and written so by `feature finish`), or from expand when written in their
        // final shape; the old one before.
        let m = self.migration.as_ref().expect("a migration");
        if let Change::Replace { table, old, new, .. } = &m.change {
            let to_new = target == Stage::Contract || (m.final_shape && target >= Stage::Expand);
            for v in self.model.views.values_mut().filter(|v| v.source == *table) {
                switch_view_reads(v, old, new, to_new);
            }
        }
        // Views over a split's parent read the moved column from the child from contract on (a
        // subquery on the key, #68), and from the parent before.
        if let Change::Split { parent, child, column, .. } = &m.change {
            for v in self.model.views.values_mut().filter(|v| v.source == *parent) {
                let reads =
                    v.columns.iter().any(|c| v.reads(c) == column) || v.filter.as_ref() == Some(column);
                if target == Stage::Contract && reads {
                    v.moved.insert(column.clone(), (child.clone(), column.clone()));
                } else if target < Stage::Contract {
                    v.moved.remove(column);
                }
            }
        }
        self.check_stage(target, &description);
        let after = match crashed {
            Some(k) => format!("{description}\nrecovered after a crash after unit {k}"),
            None => description.clone(),
        };
        self.check_converged(&after);
        self.check_rows(&after);
        let crash = crashed.map(|k| format!(" (crashed after unit {k}, recovered)")).unwrap_or_default();
        self.log(format!(
            "r{:<5} lifecycle {description} -> {} statements{crash}",
            self.round,
            planned.len()
        ));
        if self.verbose {
            for s in &planned {
                eprintln!("        {s}");
            }
        }
    }

    /// Stops the apply after a random commit unit. A plan that is one unit leaves the database
    /// as it was (and the stage unrecorded); the caller then plans again, which must recover.
    fn lifecycle_crash(&mut self, p: &ruin_core::Plan, description: &str) -> Option<usize> {
        let units =
            crate::recorder::commit_units(&p.physical, self.db.dialect().capabilities().transactional_ddl);
        if units.is_empty() {
            return None;
        }
        let k = self.prng.index(units.len());
        let mut rec = Recorder::new(&mut *self.db, None);
        rec.crash_after = Some(k);
        match apply(&mut rec, p) {
            Err(e) if e.to_string().contains(crate::recorder::CRASH) => {}
            other => fail(
                self.round,
                "a crashed apply reports the crash",
                format!("{description}\ncrash after unit {k} of {}: {other:?}", units.len()),
            ),
        }
        let from = self.migration.as_ref().expect("a migration").stage;
        self.check_stage(from, &format!("{description}\nafter a crash"));
        if units.len() == 1 {
            self.check_converged(&format!("{description}\nafter a crash before the plan's only unit"));
            self.check_rows("after a crash before the plan's only unit");
        }
        self.summary.crashes += 1;
        Some(k)
    }

    /// The stage the database recorded for the migration's feature.
    fn check_stage(&mut self, want: Stage, description: &str) {
        let m = self.migration.as_ref().expect("a migration");
        let recorded = ruin_core::state::read_feature_stages(self.db)
            .unwrap_or_else(|e| fail(self.round, "read stages", e.to_string()));
        let got = recorded.get(&m.feature).copied().unwrap_or(Stage::Off);
        if got != want {
            fail(
                self.round,
                "the database records the stage reached",
                format!("{description}\nrecorded {got}, want {want}"),
            );
        }
    }

    /// Columns the move to `target` makes NOT NULL that hold NULLs, as (table, column, the
    /// value the user fills them with).
    fn unfilled(&self, target: Stage) -> Vec<(String, String, String)> {
        let m = self.migration.as_ref().expect("a migration");
        let want = self.load_at(&m.src, &self.stages_at(target), &m.change).schema;
        let mut out = Vec::new();
        for t in want.tables.values() {
            let (Some(now), Some(rows)) =
                (self.model.schema.tables.get(&t.name), self.model.rows.get(&t.name))
            else {
                continue;
            };
            for c in t.columns.values().filter(|c| !c.nullable && !pk_columns(t).contains(&c.name)) {
                if now.columns.get(&c.name).is_none_or(|n| !n.nullable) {
                    continue;
                }
                if rows.values().any(|r| r.get(&c.name).is_none_or(Option::is_none)) {
                    let fill = match (&m.change, &c.ty) {
                        (Change::Tighten { column, fill, .. }, _) if *column == c.name => fill.clone(),
                        (_, LogicalType::Int { .. }) => "7".into(),
                        (_, LogicalType::Enum { name }) => want.enums[name].values[0].clone(),
                        _ => "f".into(),
                    };
                    out.push((t.name.clone(), c.name.clone(), fill));
                }
            }
        }
        out
    }

    /// What a stage move does to the rows: backfills, fills, rewrites and dropped columns.
    fn move_rows(&mut self, from: Stage, to: Stage) {
        let change = self.migration.as_ref().expect("a migration").change.clone();
        let entering = |s: Stage| from < s && to >= s;
        match change {
            Change::Replace { table, old, new, .. } => {
                for row in self.model.rows.entry(table).or_default().values_mut() {
                    // Synced (the sim's replaces sync both ways): copied at expand only.
                    if entering(Stage::Expand) && row.get(&new).is_none_or(Option::is_none) {
                        let v = row.get(&old).cloned().flatten();
                        row.insert(new.clone(), v);
                    }
                    if to == Stage::Contract {
                        row.remove(&old);
                    }
                    if to == Stage::Off {
                        row.remove(&new);
                    }
                }
            }
            Change::Group { table, old, new } => {
                for row in self.model.rows.entry(table).or_default().values_mut() {
                    // Synced: one backfill at expand, for rows whose new columns are all NULL.
                    if entering(Stage::Expand) && new.iter().all(|c| row.get(c).is_none_or(Option::is_none)) {
                        let values = group_forward(&old, &new, row);
                        if values.iter().any(|(_, v)| v.is_some()) {
                            row.extend(values);
                        } else {
                            row.extend(new.iter().map(|c| (c.clone(), None)));
                        }
                    }
                    if to == Stage::Contract {
                        for c in &old {
                            row.remove(c);
                        }
                    }
                    if to == Stage::Off {
                        for c in &new {
                            row.remove(c);
                        }
                    }
                }
            }
            Change::Tighten { table, column, fill } => {
                if entering(Stage::Expand) || entering(Stage::Migrate) {
                    for row in self.model.rows.entry(table).or_default().values_mut() {
                        if row.get(&column).is_none_or(Option::is_none) {
                            row.insert(column.clone(), Some(fill.clone()));
                        }
                    }
                }
            }
            Change::Split { parent, child, column, .. } => {
                if to == Stage::Off {
                    self.model.rows.remove(&child);
                    return;
                }
                // Synced either way: copied at expand only, into new child rows for the parents
                // with a value.
                if entering(Stage::Expand) {
                    self.model.rows.entry(child.clone()).or_default();
                    let parents = self.model.rows.get(&parent).cloned().unwrap_or_default();
                    for (id, r) in parents {
                        let Some(Some(v)) = r.get(&column) else { continue };
                        match self.model.rows.get_mut(&child).and_then(|k| k.get_mut(&id)) {
                            Some(k) => {
                                if k.get(&column).is_none_or(Option::is_none) {
                                    k.insert(column.clone(), Some(v.clone()));
                                }
                            }
                            None => {
                                let row = self.invented_child_row(&child, id, &column, Some(v.clone()));
                                self.model.rows.entry(child.clone()).or_default().insert(id, row);
                            }
                        }
                    }
                }
                if to == Stage::Contract {
                    for row in self.model.rows.entry(parent).or_default().values_mut() {
                        row.remove(&column);
                    }
                }
            }
            // The same rows in either shape: the copy and the triggers keep them.
            Change::Rebuild { .. } => {}
            Change::RenameTable { old, new } => {
                let (a, b) = if to == Stage::Off { (new, old) } else { (old, new) };
                if let Some(rows) = self.model.rows.remove(&a) {
                    self.model.rows.insert(b, rows);
                }
            }
            Change::RenameValue { name, from: old, to: new } => {
                let (a, b) = if to == Stage::Off { (new, old) } else { (old, new) };
                if to == Stage::Off || entering(Stage::Migrate) || to == Stage::Contract {
                    for (table, col) in self.model.enum_columns(&name) {
                        for row in self.model.rows.entry(table).or_default().values_mut() {
                            if row.get(&col).and_then(|v| v.as_deref()) == Some(a.as_str()) {
                                row.insert(col.clone(), Some(b.clone()));
                            }
                        }
                    }
                }
            }
        }
    }

    /// Rolled back to off: the user deletes the feature from the files.
    fn end_rolled_back(&mut self) {
        let m = self.migration.take().expect("a migration");
        self.model.schema = m.old_app;
        // The files no longer say the table is renamed.
        self.model.schema.table_replaces.clear();
        self.model.sync();
        self.check_converged(&format!("{} rolled back, the feature deleted", m.change.describe()));
    }

    /// `ruin feature finish`: the files lose the feature and keep the final shape, which plans no
    /// changes against the database at contract.
    fn finish(&mut self, feature: &str) {
        let m = self.migration.as_ref().expect("a migration");
        let describe = m.change.describe();
        let split = matches!(m.change, Change::Split { .. });
        let check = "a finished feature plans no changes";
        let at_contract = self.load_at(&m.src, &self.stages_at(Stage::Contract), &m.change);
        let dialect = self.db.dialect();
        let cast_type = |e: &str, ty: &LogicalType, c: Option<&str>| dialect.view_cast(e, ty, c);
        let mut inputs = ruin_hcl::finish_inputs(&at_contract, feature, &cast_type)
            .unwrap_or_else(|e| fail(self.round, check, format!("{describe}\nfinish: {e}\n{}", m.src)));
        let namespace = current_state(self.db).ok().and_then(|s| s.namespace);
        let fold = ruin_core::views::Fold::of(self.db.dialect().name());
        let in_schema = match &namespace {
            Some(ns) => ruin_core::views::InSchema::Named(ns, fold),
            None => ruin_core::views::InSchema::Unknown,
        };
        ruin_hcl::finish_qualified_views(&at_contract, feature, &mut inputs, in_schema)
            .unwrap_or_else(|e| fail(self.round, check, format!("{describe}\nfinish: {e}\n{}", m.src)));
        let (out, _) = ruin_hcl::finish_feature(&m.src, feature, &inputs)
            .unwrap_or_else(|e| fail(self.round, check, format!("{describe}\nfinish: {e}\n{}", m.src)));
        if mentions(&out, feature) {
            fail(self.round, check, format!("{describe}\nthe feature is still named:\n{out}"));
        }
        let mut schema = ruin_hcl::parse_str(&out)
            .unwrap_or_else(|e| fail(self.round, check, format!("{describe}\nparse: {e}\n{out}")));
        pk_not_null(&mut schema);
        let current = current_state(self.db).unwrap_or_else(|e| fail(self.round, check, e.to_string()));
        let mut p = plan(&current, &schema, self.db.dialect(), &PlanOptions::default())
            .unwrap_or_else(|e| fail(self.round, check, format!("{describe}\nplan: {e}\n{out}")));
        if let Change::Rebuild { table, .. } = &m.change {
            // A finished rebuild leaves its old table, which the next plan drops (DATA LOSS:
            // gated), with its reverse triggers and records; nothing else.
            use ruin_core::logical::LogicalOp as Op;
            let old = ruin_core::table_copy::old_name(table);
            let only_old = p.logical.ops().all(|op| match op {
                Op::DropTable { table: t } => t.name == old,
                Op::DropSync { sync } => sync.table == *table,
                Op::ForgetCopy { table: t, .. } => t == table,
                _ => false,
            });
            let drops = p.logical.ops().any(|op| matches!(op, Op::DropTable { table: t } if t.name == old));
            if !only_old || !drops || !p.is_destructive() {
                fail(
                    self.round,
                    "a finished rebuild drops its old table, as DATA LOSS",
                    format!("{describe}\n{}", p.logical.explain()),
                );
            }
            if let Err(e) = apply(&mut *self.db, &p) {
                fail(self.round, "apply", format!("{describe}\ndropping the old table\n{e}"));
            }
            let current = current_state(self.db).unwrap_or_else(|e| fail(self.round, check, e.to_string()));
            p = plan(&current, &schema, self.db.dialect(), &PlanOptions::default())
                .unwrap_or_else(|e| fail(self.round, check, format!("{describe}\nplan: {e}\n{out}")));
        }
        if !p.is_empty() {
            fail(
                self.round,
                check,
                format!("{describe}\n{}\nbefore:\n{}\nafter:\n{out}", p.logical.explain(), m.src),
            );
        }
        self.log(format!("r{:<5} lifecycle {describe} [{feature}] finished", self.round));
        self.migration = None;
        self.model.schema = schema;
        self.model.sync();
        // "A finished feature plans no changes" held above, for the files `finish` wrote. The
        // model then renders its views itself: a view over a split's parent reading a moved
        // column by a subquery is written without ruin's cast (Postgres) and with its own
        // spacing, which may plan a change to that view and nothing else. Applied, as a user
        // tidying the finished files would; anything else fails the check.
        // (With the views over them, which a drop and create of theirs recreates.)
        let mut rendered: BTreeSet<String> =
            self.model.views.iter().filter(|(_, v)| !v.moved.is_empty()).map(|(n, _)| n.clone()).collect();
        loop {
            let over: Vec<String> = self
                .model
                .views
                .iter()
                .filter(|(n, v)| rendered.contains(&v.source) && !rendered.contains(*n))
                .map(|(n, _)| n.clone())
                .collect();
            if over.is_empty() {
                break;
            }
            rendered.extend(over);
        }
        let current = current_state(self.db).unwrap_or_else(|e| fail(self.round, check, e.to_string()));
        let p = plan(&current, &self.model.schema, self.db.dialect(), &PlanOptions::default())
            .unwrap_or_else(|e| fail(self.round, check, format!("{describe}\nplan: {e}")));
        if !p.is_empty() {
            use ruin_core::logical::LogicalOp as Op;
            let only_rendered = p.logical.ops().all(|op| match op {
                Op::ReplaceView { to: v, .. } | Op::DropView { view: v } | Op::CreateView { view: v } => {
                    rendered.contains(&v.name)
                }
                _ => false,
            });
            if !split || !only_rendered {
                fail(self.round, check, format!("{describe}\nafter finish:\n{}", p.logical.explain()));
            }
            if let Err(e) = apply(&mut *self.db, &p) {
                fail(self.round, "apply", format!("{describe}\nviews rewritten after finish\n{e}"));
            }
            self.log(format!("r{:<5} lifecycle {describe}: views rewritten after finish", self.round));
        }
        self.check_converged(&format!("{describe}\nfinished"));
    }

    /// The table definition and enums the writer of `table` uses, and which version it is (for
    /// a table the migration shapes differently per version); `None` writes as the model.
    pub(super) fn writer_for(
        &mut self,
        table: &str,
    ) -> Option<(Version, Table, BTreeMap<String, ruin_core::Enum>)> {
        let m = self.migration.as_ref()?;
        let versions = m.versions();
        let v = *self.prng.pick(versions);
        let shaped = m.change.shaped_table() == Some(table);
        let renames = matches!(m.change, Change::RenameValue { .. });
        if !shaped && !renames {
            return None;
        }
        let app = m.app(v);
        let t = if shaped { app.tables[table].clone() } else { self.model.schema.tables[table].clone() };
        Some((v, t, app.enums.clone()))
    }

    /// Tables the workload leaves to [`Sim::split_writes`]: a split's new table.
    pub(super) fn written_apart(&self, table: &str) -> bool {
        matches!(&self.migration, Some(Migration { change: Change::Split { child, .. }, .. }) if child == table)
    }

    /// What an application write to row `id` of `table` sets, as the database then holds it:
    /// `written` plus what the triggers copy into the row (the replaced column; an old enum value
    /// translated). Triggers writing other tables (a split's child rows) update the model here.
    /// An `insert` writes every column its version knows; the database fills the others with
    /// their defaults, and the insert triggers apply their per-pair rules (#27).
    pub(super) fn stored(&mut self, table: &str, id: i64, mut row: Row, insert: bool) -> Row {
        let Some(m) = &self.migration else { return row };
        let syncing = m.stage != Stage::Contract;
        // The default the old column has while both exist (the new one has none until contract).
        let old_default = |t: &str, c: &str| {
            m.old_app
                .tables
                .get(t)
                .and_then(|t| t.columns.get(c))
                .and_then(|c| c.default.as_deref())
                .map(super::literal_value)
        };
        match m.change.clone() {
            Change::Replace { table: t, old, new, .. } if t == table && syncing && insert => {
                // A value in the new column wins (mirrored to the old one), else the old one's
                // (written, or its default when the new version leaves it out) is copied. The
                // new column's default would go to both unset, but only where the old column
                // has none, and the sim's new column is the old one renamed: same default.
                let v = match row.get(&old) {
                    Some(written) => row.get(&new).cloned().flatten().or(written.clone()),
                    None => row.get(&new).cloned().flatten().or(old_default(&t, &old)),
                };
                row.insert(old, v.clone());
                row.insert(new, v);
            }
            Change::Replace { table: t, old, new, .. } if t == table && syncing => {
                if let Some(v) = row.get(&old).cloned() {
                    row.insert(new, v);
                } else if let Some(v) = row.get(&new).cloned() {
                    row.insert(old, v);
                }
            }
            Change::Group { table: t, old, new } if t == table && syncing => {
                // The group's trigger (#67): rules 1-2 on insert (no defaults: rule 3 is off),
                // a side that changed alone carried over on update.
                let sqlite = self.db.dialect().name() == "sqlite";
                let current = if insert {
                    Row::new()
                } else {
                    self.model.rows.get(table).and_then(|r| r.get(&id)).cloned().unwrap_or_default()
                };
                let mut full = current.clone();
                full.extend(row.clone());
                let value = |r: &Row, c: &str| r.get(c).cloned().flatten();
                let set = |r: &Row, cols: &[String]| cols.iter().any(|c| value(r, c).is_some());
                let changes = if insert {
                    if set(&full, &new) {
                        group_reverse(&old, &new, &full)
                    } else if set(&full, &old) {
                        group_forward(&old, &new, &full)
                    } else {
                        Vec::new()
                    }
                } else {
                    let changed =
                        |cols: &[String]| cols.iter().any(|c| value(&full, c) != value(&current, c));
                    let matches = |pairs: Vec<(String, Option<String>)>| {
                        pairs.iter().all(|(c, v)| value(&full, c) == *v)
                    };
                    if changed(&old)
                        && !changed(&new)
                        && !(sqlite && matches(group_reverse(&old, &new, &full)))
                    {
                        group_forward(&old, &new, &full)
                    } else if changed(&new) && !changed(&old) && !matches(group_forward(&old, &new, &full)) {
                        group_reverse(&old, &new, &full)
                    } else {
                        Vec::new()
                    }
                };
                if insert {
                    for c in old.iter().chain(&new) {
                        row.entry(c.clone()).or_insert(None);
                    }
                }
                row.extend(changes);
            }
            Change::RenameValue { name, from, to } if m.stage >= Stage::Migrate => {
                for (t, col) in self.model.enum_columns(&name) {
                    if t == table && row.get(&col).and_then(|v| v.as_deref()) == Some(from.as_str()) {
                        row.insert(col, Some(to.clone()));
                    }
                }
            }
            Change::Split { parent, child, column, .. } if parent == table && syncing => {
                // The new version's insert leaves the moved column out: its default.
                if insert && !row.contains_key(&column) {
                    row.insert(column.clone(), old_default(&parent, &column));
                }
                // Into the child: update its row, or insert one if there is a value.
                if let Some(v) = row.get(&column).cloned() {
                    match self.model.rows.get_mut(&child).and_then(|k| k.get_mut(&id)) {
                        Some(k) => {
                            k.insert(column, v);
                        }
                        None if v.is_some() => {
                            let k = self.invented_child_row(&child, id, &column, v);
                            self.model.rows.entry(child).or_default().insert(id, k);
                        }
                        None => {}
                    }
                }
            }
            _ => {}
        }
        row
    }

    /// The new version writing a split's child rows directly: inserting one for a parent that
    /// has none, updating one, deleting one. Before contract the trigger copies the value back
    /// to the parent (deleting clears it); with forward sync the new version writes the parent's
    /// copy itself, and the trigger fills the child. Returns the writes made.
    pub(super) fn split_writes(&mut self, sql: &mut String) -> u64 {
        let Some(m) = &self.migration else { return 0 };
        let Change::Split { parent, child, column, forward, .. } = m.change.clone() else { return 0 };
        if m.stage == Stage::Off || !self.prng.chance(ratio(2, 3)) {
            return 0;
        }
        let syncing = m.stage != Stage::Contract;
        let t = m.new_app.tables[&child].clone();
        let enums = m.new_app.enums.clone();
        let parents: Vec<i64> =
            self.model.rows.get(&parent).map(|r| r.keys().copied().collect()).unwrap_or_default();
        let mut writes = 0;
        for _ in 0..self.prng.int_inclusive(3) {
            let Some(&id) = self.prng.pick_opt(&parents) else { break };
            if !self.model.rows.get(&parent).is_some_and(|r| r.contains_key(&id)) {
                continue;
            }
            let exists = self.model.rows.get(&child).is_some_and(|r| r.contains_key(&id));
            let v = self.gen_row_in(&t, &enums, id).remove(&column).flatten();
            let lit = |v: &Option<String>| match v {
                None => "NULL".to_string(),
                Some(s) if matches!(t.columns[&column].ty, LogicalType::Int { .. }) => s.clone(),
                Some(s) => format!("'{}'", s.replace('\'', "''")),
            };
            if exists && self.prng.chance(ratio(1, 4)) {
                if syncing && forward || self.delete_blocked(&child, id, &mut BTreeSet::new()) {
                    continue; // not seen by the old version: not modelled
                }
                let _ = writeln!(sql, "DELETE FROM {child} WHERE id = {id};");
                self.delete_row(&child, id);
                if syncing && let Some(r) = self.model.rows.get_mut(&parent).and_then(|r| r.get_mut(&id)) {
                    r.insert(column.clone(), None);
                }
            } else if syncing && forward {
                let _ = writeln!(sql, "UPDATE {parent} SET {column} = {} WHERE id = {id};", lit(&v));
                let mut written = Row::new();
                written.insert(column.clone(), v.clone());
                self.model
                    .rows
                    .get_mut(&parent)
                    .expect("has rows")
                    .get_mut(&id)
                    .expect("has row")
                    .insert(column.clone(), v.clone());
                self.stored(&parent, id, written, false);
            } else {
                if exists {
                    let _ = writeln!(sql, "UPDATE {child} SET {column} = {} WHERE id = {id};", lit(&v));
                } else {
                    let _ = writeln!(sql, "INSERT INTO {child} (id, {column}) VALUES ({id}, {});", lit(&v));
                }
                // An insert with no value would take the parent's, but a parent with a value has
                // its child row; and the default for both unset applies only where the parent's
                // column has none, while the sim's moved column keeps its definition.
                if exists {
                    let k = self.model.rows.get_mut(&child).and_then(|r| r.get_mut(&id)).expect("exists");
                    k.insert(column.clone(), v.clone());
                } else {
                    let k = self.invented_child_row(&child, id, &column, v.clone());
                    self.model.rows.entry(child.clone()).or_default().insert(id, k);
                }
                if syncing && let Some(r) = self.model.rows.get_mut(&parent).and_then(|r| r.get_mut(&id)) {
                    r.insert(column.clone(), v);
                }
            }
            writes += 1;
        }
        writes
    }

    /// A child row inserted with only its key and `column` (by a copy, a trigger, or the new
    /// version): the child's other columns take their defaults (as of now), or NULL.
    fn invented_child_row(&self, child: &str, id: i64, column: &str, v: Option<String>) -> Row {
        let mut row = Row::new();
        if let Some(t) = self.model.schema.tables.get(child) {
            for c in t.columns.values() {
                row.insert(c.name.clone(), c.default.as_deref().map(super::literal_value));
            }
        }
        row.insert("id".into(), Some(id.to_string()));
        row.insert(column.to_string(), v);
        row
    }

    /// The name an application write to `table` uses: while a rename keeps a compatibility view
    /// under the old name, the old version writes through it.
    pub(super) fn write_name(&mut self, table: &str) -> String {
        let Some(m) = &self.migration else { return table.to_string() };
        let Change::RenameTable { old, new } = &m.change else { return table.to_string() };
        if new != table || !matches!(m.stage, Stage::Expand | Stage::Migrate) {
            return table.to_string();
        }
        let old = old.clone();
        // At migrate only the new version runs, but the view still serves reads.
        if *self.prng.pick(m.versions()) == Version::Old || self.prng.chance(ratio(1, 4)) {
            old
        } else {
            table.to_string()
        }
    }

    pub(super) fn migrating(&self) -> bool {
        self.migration.is_some()
    }
}

/// The byte range of the block `<indent><header> {` ... `<indent>}\n` in HCL `to_hcl` printed.
fn block_range(text: &str, indent: &str, header: &str) -> Option<(usize, usize)> {
    let open = format!("{indent}{header} {{\n");
    let start = if text.starts_with(&open) { 0 } else { text.find(&format!("\n{open}"))? + 1 };
    let close = format!("\n{indent}}}\n");
    let end = start + text[start..].find(&close)? + close.len();
    Some((start, end))
}

/// Primary key columns as the model holds them: NOT NULL (HCL leaves it implied).
fn pk_not_null(schema: &mut Schema) {
    for t in schema.tables.values_mut() {
        for c in pk_columns(t) {
            if let Some(col) = t.columns.get_mut(&c) {
                col.nullable = false;
            }
        }
    }
}

/// Points a view's references to a replaced column at `new` (still showing it as `old`), or back
/// at `old`.
fn switch_view_reads(v: &mut ViewSpec, old: &str, new: &str, to_new: bool) {
    let (from, to) = if to_new { (old, new) } else { (new, old) };
    let switched: Vec<String> = v.columns.iter().filter(|c| v.reads(c) == from).cloned().collect();
    for c in switched {
        if c == to {
            v.read.remove(&c);
        } else {
            v.read.insert(c, to.to_string());
        }
    }
    if v.filter.as_deref() == Some(from) {
        v.filter = Some(to.to_string());
    }
}
