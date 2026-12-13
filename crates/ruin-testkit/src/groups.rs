//! Column groups: multi-column `replaces` (splits and merges, #67; see
//! docs/design/multi-column-replaces.md), on every engine.

use ruin_core::lifecycle::{self, Stage};
use ruin_core::state::current_state;
use ruin_core::{Database, LogicalOp, Plan};

use crate::{apply_stage, explain, finish_plans_nothing, plan_stage, plan_stage_forced, position};

/// How the engine splits `col` at its first space, and joins two columns with one: `(first,
/// rest, join)`. Expressions are passed through as written, so each engine gets its own.
fn name_parts(db: &dyn Database, col: &str) -> (String, String) {
    match db.dialect().name() {
        "postgres" => (
            format!("split_part({col}, ' ', 1)"),
            format!("nullif(substr({col}, length(split_part({col}, ' ', 1)) + 2), '')"),
        ),
        "mysql" => (
            format!("substring_index({col}, ' ', 1)"),
            format!("nullif(substr({col}, char_length(substring_index({col}, ' ', 1)) + 2), '')"),
        ),
        _ => (
            format!(
                "CASE WHEN instr({col}, ' ') > 0 THEN substr({col}, 1, instr({col}, ' ') - 1) ELSE {col} END"
            ),
            format!(
                "CASE WHEN instr({col}, ' ') > 0 THEN nullif(substr({col}, instr({col}, ' ') + 1), '') END"
            ),
        ),
    }
}

/// `name` split into `first` and `last`, synced both ways; a view reading the final shape
/// (`v_new`) and one reading the old column (`v_old`).
pub fn split_schema(db: &dyn Database) -> String {
    let (first, rest) = name_parts(db, "name");
    format!(
        r#"
feature "name_split" {{ lifecycle = true }}

table "people" {{
  column "id" {{ type = int }}
  column "name" {{ type = varchar(100) }}
  column "first" {{
    type = varchar(50)
    replaces {{
      column  = column.name
      feature = name_split
      using   = sql("{first}")
      reverse = sql("nullif(concat_ws(' ', first, last), '')")
    }}
  }}
  column "last" {{
    type = varchar(50)
    replaces {{
      column  = column.name
      feature = name_split
      using   = sql("{rest}")
      reverse = sql("nullif(concat_ws(' ', first, last), '')")
    }}
  }}
  primary_key {{ columns = [column.id] }}
  index "people_name_idx" {{ columns = [column.name] }}
}}

view "v_new" {{
  sql = "SELECT p.id, p.first, p.last FROM people p"
}}

view "v_old" {{
  sql = "SELECT id, name FROM people"
}}
"#
    )
}

/// `given` and `family` merged into `full_name`, synced both ways; the old columns declared in
/// the replaces' `before`.
pub fn merge_schema(db: &dyn Database) -> String {
    let (first, rest) = name_parts(db, "full_name");
    format!(
        r#"
feature "name_merge" {{ lifecycle = true }}

table "users" {{
  column "id" {{ type = int }}
  column "full_name" {{
    type = varchar(100)
    null = false
    replaces {{
      columns = [column.given, column.family]
      feature = name_merge
      using   = sql("nullif(concat_ws(' ', given, family), '')")
      reverse = {{
        given  = sql("{first}")
        family = sql("{rest}")
      }}
      before {{
        column "given" {{ type = varchar(50) }}
        column "family" {{ type = varchar(50) }}
      }}
    }}
  }}
  primary_key {{ columns = [column.id] }}
  index "users_family_idx" {{ columns = [column.family] }}
}}

view "v_new" {{
  sql = "SELECT u.id, u.full_name FROM users u"
}}

view "v_old" {{
  sql = "SELECT id, given, family FROM users"
}}
"#
    )
}

fn rows(db: &mut dyn Database, sql: &str) -> Vec<Vec<Option<String>>> {
    db.query_rows(sql).unwrap()
}

fn row(values: &[Option<&str>]) -> Vec<Option<String>> {
    values.iter().map(|v| v.map(str::to_string)).collect()
}

fn group_syncs(plan: &Plan) -> Vec<&ruin_core::SyncTrigger> {
    plan.logical
        .ops()
        .filter_map(|op| match op {
            LogicalOp::CreateSync { sync } if sync.group.is_some() => Some(sync),
            _ => None,
        })
        .collect()
}

