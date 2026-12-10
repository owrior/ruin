//! Roles and table privileges declared in the schema files (`role` and `grant` blocks; see
//! `docs/design/roles-and-grants.md`).
//!
//! Roles belong to the server, not one database. Each database records in `_ruin_meta` (key
//! `roles`) the roles ruin created or adopted from it: those it *manages*. Everything else on the
//! server is left alone, whatever its privileges here. A declared role that exists but is not
//! recorded is adopted (managed from then on); a managed role no longer declared is dropped (data
//! loss: whatever connects as it stops working), unless something outside this database's plan
//! still depends on it, in which case it is released instead: its privileges here are revoked and
//! this database stops managing it.
//!
//! Privileges are compared for managed and declared roles only, on the tables and views ruin
//! manages here (ignored objects are left alone). Grants run after the plan's DDL, so the objects
//! exist; so do revokes, which on MySQL may name a table that is gone (its privileges stay behind
//! there, keyed by name).

use std::collections::{BTreeMap, BTreeSet};

use crate::dialect::{Database, Dialect};
use crate::error::{Error, Result};
use crate::ignore::ObjectKind;
use crate::logical::{LogicalOp, LogicalPlan};
use crate::planner::Deferred;
use crate::schema::{Grant, Role, Schema};

/// `_ruin_meta` key: the names of the roles this database manages, as a JSON list.
pub const ROLES_KEY: &str = "roles";

/// Privileges a `grant` block may name (engines may accept fewer: see `Dialect::validate_schema`).
pub const PRIVILEGES: &[&str] =
    &["select", "insert", "update", "delete", "truncate", "references", "trigger"];

/// Roles and privileges as an engine reports them (see `Database::read_roles`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleState {
    /// Every role (Postgres, but its `pg_*` roles) or `'name'@'%'` account (MySQL); for those in
    /// `managed`, what depends on them (`Role::held_by`).
    pub roles: Vec<Role>,
    /// Privileges on this database's tables and views, of any role but the object's owner.
    pub grants: Vec<Grant>,
    /// Why roles could not be read; then `roles` and `grants` are empty.
    pub unreadable: Option<String>,
}

/// The roles this database's `_ruin_meta` records as managed.
pub fn recorded(db: &mut dyn Database) -> Result<Vec<String>> {
    match db.read_meta(ROLES_KEY)? {
        None => Ok(Vec::new()),
        Some(json) => serde_json::from_str(&json)
            .map_err(|e| Error::Database(format!("corrupt {}.{ROLES_KEY}: {e}", crate::state::META_TABLE))),
    }
}

/// Reads the server's roles and this database's privileges into `schema` (current state).
pub fn read(db: &mut dyn Database, schema: &mut Schema) -> Result<()> {
    if !db.dialect().capabilities().roles {
        return Ok(());
    }
    let recorded = recorded(db)?;
    let state = db.read_roles(&recorded)?;
    for mut role in state.roles {
        role.managed = recorded.contains(&role.name);
        schema.roles.insert(role.name.clone(), role);
    }
    schema.grants = state.grants.into_iter().collect();
    schema.roles_unreadable = state.unreadable;
    Ok(())
}

/// Records the roles a just-applied plan created, adopted, dropped or released. Roles that no
/// longer exist (dropped by hand) are forgotten too.
pub fn record(db: &mut dyn Database, plan: &LogicalPlan) -> Result<()> {
    let mut added = Vec::new();
    let mut removed = Vec::new();
    for op in plan.ops() {
        match op {
            LogicalOp::CreateRole { role } | LogicalOp::AdoptRole { role, .. } => {
                added.push(role.name.clone())
            }
            LogicalOp::DropRole { role } => removed.push(role.name.clone()),
            LogicalOp::ReleaseRole { name, .. } => removed.push(name.clone()),
            _ => {}
        }
    }
    if added.is_empty() && removed.is_empty() {
        return Ok(());
    }
    let existing: BTreeSet<String> = db.read_roles(&[])?.roles.into_iter().map(|r| r.name).collect();
    let mut names: BTreeSet<String> = recorded(db)?.into_iter().collect();
    names.extend(added);
    names.retain(|n| !removed.contains(n) && existing.contains(n));
    let json = serde_json::to_string(&names).expect("names serialize");
    db.write_meta(ROLES_KEY, &json)
}

/// Problems with the declared roles and grants (desired state).
pub fn validate(schema: &Schema) -> Vec<String> {
    let mut problems = Vec::new();
    for role in schema.roles.values() {
        if role.name.is_empty() {
            problems.push("role: the name is empty".to_string());
        }
    }
    for g in &schema.grants {
        if !schema.roles.contains_key(&g.role) {
            problems.push(format!("grant on {} to {}: role {} is not declared", g.object, g.role, g.role));
        }
        if !schema.tables.contains_key(&g.object) && !schema.views.contains_key(&g.object) {
            problems.push(format!(
                "grant on {} to {}: no table or view {} in the schema",
                g.object, g.role, g.object
            ));
        }
        if !PRIVILEGES.contains(&g.privilege.as_str()) {
            problems.push(format!(
                "grant on {} to {}: unknown privilege {:?} (one of {})",
                g.object,
                g.role,
                g.privilege,
                PRIVILEGES.join(", ")
            ));
        }
    }
    problems
}

