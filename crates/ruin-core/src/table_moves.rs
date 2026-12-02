//! Table splits and merges: columns moving between two tables keyed one to one, as a lifecycle
//! change (see `docs/design/table-split-merge.md`).
//!
//! The schema files say it with `replaces` naming a column of another table:
//!
//! ```hcl
//! table "user_profiles" {
//!   column "bio" {
//!     type = text
//!     replaces {
//!       column  = table.users.column.bio
//!       feature = profile_split
//!     }
//!   }
//! }
//! ```
//!
//! The two tables must be keyed one to one: one's primary key is a foreign key to the other's
//! primary key, with `on_delete = cascade`. The table holding that foreign key is the *child*. A
//! split moves columns from the parent to the child; a merge, from the child to the parent. While
//! both copies exist (expand and migrate), a missing child row reads as NULL in every moved
//! column: child rows are created only when there is a value to put in them, which also leaves the
//! new app version free to insert its own child row after inserting the parent.
//!
//! The front end works out the [`TableLink`] (which columns, which key) and the stage's triggers;
//! the planner copies rows with `CopyAcross`, and dialects lower both.

use crate::schema::{ReferentialAction, Schema, SyncTrigger, Table, TableLink};

/// The link that moves `columns` (`(from column, to column)`) from table `from` to table `to`,
/// with the key matching their rows. `Err` explains what is missing: the tables must be keyed one
/// to one by a foreign key from one's primary key to the other's, deleting with cascade.
pub fn link(
    schema: &Schema,
    feature: &str,
    from: &str,
    to: &str,
    columns: Vec<(String, String)>,
) -> Result<TableLink, String> {
    let (Some(a), Some(b)) = (schema.tables.get(from), schema.tables.get(to)) else {
        return Err(format!("internal: tables {from} and {to} must both exist"));
    };
    let (child_is_to, fk_child, fk) = match (one_to_one(b, a), one_to_one(a, b)) {
        (Some(fk), _) => (true, b, fk),
        (None, Some(fk)) => (false, a, fk),
        (None, None) => {
            return Err(format!(
                "moving columns from {from} to {to} needs the two tables keyed one to one: one table's primary key \
                 must be a foreign key to the other's primary key (e.g. {to}'s primary key {{ columns = \
                 [column.<id>] }} with a foreign_key on the same columns referencing {from}'s primary key), so \
                 each row has at most one counterpart"
            ));
        }
    };
    if fk.on_delete != ReferentialAction::Cascade {
        return Err(format!(
            "foreign_key {} on {} must have on_delete = cascade while {feature} moves columns between {from} and \
             {to}: deleting a {} row (by either app version) must delete its {} row too",
            fk.display_name(&fk_child.name),
            fk_child.name,
            fk.ref_table,
            fk_child.name,
        ));
    }
    // (child column, parent column) pairs.
    let pairs: Vec<(String, String)> =
        fk.columns.iter().cloned().zip(fk.ref_columns.iter().cloned()).collect();
    let key =
        if child_is_to { pairs.into_iter().map(|(child, parent)| (parent, child)).collect() } else { pairs };
    Ok(TableLink {
        feature: feature.to_string(),
        from: from.to_string(),
        to: to.to_string(),
        key,
        columns,
        to_child: child_is_to,
        both_ways: false,
        back: false,
        defaults: Vec::new(),
    })
}

/// A foreign key of `child` from its whole primary key to `parent`'s whole primary key.
fn one_to_one<'a>(child: &'a Table, parent: &Table) -> Option<&'a crate::schema::ForeignKey> {
    let child_pk = &child.primary_key.as_ref()?.columns;
    let parent_pk = &parent.primary_key.as_ref()?.columns;
    let sorted = |cols: &[String]| {
        let mut cols = cols.to_vec();
        cols.sort();
        cols
    };
    child.foreign_keys.iter().find(|fk| {
        fk.ref_table == parent.name
            && sorted(&fk.columns) == sorted(child_pk)
            && sorted(&fk.ref_columns) == sorted(parent_pk)
            && fk.columns.len() == child_pk.len()
    })
}