/// A split walked through every stage with old and new app versions writing in between: one
/// trigger and one backfill for the group, every insert rule from both versions, forward and
/// reverse updates, a rollback from migrate, views switched at each stage, and `feature
/// finish`. Returns every stage's plan as snapshot text.
pub fn column_split_lifecycle(db: &mut dyn Database) -> String {
    let schema = split_schema(db);
    let mut out = String::new();
    let mut step = |db: &mut dyn Database, stage: Stage| -> Plan {
        let (plan, _) =
            apply_stage(db, &schema, "name_split", stage).unwrap_or_else(|e| panic!("{stage}: {e}"));
        out.push_str(&format!("=== {stage}\n{}\n\n{}\n", explain(&plan, db), plan.physical.to_sql()));
        plan
    };
    let people = "SELECT id, name, first, last FROM people ORDER BY id";

    step(db, Stage::Off);
    db.execute_script("INSERT INTO people (id, name) VALUES (1, 'Ada Lovelace'), (2, 'Plato'), (3, NULL)")
        .unwrap();

    let expand = step(db, Stage::Expand);
    assert_eq!(group_syncs(&expand).len(), 1, "one trigger for the group:\n{}", expand.logical.explain());
    let backfills = expand.logical.ops().filter(|op| matches!(op, LogicalOp::Backfill { .. })).count();
    assert_eq!(backfills, 1, "one backfill for the group:\n{}", expand.logical.explain());
    assert_eq!(
        rows(db, people),
        vec![
            row(&[Some("1"), Some("Ada Lovelace"), Some("Ada"), Some("Lovelace")]),
            row(&[Some("2"), Some("Plato"), Some("Plato"), None]),
            row(&[Some("3"), None, None, None]),
        ]
    );
    // The views read the same values, derived until switched.
    assert_eq!(
        rows(db, "SELECT first, last FROM v_new WHERE id = 1"),
        vec![row(&[Some("Ada"), Some("Lovelace")])]
    );

    // Old app: writes name (rule 2); new app: writes first and last (rule 1), or only first
    // (last stays NULL: it may have meant that).
    db.execute_script("INSERT INTO people (id, name) VALUES (4, 'Alan Turing')").unwrap();
    db.execute_script("INSERT INTO people (id, first, last) VALUES (5, 'Grace', 'Hopper')").unwrap();
    db.execute_script("INSERT INTO people (id, first) VALUES (6, 'Linus')").unwrap();
    // Neither side: nothing to copy.
    db.execute_script("INSERT INTO people (id) VALUES (7)").unwrap();
    // Forward and reverse updates.
    db.execute_script("UPDATE people SET name = 'Ada King' WHERE id = 1").unwrap();
    db.execute_script("UPDATE people SET last = 'Brewster' WHERE id = 5").unwrap();
    // Both sides written: the writer is trusted.
    db.execute_script("UPDATE people SET name = 'X Y', first = 'Z' WHERE id = 2").unwrap();
    // Another column changes nothing.
    assert_eq!(
        rows(db, people),
        vec![
            row(&[Some("1"), Some("Ada King"), Some("Ada"), Some("King")]),
            row(&[Some("2"), Some("X Y"), Some("Z"), None]),
            row(&[Some("3"), None, None, None]),
            row(&[Some("4"), Some("Alan Turing"), Some("Alan"), Some("Turing")]),
            row(&[Some("5"), Some("Grace Brewster"), Some("Grace"), Some("Brewster")]),
            row(&[Some("6"), Some("Linus"), Some("Linus"), None]),
            row(&[Some("7"), None, None, None]),
        ]
    );
    assert_eq!(rows(db, "SELECT name FROM v_old WHERE id = 5"), vec![row(&[Some("Grace Brewster")])]);

    step(db, Stage::Migrate);
    // Synced: no catch-up backfill at migrate. A rollback to expand is allowed (bidirectional).
    apply_stage(db, &schema, "name_split", Stage::Expand).unwrap();
    db.execute_script("UPDATE people SET first = 'Augusta' WHERE id = 1").unwrap();
    assert_eq!(rows(db, "SELECT name FROM people WHERE id = 1"), vec![row(&[Some("Augusta King")])]);
    step(db, Stage::Migrate);

    let contract = step(db, Stage::Contract);
    assert!(
        contract.logical.ops().any(|op| matches!(op, LogicalOp::DropSync { .. })),
        "{}",
        contract.logical.explain()
    );
    // The old-form view reads `reverse` now.
    assert_eq!(rows(db, "SELECT name FROM v_old WHERE id = 1"), vec![row(&[Some("Augusta King")])]);
    assert_eq!(rows(db, "SELECT name FROM v_old WHERE id = 6"), vec![row(&[Some("Linus")])]);
    assert!(current_state(db).unwrap().syncs.is_empty());

    let finished = finish_plans_nothing(db, &schema, "name_split");
    assert!(!finished.contains("replaces") && !finished.contains("column \"name\""), "{finished}");
    assert!(!finished.contains("people_name_idx"), "{finished}");
    out
}