/// The role and privilege operations of a plan, and the drops held back.
#[derive(Debug, Default)]
pub struct Planned {
    /// To run after the plan's schema changes, in order: role creation and changes, revokes,
    /// grants, then drops and releases.
    pub ops: Vec<LogicalOp>,
    pub deferred: Vec<Deferred>,
}

/// Plans roles and privileges. `current` is the database with the plan's renames applied and
/// ignored objects isolated; `desired` as normalised for planning; `declared` the schema files
/// as written (before held-back drops were put back); `logical` the plan's schema changes.
pub fn plan(
    current: &Schema,
    desired: &Schema,
    declared: &Schema,
    logical: &LogicalPlan,
    dialect: &dyn Dialect,
    defer_destructive: bool,
) -> Result<Planned> {
    let mut out = Planned::default();
    if let Some(why) = &current.roles_unreadable {
        if desired.roles.is_empty() && desired.grants.is_empty() {
            return Ok(out);
        }
        return Err(Error::Schema(format!(
            "the schema files declare roles, but ruin cannot read them: {why}"
        )));
    }
    let ignored = |object: &str| {
        desired.ignore.matches(ObjectKind::Table, object) || desired.ignore.matches(ObjectKind::View, object)
    };

    let mut changes = Vec::new();
    for want in desired.roles.values() {
        match current.roles.get(&want.name) {
            None => changes.push(LogicalOp::CreateRole { role: want.clone() }),
            Some(have) if !have.managed => {
                if let Some(why) = &have.protected {
                    return Err(Error::Schema(format!(
                        "role {} {why}: ruin manages only roles for applications; remove its role block",
                        want.name
                    )));
                }
                changes.push(LogicalOp::AdoptRole { role: want.clone(), from_login: have.login });
            }
            Some(have) if have.login != want.login => {
                changes.push(LogicalOp::AlterRole { name: want.name.clone(), login: want.login })
            }
            Some(_) => {}
        }
    }

    // Managed roles no longer declared: dropped, held back, or released.
    let mut kept = BTreeSet::new();
    let mut drops = Vec::new();
    for have in current.roles.values().filter(|r| r.managed && !desired.roles.contains_key(&r.name)) {
        let mut why = have.held_by.clone();
        if let Some(p) = &have.protected {
            why.push(p.clone());
        }
        let mut on_ignored: Vec<&str> = current
            .grants
            .iter()
            .filter(|g| g.role == have.name && ignored(&g.object))
            .map(|g| g.object.as_str())
            .collect();
        on_ignored.dedup();
        if !on_ignored.is_empty() {
            why.push(format!(
                "has privileges on {}, which the ignore rules leave unmanaged",
                on_ignored.join(", ")
            ));
        }
        if !why.is_empty() {
            drops.push(LogicalOp::ReleaseRole { name: have.name.clone(), why });
        } else if defer_destructive {
            kept.insert(have.name.clone());
            out.deferred.push(Deferred::DropRole { role: have.name.clone() });
        } else {
            drops.push(LogicalOp::DropRole { role: have.clone() });
        }
    }

    // Privileges of the roles this database manages or declares.
    let in_scope = |g: &Grant| {
        (desired.roles.contains_key(&g.role) || current.roles.get(&g.role).is_some_and(|r| r.managed))
            && !kept.contains(&g.role)
            && !ignored(&g.object)
    };
    let follow = dialect.capabilities().grants_follow_objects;
    // A view replaced in place (`ReplaceView`) isn't dropped: it keeps its privileges.
    let dropped: BTreeSet<&str> = logical
        .ops()
        .filter_map(|op| match op {
            LogicalOp::DropTable { table } => Some(table.name.as_str()),
            LogicalOp::DropView { view } => Some(view.name.as_str()),
            LogicalOp::RebuildTable { to, .. } => Some(to.name.as_str()),
            _ => None,
        })
        .collect();
    let renamed: BTreeMap<&str, &str> = logical
        .ops()
        .filter_map(|op| match op {
            // Not a table-level `replaces`' renames: their privileges were left on the names
            // (see `table_replaces::resolve`).
            LogicalOp::RenameTable { from, to } => Some((to.as_str(), from.as_str())),
            _ => None,
        })
        .collect();
    let have: BTreeSet<Grant> = current
        .grants
        .iter()
        .filter(|g| in_scope(g))
        // Privileges go with a dropped object where they follow objects (a recreated view has
        // none), and stay on the old name of a renamed one where they don't.
        .filter(|g| !(follow && dropped.contains(g.object.as_str())))
        .map(|g| match renamed.get(g.object.as_str()) {
            Some(old) if !follow => Grant { object: old.to_string(), ..g.clone() },
            _ => g.clone(),
        })
        .collect();
    // Objects whose drop is held back keep their privileges until they go.
    let retained = |object: &str| {
        !declared.tables.contains_key(object)
            && !declared.views.contains_key(object)
            && (desired.tables.contains_key(object) || desired.views.contains_key(object))
    };
    let group = |grants: Vec<&Grant>| {
        let mut by: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
        for g in grants {
            by.entry((g.role.clone(), g.object.clone())).or_default().push(g.privilege.clone());
        }
        by
    };
    // A compatibility view's privileges are derived (copied from its table, or left on the name
    // by a rename), not declared: never revoked while it exists.
    let compat = |object: &str| {
        desired.views.get(object).is_some_and(|v| v.compat.is_some())
            || current.views.get(object).is_some_and(|v| v.compat.is_some()) && !dropped.contains(object)
    };
    let revokes = group(
        have.iter()
            .filter(|g| !desired.grants.contains(g) && !retained(&g.object) && !compat(&g.object))
            .collect(),
    );
    // A compatibility view created on its own (back from contract) gets its table's privileges,
    // as Postgres copies them in the statements creating it: where privileges stay on a name
    // (MySQL), the old app's went at contract.
    let derived: BTreeSet<Grant> = if follow {
        BTreeSet::new()
    } else {
        logical
            .ops()
            .filter_map(|op| match op {
                LogicalOp::CreateView { view } => view.compat.as_ref().map(|c| (view, c)),
                _ => None,
            })
            .flat_map(|(view, c)| {
                current
                    .grants
                    .iter()
                    .filter(|g| g.object == c.table && !ignored(&g.object))
                    .map(|g| Grant { object: view.name.clone(), ..g.clone() })
                    .collect::<Vec<_>>()
            })
            .collect()
    };
    let wanted: BTreeSet<Grant> = desired.grants.iter().cloned().chain(derived).collect();
    let grants = group(wanted.difference(&have).collect());

    out.ops.extend(changes);
    out.ops.extend(revokes.into_iter().map(|((role, object), privileges)| LogicalOp::RevokePrivileges {
        role,
        object,
        privileges: ordered(privileges),
    }));
    out.ops.extend(grants.into_iter().map(|((role, object), privileges)| LogicalOp::GrantPrivileges {
        role,
        object,
        privileges: ordered(privileges),
    }));
    out.ops.extend(drops);
    Ok(out)
}

