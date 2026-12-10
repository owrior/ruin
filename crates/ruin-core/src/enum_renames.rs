//! Enum value renames: `renamed_values = { active = "enabled" }` (one-shot) and
//! `replaces_values { feature = f, values = { ... } }` (a lifecycle change).
//!
//! Like `renamed_from`, a rename is a planning hint, not state: the desired enum lists its final
//! values, and the hint says which old value each new one takes over from, so rows move with
//! it instead of failing to convert. Which operations a plan needs is read off the database each
//! time (the values each column's type or check admits now against the values wanted), so a
//! rename that has run plans nothing.
//!
//! - **In place** (engines with enum types, a value the type has and the new one it doesn't):
//!   `ALTER TYPE ... RENAME VALUE`, no row touched ([`rename_in_place`]).
//! - **Row by row** ([`rewrites`]): engines enforcing enums with a generated check (SQLite,
//!   MySQL), and every lifecycle move that rewrites rows: `UPDATE ... SET col = new WHERE col =
//!   old`, batched like a backfill. Where the check changes in place (MySQL) a one-shot rename
//!   first widens it to admit both values, then narrows it; SQLite's rebuild copies the rewritten
//!   rows (the rewrite runs with the old check suspended, inside the plan's transaction).
//!
//! The lifecycle form's stages (resolved by the front end): off has the old value; expand admits
//! both (no rows change, so app versions that know only the old value keep reading it); migrate
//! rewrites the rows and adds a trigger turning writes of the old value into the new one;
//! contract rewrites any stragglers and drops the old value and the trigger. Moving back from
//! expand to off rewrites rows the new app wrote back to the old value.

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::lifecycle::{DEFAULT_BATCH_SIZE, Stage, Stages};
use crate::logical::{LogicalOp, LogicalPlan};
use crate::schema::{Check, Enum, Schema, Table, ValueRename};
use crate::types::LogicalType;

/// On engines with enum types: one-shot renames whose old value the type has and new value it
/// doesn't run in place (`RenameEnumValue`), applied to `current` (the type's values and the
/// defaults that name the old value, which the engine renames along) so the diff sees them done.
pub fn rename_in_place(
    current: &mut Schema,
    desired: &Schema,
    dialect: &dyn Dialect,
) -> Result<Vec<LogicalOp>> {
    if !dialect.capabilities().native_enums {
        return Ok(Vec::new());
    }
    let mut ops = Vec::new();
    for want in desired.enums.values() {
        for r in &want.renamed_values {
            let Some(have) = current.enums.get_mut(&want.name) else { continue };
            if !(have.values.contains(&r.from) && renames_to(want, r)) {
                continue;
            }
            if have.values.contains(&r.to) {
                if r.feature.is_none() {
                    return Err(both_present(&want.name, r));
                }
                continue; // a lifecycle contract: rows are rewritten, then the type recreated
            }
            for v in have.values.iter_mut().filter(|v| **v == r.from) {
                *v = r.to.clone();
            }
            let old = dialect.normalize_default(&dialect.quote_literal(&r.from));
            for col in current.tables.values_mut().flat_map(|t| t.columns.values_mut()) {
                if matches!(&col.ty, LogicalType::Enum { name } if *name == want.name)
                    && col.default.as_deref().is_some_and(|d| dialect.normalize_default(d) == old)
                {
                    col.default = Some(dialect.quote_literal(&r.to));
                }
            }
            ops.push(LogicalOp::RenameEnumValue {
                name: want.name.clone(),
                from: r.from.clone(),
                to: r.to.clone(),
            });
        }
    }
    Ok(ops)
}