/// A merge walked through every stage: the old columns come from the replaces' `before`, the
/// new column's NOT NULL waits for contract, and `feature finish` removes `before` with the
/// block. Returns every stage's plan as snapshot text.
pub fn column_merge_lifecycle(db: &mut dyn Database) -> String {
    let schema = merge_schema(db);
    let mut out = String::new();
    let mut step = |db: &mut dyn Database, stage: Stage| -> Plan {
        let (plan, _) =
            apply_stage(db, &schema, "name_merge", stage).unwrap_or_else(|e| panic!("{stage}: {e}"));
        out.push_str(&format!("=== {stage}\n{}\n\n{}\n", explain(&plan, db), plan.physical.to_sql()));
        plan
    };
    let users = "SELECT id, given, family, full_name FROM users ORDER BY id";

    step(db, Stage::Off);
    db.execute_script(
        "INSERT INTO users (id, given, family) VALUES (1, 'Alan', 'Turing'), (2, 'Kurt', NULL)",
    )
    .unwrap();

    let expand = step(db, Stage::Expand);
    assert_eq!(group_syncs(&expand).len(), 1, "{}", expand.logical.explain());
    db.execute_script("INSERT INTO users (id, given, family) VALUES (3, 'Emmy', 'Noether')").unwrap();
    db.execute_script("INSERT INTO users (id, full_name) VALUES (4, 'Grace Hopper')").unwrap();
    db.execute_script("UPDATE users SET family = 'Goedel' WHERE id = 2").unwrap();
    db.execute_script("UPDATE users SET full_name = 'Alan Mathison' WHERE id = 1").unwrap();
    assert_eq!(
        rows(db, users),
        vec![
            row(&[Some("1"), Some("Alan"), Some("Mathison"), Some("Alan Mathison")]),
            row(&[Some("2"), Some("Kurt"), Some("Goedel"), Some("Kurt Goedel")]),
            row(&[Some("3"), Some("Emmy"), Some("Noether"), Some("Emmy Noether")]),
            row(&[Some("4"), Some("Grace"), Some("Hopper"), Some("Grace Hopper")]),
        ]
    );
    assert_eq!(rows(db, "SELECT full_name FROM v_new WHERE id = 3"), vec![row(&[Some("Emmy Noether")])]);

    step(db, Stage::Migrate);
    step(db, Stage::Contract);
    assert_eq!(
        rows(db, "SELECT given, family FROM v_old WHERE id = 4"),
        vec![row(&[Some("Grace"), Some("Hopper")])]
    );
    // full_name is NOT NULL now.
    assert!(db.execute_script("INSERT INTO users (id) VALUES (9)").is_err());

    let finished = finish_plans_nothing(db, &schema, "name_merge");
    assert!(
        !finished.contains("before")
            && !finished.contains("column \"given\"")
            && !finished.contains("users_family_idx"),
        "{finished}"
    );
    out
}

