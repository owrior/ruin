//! Operations of a plan that belong together: a table rebuild and the views recreated around it,
//! an object dropped and created again, a lifecycle feature's stage move, or one operation run as
//! several statements that need explaining. Each group has a name and a one-line reason, shown
//! with the plan (see `docs/design/plan-explanations.md`).
//!
//! Worked out from the finished logical plan (and recomputed for saved plans), so the optimizer
//! rules that produce these shapes stay as they are.

use serde::{Deserialize, Serialize};

use crate::dialect::Dialect;
use crate::lifecycle::{Stage, Stages};
use crate::logical::{LogicalOp, LogicalPlan, NodeId};

/// Operations that belong together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    /// `rebuild table posts`, `lifecycle email_rename: off -> expand`.
    pub title: String,
    /// Why they belong together, in one sentence.
    pub why: String,
    /// In plan order.
    pub nodes: Vec<NodeId>,
}

/// How plans name an engine.
pub fn engine_name(dialect: &str) -> &str {
    match dialect {
        "sqlite" => "SQLite",
        "postgres" => "Postgres",
        "mysql" => "MySQL",
        other => other,
    }
}

/// The plan's groups, ordered by their first operation. `recorded` and `target` are the lifecycle
/// stages before and after the plan, to name stage moves.
pub fn find(plan: &LogicalPlan, dialect: &dyn Dialect, recorded: &Stages, target: &Stages) -> Vec<Group> {
    let engine = engine_name(dialect.name());
    let ops: Vec<&LogicalOp> = plan.ops().collect();
    let mut groups = Vec::new();
    // Nodes a rebuild group took, so the pairs around it are not listed again.
    let mut taken: Vec<NodeId> = Vec::new();

    for (i, op) in ops.iter().enumerate() {
        let LogicalOp::RebuildTable { from, to } = op else { continue };
        let mut nodes = vec![i];
        // Views reading the table (or such a view), dropped before the rebuild and created after.
        let mut readers: Vec<String> = vec![from.name.clone(), to.name.clone()];
        let mut views = false;
        loop {
            let found = view_pairs(&ops).into_iter().find(|(d, c, name)| {
                *d < i
                    && *c > i
                    && !nodes.contains(d)
                    && match ops[*c] {
                        LogicalOp::CreateView { view } => {
                            !readers.contains(name) && view.depends_on.iter().any(|t| readers.contains(t))
                        }
                        _ => false,
                    }
            });
            let Some((d, c, name)) = found else { break };
            nodes.extend([d, c]);
            readers.push(name);
            views = true;
        }
        // Sync triggers the rebuild dropped with the old table, created again: on columns the old
        // table has (a new sync is for a column the plan adds).
        for (c, op) in ops.iter().enumerate().skip(i + 1) {
            if let LogicalOp::CreateSync { sync } = op
                && sync.table == to.name
                && from.columns.contains_key(&sync.column)
                && !ops.iter().any(|o| matches!(o, LogicalOp::DropSync { sync: s } if s.name == sync.name))
            {
                nodes.push(c);
            }
        }
        nodes.sort_unstable();
        taken.extend(&nodes);
        let views =
            if views { ", and the views reading it are dropped before and created again after" } else { "" };
        groups.push(Group {
            title: format!("rebuild table {}", to.name),
            why: format!(
                "{engine} can't make these changes in place: a new table is created, the rows copied into it, the \
                 old table dropped and the new one renamed, then its indexes and triggers created again{views}"
            ),
            nodes,
        });
    }

    for (d, c) in replacement_pairs(&ops) {
        if taken.contains(&d) || taken.contains(&c) {
            continue;
        }
        if let Some(group) = replacement(&ops, d, c, dialect, engine) {
            groups.push(group);
        }
    }

    // A one-shot enum value rename where the column's check changes in place: widened, the rows
    // rewritten, narrowed (see `enum_renames`).
    for (i, op) in ops.iter().enumerate() {
        let LogicalOp::RewriteValues { table, column, feature: None, .. } = op else { continue };
        let checks = [
            crate::planner::enum_check_name(table, column),
            crate::planner::legacy_enum_check_name(table, column),
        ];
        let mut nodes: Vec<NodeId> = ops
            .iter()
            .enumerate()
            .filter(|(c, o)| {
                !taken.contains(c)
                    && matches!(o, LogicalOp::ReplaceCheck { table: t, to, .. } if t == table && checks.contains(&to.name))
            })
            .map(|(c, _)| c)
            .collect();
        if nodes.is_empty() {
            continue;
        }
        nodes.push(i);
        nodes.sort_unstable();
        taken.extend(&nodes);
        groups.push(Group {
            title: format!("rename values of {table}.{column}"),
            why: format!(
                "{engine} enforces the enum with a check on the column: it is widened to admit the old and new \
                 values, the rows are rewritten in batches, then it is narrowed to the new values, so the table \
                 is checked throughout"
            ),
            nodes,
        });
    }

    // A lifecycle feature's stage move: everything labelled with it.
    let mut labels: Vec<&str> = Vec::new();
    for node in &plan.nodes {
        if let Some(l) = node.feature.as_deref()
            && !labels.contains(&l)
        {
            labels.push(l);
        }
    }
    for label in labels {
        let nodes: Vec<NodeId> = plan
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.feature.as_deref() == Some(label))
            .map(|(i, _)| i)
            .collect();
        if nodes.len() < 2 {
            continue;
        }
        let from = recorded.get(label).copied().unwrap_or(Stage::Off);
        // An enum value rename moves rows in place rather than between structures.
        let renames_values = nodes.iter().any(
            |&n| matches!(&plan.nodes[n].op, LogicalOp::RewriteValues { feature: Some(f), .. } if f == label),
        );
        let copies = nodes
            .iter()
            .any(|&n| matches!(plan.nodes[n].op, LogicalOp::Backfill { .. } | LogicalOp::CopyAcross { .. }));
        let (title, why) = match target.get(label).copied() {
            Some(to) if to != from && renames_values => {
                let values = value_rename_move(from, to);
                let why = if copies { format!("{}; {values}", stage_move(from, to)) } else { values };
                (format!("lifecycle {label}: {from} -> {to}"), why)
            }
            Some(to) if to != from => (format!("lifecycle {label}: {from} -> {to}"), stage_move(from, to)),
            _ => (
                format!("lifecycle {label}"),
                "the structures lifecycle features control, as their stages have them".to_string(),
            ),
        };
        groups.push(Group { title, why, nodes });
    }

    // A role dropped or released, with its privileges revoked first.
    for (i, op) in ops.iter().enumerate() {
        let (name, why) = match op {
            LogicalOp::DropRole { role } => (
                &role.name,
                format!(
                    "the schema files no longer declare it: its privileges here are revoked, then it is dropped{}",
                    if dialect.capabilities().grants_follow_objects {
                        format!(" ({engine} refuses to drop a role that still holds privileges)")
                    } else {
                        String::new()
                    }
                ),
            ),
            LogicalOp::ReleaseRole { name, .. } => (
                name,
                "the schema files no longer declare it, but it is still used outside this plan: its privileges \
                 here are revoked and this database stops managing it, without dropping it"
                    .to_string(),
            ),
            _ => continue,
        };
        let mut nodes: Vec<NodeId> = ops
            .iter()
            .enumerate()
            .filter(|(_, o)| matches!(o, LogicalOp::RevokePrivileges { role, .. } if role == name))
            .map(|(r, _)| r)
            .collect();
        if nodes.is_empty() {
            continue;
        }
        nodes.push(i);
        groups.push(Group { title: op.headline(), why, nodes });
    }

    // Privileges granted again on a view the plan recreates, where they go with a dropped object.
    if dialect.capabilities().grants_follow_objects {
        for (d, c, name) in view_pairs(&ops) {
            let grants: Vec<NodeId> = ops
                .iter()
                .enumerate()
                .filter(|(_, o)| matches!(o, LogicalOp::GrantPrivileges { object, .. } if *object == name))
                .map(|(g, _)| g)
                .collect();
            if grants.is_empty() {
                continue;
            }
            let mut nodes = vec![d, c];
            nodes.extend(grants);
            groups.push(Group {
                title: format!("privileges on view {name}"),
                why: format!(
                    "{engine} drops a view's privileges with the view: the view created again gets them back"
                ),
                nodes,
            });
        }
    }

    groups.extend(foreign_key_cycles(&ops, true));
    groups.extend(foreign_key_cycles(&ops, false));

    // One operation, several statements: the dialect says why.
    for (i, op) in ops.iter().enumerate() {
        if taken.contains(&i) {
            continue;
        }
        if let Some(why) = dialect.explain_lowering_in(op, plan) {
            groups.push(Group { title: op.headline(), why, nodes: vec![i] });
        }
    }

    groups.sort_by_key(|g| g.nodes.first().copied());
    groups
}