/// The rows to rewrite for renamed values, one `RewriteValues` per column, given the diff's
/// operations (`current` with in-place renames applied, see [`rename_in_place`]). Per column and
/// renamed value, from what the column admits now and what is wanted:
///
/// - the old value now, only the new one wanted: rows move to the new value (a one-shot rename
///   on an engine without enum types, a lifecycle contract, or a jump straight there);
/// - lifecycle, the new value now, only the old one wanted: rows move back (rolling back to off);
/// - lifecycle, both wanted, the feature entering migrate: rows move to the new value.
///
/// A one-shot rename where the column's check changes in place first widens the check the diff
/// replaces to admit both values, then narrows it (the rewrite runs in between).
pub fn rewrites(
    current: &Schema,
    desired: &Schema,
    dialect: &dyn Dialect,
    recorded: &Stages,
    target: &Stages,
    ops: &mut LogicalPlan,
) -> Result<Vec<LogicalOp>> {
    let native = dialect.capabilities().native_enums;
    let entering_migrate = |feature: &str| {
        recorded.get(feature).copied().unwrap_or(Stage::Off) < Stage::Migrate
            && target.get(feature).is_some_and(|s| *s >= Stage::Migrate)
    };
    let mut out = Vec::new();
    for want in desired.enums.values().filter(|e| !e.renamed_values.is_empty()) {
        for table in desired.tables.values() {
            let Some(have_table) = current.tables.get(&table.name) else { continue };
            for col in table.columns.values() {
                if !matches!(&col.ty, LogicalType::Enum { name } if *name == want.name) {
                    continue;
                }
                let Some(have_col) = have_table.columns.get(&col.name) else { continue };
                let (now, check) = if native {
                    match &have_col.ty {
                        LogicalType::Enum { name } if *name == want.name => {
                            (current.enums.get(name).map(|e| e.values.clone()), None)
                        }
                        _ => continue,
                    }
                } else {
                    let check = enum_check(have_table, &col.name);
                    (check.and_then(|c| admitted(dialect, c)), check)
                };
                let has = |v: &String| now.as_ref().is_none_or(|n| n.contains(v));
                let mut pairs = Vec::new();
                let mut renames: Vec<&ValueRename> = Vec::new();
                let mut back = false;
                for r in &want.renamed_values {
                    let (wants_from, wants_to) = (want.values.contains(&r.from), want.values.contains(&r.to));
                    let pair = if has(&r.from) && renames_to(want, r) {
                        // Both admitted: a merge, unless an apply of this very rename stopped
                        // part-way (its widened check stays where DDL commits as it goes).
                        let started = current.value_renames_started.iter().any(|s| {
                            s.table == table.name && s.column == col.name && s.from == r.from && s.to == r.to
                        });
                        if r.feature.is_none() && !started && now.as_ref().is_some_and(|n| n.contains(&r.to))
                        {
                            return Err(both_present(&want.name, r));
                        }
                        Some((r.from.clone(), r.to.clone()))
                    } else if r.feature.is_some() && has(&r.to) && !wants_to && wants_from {
                        back = true;
                        Some((r.to.clone(), r.from.clone()))
                    } else if r.feature.as_deref().is_some_and(entering_migrate)
                        && wants_from
                        && wants_to
                        && has(&r.from)
                    {
                        Some((r.from.clone(), r.to.clone()))
                    } else {
                        None
                    };
                    if let Some(pair) = pair {
                        pairs.push(pair);
                        renames.push(r);
                    }
                }
                if pairs.is_empty() {
                    continue;
                }
                if let (Some(now), Some(check)) = (&now, check) {
                    widen_around(ops, dialect, current, &table.name, &col.name, check, now, &pairs);
                }
                out.push(LogicalOp::RewriteValues {
                    table: table.name.clone(),
                    column: col.name.clone(),
                    r#enum: want.name.clone(),
                    values: pairs,
                    key: crate::steps::walk_key(dialect, Some(have_table), Some(table), &[col.name.as_str()]),
                    batch_size: renames.iter().find_map(|r| r.batch_size).unwrap_or(DEFAULT_BATCH_SIZE),
                    feature: renames.iter().find_map(|r| r.feature.clone()),
                    back,
                });
            }
        }
    }
    Ok(out)
}

/// Where the diff replaces a column's enum check in place and the check today does not admit
/// the values the rows are rewritten to, the replacement becomes two: widened to admit the old
/// and new values (before the rewrite), then narrowed to what is wanted (after it).
#[allow(clippy::too_many_arguments)]
fn widen_around(
    ops: &mut LogicalPlan,
    dialect: &dyn Dialect,
    current: &Schema,
    table: &str,
    column: &str,
    check: &Check,
    now: &[String],
    pairs: &[(String, String)],
) {
    if pairs.iter().all(|(_, to)| now.contains(to)) {
        return;
    }
    let found = ops.nodes.iter().position(|n| {
        matches!(&n.op, LogicalOp::ReplaceCheck { table: t, to, .. } if t == table && to.name == check.name)
    });
    let Some(i) = found else { return };
    let LogicalOp::ReplaceCheck { from, to, validate_separately, .. } = ops.nodes[i].op.clone() else {
        unreachable!("found above")
    };
    let mut union: Vec<String> = now.to_vec();
    for (_, new) in pairs {
        if !union.contains(new) {
            union.push(new.clone());
        }
    }
    let widened =
        Check { name: check.name.clone(), expr: crate::planner::enum_check_expr(dialect, column, &union) };
    let widen = LogicalOp::ReplaceCheck {
        table: table.to_string(),
        from,
        to: widened.clone(),
        widening: true,
        validate_separately,
    };
    if !dialect.supports_in_place(&widen, current) {
        return; // rebuilt instead: the rebuild copies the rewritten rows
    }
    ops.nodes[i].op = LogicalOp::ReplaceCheck {
        table: table.to_string(),
        from: widened,
        to,
        widening: false,
        validate_separately,
    };
    ops.nodes.insert(i, LogicalPlan::from_ops([widen]).nodes.remove(0));
}