/// Rule 3 (an insert setting neither side gets the new columns' defaults, and the old side
/// their `reverse`) applies only where no old column has a default of its own; forward-only
/// groups never write the old side.
pub fn group_insert_rules(db: &mut dyn Database) {
    let schema = |old_default: &str, sync: &str| {
        format!(
            r#"
feature "f" {{ lifecycle = true }}
table "t" {{
  column "id" {{ type = int }}
  column "a" {{
    type = int
    {old_default}
  }}
  column "lo" {{
    type    = int
    default = 1
    replaces {{
      column  = column.a
      feature = f
      using   = sql("a % 10")
      {sync}
    }}
  }}
  column "hi" {{
    type    = int
    default = 2
    replaces {{
      column  = column.a
      feature = f
      using   = sql("a - a % 10")
      {sync}
    }}
  }}
  primary_key {{ columns = [column.id] }}
}}
"#
        )
    };
    let both = r#"reverse = sql("coalesce(hi, 0) + coalesce(lo, 0)")"#;
    let t = "SELECT a, lo, hi FROM t WHERE id = ";

    // No default on the old side: rule 3 gives the defaults, and `a` their reverse.
    let s = schema("", both);
    apply_stage(db, &s, "f", Stage::Off).unwrap();
    apply_stage(db, &s, "f", Stage::Expand).unwrap();
    db.execute_script("INSERT INTO t (id) VALUES (1)").unwrap();
    assert_eq!(rows(db, &format!("{t}1")), vec![row(&[Some("3"), Some("1"), Some("2")])]);
    db.execute_script("INSERT INTO t (id, a) VALUES (2, 47)").unwrap();
    assert_eq!(rows(db, &format!("{t}2")), vec![row(&[Some("47"), Some("7"), Some("40")])]);
    db.execute_script("INSERT INTO t (id, hi) VALUES (3, 50)").unwrap();
    assert_eq!(rows(db, &format!("{t}3")), vec![row(&[Some("50"), None, Some("50")])]);
    apply_stage(db, &s, "f", Stage::Off).unwrap();

    // `a` has a default: a NULL there was written on purpose, so the row is left as written.
    db.execute_script("DELETE FROM t").unwrap();
    let s = schema("default = 5", both);
    apply_stage(db, &s, "f", Stage::Off).unwrap();
    apply_stage(db, &s, "f", Stage::Expand).unwrap();
    db.execute_script("INSERT INTO t (id, a) VALUES (1, NULL)").unwrap();
    assert_eq!(rows(db, &format!("{t}1")), vec![row(&[None, None, None])]);
    // Omitted, `a` gets its default, which is copied forward.
    db.execute_script("INSERT INTO t (id) VALUES (2)").unwrap();
    assert_eq!(rows(db, &format!("{t}2")), vec![row(&[Some("5"), Some("5"), Some("0")])]);
    apply_stage(db, &s, "f", Stage::Off).unwrap();

    // Forward only: the new side's writes stay there.
    db.execute_script("DELETE FROM t").unwrap();
    let s = schema("", "");
    apply_stage(db, &s, "f", Stage::Off).unwrap();
    apply_stage(db, &s, "f", Stage::Expand).unwrap();
    db.execute_script("INSERT INTO t (id, a) VALUES (1, 12)").unwrap();
    db.execute_script("INSERT INTO t (id, lo, hi) VALUES (2, 3, 40)").unwrap();
    db.execute_script("INSERT INTO t (id) VALUES (3)").unwrap();
    db.execute_script("UPDATE t SET lo = 9 WHERE id = 1").unwrap();
    assert_eq!(
        rows(db, "SELECT a, lo, hi FROM t ORDER BY id"),
        vec![
            row(&[Some("12"), Some("9"), Some("10")]),
            row(&[None, Some("3"), Some("40")]),
            row(&[None, Some("1"), Some("2")]),
        ]
    );
    // Forward only: rolling back to off needs --allow-backward.
    let err = plan_stage(db, &s, "f", Stage::Off).map(|_| ()).unwrap_err().to_string();
    assert!(err.contains("allow-backward"), "{err}");
    plan_stage_forced(db, &s, "f", Stage::Off, false, true).unwrap();
}

/// A lossy round trip (`reverse` then `using` does not give back what was written) keeps the
/// new version's value, on insert and on update: on SQLite the forward guard stops the
/// write-back from being copied forward again.
pub fn group_lossy_round_trip(db: &mut dyn Database) {
    let schema = r#"
feature "f" { lifecycle = true }
table "t" {
  column "id" { type = int }
  column "total" {
    type = int
    replaces {
      columns = [column.tens, column.units]
      feature = f
      using   = sql("coalesce(tens, 0) + coalesce(units, 0)")
      reverse = {
        tens  = sql("total - total % 10")
        units = sql("CASE WHEN total % 10 > 5 THEN 5 ELSE total % 10 END")
      }
      before {
        column "tens" { type = int }
        column "units" { type = int }
      }
    }
  }
  primary_key { columns = [column.id] }
}
"#;
    apply_stage(db, schema, "f", Stage::Off).unwrap();
    apply_stage(db, schema, "f", Stage::Expand).unwrap();
    db.execute_script("INSERT INTO t (id, total) VALUES (1, 17)").unwrap();
    assert_eq!(rows(db, "SELECT tens, units, total FROM t"), vec![row(&[Some("10"), Some("5"), Some("17")])]);
    db.execute_script("UPDATE t SET total = 28 WHERE id = 1").unwrap();
    assert_eq!(rows(db, "SELECT tens, units, total FROM t"), vec![row(&[Some("20"), Some("5"), Some("28")])]);
    // An old-version write is carried forward.
    db.execute_script("UPDATE t SET units = 3 WHERE id = 1").unwrap();
    assert_eq!(rows(db, "SELECT tens, units, total FROM t"), vec![row(&[Some("20"), Some("3"), Some("23")])]);
}

