use crate::dialect::Dialect;
use crate::logical::{EnumColumn, LogicalOp, LogicalPlan};
use crate::schema::{Column, ForeignKey, Schema, Table};
use crate::types::LogicalType;

/// Computes the logical operations that turn `current` into `desired`.
///
/// The output is unordered and unoptimized: it states *what* changes, one fine-grained operation
/// at a time. Ordering and dialect-driven rewrites happen in the optimizer.
pub fn diff(current: &Schema, desired: &Schema, dialect: &dyn Dialect) -> LogicalPlan {
    let mut ops = Vec::new();

    if dialect.capabilities().native_enums {
        diff_enums(current, desired, &mut ops);
    }

    for (name, want) in &desired.tables {
        match current.tables.get(name) {
            None => {
                let mut table = want.clone();
                let indexes = std::mem::take(&mut table.indexes);
                ops.push(LogicalOp::CreateTable { table });
                for index in indexes.into_values() {
                    ops.push(LogicalOp::CreateIndex { table: name.clone(), index, concurrently: false });
                }
            }
            Some(have) => diff_table(have, want, dialect, &mut ops),
        }
    }

    for (name, have) in &current.tables {
        if !desired.tables.contains_key(name) {
            ops.push(LogicalOp::DropTable { table: have.clone() });
        }
    }

    for sync in desired.syncs.values() {
        match current.syncs.get(&sync.name) {
            None => ops.push(LogicalOp::CreateSync { sync: sync.clone() }),
            // Half made (an apply stopped between its statements): dropped and made again.
            Some(have) if have.incomplete => {
                ops.push(LogicalOp::DropSync { sync: have.clone() });
                ops.push(LogicalOp::CreateSync { sync: sync.clone() });
            }
            Some(_) => {}
        }
    }
    // Keyed by the desired name a trigger matched, which its own name may differ from (see
    // `lifecycle::adopt_sync_names`).
    for (key, sync) in &current.syncs {
        if !desired.syncs.contains_key(key) {
            ops.push(LogicalOp::DropSync { sync: sync.clone() });
        }
    }

    for vt in desired.virtual_tables.values() {
        match current.virtual_tables.get(&vt.name) {
            None => ops.push(LogicalOp::CreateVirtualTable { vt: vt.clone() }),
            Some(old) if !old.same_definition(vt) => {
                ops.push(LogicalOp::DropVirtualTable { vt: old.clone() });
                ops.push(LogicalOp::CreateVirtualTable { vt: vt.clone() });
            }
            Some(_) => {}
        }
    }
    for vt in current.virtual_tables.values() {
        if !desired.virtual_tables.contains_key(&vt.name) {
            ops.push(LogicalOp::DropVirtualTable { vt: vt.clone() });
        }
    }

    for view in desired.views.values() {
        match current.views.get(&view.name) {
            None => ops.push(LogicalOp::CreateView { view: view.clone() }),
            Some(old)
                if dialect.normalize_view(&old.sql) != dialect.normalize_view(&view.sql)
                    && !crate::views::same_ignoring_trivial_aliases(&old.sql, &view.sql) =>
            {
                // In place where the engine takes the change (see docs/design/view-switching.md),
                // keeping the view's grants and the views reading it; otherwise dropped and
                // created, and `RecreateDependentViews` restores what reads it.
                let in_place = dialect.replaces_any_view()
                    || crate::views::keeps_output_columns(
                        &old.sql,
                        current,
                        &view.sql,
                        desired,
                        |a, b| dialect.types_equivalent(a, b),
                        |ty| match dialect.parse_native_type(ty) {
                            // A cast to an enum type names the type.
                            LogicalType::Native(name)
                                if desired.enums.contains_key(name.trim_matches('"'))
                                    || current.enums.contains_key(name.trim_matches('"')) =>
                            {
                                LogicalType::Enum { name: name.trim_matches('"').to_string() }
                            }
                            other => other,
                        },
                    );
                if in_place {
                    ops.push(LogicalOp::ReplaceView { from: old.clone(), to: view.clone() });
                } else {
                    ops.push(LogicalOp::DropView { view: old.clone() });
                    ops.push(LogicalOp::CreateView { view: view.clone() });
                }
            }
            Some(_) => {}
        }
    }
    for view in current.views.values() {
        if !desired.views.contains_key(&view.name) {
            ops.push(LogicalOp::DropView { view: view.clone() });
        }
    }

    LogicalPlan::from_ops(ops)
}