/// The triggers keeping a move's two copies in step while both exist: one on `link.from`
/// writing `link.to`, and with `both_ways` one on `link.to` writing back.
pub fn syncs(link: &TableLink, both_ways: bool) -> Vec<SyncTrigger> {
    let link = TableLink { both_ways, ..link.clone() };
    let mut links = vec![link.clone()];
    if both_ways {
        links.push(link.reversed());
    }
    links
        .into_iter()
        .map(|l| {
            let column = l.columns.first().map(|(from, _)| from.clone()).unwrap_or_default();
            let name = crate::lifecycle::link_sync_name(&l.from, &column, &l);
            SyncTrigger {
                column,
                key: l.key.iter().map(|(from, _)| from.clone()).collect(),
                link: Some(l.clone()),
                ..SyncTrigger::named(name, l.from.clone())
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{Column, ForeignKey, PrimaryKey};
    use crate::types::LogicalType;

    fn schema(on_delete: ReferentialAction) -> Schema {
        let mut users = Table::new("users");
        users.columns.insert("id".into(), Column::new("id", LogicalType::Int { bits: 64 }));
        users.primary_key = Some(PrimaryKey { columns: vec!["id".into()] });
        let mut profiles = Table::new("user_profiles");
        profiles.columns.insert("user_id".into(), Column::new("user_id", LogicalType::Int { bits: 64 }));
        profiles.primary_key = Some(PrimaryKey { columns: vec!["user_id".into()] });
        profiles.foreign_keys.push(ForeignKey {
            name: Some("user_profiles_user_id_fkey".into()),
            columns: vec!["user_id".into()],
            ref_table: "users".into(),
            ref_columns: vec!["id".into()],
            on_delete,
            on_update: ReferentialAction::NoAction,
        });
        let mut s = Schema::default();
        s.tables.insert("users".into(), users);
        s.tables.insert("user_profiles".into(), profiles);
        s
    }

    #[test]
    fn the_key_comes_from_the_one_to_one_foreign_key_either_way() {
        let s = schema(ReferentialAction::Cascade);
        let cols = vec![("bio".to_string(), "bio".to_string())];
        let split = link(&s, "f", "users", "user_profiles", cols.clone()).unwrap();
        assert!(split.to_child);
        assert_eq!(split.key, vec![("id".to_string(), "user_id".to_string())]);
        let merge = link(&s, "f", "user_profiles", "users", cols).unwrap();
        assert!(!merge.to_child);
        assert_eq!(merge.key, vec![("user_id".to_string(), "id".to_string())]);
        assert_eq!(merge.reversed(), TableLink { back: true, ..split });
    }

    #[test]
    fn tables_not_keyed_one_to_one_or_not_cascading_are_refused() {
        let cols = vec![("bio".to_string(), "bio".to_string())];
        let err = link(&schema(ReferentialAction::NoAction), "f", "users", "user_profiles", cols.clone())
            .unwrap_err();
        assert!(err.contains("on_delete = cascade"), "{err}");
        let mut s = schema(ReferentialAction::Cascade);
        s.tables.get_mut("user_profiles").unwrap().primary_key = None;
        let err = link(&s, "f", "users", "user_profiles", cols).unwrap_err();
        assert!(err.contains("keyed one to one"), "{err}");
    }

    #[test]
    fn syncs_go_one_way_or_both() {
        let s = schema(ReferentialAction::Cascade);
        let l = link(&s, "f", "users", "user_profiles", vec![("bio".into(), "bio".into())]).unwrap();
        let one = syncs(&l, false);
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].table, "users");
        assert!(one[0].name.starts_with("_ruin_sync_users_bio_"), "{}", one[0].name);
        let two = syncs(&l, true);
        assert_eq!(two.len(), 2);
        assert_eq!(two[1].table, "user_profiles");
        assert_eq!(two[1].key, vec!["user_id".to_string()]);
        assert!(two.iter().all(|s| s.link.as_ref().is_some_and(|l| l.both_ways)));
    }
}