/// A split whose `using` looks values up in another table (by its primary key), and whose
/// `reverse` looks the old value up by a unique key: each side follows the other.
pub fn group_lookups(db: &mut dyn Database) {
    let schema = r#"
feature "f" { lifecycle = true }
table "statuses" {
  column "id" { type = int }
  column "code" { type = varchar(20) }
  column "ord" { type = int }
  primary_key { columns = [column.id] }
  unique "statuses_code_key" { columns = [column.code] }
}
table "orders" {
  column "id" { type = int }
  column "status_id" { type = int }
  column "status_code" {
    type = varchar(20)
    replaces {
      column  = column.status_id
      feature = f
      using   = sql("(SELECT s.code FROM statuses s WHERE s.id = orders.status_id)")
      reverse = sql("(SELECT s.id FROM statuses s WHERE s.code = orders.status_code)")
    }
  }
  column "status_rank" {
    type = int
    replaces {
      column  = column.status_id
      feature = f
      using   = sql("(SELECT s.ord FROM statuses s WHERE s.id = orders.status_id)")
      reverse = sql("(SELECT s.id FROM statuses s WHERE s.code = orders.status_code)")
    }
  }
  primary_key { columns = [column.id] }
}
"#;
    apply_stage(db, schema, "f", Stage::Off).unwrap();
    db.execute_script("INSERT INTO statuses (id, code, ord) VALUES (1, 'new', 10), (2, 'paid', 20)").unwrap();
    db.execute_script("INSERT INTO orders (id, status_id) VALUES (1, 1)").unwrap();
    let (plan, _) = apply_stage(db, schema, "f", Stage::Expand).unwrap();
    let sync = group_syncs(&plan)[0].clone();
    assert_eq!(sync.group_sources(), ["status_id"]);
    let o = "SELECT status_id, status_code, status_rank FROM orders WHERE id = ";
    assert_eq!(rows(db, &format!("{o}1")), vec![row(&[Some("1"), Some("new"), Some("10")])]);
    db.execute_script("UPDATE orders SET status_id = 2 WHERE id = 1").unwrap();
    assert_eq!(rows(db, &format!("{o}1")), vec![row(&[Some("2"), Some("paid"), Some("20")])]);
    db.execute_script("INSERT INTO orders (id, status_code) VALUES (2, 'new')").unwrap();
    assert_eq!(rows(db, &format!("{o}2")), vec![row(&[Some("1"), Some("new"), None])]);
    db.execute_script("UPDATE orders SET status_code = 'paid' WHERE id = 2").unwrap();
    assert_eq!(rows(db, "SELECT status_id FROM orders WHERE id = 2"), vec![row(&[Some("2")])]);
    apply_stage(db, schema, "f", Stage::Migrate).unwrap();
    apply_stage(db, schema, "f", Stage::Contract).unwrap();
}