/// The rename's new value is wanted and its old one is not (the shape at contract, or of a
/// one-shot rename).
fn renames_to(want: &Enum, r: &ValueRename) -> bool {
    want.values.contains(&r.to) && !want.values.contains(&r.from)
}

/// The generated check enforcing an enum column (see `planner::enum_check_name`).
fn enum_check<'a>(table: &'a Table, column: &str) -> Option<&'a Check> {
    let names = [
        crate::planner::enum_check_name(&table.name, column),
        crate::planner::legacy_enum_check_name(&table.name, column),
    ];
    names.iter().find_map(|n| table.checks.get(n))
}

/// The values an enum check admits, as the engine reports it.
fn admitted(dialect: &dyn Dialect, check: &Check) -> Option<Vec<String>> {
    let backslash_escapes = dialect.quote_literal("\\").len() > 3;
    crate::state::enum_values(&check.expr, backslash_escapes)
}

fn both_present(name: &str, r: &ValueRename) -> Error {
    Error::Schema(format!(
        "enum {name}: renamed_values renames {:?} to {:?}, but the database already has both values. A \
         rename gives a value a new name; to merge two values, rewrite the rows with a data step (`step` \
         with `set` and `where`) and then remove {:?} from the values",
        r.from, r.to, r.from
    ))
}

/// One-shot renames (`renamed_values`) that have run on this database: it has the new value and
/// not the old one wherever the enum is used. The hint only matters to databases that still
/// have the old value; once every environment has run it, it can go. One note per enum.
pub fn applied_hints(current: &Schema, desired: &Schema, dialect: &dyn Dialect) -> Vec<String> {
    let mut notes = Vec::new();
    for want in desired.enums.values() {
        let hints: Vec<&ValueRename> = want.renamed_values.iter().filter(|r| r.feature.is_none()).collect();
        if hints.is_empty() {
            continue;
        }
        // What each place the enum is used admits now.
        let mut places: Vec<Option<Vec<String>>> = Vec::new();
        if dialect.capabilities().native_enums {
            if let Some(e) = current.enums.get(&want.name) {
                places.push(Some(e.values.clone()));
            }
        } else {
            for table in desired.tables.values() {
                let Some(have) = current.tables.get(&table.name) else { continue };
                for col in table.columns.values() {
                    if matches!(&col.ty, LogicalType::Enum { name } if *name == want.name)
                        && have.columns.contains_key(&col.name)
                    {
                        places.push(enum_check(have, &col.name).and_then(|c| admitted(dialect, c)));
                    }
                }
            }
        }
        let ran = |r: &ValueRename| {
            !places.is_empty()
                && places
                    .iter()
                    .all(|p| p.as_ref().is_some_and(|v| v.contains(&r.to) && !v.contains(&r.from)))
        };
        if hints.iter().all(|r| ran(r)) {
            let pairs: Vec<String> =
                hints.iter().map(|r| format!("{} = {:?}", hcl_key(&r.from), r.to)).collect();
            notes.push(format!(
                "enum {}: renamed_values {{ {} }} has run on this database. It only matters to databases that \
                 still have the old value{}: delete it once every environment has applied it.",
                want.name,
                pairs.join(", "),
                if hints.len() == 1 { "" } else { "s" }
            ));
        }
    }
    notes
}