fn diff_enums(current: &Schema, desired: &Schema, ops: &mut Vec<LogicalOp>) {
    for want in desired.enums.values() {
        let Some(have) = current.enums.get(&want.name) else {
            ops.push(LogicalOp::CreateEnum { r#enum: want.clone() });
            continue;
        };
        if have.values == want.values {
            continue;
        }
        // Pure additions keep the existing values in order: insert each new value in place.
        let kept: Vec<&String> = want.values.iter().filter(|v| have.values.contains(v)).collect();
        let only_added =
            kept.len() == have.values.len() && kept.iter().zip(&have.values).all(|(a, b)| *a == b);
        if only_added {
            for (i, value) in want.values.iter().enumerate() {
                if !have.values.contains(value) {
                    let after = i.checked_sub(1).map(|p| want.values[p].clone());
                    let before = if after.is_none() { have.values.first().cloned() } else { None };
                    ops.push(LogicalOp::AddEnumValue {
                        name: want.name.clone(),
                        value: value.clone(),
                        after,
                        before,
                    });
                }
            }
        } else {
            let columns = current
                .tables
                .values()
                .flat_map(|t| t.columns.values().map(move |c| (t, c)))
                .filter(|(_, c)| matches!(&c.ty, LogicalType::Enum { name } if *name == want.name))
                .map(|(t, c)| EnumColumn {
                    table: t.name.clone(),
                    column: c.name.clone(),
                    default: desired
                        .tables
                        .get(&t.name)
                        .and_then(|dt| dt.columns.get(&c.name))
                        .and_then(|dc| dc.default.clone()),
                })
                .collect();
            ops.push(LogicalOp::RecreateEnum { from: have.clone(), to: want.clone(), columns });
        }
    }
    for have in current.enums.values() {
        if !desired.enums.contains_key(&have.name) {
            ops.push(LogicalOp::DropEnum { r#enum: have.clone() });
        }
    }
}

fn diff_table(have: &Table, want: &Table, dialect: &dyn Dialect, ops: &mut Vec<LogicalOp>) {
    let table = &want.name;
    let replaced = replaced_columns(have, want, dialect);

    for col in want.columns.values() {
        match have.columns.get(&col.name) {
            None => ops.push(LogicalOp::AddColumn { table: table.clone(), column: col.clone() }),
            // A generated column (or one turning generated or plain) is dropped and added again:
            // see docs/design/generated-columns.md.
            Some(old) if replaced.contains(&col.name) => {
                // A generated column turning plain here loses its values (the engine can't keep
                // them in place): dropped as the plain column it becomes, which is DATA LOSS.
                let dropped =
                    if col.is_generated() { old.clone() } else { Column { generated: None, ..old.clone() } };
                ops.push(LogicalOp::DropColumn { table: table.clone(), column: dropped });
                ops.push(LogicalOp::AddColumn { table: table.clone(), column: col.clone() });
            }
            Some(old) if !columns_equivalent(old, col, dialect) => {
                // A type the engine stores the same way is no type change (an enum column read
                // back as the text it is stored as, say): keep it, so the change shows and is
                // judged as what it is (a new default, say).
                let mut to = col.clone();
                if dialect.types_equivalent(&old.ty, &col.ty) {
                    to.ty = old.ty.clone();
                }
                ops.push(LogicalOp::AlterColumn { table: table.clone(), from: old.clone(), to })
            }
            Some(_) => {}
        }
    }
    for col in have.columns.values() {
        if !want.columns.contains_key(&col.name) {
            ops.push(LogicalOp::DropColumn { table: table.clone(), column: col.clone() });
        }
    }

    if have.primary_key != want.primary_key {
        ops.push(LogicalOp::SetPrimaryKey {
            table: table.clone(),
            from: have.primary_key.clone(),
            to: want.primary_key.clone(),
            concurrently: false,
        });
    }

    for index in want.indexes.values() {
        match have.indexes.get(&index.name) {
            None => ops.push(LogicalOp::CreateIndex {
                table: table.clone(),
                index: index.clone(),
                concurrently: false,
            }),
            Some(old)
                if !indexes_equivalent(old, index, dialect) || uses(&replaced, &old.referenced_columns()) =>
            {
                ops.push(LogicalOp::DropIndex {
                    table: table.clone(),
                    index: old.clone(),
                    concurrently: false,
                });
                ops.push(LogicalOp::CreateIndex {
                    table: table.clone(),
                    index: index.clone(),
                    concurrently: false,
                });
            }
            Some(_) => {}
        }
    }
    for index in have.indexes.values() {
        if !want.indexes.contains_key(&index.name) {
            ops.push(LogicalOp::DropIndex {
                table: table.clone(),
                index: index.clone(),
                concurrently: false,
            });
        }
    }

    for unique in want.uniques.values() {
        match have.uniques.get(&unique.name) {
            None => ops.push(LogicalOp::AddUnique {
                table: table.clone(),
                unique: unique.clone(),
                concurrently: false,
            }),
            Some(old) if old.columns != unique.columns || uses(&replaced, &old.columns) => {
                ops.push(LogicalOp::DropUnique { table: table.clone(), unique: old.clone() });
                ops.push(LogicalOp::AddUnique {
                    table: table.clone(),
                    unique: unique.clone(),
                    concurrently: false,
                });
            }
            Some(_) => {}
        }
    }
    for unique in have.uniques.values() {
        if !want.uniques.contains_key(&unique.name) {
            ops.push(LogicalOp::DropUnique { table: table.clone(), unique: unique.clone() });
        }
    }

    for check in want.checks.values() {
        match have.checks.get(&check.name) {
            None => ops.push(LogicalOp::AddCheck {
                table: table.clone(),
                check: check.clone(),
                validate_separately: false,
            }),
            Some(old)
                if uses(
                    &replaced,
                    &crate::views::referenced_columns(&old.expr).into_iter().collect::<Vec<_>>(),
                ) =>
            {
                ops.push(LogicalOp::DropCheck { table: table.clone(), check: old.clone() });
                ops.push(LogicalOp::AddCheck {
                    table: table.clone(),
                    check: check.clone(),
                    validate_separately: false,
                });
            }
            Some(old) if dialect.normalize_check(&old.expr) != dialect.normalize_check(&check.expr) => {
                if replaceable_in_place(have, want, old, check, dialect) {
                    ops.push(LogicalOp::ReplaceCheck {
                        table: table.clone(),
                        from: old.clone(),
                        to: check.clone(),
                        widening: crate::checks::widens(dialect, &old.expr, &check.expr),
                        validate_separately: false,
                    });
                } else {
                    ops.push(LogicalOp::DropCheck { table: table.clone(), check: old.clone() });
                    ops.push(LogicalOp::AddCheck {
                        table: table.clone(),
                        check: check.clone(),
                        validate_separately: false,
                    });
                }
            }
            Some(_) => {}
        }
    }
    for check in have.checks.values() {
        if !want.checks.contains_key(&check.name) {
            ops.push(LogicalOp::DropCheck { table: table.clone(), check: check.clone() });
        }
    }

    diff_foreign_keys(have, want, &replaced, dialect, ops);
}

/// Columns in both tables that are dropped and added again rather than altered: a generated
/// column whose definition changes in any way, a column turning generated, one turning plain
/// where the engine can't keep its values (`Dialect::keeps_values_turning_plain`; where it can,
/// it is altered), a kept generated column reading a column whose type changes (Postgres refuses
/// to retype a column a generated column uses), and, transitively, generated columns reading a
/// replaced one (MySQL refuses to drop a column a generated column reads).
fn replaced_columns(have: &Table, want: &Table, dialect: &dyn Dialect) -> Vec<String> {
    let mut replaced: Vec<String> = want
        .columns
        .values()
        .filter(|c| {
            have.columns.get(&c.name).is_some_and(|old| {
                let materialized = !c.is_generated() && dialect.keeps_values_turning_plain(old);
                (old.is_generated() || c.is_generated())
                    && !materialized
                    && !columns_equivalent(old, c, dialect)
            })
        })
        .map(|c| c.name.clone())
        .collect();
    let retyped: Vec<&String> = want
        .columns
        .values()
        .filter(|c| have.columns.get(&c.name).is_some_and(|old| !dialect.types_equivalent(&old.ty, &c.ty)))
        .map(|c| &c.name)
        .collect();
    loop {
        let mut more = Vec::new();
        for col in want.columns.values() {
            let Some(g) = &col.generated else { continue };
            if replaced.contains(&col.name) || !have.columns.contains_key(&col.name) {
                continue;
            }
            let reads = crate::views::referenced_columns(g.expr.as_str());
            let reads_any =
                |names: &[&String]| names.iter().any(|r| reads.iter().any(|c| c.eq_ignore_ascii_case(r)));
            if reads_any(&retyped) || reads_any(&replaced.iter().collect::<Vec<_>>()) {
                more.push(col.name.clone());
            }
        }
        if more.is_empty() {
            return replaced;
        }
        replaced.extend(more);
    }
}

/// Whether any of `columns` is one of `replaced`.
fn uses(replaced: &[String], columns: &[String]) -> bool {
    columns.iter().any(|c| replaced.iter().any(|r| r.eq_ignore_ascii_case(c)))
}

/// Foreign keys match by name. A key the database reports without one (SQLite, declared without
/// `CONSTRAINT <name>`) matches by shape instead, so adopting such a database doesn't churn. A key
/// whose name alone changed is renamed in place where the engine can, else dropped and added.
fn diff_foreign_keys(
    have: &Table,
    want: &Table,
    replaced: &[String],
    dialect: &dyn Dialect,
    ops: &mut Vec<LogicalOp>,
) {
    let table = &want.name;
    // A key on a column dropped and added again goes with it, and comes back after.
    let (carried, kept): (Vec<&ForeignKey>, Vec<&ForeignKey>) =
        have.foreign_keys.iter().partition(|fk| uses(replaced, &fk.columns));
    for fk in carried {
        ops.push(LogicalOp::DropForeignKey { table: table.clone(), fk: fk.clone() });
    }
    let mut unmatched: Vec<&ForeignKey> = kept;
    let mut wanted = Vec::new();
    for fk in &want.foreign_keys {
        let by_name = unmatched.iter().position(|f| f.name.is_some() && f.name == fk.name);
        match by_name {
            Some(i) if unmatched[i].same_shape(fk) => {
                unmatched.remove(i);
            }
            Some(i) => {
                let old = unmatched.remove(i);
                ops.push(LogicalOp::DropForeignKey { table: table.clone(), fk: old.clone() });
                ops.push(LogicalOp::AddForeignKey {
                    table: table.clone(),
                    fk: fk.clone(),
                    validate_separately: false,
                });
            }
            None => wanted.push(fk),
        }
    }
    for fk in wanted {
        // Prefer an unnamed key of the same shape, which is the same key; then a renamed one.
        let found = unmatched
            .iter()
            .position(|f| f.name.is_none() && f.same_shape(fk))
            .or_else(|| unmatched.iter().position(|f| f.same_shape(fk) && !want_named(want, f)));
        match found.map(|i| unmatched.remove(i)) {
            Some(old) if old.name.is_none() => {}
            Some(old) if dialect.capabilities().rename_constraint => ops.push(LogicalOp::RenameForeignKey {
                table: table.clone(),
                from: old.display_name(table),
                fk: fk.clone(),
            }),
            Some(old) => {
                ops.push(LogicalOp::DropForeignKey { table: table.clone(), fk: old.clone() });
                ops.push(LogicalOp::AddForeignKey {
                    table: table.clone(),
                    fk: fk.clone(),
                    validate_separately: false,
                });
            }
            None => ops.push(LogicalOp::AddForeignKey {
                table: table.clone(),
                fk: fk.clone(),
                validate_separately: false,
            }),
        }
    }
    for fk in unmatched {
        ops.push(LogicalOp::DropForeignKey { table: table.clone(), fk: fk.clone() });
    }
}

/// Whether a changed check can be replaced as one step, after the table's columns are in their
/// final shape. Not when the old expression reads a column being dropped or retyped (the old
/// check must go before that change: dropping the column may take the check with it, and a
/// retype re-checks it), nor when either expression can't be parsed (which columns it reads is
/// then unknown).
fn replaceable_in_place(
    have: &Table,
    want: &Table,
    old: &crate::schema::Check,
    new: &crate::schema::Check,
    dialect: &dyn Dialect,
) -> bool {
    let parses = |expr: &str| crate::views::canonical_expr(&dialect.normalize_check(expr)).is_some();
    if !parses(&old.expr) || !parses(&new.expr) {
        return false;
    }
    let reads = crate::views::referenced_columns(&dialect.normalize_check(&old.expr));
    let reshaped = |name: &str| {
        have.columns
            .values()
            .filter(|c| c.name.eq_ignore_ascii_case(name))
            .any(|c| want.columns.get(&c.name).is_none_or(|w| !dialect.types_equivalent(&c.ty, &w.ty)))
    };
    !reads.iter().any(|r| reshaped(r))
}

/// Whether two indexes are the same, comparing expression keys and predicates in the dialect's
/// normalised form (as checks are), since engines rewrite them.
fn indexes_equivalent(a: &crate::schema::Index, b: &crate::schema::Index, dialect: &dyn Dialect) -> bool {
    let norm = |i: &crate::schema::Index| {
        let mut i = i.clone();
        let exprs: Vec<String> = i.expressions().iter().map(|e| dialect.normalize_check(e)).collect();
        i.set_expressions(&exprs);
        for k in &mut i.keys {
            k.normalize_nulls();
        }
        i
    };
    a == b || norm(a) == norm(b)
}

/// Whether the desired table declares a foreign key under `fk`'s name (so `fk` is not renamed).
fn want_named(want: &Table, fk: &ForeignKey) -> bool {
    fk.name.is_some() && want.foreign_keys.iter().any(|w| w.name == fk.name)
}

fn columns_equivalent(a: &Column, b: &Column, dialect: &dyn Dialect) -> bool {
    let default = |c: &Column| c.default.as_deref().map(|d| dialect.normalize_default(d));
    let generated = |c: &Column| c.generated.as_ref().map(|g| (dialect.normalize_check(&g.expr), g.stored));
    dialect.types_equivalent(&a.ty, &b.ty)
        && a.nullable == b.nullable
        && a.identity == b.identity
        && default(a) == default(b)
        && generated(a) == generated(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialect::Capabilities;
    use crate::schema::{Generated, Index};
    use crate::sql::SqlWriter;
    use crate::version::Version;
    use crate::{PlanOptions, plan};

    /// Standard SQL, everything in place.
    struct Plain;

    impl SqlWriter for Plain {
        fn render_type(&self, ty: &LogicalType) -> String {
            ty.to_string()
        }
    }

    impl Dialect for Plain {
        fn name(&self) -> &'static str {
            "plain"
        }
        fn version(&self) -> Version {
            Version::new(1, 0, 0)
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                transactional_ddl: true,
                concurrent_index: false,
                native_enums: false,
                rename_rewrites_checks: true,
                rename_constraint: true,
                validate_constraints_separately: false,
                roles: false,
                grants_follow_objects: true,
                locks_up_front: false,
            }
        }
        fn parse_native_type(&self, native: &str) -> LogicalType {
            LogicalType::Native(native.into())
        }
        fn supports_in_place(&self, _: &LogicalOp, _: &Schema) -> bool {
            true
        }
    }

    fn lines(price: LogicalType, total: &str) -> Schema {
        let mut t = Table::new("lines");
        t.columns.insert("price".into(), Column::new("price", price));
        t.columns.insert("qty".into(), Column::new("qty", LogicalType::Int { bits: 32 }));
        t.columns.insert(
            "total".into(),
            Column {
                generated: Some(Generated { expr: total.into(), stored: true }),
                ..Column::new("total", LogicalType::Int { bits: 64 })
            },
        );
        t.indexes.insert("lines_total".into(), Index::on_columns("lines_total", vec!["total".into()], false));
        let mut s = Schema::default();
        s.tables.insert("lines".into(), t);
        s
    }

    fn headlines(current: &Schema, desired: &Schema) -> Vec<String> {
        let p = plan(current, desired, &Plain, &PlanOptions::default()).unwrap();
        assert!(!p.is_destructive(), "{}", p.logical.explain());
        p.logical.nodes.iter().map(|n| n.op.headline()).collect()
    }

    #[test]
    fn an_expression_change_replaces_the_column_and_what_uses_it() {
        let int = LogicalType::Int { bits: 32 };
        let ops = headlines(&lines(int.clone(), "price * qty"), &lines(int.clone(), "price * qty + 1"));
        assert_eq!(
            ops,
            [
                "drop index lines_total on lines",
                "drop column lines.total",
                "add column lines.total",
                "create index lines_total on lines (total)",
            ]
        );
        // Spelling the same expression differently changes nothing.
        assert!(headlines(&lines(int.clone(), "(price * qty)"), &lines(int, "price*qty")).is_empty());
    }

    #[test]
    fn a_plain_column_turning_generated_is_deferred_by_non_destructive_plans() {
        let int = LogicalType::Int { bits: 32 };
        let mut current = lines(int.clone(), "price * qty");
        let t = current.tables.get_mut("lines").unwrap();
        t.columns.get_mut("total").unwrap().generated = None;
        let desired = lines(int, "price * qty");
        let p = plan(&current, &desired, &Plain, &PlanOptions::default()).unwrap();
        assert!(p.is_destructive(), "{}", p.logical.explain());
        let p = plan(&current, &desired, &Plain, &PlanOptions::non_destructive()).unwrap();
        assert!(p.is_empty(), "{}", p.logical.explain());
        assert_eq!(p.deferred.len(), 1, "{:?}", p.deferred);
    }

    #[test]
    fn a_generated_column_turning_plain_loses_its_values_where_the_engine_cant_keep_them() {
        // `Plain` keeps no values (the default `keeps_values_turning_plain`).
        let int = LogicalType::Int { bits: 32 };
        let current = lines(int.clone(), "price * qty");
        let mut desired = lines(int, "price * qty");
        desired.tables.get_mut("lines").unwrap().columns.get_mut("total").unwrap().generated = None;
        let p = plan(&current, &desired, &Plain, &PlanOptions::default()).unwrap();
        assert!(p.is_destructive(), "{}", p.logical.explain());
        let p = plan(&current, &desired, &Plain, &PlanOptions::non_destructive()).unwrap();
        assert!(p.is_empty(), "{}", p.logical.explain());
        assert_eq!(p.deferred.len(), 1, "{:?}", p.deferred);
    }

    #[test]
    fn a_column_it_reads_changing_type_replaces_it_around_the_change() {
        let ops = headlines(
            &lines(LogicalType::Int { bits: 32 }, "price * qty"),
            &lines(LogicalType::Int { bits: 64 }, "price * qty"),
        );
        assert_eq!(
            ops,
            [
                "drop index lines_total on lines",
                "drop column lines.total",
                "alter column lines.price",
                "add column lines.total",
                "create index lines_total on lines (total)",
            ]
        );
    }
}