/// A `using` that gives two existing rows the same value, into a unique column, stops the plan
/// before the trigger exists (the backfill, and the old app's writes through the trigger,
/// would collide). Nothing changes.
pub fn group_using_collision_is_refused(db: &mut dyn Database) {
    let (first, rest) = name_parts(db, "name");
    let schema = format!(
        r#"
feature "f" {{ lifecycle = true }}
table "people" {{
  column "id" {{ type = int }}
  column "name" {{ type = varchar(100) }}
  column "first" {{
    type = varchar(50)
    replaces {{
      column  = column.name
      feature = f
      using   = sql("{first}")
    }}
  }}
  column "last" {{
    type = varchar(50)
    replaces {{
      column  = column.name
      feature = f
      using   = sql("{rest}")
    }}
  }}
  primary_key {{ columns = [column.id] }}
  unique "people_first_key" {{ columns = [column.first] }}
}}
"#
    );
    apply_stage(db, &schema, "f", Stage::Off).unwrap();
    db.execute_script("INSERT INTO people (id, name) VALUES (1, 'Ada Lovelace'), (2, 'Ada King')").unwrap();
    let (plan, _) = plan_stage(db, &schema, "f", Stage::Expand).unwrap();
    let check = position(
        &plan,
        |op| matches!(op, LogicalOp::VerifyEvaluates { distinct, .. } if !distinct.is_empty()),
    );
    let sync = position(&plan, |op| matches!(op, LogicalOp::CreateSync { .. }));
    assert!(check < sync, "{}", plan.logical.explain());
    let err = ruin_core::state::apply(db, &plan).map(|_| ()).unwrap_err().to_string();
    assert!(err.contains("gives the same value"), "{err}");
    assert!(current_state(db).unwrap().syncs.is_empty());
    let cols = db.query_rows("SELECT * FROM people WHERE id = 1").unwrap();
    assert_eq!(cols[0].len(), 2, "nothing added");
    // Fixed, it goes ahead.
    db.execute_script("UPDATE people SET name = 'Augusta King' WHERE id = 2").unwrap();
    apply_stage(db, &schema, "f", Stage::Expand).unwrap();
}