/// The lifecycle feature of an enum value rename whose trigger a plan drops (at contract). Read
/// back from the database, a trigger knows only its name and table; its name is
/// `_ruin_sync_<table>_<column>_<hash>` (see `lifecycle::rewrite_sync_name`), `<table>` being the
/// name it was made under.
pub fn label_dropped_sync(op: &LogicalOp, desired: &Schema) -> Option<String> {
    let LogicalOp::DropSync { sync } = op else { return None };
    let table = desired.tables.get(&sync.table)?;
    table.columns.values().find_map(|col| {
        let LogicalType::Enum { name } = &col.ty else { return None };
        let feature = desired.enums.get(name)?.renamed_values.iter().find_map(|r| r.feature.clone())?;
        let names = std::iter::once(table.name.as_str()).chain(table.renamed_from.iter().map(String::as_str));
        (sync.column == col.name || crate::lifecycle::sync_name_for_column(&sync.name, names, &col.name))
            .then_some(feature)
    })
}

/// An object key as written in HCL: bare when it is an identifier, quoted otherwise.
fn hcl_key(s: &str) -> String {
    let ident = s.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if ident { s.to_string() } else { format!("{s:?}") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialect::Capabilities;
    use crate::schema::Column;
    use crate::sql::SqlWriter;
    use crate::version::Version;

    /// Standard SQL, enums as checks, everything in place (checks replaced in place, as MySQL).
    struct TextDialect;

    impl SqlWriter for TextDialect {
        fn render_type(&self, ty: &LogicalType) -> String {
            ty.to_string()
        }
    }

    impl Dialect for TextDialect {
        fn name(&self) -> &'static str {
            "text"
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
                locks_up_front: false,
                roles: false,
                grants_follow_objects: true,
            }
        }
        fn parse_native_type(&self, native: &str) -> LogicalType {
            LogicalType::Native(native.into())
        }
        fn supports_in_place(&self, _: &LogicalOp, _: &Schema) -> bool {
            true
        }
    }

    fn rename(from: &str, to: &str, feature: Option<&str>) -> ValueRename {
        ValueRename { from: from.into(), to: to.into(), feature: feature.map(Into::into), batch_size: None }
    }

    fn schema(values: &[&str], renames: Vec<ValueRename>) -> Schema {
        let mut s = Schema::default();
        let mut e = Enum::new("status", values.iter().map(|v| v.to_string()).collect());
        e.renamed_values = renames;
        s.enums.insert("status".into(), e);
        let mut t = Table::new("accounts");
        t.columns.insert("id".into(), Column::new("id", LogicalType::Int { bits: 32 }));
        let mut c = Column::new("status", LogicalType::Enum { name: "status".into() });
        c.default = Some("'active'".into());
        t.columns.insert("status".into(), c);
        t.primary_key = Some(crate::schema::PrimaryKey { columns: vec!["id".into()] });
        s.tables.insert("accounts".into(), t);
        s
    }

    #[test]
    fn one_shot_renames_widen_a_check_replaced_in_place_around_the_rewrite() {
        let d = TextDialect;
        let check = crate::planner::enum_check_name("accounts", "status");
        let expr = |values: &[&str]| {
            let values: Vec<String> = values.iter().map(|v| v.to_string()).collect();
            crate::planner::enum_check_expr(&d, "status", &values)
        };
        let mut current = schema(&["active", "suspended"], Vec::new());
        current.enums.clear();
        let old = Check { name: check.clone(), expr: expr(&["active", "suspended"]) };
        current.tables.get_mut("accounts").unwrap().checks.insert(check.clone(), old.clone());
        let want = schema(&["enabled", "suspended"], vec![rename("active", "enabled", None)]);
        let new = Check { name: check.clone(), expr: expr(&["enabled", "suspended"]) };
        let mut ops = LogicalPlan::from_ops([LogicalOp::ReplaceCheck {
            table: "accounts".into(),
            from: old.clone(),
            to: new.clone(),
            widening: false,
            validate_separately: false,
        }]);
        let out = rewrites(&current, &want, &d, &Stages::new(), &Stages::new(), &mut ops).unwrap();
        assert!(matches!(&out[..], [LogicalOp::RewriteValues { feature: None, .. }]), "{out:?}");
        let both = Check { name: check, expr: expr(&["active", "suspended", "enabled"]) };
        let replaced: Vec<(Check, Check, bool)> = ops
            .ops()
            .map(|op| match op {
                LogicalOp::ReplaceCheck { from, to, widening, .. } => (from.clone(), to.clone(), *widening),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(replaced, [(old, both.clone(), true), (both, new, false)]);

        // Once it ran, nothing: the hint names a value the database no longer has.
        let mut after = current.clone();
        after
            .tables
            .get_mut("accounts")
            .unwrap()
            .checks
            .values_mut()
            .for_each(|c| c.expr = expr(&["enabled", "suspended"]));
        let mut ops = LogicalPlan::default();
        assert!(rewrites(&after, &want, &d, &Stages::new(), &Stages::new(), &mut ops).unwrap().is_empty());
        assert_eq!(applied_hints(&after, &want, &d).len(), 1);
        assert!(applied_hints(&current, &want, &d).is_empty(), "not run yet");
    }

    #[test]
    fn hint_keys_are_written_as_hcl() {
        assert_eq!(hcl_key("active"), "active");
        assert_eq!(hcl_key("in progress"), "\"in progress\"");
        assert_eq!(hcl_key("1st"), "\"1st\"");
    }

    #[test]
    fn renames_need_the_new_value_wanted_and_the_old_one_gone() {
        let want = schema(&["enabled", "suspended"], vec![rename("active", "enabled", None)]);
        assert!(renames_to(&want.enums["status"], &want.enums["status"].renamed_values[0]));
        let both = schema(&["active", "enabled"], vec![rename("active", "enabled", Some("f"))]);
        assert!(!renames_to(&both.enums["status"], &both.enums["status"].renamed_values[0]));
    }

    #[test]
    fn stages_say_which_way_rows_move() {
        let d = TextDialect;
        let mut current = schema(&["active", "enabled", "suspended"], Vec::new());
        current.enums.clear();
        let check = crate::planner::enum_check_name("accounts", "status");
        let expr = crate::planner::enum_check_expr(
            &d,
            "status",
            &["active".into(), "enabled".into(), "suspended".into()],
        );
        current.tables.get_mut("accounts").unwrap().checks.insert(check.clone(), Check { name: check, expr });
        let lifecycle = |values: &[&str]| schema(values, vec![rename("active", "enabled", Some("f"))]);
        let stages = |s: Stage| [("f".to_string(), s)].into_iter().collect::<Stages>();
        let run = |want: &Schema, from: Stage, to: Stage| {
            let mut ops = LogicalPlan::default();
            rewrites(&current, want, &d, &stages(from), &stages(to), &mut ops).unwrap()
        };
        let pairs = |ops: Vec<LogicalOp>| -> Vec<(String, String)> {
            ops.into_iter()
                .flat_map(|op| match op {
                    LogicalOp::RewriteValues { values, .. } => values,
                    _ => Vec::new(),
                })
                .collect()
        };
        let both = lifecycle(&["active", "enabled", "suspended"]);
        let forward = vec![("active".to_string(), "enabled".to_string())];
        assert_eq!(pairs(run(&both, Stage::Expand, Stage::Migrate)), forward);
        assert!(run(&both, Stage::Migrate, Stage::Migrate).is_empty(), "no transition, no rewrite");
        assert!(run(&both, Stage::Off, Stage::Expand).is_empty(), "expand changes no rows");
        assert_eq!(
            pairs(run(&lifecycle(&["enabled", "suspended"]), Stage::Migrate, Stage::Contract)),
            forward
        );
        assert_eq!(
            pairs(run(&lifecycle(&["active", "suspended"]), Stage::Expand, Stage::Off)),
            vec![("enabled".to_string(), "active".to_string())],
            "rolling back moves rows the new app wrote back"
        );

        // A one-shot rename where the database already has both values is a merge: refused.
        let hint = schema(&["enabled", "suspended"], vec![rename("active", "enabled", None)]);
        let mut ops = LogicalPlan::default();
        let err = rewrites(&current, &hint, &d, &Stages::new(), &Stages::new(), &mut ops).unwrap_err();
        assert!(err.to_string().contains("already has both values"), "{err}");

        // Unless an apply of that very rename stopped part-way: then planning finishes it.
        let mut stopped = current.clone();
        stopped.value_renames_started.push(crate::schema::StartedValueRename {
            table: "accounts".into(),
            column: "status".into(),
            from: "active".into(),
            to: "enabled".into(),
        });
        let mut ops = LogicalPlan::default();
        let done = rewrites(&stopped, &hint, &d, &Stages::new(), &Stages::new(), &mut ops).unwrap();
        assert_eq!(pairs(done), forward);
        // A different rename recorded doesn't excuse this one.
        stopped.value_renames_started[0].to = "other".into();
        let mut ops = LogicalPlan::default();
        assert!(rewrites(&stopped, &hint, &d, &Stages::new(), &Stages::new(), &mut ops).is_err());
    }
}