fn stage_move(from: Stage, to: Stage) -> String {
    if to < from {
        return format!(
            "rolls back to {to}: what {from} added is undone, and what it relaxed or retired is restored"
        );
    }
    match to {
        Stage::Expand => {
            "the new structures are added beside the old ones and kept in step with them, so old and \
                          new app versions can run side by side"
                .into()
        }
        Stage::Migrate => {
            "existing rows are copied into the new structures, in batches; old and new stay in step".into()
        }
        Stage::Contract => {
            "the old structures go and the new ones are tightened, now that no app version uses the old ones"
                .into()
        }
        Stage::Off => String::new(),
    }
}

/// Why an enum value rename's stage move rewrites rows (see `enum_renames`).
fn value_rename_move(from: Stage, to: Stage) -> String {
    if to < from {
        return "rows written with the new value are rewritten back to the old one, then the new value is \
                removed"
            .into();
    }
    match to {
        Stage::Contract => "rows still holding the old value are rewritten, then the old value is removed and \
                            the trigger translating it dropped, now that no app version writes it"
            .into(),
        _ => "a trigger turns writes of the old value into the new one, then the rows holding it are rewritten in \
              batches: every row says the new value from here on, and versions still writing the old one keep \
              working"
            .into(),
    }
}

/// `(drop, create, view name)` for every view the plan drops and creates again.
fn view_pairs(ops: &[&LogicalOp]) -> Vec<(NodeId, NodeId, String)> {
    let mut out = Vec::new();
    for (d, op) in ops.iter().enumerate() {
        let LogicalOp::DropView { view } = op else { continue };
        if let Some(c) =
            ops.iter().position(|o| matches!(o, LogicalOp::CreateView { view: v } if v.name == view.name))
        {
            out.push((d, c, view.name.clone()));
        }
    }
    out
}