/// Privileges in the order of [`PRIVILEGES`], then any others by name.
fn ordered(mut privileges: Vec<String>) -> Vec<String> {
    let rank = |p: &String| PRIVILEGES.iter().position(|k| k == p).unwrap_or(PRIVILEGES.len());
    privileges.sort_by(|a, b| rank(a).cmp(&rank(b)).then(a.cmp(b)));
    privileges.dedup();
    privileges
}

/// Which operations an appended role or privilege operation (at `index` in `nodes`) runs
/// after: a grant after its role's creation or adoption, a drop after its revokes.
pub fn deps(nodes: &[crate::logical::Node], index: usize) -> Vec<usize> {
    let op = &nodes[index].op;
    let role_of = |o: &LogicalOp| -> Option<String> {
        match o {
            LogicalOp::CreateRole { role } | LogicalOp::AdoptRole { role, .. } => Some(role.name.clone()),
            _ => None,
        }
    };
    nodes[..index]
        .iter()
        .enumerate()
        .filter(|(_, n)| match op {
            LogicalOp::GrantPrivileges { role, .. } => role_of(&n.op).as_ref() == Some(role),
            LogicalOp::DropRole { role: Role { name, .. } } | LogicalOp::ReleaseRole { name, .. } => {
                matches!(&n.op, LogicalOp::RevokePrivileges { role, .. } if role == name)
            }
            _ => false,
        })
        .map(|(i, _)| i)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(role: &str, object: &str, privilege: &str) -> Grant {
        Grant { role: role.into(), object: object.into(), privilege: privilege.into() }
    }

    #[test]
    fn privileges_keep_a_fixed_order() {
        let got = ordered(vec!["delete".into(), "maintain".into(), "select".into(), "select".into()]);
        assert_eq!(got, vec!["select", "delete", "maintain"]);
    }

    #[test]
    fn grants_must_name_declared_roles_objects_and_privileges() {
        let mut schema = Schema::default();
        schema.tables.insert("calls".into(), crate::schema::Table::new("calls"));
        schema.roles.insert("status".into(), Role::new("status", true));
        schema.grants.insert(grant("status", "calls", "select"));
        assert!(validate(&schema).is_empty());
        schema.grants.insert(grant("ghost", "calls", "select"));
        schema.grants.insert(grant("status", "nope", "select"));
        schema.grants.insert(grant("status", "calls", "drop"));
        let problems = validate(&schema).join("\n");
        assert!(problems.contains("role ghost is not declared"), "{problems}");
        assert!(problems.contains("no table or view nope"), "{problems}");
        assert!(problems.contains("unknown privilege \"drop\""), "{problems}");
    }
}