/// Sync trigger names of single-column `replaces` are as they were before groups: a database
/// whose triggers the previous release made plans no changes. Pinned for a plain copy, a
/// transform with `reverse`, and a lookup.
pub fn single_column_sync_names_are_unchanged(db: &mut dyn Database) {
    let schema = r#"
feature "f" { lifecycle = true }
table "statuses" {
  column "id" { type = int }
  column "code" { type = varchar(20) }
  primary_key { columns = [column.id] }
  unique "statuses_code_key" { columns = [column.code] }
}
table "items" {
  column "id" { type = int }
  column "email" { type = varchar(100) }
  column "email_address" {
    type = varchar(100)
    replaces {
      column  = column.email
      feature = f
    }
  }
  column "price" { type = int }
  column "cents" {
    type = int
    replaces {
      column  = column.price
      feature = f
      using   = sql("price * 100")
      reverse = sql("cents / 100")
    }
  }
  column "status_id" { type = int }
  column "status" {
    type = varchar(20)
    replaces {
      column  = column.status_id
      feature = f
      using   = sql("(SELECT s.code FROM statuses s WHERE s.id = items.status_id)")
      reverse = sql("(SELECT s.id FROM statuses s WHERE s.code = items.status)")
    }
  }
  primary_key { columns = [column.id] }
}
"#;
    apply_stage(db, schema, "f", Stage::Off).unwrap();
    let (plan, desired) = plan_stage(db, schema, "f", Stage::Expand).unwrap();
    ruin_core::state::apply(db, &plan).unwrap();
    let names: Vec<&String> = desired.syncs.keys().collect();
    // As named before groups, under the same-table rules of the time (2), which MySQL and SQLite
    // keep (#89 changed only Postgres' triggers).
    let older: Vec<String> = desired
        .syncs
        .values()
        .map(|sync| {
            let reverse = sync.reverse.as_ref().map(|r| (r.column.clone(), r.value.clone()));
            lifecycle::sync_name_under_rules(
                lifecycle::SYNC_RULES,
                &sync.table,
                &sync.column,
                sync.source.as_ref().unwrap(),
                reverse.as_ref(),
                sync.default.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        older,
        [
            "_ruin_sync_items_cents_69f75749",
            "_ruin_sync_items_email_address_9b89d2d6",
            "_ruin_sync_items_status_92299537",
        ],
        "{}",
        plan.logical.explain()
    );
    assert_eq!(names.len(), 3);
    for name in &names {
        assert!(lifecycle::legacy_sync_name(&desired.syncs[*name], "items").is_some());
    }
}

/// A `tighten { fill }` on a group's new column runs after the group's backfill (#78 review):
/// the fill covers only the rows the backfill leaves NULL, and the old columns keep their
/// values. Before, the fill ran first, the sync wrote it back over the old side, and the
/// backfill found nothing left to copy. For a merge and a split.
pub fn group_tighten_fills_after_the_backfill(db: &mut dyn Database) {
    let merge = r#"
feature "f" { lifecycle = true }
table "t" {
  column "id" { type = int }
  column "total" {
    type = int
    null = false
    replaces {
      columns = [column.tens, column.units]
      feature = f
      using   = sql("tens + units")
      reverse = {
        tens  = sql("total - total % 10")
        units = sql("total % 10")
      }
      before {
        column "tens" { type = int }
        column "units" { type = int }
      }
    }
    tighten {
      feature = f
      fill    = sql("0")
    }
  }
  primary_key { columns = [column.id] }
}
"#;
    apply_stage(db, merge, "f", Stage::Off).unwrap();
    db.execute_script("INSERT INTO t (id, tens, units) VALUES (1, 40, 2), (2, 10, 5), (3, NULL, NULL)")
        .unwrap();
    let (plan, _) = apply_stage(db, merge, "f", Stage::Expand).unwrap();
    let fills: Vec<usize> = plan
        .logical
        .ops()
        .enumerate()
        .filter(|(_, op)| matches!(op, LogicalOp::Backfill { .. }))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(fills.len(), 2, "{}", plan.logical.explain());
    assert!(
        matches!(plan.logical.ops().nth(fills[0]), Some(LogicalOp::Backfill { group, .. }) if !group.is_empty()),
        "the group's backfill first:\n{}",
        plan.logical.explain()
    );
    assert_eq!(
        rows(db, "SELECT tens, units, total FROM t ORDER BY id"),
        vec![
            row(&[Some("40"), Some("2"), Some("42")]),
            row(&[Some("10"), Some("5"), Some("15")]),
            row(&[Some("0"), Some("0"), Some("0")]),
        ]
    );
    apply_stage(db, merge, "f", Stage::Migrate).unwrap();
    apply_stage(db, merge, "f", Stage::Contract).unwrap();

    let split = r#"
feature "g" { lifecycle = true }
table "s" {
  column "id" { type = int }
  column "raw" { type = int }
  column "lo" {
    type = int
    replaces {
      column  = column.raw
      feature = g
      using   = sql("raw % 10")
      reverse = sql("coalesce(hi, 0) + coalesce(lo, 0)")
    }
  }
  column "hi" {
    type = int
    null = false
    replaces {
      column  = column.raw
      feature = g
      using   = sql("raw - raw % 10")
      reverse = sql("coalesce(hi, 0) + coalesce(lo, 0)")
    }
    tighten {
      feature = g
      fill    = sql("0")
    }
  }
  primary_key { columns = [column.id] }
}
"#;
    apply_stage(db, split, "g", Stage::Off).unwrap();
    db.execute_script("INSERT INTO s (id, raw) VALUES (1, 47), (2, NULL)").unwrap();
    apply_stage(db, split, "g", Stage::Expand).unwrap();
    assert_eq!(
        rows(db, "SELECT raw, lo, hi FROM s ORDER BY id"),
        vec![row(&[Some("47"), Some("7"), Some("40")]), row(&[Some("0"), None, Some("0")])]
    );
}

/// A change to another column `using` reads (not on the old side) is carried forward, on every
/// engine (#78 review: SQLite's forward guard skipped it).
pub fn group_follows_other_columns_using_reads(db: &mut dyn Database) {
    let schema = r#"
feature "f" { lifecycle = true }
table "t" {
  column "id" { type = int }
  column "bonus" { type = int }
  column "total" {
    type = int
    replaces {
      columns = [column.tens, column.units]
      feature = f
      using   = sql("coalesce(tens, 0) + coalesce(units, 0) + coalesce(bonus, 0)")
      reverse = {
        tens  = sql("total - total % 10")
        units = sql("total % 10")
      }
      before {
        column "tens" { type = int }
        column "units" { type = int }
      }
    }
  }
  primary_key { columns = [column.id] }
}
"#;
    apply_stage(db, schema, "f", Stage::Off).unwrap();
    apply_stage(db, schema, "f", Stage::Expand).unwrap();
    db.execute_script("INSERT INTO t (id, bonus, tens, units) VALUES (1, 0, 40, 2)").unwrap();
    assert_eq!(rows(db, "SELECT total FROM t"), vec![row(&[Some("42")])]);
    db.execute_script("UPDATE t SET bonus = 5 WHERE id = 1").unwrap();
    assert_eq!(rows(db, "SELECT tens, units, total FROM t"), vec![row(&[Some("40"), Some("2"), Some("47")])]);
}

/// The uniqueness pre-check covers a composite unique key over a group's new columns, and
/// compares values as the target columns store them (`'01'` and `' 1'` are both 1 in an
/// integer column). Nothing changes when it fails.
pub fn group_unique_keys_are_checked(db: &mut dyn Database) {
    // Postgres has no implicit text to integer assignment: the transforms convert there.
    let part = |from: u32| match db.dialect().name() {
        "postgres" => format!("CAST(substr(code, {from}, 2) AS integer)"),
        _ => format!("substr(code, {from}, 2)"),
    };
    let (a, b) = (part(1), part(4));
    let schema = |unique: &str| {
        format!(
            r#"
feature "f" {{ lifecycle = true }}
table "t" {{
  column "id" {{ type = int }}
  column "code" {{ type = varchar(20) }}
  column "a" {{
    type = int
    replaces {{
      column  = column.code
      feature = f
      using   = sql("{a}")
    }}
  }}
  column "b" {{
    type = int
    replaces {{
      column  = column.code
      feature = f
      using   = sql("{b}")
    }}
  }}
  primary_key {{ columns = [column.id] }}
  {unique}
}}
"#
        )
    };
    let refused = |db: &mut dyn Database, schema: &str| {
        let (plan, _) = plan_stage(db, schema, "f", Stage::Expand).unwrap();
        let distinct = |op: &LogicalOp| matches!(op, LogicalOp::VerifyEvaluates { distinct, .. } if !distinct.is_empty());
        assert!(plan.logical.ops().any(distinct), "{}", plan.logical.explain());
        let err = ruin_core::state::apply(db, &plan).map(|_| ()).unwrap_err().to_string();
        assert!(err.contains("gives the same value"), "{err}");
        assert!(current_state(db).unwrap().syncs.is_empty());
    };

    // (1, 2), (1, 3), (2, 5): `a` repeats, `(a, b)` does not.
    let pair = schema(r#"unique "t_a_b_key" { columns = [column.a, column.b] }"#);
    apply_stage(db, &pair, "f", Stage::Off).unwrap();
    db.execute_script("INSERT INTO t (id, code) VALUES (1, '01-02'), (2, '01-03'), (3, '02-05')").unwrap();
    apply_stage(db, &pair, "f", Stage::Expand).unwrap();
    // Forward only: back to off needs --allow-backward.
    crate::apply_stage_forced(db, &pair, "f", Stage::Off, true).unwrap();
    db.execute_script("UPDATE t SET code = '01-02' WHERE id = 2").unwrap();
    refused(db, &pair);

    // '01' and ' 1' differ as text and are both 1 as integers.
    let single = schema(r#"unique "t_a_key" { columns = [column.a] }"#);
    db.execute_script("DELETE FROM t; INSERT INTO t (id, code) VALUES (1, '01-07'), (2, ' 1-08')").unwrap();
    apply_stage(db, &single, "f", Stage::Off).unwrap();
    refused(db, &single);
    db.execute_script("UPDATE t SET code = '02-08' WHERE id = 2").unwrap();
    apply_stage(db, &single, "f", Stage::Expand).unwrap();
}

/// The uniqueness pre-check reports only duplicates the unique key would reject (#78 review):
/// an INTEGER column of a SQLite table that isn't STRICT stores 1.5 as it is, so 1.5 and 1 are
/// distinct there (a plain CAST would have made them 1 and 1), and Postgres and MySQL round 1.5
/// to 2. A single-column `replaces`, which the check covers too.
pub fn unique_precheck_reports_only_real_duplicates(db: &mut dyn Database) {
    let schema = r#"
feature "f" { lifecycle = true }
table "t" {
  column "id" { type = int }
  column "amount" { type = int }
  column "half" {
    type = int
    replaces {
      column  = column.amount
      feature = f
      using   = sql("amount / 2.0")
      reverse = sql("half * 2")
    }
  }
  primary_key { columns = [column.id] }
  unique "t_half_key" { columns = [column.half] }
}
"#;
    apply_stage(db, schema, "f", Stage::Off).unwrap();
    db.execute_script("INSERT INTO t (id, amount) VALUES (1, 3), (2, 2)").unwrap();
    let (plan, _) = apply_stage(db, schema, "f", Stage::Expand).unwrap();
    assert!(plan.physical.steps.iter().any(|s| s.sql.contains("ruin_dups")), "{}", plan.physical.to_sql());
    assert_eq!(rows(db, "SELECT count(DISTINCT half) FROM t"), vec![row(&[Some("2")])]);
}