/// Tables the plan creates (`create`) or drops that reference each other in a cycle, with the
/// keys that close it added once they all exist, or dropped before them (see
/// `optimizer::BreakForeignKeyCycles`): one group per cycle. Such a key is the only one the plan
/// adds to a table it creates, or drops from a table it drops.
fn foreign_key_cycles(ops: &[&LogicalOp], create: bool) -> Vec<Group> {
    use std::collections::BTreeSet;
    // Each table's position and the tables its keys reference, inline or split out.
    let mut tables: Vec<(&str, NodeId, BTreeSet<&str>)> = Vec::new();
    let mut split: Vec<(NodeId, &str, &crate::schema::ForeignKey)> = Vec::new();
    for (i, op) in ops.iter().enumerate() {
        match (op, create) {
            (LogicalOp::CreateTable { table }, true) | (LogicalOp::DropTable { table }, false) => tables
                .push((&table.name, i, table.foreign_keys.iter().map(|fk| fk.ref_table.as_str()).collect())),
            (LogicalOp::AddForeignKey { table, fk, .. }, true)
            | (LogicalOp::DropForeignKey { table, fk }, false) => split.push((i, table, fk)),
            _ => {}
        }
    }
    split.retain(|(_, t, _)| tables.iter().any(|(name, ..)| name == t));
    for (_, t, fk) in &split {
        if let Some(entry) = tables.iter_mut().find(|(name, ..)| name == t) {
            entry.2.insert(&fk.ref_table);
        }
    }
    let reach = |from: &str| {
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let mut todo = vec![from];
        while let Some(t) = todo.pop() {
            for (_, _, refs) in tables.iter().filter(|(name, ..)| *name == t) {
                for r in refs {
                    if seen.insert(r) {
                        todo.push(r);
                    }
                }
            }
        }
        seen
    };
    let mut groups = Vec::new();
    let mut done: BTreeSet<&str> = BTreeSet::new();
    for (_, t, _) in &split {
        if done.contains(t) {
            continue;
        }
        let from_t = reach(t);
        // The cycle: the tables `t` reaches that reach it back, in plan order.
        let cycle: Vec<(&str, NodeId)> = tables
            .iter()
            .filter(|(name, ..)| name == t || (from_t.contains(name) && reach(name).contains(t)))
            .map(|(name, i, _)| (*name, *i))
            .collect();
        if cycle.len() < 2 {
            continue;
        }
        done.extend(cycle.iter().map(|(name, _)| *name));
        let keys: Vec<(NodeId, String)> = split
            .iter()
            .filter(|(_, table, _)| cycle.iter().any(|(name, _)| name == table))
            .map(|(i, table, fk)| (*i, fk.display_name(table)))
            .collect();
        let names: Vec<&str> = cycle.iter().map(|(name, _)| *name).collect();
        let key_names = keys.iter().map(|(_, k)| k.as_str()).collect::<Vec<_>>().join(", ");
        let why = if create {
            format!(
                "these tables reference each other, so none can be created after every table it references: they \
                 are created without {key_names}, which {} added once they all exist",
                if keys.len() == 1 { "is" } else { "are" }
            )
        } else {
            format!(
                "these tables reference each other, so none can be dropped after every table referencing it: \
                 {key_names} {} dropped first, then the tables",
                if keys.len() == 1 { "is" } else { "are" }
            )
        };
        let mut nodes: Vec<NodeId> =
            cycle.iter().map(|(_, i)| *i).chain(keys.iter().map(|(i, _)| *i)).collect();
        nodes.sort_unstable();
        groups.push(Group { title: format!("foreign key cycle {}", names.join(", ")), why, nodes });
    }
    groups
}

/// `(drop, create)` for every object the plan drops and creates again (the pairs plan summaries
/// count as replacements).
fn replacement_pairs(ops: &[&LogicalOp]) -> Vec<(NodeId, NodeId)> {
    let mut out = Vec::new();
    for (d, drop) in ops.iter().enumerate() {
        for (created, key) in drop.replacement_keys() {
            if created {
                continue;
            }
            let pair =
                ops.iter().enumerate().find(|(_, o)| o.replacement_keys().contains(&(true, key.clone())));
            if let Some((c, _)) = pair
                && !out.contains(&(d, c))
            {
                out.push((d, c));
            }
        }
    }
    out
}

/// The group for an object dropped at `d` and created again at `c`: recreated unchanged around
/// the operations that needed it gone (included), or replaced by a new definition.
fn replacement(
    ops: &[&LogicalOp],
    d: NodeId,
    c: NodeId,
    dialect: &dyn Dialect,
    engine: &str,
) -> Option<Group> {
    let between =
        |pred: &dyn Fn(&LogicalOp) -> bool| -> Vec<NodeId> { (d + 1..c).filter(|&i| pred(ops[i])).collect() };
    let (title, why, cause) = match (ops[d], ops[c]) {
        (LogicalOp::DropView { view: old }, LogicalOp::CreateView { view: new }) => {
            if dialect.normalize_view(&old.sql) != dialect.normalize_view(&new.sql) {
                (
                    format!("replace view {}", new.name),
                    "its query changed: dropped and created again".into(),
                    Vec::new(),
                )
            } else {
                let reads = |t: &str| new.depends_on.iter().any(|dep| dep == t);
                let cause = between(&|op| match op {
                    LogicalOp::AlterColumn { table, .. }
                    | LogicalOp::DropColumn { table, .. }
                    | LogicalOp::RenameColumn { table, .. } => reads(table),
                    LogicalOp::RenameTable { from, to } => reads(from) || reads(to),
                    _ => false,
                });
                (
                    format!("recreate view {}", new.name),
                    "a view is dropped before the columns or tables it reads change, and created again after"
                        .into(),
                    cause,
                )
            }
        }
        (LogicalOp::DropCheck { table, check: old }, LogicalOp::AddCheck { check: new, .. }) => {
            if dialect.normalize_check(&old.expr) == dialect.normalize_check(&new.expr) {
                let cause =
                    between(&|op| matches!(op, LogicalOp::RenameColumn { table: t, .. } if t == table));
                let why = if cause.is_empty() {
                    "dropped and added again unchanged, around other changes to its table".to_string()
                } else {
                    format!(
                        "{engine} refuses to rename a column a check uses: the check is dropped before the rename and \
                         added again after"
                    )
                };
                (format!("recreate check {} on {table}", new.name), why, cause)
            } else {
                (
                    format!("replace check {} on {table}", new.name),
                    "the old expression reads a column this plan drops or changes the type of, so the check is \
                     dropped first and the new one added after"
                        .into(),
                    Vec::new(),
                )
            }
        }
        (LogicalOp::DropForeignKey { table, fk: old }, LogicalOp::AddForeignKey { fk: new, .. }) => {
            let name = new.display_name(table);
            if old.same(new) {
                let touches = |t: &str| t == table || t == new.ref_table;
                let cause = between(&|op| match op {
                    LogicalOp::AlterColumn { table: t, .. }
                    | LogicalOp::SetPrimaryKey { table: t, .. }
                    | LogicalOp::DropUnique { table: t, .. }
                    | LogicalOp::AddUnique { table: t, .. }
                    | LogicalOp::DropIndex { table: t, .. }
                    | LogicalOp::CreateIndex { table: t, .. } => touches(t),
                    _ => false,
                });
                let retypes = cause
                    .iter()
                    .any(|&i| matches!(ops[i], LogicalOp::AlterColumn { from, to, .. } if from.ty != to.ty));
                let why = if retypes && !dialect.alter_type_keeps_foreign_keys() {
                    format!(
                        "{engine} refuses to change the type of a column a foreign key uses: the key is dropped first \
                         and added again after"
                    )
                } else if cause.is_empty() {
                    "dropped and added again unchanged, around other changes to the tables it joins"
                        .to_string()
                } else {
                    "a key a foreign key relies on can't change while the foreign key exists: it is dropped first \
                     and added again after"
                        .to_string()
                };
                (format!("recreate foreign key {name} on {table}"), why, cause)
            } else if old.same_shape(new) && !dialect.capabilities().rename_constraint {
                (
                    format!("rename foreign key {} -> {name} on {table}", old.display_name(table)),
                    format!(
                        "{engine} can't rename a foreign key: it is dropped and added again under the new name"
                    ),
                    Vec::new(),
                )
            } else {
                (
                    format!("replace foreign key {name} on {table}"),
                    "its definition changed: a foreign key can't be altered, so it is dropped and added again".into(),
                    Vec::new(),
                )
            }
        }
        (LogicalOp::DropIndex { table, index: old, .. }, LogicalOp::CreateIndex { index: new, .. }) => {
            let why = if old == new {
                "dropped and created again unchanged, around other changes to its table"
            } else {
                "its definition changed: an index can't be altered, so it is dropped and created again"
            };
            let verb = if old == new { "recreate" } else { "replace" };
            (format!("{verb} index {} on {table}", new.name), why.into(), Vec::new())
        }
        (LogicalOp::DropColumn { table, column: old }, LogicalOp::AddColumn { column: new, .. }) => {
            let reads = |c: &str| {
                new.generated.as_ref().is_some_and(|g| {
                    crate::views::referenced_columns(&g.expr).iter().any(|r| r.eq_ignore_ascii_case(c))
                })
            };
            let cause = between(&|op| match op {
                LogicalOp::AlterColumn { table: t, to, .. } => t == table && reads(&to.name),
                LogicalOp::RenameColumn { table: t, from, to } => t == table && (reads(from) || reads(to)),
                _ => false,
            });
            let renames = cause.iter().any(|&i| matches!(ops[i], LogicalOp::RenameColumn { .. }));
            let why = match (old.is_generated(), new.is_generated()) {
                (true, true) if renames => format!(
                    "{engine} refuses to rename a column a generated column reads: the generated column is dropped \
                     before the rename and added again after"
                ),
                (true, true) if !cause.is_empty() => {
                    "a column a generated column reads changes type: the generated \
                     column is dropped first and added again after (Postgres refuses otherwise)"
                        .to_string()
                }
                (true, true) => {
                    "a generated column changes by being dropped and added again; its values are \
                     computed, so nothing is lost"
                        .to_string()
                }
                (false, true) => {
                    "the column turns generated: it is dropped, with its values, and added again as generated"
                        .into()
                }
                _ => format!(
                    "{engine} can't turn this generated column plain in place (a virtual column, or Postgres before \
                     13): it is dropped, with its computed values, and added again as a plain column, empty"
                ),
            };
            (format!("replace column {table}.{}", new.name), why, cause)
        }
        (LogicalOp::DropUnique { table, unique: old }, LogicalOp::AddUnique { unique: new, .. }) => {
            let why = if old == new {
                "dropped and added again unchanged, around other changes to its table"
            } else {
                "its columns changed: a unique constraint can't be altered, so it is dropped and added again"
            };
            let verb = if old == new { "recreate" } else { "replace" };
            (format!("{verb} unique {} on {table}", new.name), why.into(), Vec::new())
        }
        _ => return None,
    };
    let mut nodes = vec![d, c];
    nodes.extend(cause);
    nodes.sort_unstable();
    Some(Group { title, why, nodes })
}
