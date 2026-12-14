use crate::catalog::qualify;
use ruin_core::lifecycle::BackfillSource;
use ruin_core::locks::{Blocks, Duration, Lock};
use ruin_core::logical::{Hazard, LogicalOp};
use ruin_core::physical::{Statement, StepKind};
use ruin_core::schema::{Check, Column, Schema};
use ruin_core::schema::{SyncGroup, SyncTrigger, TableLink};
use ruin_core::sql::lower_standard;
use ruin_core::sql::{SqlWriter, strip_wrapping_parens};
use ruin_core::types::{Family, LogicalType, lookup_alias, split_type_name};
use ruin_core::version::{FeatureTable, Version};
use ruin_core::views::qualify_columns;
use ruin_core::{Capabilities, Dialect, Error, Result};

/// Names as written by users and as reported by `format_type()` / `information_schema`.
const ALIASES: &[(&str, Family)] = &[
    ("smallint", Family::SmallInt),
    ("int2", Family::SmallInt),
    ("integer", Family::Int),
    ("int", Family::Int),
    ("int4", Family::Int),
    ("bigint", Family::BigInt),
    ("int8", Family::BigInt),
    ("real", Family::Real),
    ("float4", Family::Real),
    ("double precision", Family::Double),
    ("float8", Family::Double),
    ("numeric", Family::Decimal),
    ("decimal", Family::Decimal),
    ("character varying", Family::Varchar),
    ("varchar", Family::Varchar),
    ("character", Family::Char),
    ("char", Family::Char),
    ("bpchar", Family::Char),
    ("text", Family::Text),
    ("boolean", Family::Bool),
    ("bool", Family::Bool),
    ("bytea", Family::Bytes),
    ("date", Family::Date),
    ("time", Family::Time),
    ("time without time zone", Family::Time),
    ("timestamp", Family::Timestamp),
    ("timestamp without time zone", Family::Timestamp),
    ("timestamptz", Family::TimestampTz),
    ("timestamp with time zone", Family::TimestampTz),
    ("uuid", Family::Uuid),
    ("json", Family::Json),
];

/// Identity columns arrived in 10; older servers are long out of support.
pub const MIN_VERSION: Version = Version::new(10, 0, 0);

/// Newest version this dialect has been checked against; the default for offline planning.
pub const LATEST_VERSION: Version = Version::new(18, 0, 0);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Feature {
    /// `ADD COLUMN ... DEFAULT <constant>` without rewriting the table.
    FastColumnDefault,
    /// `CREATE TRIGGER ... EXECUTE FUNCTION` (before 11: `EXECUTE PROCEDURE`).
    ExecuteFunction,
    /// `pg_input_is_valid(text, type)`: whether a value would convert, without an error.
    InputIsValid,
    /// `GRANT`/`REVOKE` on a table lock it (`ACCESS SHARE`, observed in `pg_locks`); before 18
    /// they only update the catalog.
    GrantLocksTable,
    /// `SET NOT NULL` skips its scan when a validated `CHECK (c IS NOT NULL)` proves it.
    NotNullFromCheck,
    /// `GENERATED ALWAYS AS (...) STORED` columns.
    GeneratedColumns,
    /// `GENERATED ALWAYS AS (...) VIRTUAL` columns.
    VirtualGeneratedColumns,
    /// `ALTER COLUMN ... DROP EXPRESSION`.
    DropExpression,
}

const FEATURES: FeatureTable<Feature> = FeatureTable(&[
    (Feature::FastColumnDefault, Version::new(11, 0, 0)),
    (Feature::ExecuteFunction, Version::new(11, 0, 0)),
    (Feature::NotNullFromCheck, Version::new(12, 0, 0)),
    (Feature::InputIsValid, Version::new(16, 0, 0)),
    (Feature::GrantLocksTable, Version::new(18, 0, 0)),
    (Feature::GeneratedColumns, Version::new(12, 0, 0)),
    (Feature::VirtualGeneratedColumns, Version::new(18, 0, 0)),
    (Feature::DropExpression, Version::new(13, 0, 0)),
]);

#[derive(Debug, Clone, Copy)]
pub struct PostgresDialect {
    version: Version,
    /// Lowering a plan that keeps its transactions whole (see
    /// `LogicalPlan::keeps_transactions_whole`): no statement is moved out of the plan's
    /// transaction that could stay in it.
    whole_transactions: bool,
}

impl PostgresDialect {
    /// A `BEFORE INSERT OR UPDATE` trigger function that sets the incoming row: on insert it
    /// fills whichever column is missing; on update it carries a change to the source over to the
    /// new column, or (with a reverse) an independent change to the new column back to the old.
    fn create_sync(&self, sync: &SyncTrigger) -> Result<Vec<String>> {
        if let Some(link) = &sync.copy {
            return Ok(self.create_copy_sync(sync, link));
        }
        if let Some(rewrite) = &sync.rewrite {
            return Ok(self.create_rewrite_sync(sync, &rewrite.values));
        }
        if let Some(link) = &sync.link {
            return Ok(self.create_link_sync(sync, link));
        }
        if let Some(group) = &sync.group {
            return self.create_group_sync(sync, group);
        }
        let q = |c: &str| self.quote_ident(c);
        // Parenthesized: the value lands inside plpgsql `IF ... THEN` conditions, which end at
        // the first `THEN`, a bare `CASE`'s own included (#82); and next to `IS DISTINCT FROM`,
        // which binds tighter than `OR`/`AND`.
        let on_new = |source: &BackfillSource| -> Result<String> {
            match source {
                BackfillSource::Column(c) => Ok(format!("NEW.{}", q(c))),
                BackfillSource::Sql(s) => qualify_columns(s, &sync.table, "NEW", &sync.columns)
                    .map(|e| format!("({e})"))
                    .ok_or_else(|| {
                        Error::Schema(format!("{}: cannot parse backfill expression `{s}`", sync.name))
                    }),
            }
        };
        let Some(source) = &sync.source else {
            return Err(Error::Schema(format!("{}: sync trigger without a source", sync.name)));
        };
        let new = format!("NEW.{}", q(&sync.column));
        let old_new = format!("OLD.{}", q(&sync.column));
        let value = on_new(source)?;

        // On insert, one rule per pair (#27): a value in the new column came from the new version
        // (it has no default until contract), so it is mirrored to the old one; otherwise the old
        // value is copied; if both are unset, the new column's declared default (`sync.default`) applies
        // to both.
        let rev = sync.reverse.as_ref().map(|rev| -> Result<String> {
            Ok(format!("NEW.{} := {};", q(&rev.column), on_new(&rev.value)?))
        });
        let rev = rev.transpose()?;
        let mut insert = vec![match &rev {
            Some(mirror) => format!("IF {new} IS NOT NULL THEN {mirror} ELSE"),
            None => format!("IF {new} IS NULL THEN"),
        }];
        insert.push(format!("  {new} := {value};"));
        if let Some(default) = &sync.default {
            insert.push(format!(
                "  IF {new} IS NULL THEN {new} := {default}; {}END IF;",
                rev.as_ref().map(|m| format!("{m} ")).unwrap_or_default()
            ));
        }
        insert.push("END IF;".into());
        let changed: Vec<String> = sync
            .source_columns()
            .iter()
            .map(|c| differs(&format!("NEW.{}", q(c)), &format!("OLD.{}", q(c))))
            .collect();
        let mut update = Vec::new();
        if !changed.is_empty() {
            update.push(format!(
                "IF ({}) AND {} THEN {new} := {value};",
                changed.join(" OR "),
                same(&new, &old_new)
            ));
        }
        if let Some(rev) = &sync.reverse {
            let target = format!("NEW.{}", q(&rev.column));
            let old_target = format!("OLD.{}", q(&rev.column));
            let rev_value = on_new(&rev.value)?;
            // Only an independent change: the backfill's own writes match the source.
            let keyword = if update.is_empty() { "IF" } else { "ELSIF" };
            update.push(format!(
                "{keyword} {} AND {} AND {} THEN {target} := {rev_value};",
                differs(&new, &old_new),
                same(&target, &old_target),
                differs_text(&new, &value)
            ));
        }
        if !update.is_empty() {
            update.push("END IF;".into());
        }

        let body = format!(
            "BEGIN\n  IF TG_OP OPERATOR(pg_catalog.=) 'INSERT' THEN\n    {}\n  ELSE\n    {}\n  END IF;\n  RETURN \
             NEW;\nEND",
            insert.join("\n    "),
            if update.is_empty() { "NULL;".to_string() } else { update.join("\n    ") }
        );
        Ok(self.trigger_function(sync, &body))
    }

    /// A column group's trigger (a split or merge, see `ruin_core::schema::SyncGroup`): one
    /// `BEFORE INSERT OR UPDATE` function making every assignment from one view of the row. The
    /// read rules (no `using` reads the new side, no `reverse` the old) let the assignments run
    /// one after another. On insert: a value on the new side came from the new version, so the
    /// old side is set from `reverse`; otherwise a value on the old side is copied forward;
    /// otherwise (rule 3, where it applies) the new side gets its defaults and the old side their
    /// `reverse`. On update, a side that changed alone is carried over (back only where the new
    /// side is not what `using` gives already: the backfill's own writes).
    fn create_group_sync(&self, sync: &SyncTrigger, group: &SyncGroup) -> Result<Vec<String>> {
        let q = |c: &str| self.quote_ident(c);
        let on_new = |source: &BackfillSource| -> Result<String> {
            match source {
                BackfillSource::Column(c) => Ok(format!("NEW.{}", q(c))),
                BackfillSource::Sql(s) => qualify_columns(s, &sync.table, "NEW", &sync.columns)
                    .map(|e| format!("({e})"))
                    .ok_or_else(|| Error::Schema(format!("{}: cannot parse transform `{s}`", sync.name))),
            }
        };
        let new = group.new_columns();
        let any_set = |cols: &[String]| {
            cols.iter().map(|c| format!("NEW.{} IS NOT NULL", q(c))).collect::<Vec<_>>().join(" OR ")
        };
        let none_set = |cols: &[String]| {
            cols.iter().map(|c| format!("NEW.{} IS NULL", q(c))).collect::<Vec<_>>().join(" AND ")
        };
        let changed = |cols: &[String]| {
            cols.iter()
                .map(|c| differs(&format!("NEW.{}", q(c)), &format!("OLD.{}", q(c))))
                .collect::<Vec<_>>()
                .join(" OR ")
        };
        let unchanged = |cols: &[String]| {
            cols.iter()
                .map(|c| same(&format!("NEW.{}", q(c)), &format!("OLD.{}", q(c))))
                .collect::<Vec<_>>()
                .join(" AND ")
        };
        let assign = |pairs: &[(String, BackfillSource)]| -> Result<String> {
            Ok(pairs
                .iter()
                .map(|(c, v)| Ok(format!("NEW.{} := {};", q(c), on_new(v)?)))
                .collect::<Result<Vec<_>>>()?
                .join(" "))
        };
        let forward = assign(&group.forward)?;
        let reverse = assign(&group.reverse)?;
        let both = !group.reverse.is_empty();

        let mut insert = Vec::new();
        if both {
            insert.push(format!("IF {} THEN {reverse}", any_set(&new)));
            insert.push(format!("ELSIF {} THEN {forward}", any_set(&group.old)));
        } else {
            insert.push(format!("IF ({}) AND ({}) THEN {forward}", none_set(&new), any_set(&group.old)));
        }
        if !group.defaults.is_empty() {
            let defaults: Vec<String> =
                group.defaults.iter().map(|(c, d)| format!("NEW.{} := {d};", q(c))).collect();
            let rest = if both { format!(" {reverse}") } else { String::new() };
            let cond = if both {
                "ELSE".to_string()
            } else {
                format!("ELSIF ({}) AND ({}) THEN", none_set(&new), none_set(&group.old))
            };
            insert.push(format!("{cond} {}{rest}", defaults.join(" ")));
        }
        insert.push("END IF;".into());

        let sources = sync.group_sources();
        let mut update = vec![format!("IF ({}) AND {} THEN {forward}", changed(&sources), unchanged(&new))];
        if both {
            let computed: Vec<String> = group
                .forward
                .iter()
                .map(|(c, v)| Ok(differs_text(&format!("NEW.{}", q(c)), &on_new(v)?)))
                .collect::<Result<Vec<_>>>()?;
            update.push(format!(
                "ELSIF ({}) AND {} AND ({}) THEN {reverse}",
                changed(&new),
                unchanged(&group.old),
                computed.join(" OR ")
            ));
        }
        update.push("END IF;".into());
        let body = format!(
            "BEGIN\n  IF TG_OP OPERATOR(pg_catalog.=) 'INSERT' THEN\n    {}\n  ELSE\n    {}\n  END IF;\n  RETURN \
             NEW;\nEND",
            insert.join("\n    "),
            update.join("\n    ")
        );
        Ok(self.trigger_function(sync, &body))
    }

    /// An enum value rename's trigger (see `ruin_core::enum_renames`): a `BEFORE INSERT OR
    /// UPDATE` function storing the new value for a write of the old one. Compared as text, and
    /// on every update rather than `UPDATE OF` the column, so the column's type can be recreated
    /// while the trigger exists.
    fn create_rewrite_sync(&self, sync: &SyncTrigger, values: &[(String, String)]) -> Vec<String> {
        let col = format!("NEW.{}", self.quote_ident(&sync.column));
        let branches: Vec<String> = values
            .iter()
            .enumerate()
            .map(|(i, (old, new))| {
                format!(
                    "{} {col}::text = {} THEN {col} := {};",
                    if i == 0 { "IF" } else { "ELSIF" },
                    self.quote_literal(old),
                    self.quote_literal(new)
                )
            })
            .collect();
        let body = format!("BEGIN\n  {}\n  END IF;\n  RETURN NEW;\nEND", branches.join("\n  "));
        self.trigger_function(sync, &body)
    }

    /// A table move's trigger (see `ruin_core::table_moves`): an `AFTER` row trigger writing the
    /// moved columns to the same row of the other table, only where they differ (so the other
    /// table's trigger writing back changes nothing, and stops there). Into a child table a
    /// missing row is inserted when there is a value; deleting a child row clears the parent's
    /// copies.
    ///
    /// It writes a table the app's role writing this one may have no privileges on (#88), so it
    /// runs as a fixed role (`SECURITY DEFINER`, see [`Self::definer_function`]), and like the
    /// copy triggers nothing in it may resolve through a schema another role can create in
    /// (#89): every relation is qualified, and values are compared as text (see [`differs`]).
    /// Keys are compared with their type's own equality (so an index on them serves the lookup,
    /// and a `citext` key matches as it does in the app), named with its schema: the operator
    /// of the type's default btree class, looked up when the function is created
    /// ([`Self::definer_function`]), and only one a superuser or ruin's role owns. A moved
    /// column's declared default is SQL from the schema files, which may call the schema's own
    /// functions: then the schema is on the function's search path too, after `pg_catalog`.
    fn create_link_sync(&self, sync: &SyncTrigger, link: &TableLink) -> Vec<String> {
        let q = |c: &str| self.quote_ident(c);
        let eq = "OPERATOR(pg_catalog.=)";
        let to = format!("{SCHEMA}.{}", q(&link.to));
        let own = format!("{SCHEMA}.{}", q(&sync.table));
        let apart = differs;
        let op = |name: &str| format!("TG_OP {eq} '{name}'");
        // Key `i` of the other table against this one's (`__ruin_key_i__`), and this one's
        // against itself (`__ruin_own_i__`).
        let mut keys = Vec::new();
        for (i, (f, t)) in link.key.iter().enumerate() {
            keys.push(KeyOperator {
                placeholder: format!("__ruin_key_{i}__"),
                left: (link.to.clone(), t.clone()),
                right: (sync.table.clone(), f.clone()),
            });
            keys.push(KeyOperator {
                placeholder: format!("__ruin_own_{i}__"),
                left: (sync.table.clone(), f.clone()),
                right: (sync.table.clone(), f.clone()),
            });
        }
        let key_op = |i: usize| format!("OPERATOR(__ruin_key_{i}__)");
        let own_op = |i: usize| format!("OPERATOR(__ruin_own_{i}__)");
        let row = |rec: &str| {
            link.key
                .iter()
                .enumerate()
                .map(|(i, (f, t))| format!("{} {} {rec}.{}", q(t), key_op(i), q(f)))
                .collect::<Vec<_>>()
                .join(" AND ")
        };
        let sets: Vec<String> =
            link.columns.iter().map(|(f, t)| format!("{} = NEW.{}", q(t), q(f))).collect();
        let differ: Vec<String> = link
            .columns
            .iter()
            .map(|(f, t)| apart(&format!("{to}.{}", q(t)), &format!("NEW.{}", q(f))))
            .collect();
        let unchanged: Vec<String> = link
            .columns
            .iter()
            .map(|(f, _)| same(&format!("NEW.{}", q(f)), &format!("OLD.{}", q(f))))
            .collect();
        let mut body = Vec::new();
        if !link.to_child {
            let clear: Vec<String> = link.columns.iter().map(|(_, t)| format!("{} = NULL", q(t))).collect();
            let set: Vec<String> =
                link.columns.iter().map(|(_, t)| format!("{to}.{} IS NOT NULL", q(t))).collect();
            body.push(format!(
                "IF {} THEN\n    UPDATE {to} SET {} WHERE {} AND ({});\n    RETURN NULL;\n  END IF;",
                op("DELETE"),
                clear.join(", "),
                row("OLD"),
                set.join(" OR ")
            ));
        }
        body.push(format!(
            "IF {} AND {} THEN\n    RETURN NULL;\n  END IF;",
            op("UPDATE"),
            unchanged.join(" AND ")
        ));
        // An insert follows the per-pair rules (#27): the new copy's value wins, else the old
        // copy's, else the new column's declared default; with two-way sync the inserted row is
        // then updated to match. An update carries the change over.
        let inserted: Vec<(String, String)> = link
            .columns
            .iter()
            .enumerate()
            .map(|(i, (f, t))| {
                let (ours, theirs) = (format!("NEW.{}", q(f)), format!("{to}.{}", q(t)));
                let mut parts = if link.back { vec![ours, theirs] } else { vec![theirs, ours] };
                parts.extend(link.default_of(i).map(str::to_string));
                (q(t), format!("coalesce({})", parts.join(", ")))
            })
            .collect();
        let inserted_differ: Vec<String> =
            inserted.iter().map(|(t, v)| apart(&format!("{to}.{t}"), v)).collect();
        let inserted: Vec<String> = inserted.iter().map(|(t, v)| format!("{t} = {v}")).collect();
        let mut on_insert = vec![format!(
            "UPDATE {to} SET {} WHERE {} AND ({});",
            inserted.join(", "),
            row("NEW"),
            inserted_differ.join(" OR ")
        )];
        let mut on_update = vec![format!(
            "UPDATE {to} SET {} WHERE {} AND ({});",
            sets.join(", "),
            row("NEW"),
            differ.join(" OR ")
        )];
        if link.to_child {
            let cols: Vec<&(String, String)> = link.key.iter().chain(&link.columns).collect();
            let any: Vec<String> =
                link.columns.iter().map(|(f, _)| format!("NEW.{} IS NOT NULL", q(f))).collect();
            let insert = format!(
                "IF NOT FOUND AND ({}) THEN\n      INSERT INTO {to} ({}) VALUES ({}) ON CONFLICT DO NOTHING;\n    END IF;",
                any.join(" OR "),
                cols.iter().map(|(_, t)| q(t)).collect::<Vec<_>>().join(", "),
                link.insert_values("NEW", q)
            );
            on_insert.push(insert.clone());
            on_update.push(insert);
        }
        if link.both_ways {
            let matched: Vec<String> = link
                .key
                .iter()
                .enumerate()
                .map(|(i, (f, t))| format!("_o.{} {} {own}.{}", q(t), key_op(i), q(f)))
                .collect();
            let pulled: Vec<String> =
                link.columns.iter().map(|(f, t)| format!("{} = _o.{}", q(f), q(t))).collect();
            let differs: Vec<String> = link
                .columns
                .iter()
                .map(|(f, t)| apart(&format!("{own}.{}", q(f)), &format!("_o.{}", q(t))))
                .collect();
            let this_row: Vec<String> = link
                .key
                .iter()
                .enumerate()
                .map(|(i, (f, _))| format!("{own}.{1} {0} NEW.{1}", own_op(i), q(f)))
                .collect();
            on_insert.push(format!(
                "UPDATE {own} SET {} FROM {to} AS _o WHERE {} AND {} AND ({});",
                pulled.join(", "),
                this_row.join(" AND "),
                matched.join(" AND "),
                differs.join(" OR ")
            ));
        }
        body.push(format!(
            "IF {} THEN\n    {}\n  ELSE\n    {}\n  END IF;",
            op("INSERT"),
            on_insert.join("\n    "),
            on_update.join("\n    ")
        ));
        body.push("RETURN NULL;".into());
        let body = format!("BEGIN\n  {}\nEND", body.join("\n  "));
        let events = if link.to_child { "INSERT OR UPDATE" } else { "INSERT OR UPDATE OR DELETE" };
        let defaults = link.defaults.iter().any(Option::is_some);
        let mut out = self.definer_function(
            &sync.name,
            &body,
            defaults,
            &sync.table,
            Some(&[&link.to, &sync.table]),
            &keys,
        );
        let f = q(&sync.name);
        let execute = if self.supports(Feature::ExecuteFunction) { "FUNCTION" } else { "PROCEDURE" };
        out.push(format!(
            "CREATE TRIGGER {f} AFTER {events} ON {} FOR EACH ROW EXECUTE {execute} {f}()",
            q(&sync.table)
        ));
        out
    }

    /// The SQL giving `key`'s operator (`schema.=`), or NULL (see [`Self::definer_function`]).
    /// `reg` gives a table's oid.
    fn key_operator(&self, key: &KeyOperator, reg: &dyn Fn(&str) -> String) -> String {
        let eq = "OPERATOR(pg_catalog.=)";
        let base = |(table, column): &(String, String)| {
            format!(
                "(SELECT CASE WHEN ty.typtype {eq} 'd' THEN ty.typbasetype ELSE ty.oid END FROM \
                 pg_catalog.pg_attribute a JOIN pg_catalog.pg_type ty ON ty.oid {eq} a.atttypid WHERE a.attrelid {eq} \
                 {} AND a.attname {eq} {}::pg_catalog.name)",
                reg(table),
                self.quote_literal(column)
            )
        };
        let catalog = |t: &str| {
            format!(
                "({t}.typnamespace {eq} 'pg_catalog'::pg_catalog.regnamespace::pg_catalog.oid OR {t}.typtype {eq} 'e')"
            )
        };
        let trusted = |owner: &str| {
            format!(
                "(SELECT r.rolsuper OR r.rolname {eq} CURRENT_USER FROM pg_catalog.pg_roles r WHERE r.oid {eq} {owner})"
            )
        };
        format!(
            "(SELECT CASE WHEN {} AND {} THEN 'pg_catalog.=' ELSE (SELECT pg_catalog.quote_ident(n.nspname::pg_catalog.text) \
             OPERATOR(pg_catalog.||) '.' OPERATOR(pg_catalog.||) o.oprname::pg_catalog.text FROM pg_catalog.pg_opclass oc JOIN pg_catalog.pg_am am ON am.oid {eq} oc.opcmethod \
             JOIN pg_catalog.pg_amop ao ON ao.amopfamily {eq} oc.opcfamily AND ao.amopstrategy {eq} 3 AND ao.amoplefttype \
             {eq} lb.oid AND ao.amoprighttype {eq} rb.oid JOIN pg_catalog.pg_operator o ON o.oid {eq} ao.amopopr JOIN \
             pg_catalog.pg_namespace n ON n.oid {eq} o.oprnamespace JOIN pg_catalog.pg_proc p ON p.oid {eq} o.oprcode \
             WHERE am.amname {eq} 'btree' AND oc.opcdefault AND oc.opcintype {eq} lb.oid AND {} AND {} LIMIT 1) END FROM \
             pg_catalog.pg_type lb, pg_catalog.pg_type rb WHERE lb.oid {eq} {} AND rb.oid {eq} {})",
            catalog("lb"),
            catalog("rb"),
            trusted("o.oprowner"),
            trusted("p.proowner"),
            base(&key.left),
            base(&key.right)
        )
    }

    /// Creates trigger function `name` running `body` (PL/pgSQL, its relations qualified with
    /// [`SCHEMA`]) as a fixed role (`SECURITY DEFINER`), with the search path pinned to
    /// `pg_catalog, pg_temp` (functions and operators are never looked up in `pg_temp`), or, with
    /// `user_sql` (SQL from the schema files in the body), `pg_catalog` then the session's path (the
    /// schemas the connection was configured with). [`SCHEMA`] is replaced with the managed schema
    /// (`current_schema()`) when the function is created.
    ///
    /// It refuses to run for any table but `on` (by oid, substituted at creation, so it follows
    /// renames): `TG_RELID` is the table it fires on, and a role that may create triggers could
    /// otherwise attach it to a table of its own (a temporary one, say) and write through it as
    /// the function's owner. Nobody but its owner may call it: `EXECUTE` is revoked from
    /// `PUBLIC` and from every role granted it (default privileges, `ON ALL FUNCTIONS`).
    ///
    /// With `hand_over`, it runs as the owner of those tables where one role owns them all, else
    /// as ruin's role (#89): then code that owner can attach to them (a trigger, a check calling
    /// its function) runs as the owner, who could run it anyway, not as ruin. Where ruin's role
    /// can't hand the function to that owner (not a superuser, and the owner can't create in the
    /// schema), it stays ruin's.
    ///
    /// Each of `keys` names a placeholder in `body` (as `OPERATOR(placeholder)`) replaced with
    /// the equality operator of the default btree class of its left column's type (by base type,
    /// for a domain) against its right one's, schema and all: `pg_catalog.=` for the catalog's
    /// own types and enums, else the class's (an extension's, `citext`'s), refused when a role but
    /// a superuser or ruin's own owns that operator or its function, or there is none.
    ///
    /// Values compared as text read the same under every setting a session can change but
    /// `extra_float_digits`, which below 1 rounds floats: it is pinned to 3 (see [`differs`]).
    fn definer_function(
        &self,
        name: &str,
        body: &str,
        user_sql: bool,
        on: &str,
        hand_over: Option<&[&str]>,
        keys: &[KeyOperator],
    ) -> Vec<String> {
        let f = self.quote_ident(name);
        let relid = "__ruin_relid__";
        let body = body.replacen(
            "BEGIN\n",
            &format!(
                "BEGIN\n  IF TG_RELID OPERATOR(pg_catalog.<>) {relid}::pg_catalog.oid THEN\n    RAISE EXCEPTION 'ruin: \
                 % fires only on the table ruin made it for', TG_NAME;\n  END IF;\n"
            ),
            1,
        );
        let tag = dollar_tag(&body);
        let path = if user_sql { "pg_catalog, __ruin_path__" } else { "pg_catalog, pg_temp" };
        let create = format!(
            "CREATE OR REPLACE FUNCTION {f}() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER SET search_path = \
             {path} SET extra_float_digits = 3 AS {tag}\n{body}\n{tag}"
        );
        let text = dollar_tag_after(&create, 1000);
        let outer = dollar_tag_after(&format!("{create}{text}"), 2000);
        let reg = |t: &str| {
            format!("{}::pg_catalog.regclass::pg_catalog.oid", self.quote_literal(&self.quote_ident(t)))
        };
        let mut lock_down = format!(
            "DECLARE f pg_catalog.oid := {}::pg_catalog.regprocedure::pg_catalog.oid; r record; o pg_catalog.oid; \
             BEGIN FOR r IN SELECT DISTINCT a.grantee FROM pg_catalog.pg_proc p CROSS JOIN LATERAL \
             pg_catalog.aclexplode(p.proacl) a WHERE p.oid OPERATOR(pg_catalog.=) f AND a.grantee \
             OPERATOR(pg_catalog.<>) p.proowner LOOP EXECUTE pg_catalog.format('REVOKE ALL ON FUNCTION %s FROM %s', \
             f::pg_catalog.regprocedure, CASE WHEN r.grantee OPERATOR(pg_catalog.=) 0::pg_catalog.oid THEN \
             'PUBLIC'::pg_catalog.text ELSE pg_catalog.quote_ident(pg_catalog.pg_get_userbyid(r.grantee)) END); END \
             LOOP;",
            self.quote_literal(&format!("{f}()"))
        );
        if let Some(tables) = hand_over {
            let owners: Vec<String> = tables
                .iter()
                .map(|t| {
                    format!(
                        "(SELECT relowner FROM pg_catalog.pg_class WHERE oid OPERATOR(pg_catalog.=) {})",
                        reg(t)
                    )
                })
                .collect();
            let same: Vec<String> =
                owners.iter().skip(1).map(|o| format!("o OPERATOR(pg_catalog.=) {o}")).collect();
            let same = if same.is_empty() { "true".to_string() } else { same.join(" AND ") };
            lock_down.push_str(&format!(
                " o := {}; IF {same} AND o OPERATOR(pg_catalog.<>) (SELECT oid FROM pg_catalog.pg_roles WHERE rolname \
                 OPERATOR(pg_catalog.=) CURRENT_USER) THEN BEGIN EXECUTE pg_catalog.format('ALTER FUNCTION %s OWNER TO \
                 %I', f::pg_catalog.regprocedure, pg_catalog.pg_get_userbyid(o)); EXCEPTION WHEN insufficient_privilege \
                 THEN NULL; END; END IF;",
                owners[0]
            ));
        }
        lock_down.push_str(" END");
        let mut resolve = String::new();
        for k in keys {
            let refusal = format!(
                "ruin: no equality operator to match {}.{} with {}.{} by: the default btree operator class of the \
                 key's type has none, or a role but a superuser or ruin's own owns it (it would run as the trigger's \
                 role, #89). Nothing in the trigger was created",
                k.left.0, k.left.1, k.right.0, k.right.1
            );
            resolve.push_str(&format!(
                " op := {}; IF op IS NULL THEN RAISE EXCEPTION '%', {}; END IF; s := pg_catalog.replace(s, {}, op);",
                self.key_operator(k, &reg),
                self.quote_literal(&refusal),
                self.quote_literal(&k.placeholder)
            ));
        }
        vec![
            format!(
                "DO {outer} DECLARE s pg_catalog.text := pg_catalog.replace(pg_catalog.replace(pg_catalog.replace(\
                 {text}{create}{text}, {}, pg_catalog.quote_ident(pg_catalog.current_schema())), {}, \
                 ({})::pg_catalog.text), {}, pg_catalog.current_setting('search_path')); op pg_catalog.text; BEGIN{resolve} \
                 EXECUTE s; END {outer}",
                self.quote_literal(SCHEMA),
                self.quote_literal(relid),
                reg(on),
                self.quote_literal("__ruin_path__"),
            ),
            format!("REVOKE ALL ON FUNCTION {f}() FROM PUBLIC"),
            format!("DO {outer} {lock_down} {outer}"),
        ]
    }

    /// A table rebuild's copy trigger (see `ruin_core::table_copy`): an `AFTER` row trigger
    /// writing each change to the same row of the other table, matched by the old key. A delete
    /// (or an update moving the key) deletes the old key's row; then the row is updated, or
    /// inserted where missing. Any other conflict (a key new to the shape) fails the writer's
    /// statement, by design. In reverse (new table to old, after the swap) a write the old table
    /// can't take is skipped and recorded in `_ruin_meta`, never failed.
    fn create_copy_sync(&self, sync: &SyncTrigger, link: &ruin_core::table_copy::CopyLink) -> Vec<String> {
        // The function runs as ruin's role (`SECURITY DEFINER`), so nothing in it may resolve
        // through a schema the app's role can create in: the search path is `pg_catalog, pg_temp`
        // (functions and operators are never looked up in `pg_temp`), every relation is qualified
        // with the schema (substituted when the function is created), every operator and cast is
        // `pg_catalog`'s, and there are no other function calls.
        let q = |c: &str| self.quote_ident(c);
        let eq = "OPERATOR(pg_catalog.=)";
        let to = format!("{SCHEMA}.{}", q(&link.to));
        let meta = format!("{SCHEMA}._ruin_meta");
        let at = |rec: &str| {
            link.key.iter().map(|k| format!("{} {eq} {rec}.{}", q(k), q(k))).collect::<Vec<_>>().join(" AND ")
        };
        // The old key's columns are NOT NULL on both sides (the old table's primary key, and
        // `before` changes types only): equality is enough.
        let same_key: Vec<String> = link.key.iter().map(|k| format!("OLD.{0} {eq} NEW.{0}", q(k))).collect();
        let sets: Vec<String> = link.columns.iter().map(|c| format!("{} = NEW.{}", q(c), q(c))).collect();
        let values: Vec<String> = link.columns.iter().map(|c| format!("NEW.{}", q(c))).collect();
        let op = |name: &str| format!("TG_OP {eq} '{name}'");
        let moved = format!("{} AND NOT ({})", op("UPDATE"), same_key.join(" AND "));
        let insert = format!(
            "INSERT INTO {to} ({}) OVERRIDING SYSTEM VALUE VALUES ({});",
            self.quote_list(&link.columns),
            values.join(", ")
        );
        let update = format!(
            "UPDATE {to} SET {} WHERE {};\n    IF NOT FOUND THEN\n      {insert}\n    END IF;",
            sets.join(", "),
            at("NEW")
        );
        // Forward, the old key is unique on both sides: a row is updated, or inserted where
        // missing. In reverse, a row new to the new table is inserted: one whose old key the old
        // table has already (another row's, the old key no longer unique) fails, and is skipped
        // as one the old table can't take, rather than overwriting that row.
        let write = if link.reverse {
            format!(
                "IF {} OR ({moved}) THEN\n    {insert}\n  ELSIF {} THEN\n    {update}\n  END IF;",
                op("INSERT"),
                op("UPDATE")
            )
        } else {
            format!("IF NOT ({}) THEN\n    {update}\n  END IF;", op("DELETE"))
        };
        let mut body = format!(
            "IF {} OR ({moved}) THEN\n    DELETE FROM {to} WHERE {};\n  END IF;\n  {write}",
            op("DELETE"),
            at("OLD")
        );
        // A write the old table can't take is recorded as a divergence (rollback then refuses),
        // not failed: the app's write goes on. A transient failure (deadlock, serialization,
        // lock timeout, cancel) is raised: the writer retries and the reverse write with it, so
        // it doesn't disable rollback. The record itself never fails the app's write either.
        if link.reverse {
            body = format!(
                "BEGIN\n  {body}\n  EXCEPTION WHEN deadlock_detected OR serialization_failure OR lock_not_available \
                 OR query_canceled THEN\n    RAISE;\n  WHEN OTHERS THEN\n    BEGIN\n      INSERT INTO {meta} (key, \
                 value) VALUES ({}, CURRENT_TIMESTAMP::pg_catalog.text) ON CONFLICT (key) DO NOTHING;\n    EXCEPTION \
                 WHEN OTHERS THEN\n      RAISE WARNING 'ruin: could not record that {} diverged: %', SQLERRM;\n    \
                 END;\n  END;",
                self.quote_literal(&ruin_core::table_copy::diverged_key(&link.table)),
                link.table.replace('\'', "''").replace('%', "%%")
            );
        }
        let body = format!("BEGIN\n  {body}\n  RETURN NULL;\nEND");
        let f = q(&sync.name);
        let execute = if self.supports(Feature::ExecuteFunction) { "FUNCTION" } else { "PROCEDURE" };
        let mut out = self.definer_function(&sync.name, &body, false, &sync.table, None, &[]);
        out.extend([
            self.only_ruin(&link.to),
            format!(
                "CREATE TRIGGER {f} AFTER INSERT OR UPDATE OR DELETE ON {} FOR EACH ROW EXECUTE {execute} {f}()",
                q(&sync.table)
            ),
        ]);
        out
    }

    /// A rebuild's swap (see `ruin_core::table_copy::Swap`), in one transaction whose first
    /// statement takes every lock it needs (so a timeout strikes before anything is done, and
    /// no writer slips in between the renames): the triggers of the direction ending dropped,
    /// the tables and their indexes renamed, the sequences carried on, foreign keys from other
    /// tables re-pointed (`NOT VALID`; validated after the commit), views reading the table
    /// rebound, privileges and the rest carried over, and the triggers of the other direction
    /// created. `ANALYZE` of the table moving in runs first, on its own.
    fn swap_tables(&self, swap: &ruin_core::table_copy::Swap) -> Result<Vec<Statement>> {
        let q = |c: &str| self.quote_ident(c);
        let lit = |c: &str| self.quote_literal(c);
        let (out_of, out_to) = swap.moving_out();
        let (out_of, out_to) = (out_of.to_string(), out_to.to_string());
        let incoming = swap.moving_in().to_string();
        let table = swap.table.clone();
        let brief = |t: &str| exclusive(t, Duration::Brief);
        let mut out = Vec::new();
        out.push(Statement::non_transactional(format!("ANALYZE {}", q(&incoming))).lock(Lock::table(
            &incoming,
            SHARE_UPDATE_EXCLUSIVE,
            Blocks::Nothing,
            Duration::Scan,
        )));
        // Every lock up front: the tables, the children (re-pointed), the views (rebound).
        let mut locked: Vec<(String, bool)> = vec![(out_of.clone(), false), (incoming.clone(), false)];
        for c in &swap.children {
            if !locked.iter().any(|(t, _)| *t == c.table) {
                locked.push((c.table.clone(), false));
            }
        }
        for v in &swap.views {
            locked.push((v.name.clone(), true));
        }
        let take: String = locked
            .iter()
            .map(|(name, view)| {
                if *view {
                    format!(
                        " SELECT oid, relowner INTO r FROM pg_class WHERE oid = to_regclass({})::oid; IF r.oid IS NOT \
                         NULL THEN BEGIN EXECUTE format('ALTER VIEW %s OWNER TO %I', r.oid::regclass, \
                         pg_get_userbyid(r.relowner)); EXCEPTION WHEN insufficient_privilege OR raise_exception THEN \
                         NULL; END; END IF;",
                        lit(&q(name))
                    )
                } else {
                    format!(" LOCK TABLE {} IN ACCESS EXCLUSIVE MODE;", q(name))
                }
            })
            .collect();
        out.push(
            Statement::from(qualify(&format!("DO $ruin$ DECLARE r record; BEGIN{take} END $ruin$")))
                .locks(locked.iter().map(|(t, _)| brief(t))),
        );
        for sync in &swap.drop_syncs {
            let f = q(&sync.name);
            out.push(
                Statement::from(format!("DROP TRIGGER IF EXISTS {f} ON {}", q(&out_of))).lock(brief(&out_of)),
            );
            out.push(Statement::from(format!("DROP FUNCTION IF EXISTS {f}()")));
        }
        out.push(Statement::from(self.rename_table(&out_of, &out_to)).lock(brief(&out_of)));
        out.push(Statement::from(self.rename_table(&incoming, &table)).lock(brief(&incoming)));
        // The primary keys' indexes: the one moving out frees its name for the one moving in.
        let prefix = if swap.back { "_ruin_copy_" } else { "_ruin_old_" };
        let pkey = |t: &str| {
            format!(
                "(SELECT i.relname FROM pg_constraint c JOIN pg_class i ON i.oid = c.conindid WHERE c.conrelid = \
                 {}::regclass::oid AND c.contype = 'p')",
                lit(&q(t))
            )
        };
        out.push(
            Statement::from(qualify(&format!(
                "DO $ruin$ DECLARE o text := {}; n text := {}; p text := {p}; BEGIN IF o IS NOT NULL THEN EXECUTE \
                 format('ALTER INDEX %I RENAME TO %I', o, CASE WHEN octet_length(p || o) <= 63 THEN p || o ELSE \
                 left(p || o, 54) || '_' || left(encode(sha256(convert_to(o, 'UTF8')), 'hex'), 8) END); IF n IS NOT \
                 NULL THEN EXECUTE format('ALTER INDEX %I RENAME TO %I', n, o); END IF; END IF; END $ruin$",
                pkey(&out_to),
                pkey(&table),
                p = lit(prefix)
            ))),
        );
        // Renaming an index locks the index only (SHARE UPDATE EXCLUSIVE), not its table.
        for change in swap.out_names.iter().chain(&swap.in_names) {
            out.push(Statement::from(format!("ALTER INDEX {} RENAME TO {}", q(&change.from), q(&change.to))));
        }
        // Sequences go on past the higher of the two: ids handed out and deleted aren't reused.
        for column in &swap.identities {
            let body = format!(
                "DECLARE s text := pg_get_serial_sequence({t}, {c}); o text := pg_get_serial_sequence({o}, {c}); m \
                 bigint; l bigint; BEGIN IF s IS NULL THEN RETURN; END IF; EXECUTE format('SELECT pg_catalog.max(%I) \
                 FROM %I', {c}, {tn}) INTO m; IF o IS NOT NULL THEN EXECUTE format('SELECT CASE WHEN is_called THEN \
                 last_value ELSE last_value OPERATOR(pg_catalog.-) 1 END FROM %s', o) INTO l; END IF; IF \
                 coalesce(greatest(m, l), 0) > 0 THEN PERFORM setval(s::regclass, greatest(m, l)); END IF; END",
                t = lit(&q(&table)),
                o = lit(&q(&out_to)),
                c = lit(column),
                tn = lit(&table),
            );
            let tag = dollar_tag(&body);
            out.push(Statement::from(qualify(&format!("DO {tag} {body} {tag}"))));
        }
        for key in &swap.drop_self_keys {
            let fk = key.display_name(&table);
            out.push(
                Statement::from(format!("ALTER TABLE {} DROP CONSTRAINT IF EXISTS {}", q(&out_to), q(&fk)))
                    .lock(brief(&out_to)),
            );
        }
        for child in &swap.children {
            let name = child.fk.display_name(&child.table);
            out.push(
                Statement::from(format!(
                    "ALTER TABLE {} DROP CONSTRAINT IF EXISTS {}",
                    q(&child.table),
                    q(&name)
                ))
                .lock(brief(&child.table))
                .lock(brief(&out_to).with_note("the key's triggers there go too")),
            );
            out.push(
                Statement::from(format!("{} NOT VALID", self.add_foreign_key(&child.table, &child.fk)))
                    .locks([
                        Lock::table(&child.table, SHARE_ROW_EXCLUSIVE, Blocks::Writes, Duration::Brief),
                        Lock::table(&table, SHARE_ROW_EXCLUSIVE, Blocks::Writes, Duration::Brief),
                    ]),
            );
        }
        for key in &swap.self_keys {
            out.push(
                Statement::from(format!("{} NOT VALID", self.add_foreign_key(&table, key)))
                    .lock(Lock::table(&table, SHARE_ROW_EXCLUSIVE, Blocks::Writes, Duration::Brief)),
            );
        }
        out.extend(self.swap_views(swap));
        out.push(
            Statement::from(self.carry_over(&out_to, &table)).lock(
                Lock::table(&table, SHARE_UPDATE_EXCLUSIVE, Blocks::Nothing, Duration::Brief)
                    .with_note("ACCESS EXCLUSIVE where it changes the owner or the replica identity"),
            ),
        );
        for sync in &swap.create_syncs {
            let mut sync = sync.clone();
            sync.table = table.clone();
            let mut parts = self.create_sync(&sync)?;
            let trigger = parts.pop().expect("a trigger");
            out.extend(parts.into_iter().map(Statement::from));
            out.push(Statement::from(trigger).lock(Lock::table(
                &table,
                SHARE_ROW_EXCLUSIVE,
                Blocks::Writes,
                Duration::Brief,
            )));
        }
        // `feature finish` labels the old table's drop from this record.
        if !swap.back {
            out.push(Statement::from(
                self.meta_upsert(&lit(&ruin_core::table_copy::feature_key(&table)), &lit(&swap.feature)),
            ));
        }
        Ok(out)
    }

    /// Views reading the swapped table, which bind to it rather than its name: each replaced in
    /// place (`CREATE OR REPLACE`, which keeps its privileges and owner) where its output keeps its
    /// types; otherwise dropped (outermost first) and created again (innermost first), their
    /// privileges, column privileges, owners and comments put back.
    fn swap_views(&self, swap: &ruin_core::table_copy::Swap) -> Vec<Statement> {
        let q = |c: &str| self.quote_ident(c);
        let lit = |c: &str| self.quote_literal(c);
        let brief = |t: &str| exclusive(t, Duration::Brief);
        let mut out = Vec::new();
        let recreated: Vec<&ruin_core::table_copy::SwapView> =
            swap.views.iter().filter(|v| v.recreate).collect();
        for v in swap.views.iter().filter(|v| !v.recreate) {
            out.push(
                Statement::from(format!(
                    "CREATE OR REPLACE VIEW {} AS {}",
                    q(&v.name),
                    v.sql.trim().trim_end_matches(';')
                ))
                .lock(brief(&v.name)),
            );
        }
        if recreated.is_empty() {
            return out;
        }
        let oids: Vec<String> = recreated.iter().map(|v| format!("{}::regclass", lit(&q(&v.name)))).collect();
        let oids = format!("ARRAY[{}]::oid[]", oids.join(", "));
        // Kept in temporary tables (`pg_temp.`, which is last on the search path: a table of that
        // name in another schema must not be read instead), by role and column name; the grants
        // put back are built from those with `%I`, the privilege checked against the known ones.
        let mut body = format!(
            "DECLARE r record; BEGIN CREATE TEMP TABLE pg_temp._ruin_view_acl ON COMMIT DROP AS SELECT c.relname::text \
             AS v, a.privilege_type AS p, a.is_grantable AS g, a.grantee AS who, NULL::text AS col FROM pg_class c, \
             aclexplode(c.relacl) a WHERE c.oid = ANY ({oids}) AND a.grantee <> c.relowner UNION ALL SELECT \
             c.relname::text, a.privilege_type, a.is_grantable, a.grantee, t.attname::text FROM pg_class c JOIN \
             pg_attribute t ON t.attrelid = c.oid, aclexplode(t.attacl) a WHERE c.oid = ANY ({oids}) AND t.attnum > \
             0; CREATE TEMP TABLE pg_temp._ruin_view_owner ON COMMIT DROP AS SELECT c.relname::text AS v, \
             pg_get_userbyid(c.relowner)::text AS o, obj_description(c.oid, 'pg_class') AS d FROM pg_class c WHERE \
             c.oid = ANY ({oids});"
        );
        for v in recreated.iter().rev() {
            body.push_str(&format!(" EXECUTE {};", lit(&format!("DROP VIEW {}", q(&v.name)))));
        }
        for v in &recreated {
            body.push_str(&format!(
                " EXECUTE {};",
                lit(&format!("CREATE VIEW {} AS {}", q(&v.name), v.sql.trim().trim_end_matches(';')))
            ));
        }
        body.push_str(
            " FOR r IN SELECT * FROM pg_temp._ruin_view_owner LOOP IF r.o <> CURRENT_USER THEN BEGIN EXECUTE \
             format('ALTER VIEW %I OWNER TO %I', r.v, r.o); EXCEPTION WHEN insufficient_privilege THEN NULL; END; END \
             IF; IF r.d IS NOT NULL THEN EXECUTE format('COMMENT ON VIEW %I IS %L', r.v, r.d); END IF; END LOOP; FOR \
             r IN SELECT * FROM pg_temp._ruin_view_acl LOOP {GRANT_BACK} END LOOP; DROP TABLE pg_temp._ruin_view_acl; \
             DROP TABLE pg_temp._ruin_view_owner; END",
        );
        let body = qualify(&body.replace("{GRANT_BACK}", &grant_back("%I", "r.v")));
        let tag = dollar_tag(&body);
        out.push(
            Statement::from(format!("DO {tag} {body} {tag}")).locks(recreated.iter().map(|v| brief(&v.name))),
        );
        out
    }

    /// Carries what the table moving out had over to the one moving in (`to`, by then under the
    /// table's name): its privileges (table- and column-level, any role's; the incoming one's own
    /// revoked first), its owner, comments on it and its columns, storage options, replica
    /// identity and per-column statistics targets.
    /// The table a copy trigger writes (the shadow, or after the swap the old table) left to
    /// ruin's role alone: refused (raising, so the swap's transaction rolls back) if it has any
    /// trigger or rule (ruin's own were dropped before; one carried over by the rename would run
    /// as ruin's role), then every other role's privileges revoked (column ones with them), and
    /// owned by ruin's role. The trigger runs as ruin's role, so a trigger another role could
    /// put on that table (with the TRIGGER privilege, or as its owner) would run as ruin's role
    /// too. Where ruin's role can't take it over, this fails (and the plan with it).
    fn only_ruin(&self, table: &str) -> String {
        let rc = format!("{}::regclass", self.quote_literal(&self.quote_ident(table)));
        let reg = format!("{rc}::oid");
        let who =
            "CASE WHEN a.grantee = 0::oid THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(a.grantee)) END";
        let body = format!(
            "DECLARE r record; BEGIN \
             SELECT string_agg(n, ', ') AS n INTO r FROM (SELECT 'trigger ' || tgname::text AS n FROM pg_trigger \
             WHERE tgrelid = {reg} AND NOT tgisinternal UNION ALL SELECT 'rule ' || rulename::text FROM pg_rewrite \
             WHERE ev_class = {reg}) x; IF r.n IS NOT NULL THEN RAISE EXCEPTION 'ruin: % has % ruin didn''t make: \
             the copy trigger writing it runs as ruin''s role, so it would run them as ruin''s role. Nothing was \
             changed; drop them (on the table, before it moves there) and set them up again after `feature \
             finish`', {rc}, r.n; END IF; \
             FOR r IN SELECT DISTINCT {who} AS who FROM pg_class c, aclexplode(c.relacl) a WHERE c.oid = {reg} AND \
             a.grantee <> c.relowner UNION SELECT DISTINCT {who} FROM pg_attribute t, aclexplode(t.attacl) a WHERE \
             t.attrelid = {reg} AND t.attnum > 0 LOOP EXECUTE format('REVOKE ALL ON %s FROM %s', {rc}, r.who); \
             END LOOP; \
             IF (SELECT relowner FROM pg_class WHERE oid = {reg}) <> (SELECT oid FROM pg_roles WHERE rolname = \
             CURRENT_USER) THEN BEGIN EXECUTE format('ALTER TABLE %s OWNER TO CURRENT_USER', {rc}); EXCEPTION WHEN \
             insufficient_privilege THEN RAISE EXCEPTION 'ruin: % is owned by role %, which ruin''s role can''t \
             take it from: its copy trigger runs as ruin''s role, so the owner could act as it through a trigger \
             on it. Make ruin''s role a member of that role, or rebuild as it', {rc}, (SELECT \
             pg_get_userbyid(relowner) FROM pg_class WHERE oid = {reg}); END; END IF; END"
        );
        let tag = dollar_tag(&body);
        qualify(&format!("DO {tag} {body} {tag}"))
    }

    fn carry_over(&self, from: &str, to: &str) -> String {
        let rc = |name: &str| format!("{}::regclass", self.quote_literal(&self.quote_ident(name)));
        // `src`/`dst` compare with `oid` columns; `dst_rc` names the table in the statements built.
        let (src, dst, dst_rc) = (format!("{}::oid", rc(from)), format!("{}::oid", rc(to)), rc(to));
        let who =
            "CASE WHEN a.grantee = 0::oid THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(a.grantee)) END";
        let body = format!(
            "DECLARE r record; o name; BEGIN \
             FOR r IN SELECT DISTINCT {who} AS who FROM pg_class c, aclexplode(c.relacl) a WHERE c.oid = {dst} AND \
             a.grantee <> c.relowner UNION SELECT DISTINCT {who} FROM pg_attribute t, aclexplode(t.attacl) a WHERE \
             t.attrelid = {dst} AND t.attnum > 0 LOOP EXECUTE format('REVOKE ALL ON %s FROM %s', {dst_rc}, r.who); \
             END LOOP; \
             FOR r IN SELECT a.privilege_type AS p, a.is_grantable AS g, a.grantee AS who, NULL::text AS col FROM \
             pg_class c, aclexplode(c.relacl) a WHERE c.oid = {src} AND a.grantee <> c.relowner UNION ALL SELECT \
             a.privilege_type, a.is_grantable, a.grantee, t.attname::text FROM pg_attribute t, \
             aclexplode(t.attacl) a WHERE t.attrelid = {src} AND t.attnum > 0 AND NOT t.attisdropped AND EXISTS \
             (SELECT 1 FROM pg_attribute n WHERE n.attrelid = {dst} AND n.attname = t.attname AND NOT \
             n.attisdropped) LOOP {grant} END LOOP; \
             SELECT pg_get_userbyid(relowner) INTO o FROM pg_class WHERE oid = {src}; IF o <> (SELECT \
             pg_get_userbyid(relowner) FROM pg_class WHERE oid = {dst}) THEN BEGIN EXECUTE format('ALTER TABLE %s \
             OWNER TO %I', {dst_rc}, o); EXCEPTION WHEN insufficient_privilege THEN EXECUTE format('GRANT ALL ON %s TO \
             %I', {dst_rc}, o); END; END IF; \
             EXECUTE format('COMMENT ON TABLE %s IS %L', {dst_rc}, obj_description({src}, 'pg_class')); \
             FOR r IN SELECT t.attname, col_description({src}, t.attnum::integer) AS d FROM pg_attribute t WHERE \
             t.attrelid = {src} AND t.attnum > 0 AND NOT t.attisdropped AND EXISTS (SELECT 1 FROM pg_attribute n \
             WHERE n.attrelid = {dst} AND n.attname = t.attname AND NOT n.attisdropped) LOOP EXECUTE format('COMMENT \
             ON COLUMN %s.%I IS %L', {dst_rc}, r.attname, r.d); END LOOP; \
             FOR r IN SELECT unnest(reloptions) AS opt FROM pg_class WHERE oid = {src} LOOP EXECUTE format('ALTER \
             TABLE %s SET (%s)', {dst_rc}, r.opt); END LOOP; \
             SELECT relreplident::text AS i INTO r FROM pg_class WHERE oid = {src}; \
             IF r.i = 'n' THEN EXECUTE format('ALTER TABLE %s REPLICA IDENTITY NOTHING', {dst_rc}); \
             ELSIF r.i = 'f' THEN EXECUTE format('ALTER TABLE %s REPLICA IDENTITY FULL', {dst_rc}); \
             ELSIF r.i = 'i' THEN FOR r IN SELECT regexp_replace(c.relname::text, '^_ruin_(old|copy)_', '') AS n \
             FROM pg_index x JOIN pg_class c ON c.oid = x.indexrelid WHERE x.indrelid = {src} AND x.indisreplident \
             LOOP IF EXISTS (SELECT 1 FROM pg_index x JOIN pg_class c ON c.oid = x.indexrelid WHERE x.indrelid = \
             {dst} AND c.relname::text = r.n) THEN EXECUTE format('ALTER TABLE %s REPLICA IDENTITY USING INDEX %I', \
             {dst_rc}, r.n); END IF; END LOOP; END IF; \
             FOR r IN SELECT t.attname, t.attstattarget::integer AS s FROM pg_attribute t WHERE t.attrelid = {src} \
             AND t.attnum > 0 AND NOT t.attisdropped AND coalesce(t.attstattarget::integer, -1) >= 0 AND EXISTS \
             (SELECT 1 FROM pg_attribute n WHERE n.attrelid = {dst} AND n.attname = t.attname AND NOT \
             n.attisdropped) LOOP EXECUTE format('ALTER TABLE %s ALTER COLUMN %I SET STATISTICS %s', {dst_rc}, \
             r.attname, r.s); END LOOP; \
             END",
            grant = grant_back("%s", &dst_rc)
        );
        let tag = dollar_tag(&body);
        qualify(&format!("DO {tag} {body} {tag}"))
    }

    /// What a rebuild's swap would not carry over, refused before it starts (and again before
    /// the swap): row-level security, triggers ruin doesn't manage, publication membership, and
    /// views in other schemas (which bind to the table, so would keep reading the old one).
    fn rebuild_checks(
        &self,
        table: &str,
        feature: &str,
        views: &[String],
        children: &[(String, String)],
        triggers: &[String],
    ) -> Vec<Statement> {
        let reg = format!("to_regclass({})::oid", self.quote_literal(&self.quote_ident(table)));
        let check = |sql: String, what: &str| Statement {
            sql: qualify(&sql),
            transactional: false,
            kind: StepKind::Check {
                expect: "0".into(),
                message: format!(
                    "table {table} has {what}, which the rebuild's swap (feature {feature}) would not carry over to \
                     the new table; remove it first (and set it up again after the swap)"
                ),
            },
            locks: Vec::new(),
        };
        vec![
            check(
                format!(
                    "SELECT count(*) FROM pg_class c WHERE c.oid = {reg} AND (c.relrowsecurity OR EXISTS (SELECT 1 \
                     FROM pg_policy p WHERE p.polrelid = c.oid))"
                ),
                "row-level security or policies",
            ),
            // Any trigger but ruin's own (by exact name): the swap would carry it to a table the
            // copy triggers write as ruin's role.
            Statement {
                sql: qualify(&format!(
                    "SELECT coalesce(string_agg(tgname::text, ', ' ORDER BY tgname), 'none') FROM pg_trigger WHERE \
                     tgrelid = {reg} AND NOT tgisinternal AND NOT (tgname::text = ANY ({}))",
                    self.text_array(triggers)
                )),
                transactional: false,
                kind: StepKind::Check {
                    expect: "none".into(),
                    message: format!(
                        "table {table} has triggers ruin doesn't manage: the rebuild's swap (feature {feature}) would \
                         carry them to a table its copy triggers write as ruin's role, which would run them as \
                         ruin's role. Drop them first, and set them up again after `feature finish`"
                    ),
                },
                locks: Vec::new(),
            },
            check(
                format!("SELECT count(*) FROM pg_publication_rel WHERE prrelid = {reg}"),
                "publication membership",
            ),
            // The reverse trigger records a divergence in `_ruin_meta` as ruin's role: no other
            // role may put a trigger on it.
            Statement {
                sql: qualify(
                    "SELECT coalesce((SELECT count(*) FROM pg_class c, aclexplode(c.relacl) a WHERE c.oid = \
                     to_regclass('_ruin_meta')::oid AND a.grantee <> c.relowner AND a.privilege_type = 'TRIGGER') + \
                     (SELECT count(*) FROM pg_trigger WHERE tgrelid = to_regclass('_ruin_meta')::oid AND NOT \
                     tgisinternal) + (SELECT count(*) FROM pg_class WHERE oid = to_regclass('_ruin_meta')::oid AND \
                     relowner <> (SELECT oid FROM pg_roles WHERE rolname = CURRENT_USER)), 0)",
                ),
                transactional: false,
                kind: StepKind::Check {
                    expect: "0".into(),
                    message: format!(
                        "_ruin_meta has triggers, belongs to another role, or another role may create triggers on it \
                         (TRIGGER): the rebuild's copy triggers (feature {feature}) write it as ruin's role, so such \
                         a trigger would run as ruin's role. Drop its triggers, revoke TRIGGER on it, and if ruin \
                         now runs as another role than the one that made it, `ALTER TABLE _ruin_meta OWNER TO \
                         <ruin's role>`"
                    ),
                },
                locks: Vec::new(),
            },
            check(
                format!(
                    "SELECT count(*) FROM pg_depend d JOIN pg_rewrite w ON w.oid = d.objid JOIN pg_class v ON v.oid \
                     = w.ev_class WHERE d.classid = 'pg_rewrite'::regclass::oid AND d.refobjid = {reg} AND v.oid <> \
                     d.refobjid AND (v.relnamespace <> current_schema()::regnamespace::oid OR v.relkind = 'm')"
                ),
                "views in other schemas, or materialized views, reading it",
            ),
            // Views (from `pg_depend`, whatever their SQL) and foreign keys on the table that the
            // swap wouldn't move: ones ruin ignores, or views whose SQL it can't read.
            Statement {
                sql: qualify(&format!(
                    "SELECT coalesce(string_agg(DISTINCT n, ', ' ORDER BY n), 'none') FROM (SELECT 'view ' || \
                     v.oid::regclass::text AS n FROM pg_depend d JOIN pg_rewrite w ON w.oid = d.objid JOIN pg_class v \
                     ON v.oid = w.ev_class WHERE d.classid = 'pg_rewrite'::regclass::oid AND d.refobjid = {reg} AND \
                     v.oid <> {reg} AND NOT (v.relnamespace = current_schema()::regnamespace::oid AND v.relname::text = \
                     ANY({})) UNION SELECT 'foreign key ' || c.conname::text || ' on ' || c.conrelid::regclass::text \
                     FROM pg_constraint c JOIN pg_class r ON r.oid = c.conrelid WHERE c.contype = 'f' AND c.confrelid = \
                     {reg} AND c.conrelid <> {reg} AND NOT (r.relnamespace = current_schema()::regnamespace::oid AND \
                     r.relname::text || '.' || c.conname::text = ANY({}))) x",
                    self.text_array(views),
                    self.text_array(&children.iter().map(|(t, k)| format!("{t}.{k}")).collect::<Vec<_>>())
                )),
                transactional: false,
                kind: StepKind::Check {
                    expect: "none".into(),
                    message: format!(
                        "objects ruin doesn't manage, or views whose SQL it can't read, depend on table {table}: the \
                         rebuild's swap (feature {feature}) would leave them on the old table, out of date. Drop \
                         them for the rebuild (and create them again after it), or for a view ruin manages, write \
                         its SQL so ruin can read which tables it uses"
                    ),
                },
                locks: Vec::new(),
            },
        ]
    }

    /// `ARRAY['a', 'b']::text[]`.
    fn text_array(&self, items: &[String]) -> String {
        let items: Vec<String> = items.iter().map(|i| self.quote_literal(i)).collect();
        format!("ARRAY[{}]::text[]", items.join(", "))
    }

    /// The function with `body` and the row trigger calling it, both named after the sync.
    fn trigger_function(&self, sync: &SyncTrigger, body: &str) -> Vec<String> {
        let q = |c: &str| self.quote_ident(c);
        let f = q(&sync.name);
        let execute = if self.supports(Feature::ExecuteFunction) { "FUNCTION" } else { "PROCEDURE" };
        let tag = dollar_tag(body);
        vec![
            format!(
                "CREATE OR REPLACE FUNCTION {f}() RETURNS trigger LANGUAGE plpgsql SET extra_float_digits = 3 AS \
                 {tag}\n{body}\n{tag}"
            ),
            format!(
                "CREATE TRIGGER {f} BEFORE INSERT OR UPDATE ON {} FOR EACH ROW EXECUTE {execute} {f}()",
                q(&sync.table)
            ),
        ]
    }

    pub fn new(version: Version) -> Result<Self> {
        if version < MIN_VERSION {
            return Err(Error::UnsupportedVersion {
                dialect: "postgres",
                version: version.to_string(),
                minimum: MIN_VERSION.to_string(),
            });
        }
        Ok(PostgresDialect { version, whole_transactions: false })
    }

    fn supports(&self, feature: Feature) -> bool {
        FEATURES.supports(feature, self.version)
    }

    /// Adds a check or foreign key (`clause`, named `name`) without scanning existing rows under
    /// the lock the `ADD` takes (`ACCESS EXCLUSIVE` for a check), then scans them with `VALIDATE
    /// CONSTRAINT`, whose lock lets writes through. The validation runs outside the plan's
    /// transaction: inside it, the `ADD`'s lock would be held through the scan.
    ///
    /// Rows that violate the constraint make the validation drop it again (a `NOT VALID`
    /// constraint still checks new writes, which the failed change must not leave behind), and
    /// the step after it fail the apply with `failure`. A validation that stops otherwise
    /// (cancelled, timed out) can leave the constraint `NOT VALID`; introspection treats that as
    /// absent, so the next plan drops it before adding it again.
    ///
    /// `references` is a foreign key's referenced table (`None` for a check), which the `ADD` and
    /// the validation lock too.
    fn add_validated_separately(
        &self,
        table: &str,
        name: &str,
        clause: &str,
        references: Option<&str>,
        failure: String,
    ) -> Vec<Statement> {
        let t = self.quote_ident(table);
        let n = self.quote_ident(name);
        let body = format!(
            "BEGIN ALTER TABLE {t} VALIDATE CONSTRAINT {n}; EXCEPTION WHEN check_violation OR \
             foreign_key_violation THEN ALTER TABLE {t} DROP CONSTRAINT {n}; END"
        );
        let tag = dollar_tag(&body);
        let add = match references {
            Some(parent) => vec![
                Lock::table(table, SHARE_ROW_EXCLUSIVE, Blocks::Writes, Duration::Brief),
                Lock::table(parent, SHARE_ROW_EXCLUSIVE, Blocks::Writes, Duration::Brief),
            ],
            None => vec![exclusive(table, Duration::Brief)],
        };
        let mut validate = vec![
            Lock::table(table, SHARE_UPDATE_EXCLUSIVE, Blocks::Nothing, Duration::Scan)
                .with_note("if rows fail, it drops the constraint again under ACCESS EXCLUSIVE, briefly"),
        ];
        if let Some(parent) = references {
            validate.push(Lock::table(parent, "ROW SHARE", Blocks::Nothing, Duration::Scan).during(table));
        }
        vec![
            Statement::from(format!("ALTER TABLE {t} DROP CONSTRAINT IF EXISTS {n}"))
                .lock(exclusive(table, Duration::Brief)),
            Statement::from(format!("ALTER TABLE {t} ADD {clause} NOT VALID")).locks(add),
            Statement::non_transactional(format!("DO {tag} {body} {tag}")).locks(validate),
            Statement {
                sql: qualify(&format!(
                    "SELECT count(*) FROM pg_constraint WHERE conrelid = {}::regclass::oid AND conname = {}",
                    self.quote_literal(&t),
                    self.quote_literal(name)
                )),
                transactional: false,
                kind: StepKind::Check { expect: "1".into(), message: failure },
                locks: Vec::new(),
            },
        ]
    }

    /// Builds the unique index a unique constraint or primary key is then made from (`ADD
    /// CONSTRAINT ... USING INDEX`), concurrently, so writes continue while it reads the table:
    /// as a concurrent `CreateIndex`, an INVALID index of the same name left by a failed build
    /// (duplicates) is dropped first.
    fn build_unique_index(&self, table: &str, name: &str, columns: &[String]) -> Vec<Statement> {
        let index = ruin_core::schema::Index::on_columns(name, columns.to_vec(), true);
        let create = LogicalOp::CreateIndex { table: table.into(), index, concurrently: true };
        // Index names are the schema's: the leftover dropped by name must be this table's.
        let elsewhere = Statement {
            sql: qualify(&format!(
                "SELECT count(*) FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid \
                 WHERE c.relname = {} AND c.relnamespace = current_schema()::regnamespace::oid \
                 AND i.indrelid <> {}::regclass::oid",
                self.quote_literal(name),
                self.quote_literal(&self.quote_ident(table))
            )),
            transactional: false,
            kind: StepKind::Check {
                expect: "0".into(),
                message: format!(
                    "{table}: an index named {name} exists on another table; rename one of them"
                ),
            },
            locks: Vec::new(),
        };
        std::iter::once(elsewhere).chain(self.lower_op(&create).expect("a concurrent build lowers")).collect()
    }

    /// This dialect, lowering `plan` (see `whole_transactions`).
    fn for_plan(&self, plan: &ruin_core::LogicalPlan) -> Self {
        PostgresDialect { whole_transactions: plan.keeps_transactions_whole(), ..*self }
    }

    /// Whether making a column NOT NULL goes through a validated check (see
    /// [`PostgresDialect::set_not_null_via_check`]): from 12, when nothing else about the column
    /// changes but its default (`tighten`, a `replaces` contract), and the plan removes nothing
    /// first. Otherwise the plain `SET NOT NULL` stays in the plan's transaction: the validation,
    /// outside it, would commit a dropped view (recreated later) or key gone before it, and for
    /// good if it failed.
    fn not_null_via_check(&self, from: &Column, to: &Column) -> bool {
        !self.whole_transactions
            && from.nullable
            && !to.nullable
            && self.supports(Feature::NotNullFromCheck)
            && *from == Column { nullable: true, default: from.default.clone(), ..to.clone() }
    }

    /// `SET NOT NULL` without scanning under `ACCESS EXCLUSIVE`: a `CHECK (c IS NOT NULL)` is
    /// added `NOT VALID` and validated without blocking writes (as
    /// [`PostgresDialect::add_validated_separately`] adds any check), then `SET NOT NULL` finds
    /// it and skips its scan (12+), and the check is dropped. NULLs make the validation drop the
    /// check and the apply fail. The check's name is ruin's own (`<table>_<column>__ruin_not_null`):
    /// one left by an apply stopped after the validation shows as a check to drop, and the next
    /// apply drops it before anything else.
    fn set_not_null_via_check(&self, table: &str, col: &str) -> Vec<Statement> {
        let name = fit_identifier(&format!("{table}_{col}"), NOT_NULL_CHECK_SUFFIX);
        let check = Check { name: name.clone(), expr: format!("{} IS NOT NULL", self.quote_ident(col)) };
        let failure = format!(
            "{table}.{col} holds NULLs, so it was not made NOT NULL. Fill them (or keep the column nullable) and \
             apply again"
        );
        let mut out = self.add_validated_separately(table, &name, &self.check_clause(&check), None, failure);
        out.push(
            Statement::from(self.set_column_nullable(table, col, false))
                .lock(exclusive(table, Duration::Brief).with_note("no scan: the validated check proves it")),
        );
        out.push(Statement::from(self.drop_check(table, &check)).lock(exclusive(table, Duration::Brief)));
        out
    }

    /// Every change to one column, ordered so each statement can succeed:
    ///
    /// - Removing identity also drops the default: a `serial` column reads as identity, and its
    ///   `nextval()` default is what makes it one.
    /// - A default typed for the old type blocks `ALTER TYPE` (`default for column cannot be cast
    ///   automatically`), so it is dropped first and the new one set afterwards.
    /// - Enums convert through text: there is no cast between two enum types.
    /// - A new identity starts after the largest existing value, not at 1.
    fn alter_column_all(&self, table: &str, from: &Column, to: &Column) -> Vec<Statement> {
        let col = &to.name;
        let q = self.quote_ident(col);
        let mut out = Vec::new();
        let brief = |sql: String| Statement::from(sql).lock(exclusive(table, Duration::Brief));
        let retype = !self.types_equivalent(&from.ty, &to.ty);
        let mut default_cleared = false;
        // A stored generated column turning plain keeps its values (13+).
        if from.generated.is_some() && to.generated.is_none() {
            out.push(brief(self.drop_column_expression(table, col)));
        }
        if from.identity && !to.identity {
            out.push(brief(format!("{} DROP IDENTITY IF EXISTS", self.alter_column(table, col))));
            out.push(brief(self.set_column_default(table, col, None)));
            default_cleared = true;
        }
        if retype {
            if from.default.is_some() && !default_cleared {
                out.push(brief(self.set_column_default(table, col, None)));
                default_cleared = true;
            }
            let ty = self.render_type(&to.ty);
            let via_text = matches!(from.ty, LogicalType::Enum { .. }) && !matches!(to.ty, LogicalType::Text);
            let value = if via_text { format!("{q}::text") } else { q.clone() };
            let duration =
                if binary_coercible(&from.ty, &to.ty) { Duration::Brief } else { Duration::Rewrite };
            out.push(
                Statement::from(format!("{} TYPE {ty} USING {value}::{ty}", self.alter_column(table, col)))
                    .lock(exclusive(table, duration)),
            );
        }
        let set_default = if default_cleared { to.default.is_some() } else { from.default != to.default };
        if set_default {
            out.push(brief(self.set_column_default(table, col, to.default.as_deref())));
        }
        if from.nullable != to.nullable {
            if self.not_null_via_check(from, to) {
                out.extend(self.set_not_null_via_check(table, col));
            } else {
                // Setting NOT NULL scans the table for NULLs under its lock.
                let duration = if to.nullable { Duration::Brief } else { Duration::Scan };
                out.push(
                    Statement::from(self.set_column_nullable(table, col, to.nullable))
                        .lock(exclusive(table, duration)),
                );
            }
        }
        if !from.identity && to.identity {
            out.push(brief(format!("{} ADD {}", self.alter_column(table, col), self.identity_clause())));
            // `setval(seq, max + 1, false)`: the next value handed out is one past the largest.
            out.push(
                Statement::from(format!(
                    "SELECT pg_catalog.setval(pg_catalog.pg_get_serial_sequence({}, {})::pg_catalog.regclass, \
                     coalesce(pg_catalog.max({q}), 0) OPERATOR(pg_catalog.+) 1, false) FROM {}",
                    self.quote_literal(&self.quote_ident(table)),
                    self.quote_literal(col),
                    self.quote_ident(table)
                ))
                .lock(Lock::table(table, "ACCESS SHARE", Blocks::Nothing, Duration::Scan)),
            );
        }
        out
    }
}

impl Default for PostgresDialect {
    fn default() -> Self {
        PostgresDialect { version: LATEST_VERSION, whole_transactions: false }
    }
}

impl SqlWriter for PostgresDialect {
    /// The view, a copy of every privilege on its table (table- and column-level, any role's: the
    /// old app's role keeps its access), and a comment saying what it is. It runs as its owner
    /// (`security_invoker` off), so the copied privileges suffice.
    fn create_compat_view(&self, view: &ruin_core::View) -> Vec<String> {
        let mut out = vec![self.create_view(view)];
        out.extend(self.compat_extras(view));
        out
    }

    fn replace_compat_view(&self, view: &ruin_core::View) -> Vec<String> {
        let mut out = self.replace_view(view);
        out.extend(self.compat_extras(view));
        out
    }

    /// Converted to the column's type (text for a length-limited one: a cast to it would cut
    /// longer values short, where storing them fails), under the type's default collation, which
    /// a new column has: an expression keeps its source column's, which may be nondeterministic.
    fn key_value(&self, expr: &str, target: &Column) -> String {
        match &target.ty {
            LogicalType::Text | LogicalType::Varchar { .. } | LogicalType::Char { .. } => {
                format!("CAST(({expr}) AS text) COLLATE \"default\"")
            }
            // An enum compares by its labels; the type may not exist yet (created in this plan).
            LogicalType::Enum { .. } => format!("CAST(({expr}) AS text)"),
            ty => format!("CAST(({expr}) AS {})", self.render_type(ty)),
        }
    }

    /// `timestamptz` is reported in the session's time zone; epoch seconds are not.
    fn read_value(&self, expr: &str, ty: &LogicalType) -> String {
        match ty {
            LogicalType::Timestamp { tz: true } => format!("extract(epoch from {expr})"),
            _ => expr.to_string(),
        }
    }

    fn render_type(&self, ty: &LogicalType) -> String {
        match ty {
            LogicalType::Int { bits: 16 } => "smallint".into(),
            LogicalType::Int { bits: 64 } => "bigint".into(),
            LogicalType::Int { .. } => "integer".into(),
            LogicalType::Float { bits: 32 } => "real".into(),
            LogicalType::Float { .. } => "double precision".into(),
            LogicalType::Decimal { precision: Some(p), scale: Some(s) } => format!("numeric({p}, {s})"),
            LogicalType::Decimal { precision: Some(p), scale: None } => format!("numeric({p})"),
            LogicalType::Decimal { .. } => "numeric".into(),
            LogicalType::Varchar { len: Some(n) } => format!("varchar({n})"),
            LogicalType::Varchar { len: None } => "varchar".into(),
            LogicalType::Char { len: Some(n) } => format!("char({n})"),
            LogicalType::Char { len: None } => "char".into(),
            LogicalType::Text => "text".into(),
            LogicalType::Bool => "boolean".into(),
            LogicalType::Bytes => "bytea".into(),
            LogicalType::Date => "date".into(),
            LogicalType::Time => "time".into(),
            LogicalType::Timestamp { tz: false } => "timestamp".into(),
            LogicalType::Timestamp { tz: true } => "timestamptz".into(),
            LogicalType::Uuid => "uuid".into(),
            LogicalType::Json => "json".into(),
            LogicalType::Enum { name } => self.quote_ident(name),
            LogicalType::Native(s) => s.clone(),
        }
    }

    /// The physical row address, for batching tables without a primary key.
    fn row_locator(&self) -> Option<&'static str> {
        Some("ctid")
    }

    fn hex_read(&self, expr: &str) -> String {
        format!("encode({expr}, 'hex')")
    }

    fn hex_literal(&self, hex: &str) -> String {
        format!("'\\x{hex}'::bytea")
    }

    /// The planner's estimate (-1, or 0, before the table is first vacuumed or analyzed).
    /// The batch and its cursor in one statement, so one transaction.
    fn unordered_columns(&self, table: &str, columns: &[String]) -> Option<String> {
        // A domain by its base type; an enum by `anyenum`'s; any other type by its own default
        // btree class in `pg_catalog`, or one it coerces to as it is (`varchar` to `text`'s) where
        // it has no default btree class of its own elsewhere (`citext` has).
        Some(qualify(&format!(
            "SELECT coalesce(string_agg(a.attname::text || ' (' || format_type(a.atttypid, a.atttypmod) || ')', \
             ', '), 'none') FROM pg_attribute a JOIN pg_type ty ON ty.oid = a.atttypid JOIN pg_type bt ON bt.oid = \
             CASE WHEN ty.typtype = 'd' THEN ty.typbasetype ELSE ty.oid END WHERE a.attrelid = to_regclass({})::oid \
             AND a.attname::text = ANY({}) AND NOT (bt.typtype = 'e' OR (NOT EXISTS (SELECT 1 FROM pg_opclass oc \
             JOIN pg_am am ON am.oid = oc.opcmethod WHERE am.amname = 'btree' AND oc.opcdefault AND oc.opcintype = \
             bt.oid AND oc.opcnamespace <> 'pg_catalog'::regnamespace::oid) AND EXISTS (SELECT 1 FROM pg_opclass oc \
             JOIN pg_am am ON am.oid = oc.opcmethod WHERE am.amname = 'btree' AND oc.opcdefault AND oc.opcnamespace \
             = 'pg_catalog'::regnamespace::oid AND (oc.opcintype = bt.oid OR EXISTS (SELECT 1 FROM pg_cast c WHERE \
             c.castsource = bt.oid AND c.casttarget = oc.opcintype AND c.castmethod = 'b')))))",
            self.quote_literal(&self.quote_ident(table)),
            self.text_array(columns)
        )))
    }

    fn foreign_owner(&self, table: &str) -> Option<String> {
        Some(qualify(&format!(
            "SELECT count(*) FROM pg_class WHERE oid = to_regclass({})::oid AND relowner <> (SELECT oid FROM pg_roles \
             WHERE rolname = CURRENT_USER)",
            self.quote_literal(&self.quote_ident(table))
        )))
    }

    fn foreign_triggers(&self, table: &str, allowed: &[String]) -> String {
        let reg = format!("to_regclass({})::oid", self.quote_literal(&self.quote_ident(table)));
        qualify(&format!(
            "SELECT (SELECT count(*) FROM pg_trigger WHERE tgrelid = {reg} AND NOT tgisinternal AND NOT (tgname::text \
             = ANY ({}))) + (SELECT count(*) FROM pg_rewrite WHERE ev_class = {reg})",
            self.text_array(allowed)
        ))
    }

    fn catalog_operators(&self) -> Option<&'static str> {
        Some("pg_catalog")
    }

    fn copy_cursor_in_batch(&self) -> bool {
        true
    }

    /// A rebuild's batch: rows read in share mode in a CTE, inserted unless the shadow has the
    /// old key already (the triggers wrote it); identity columns take the values given.
    fn copy_insert(&self, copy: &ruin_core::table_copy::TableCopy, gaps: bool) -> String {
        let q = |c: &str| self.quote_ident(c);
        let cols = self.quote_list(&copy.columns);
        let src: Vec<String> = copy.columns.iter().map(|c| format!("_s.{}", q(c))).collect();
        let keys: Vec<String> = copy.key.iter().map(|k| k.name.clone()).collect();
        let missing = if gaps {
            let matched: Vec<String> = copy
                .key
                .iter()
                .map(|k| format!("_c.{0} OPERATOR(pg_catalog.=) _s.{0}", q(&k.name)))
                .collect();
            format!("NOT EXISTS (SELECT 1 FROM {} AS _c WHERE {})", q(&copy.shadow), matched.join(" AND "))
        } else {
            "TRUE".to_string()
        };
        format!(
            "WITH _src AS (SELECT {} FROM {} AS _s WHERE {missing}{} FOR SHARE) INSERT INTO {} ({cols}) OVERRIDING \
             SYSTEM VALUE SELECT {cols} FROM _src ON CONFLICT ({}) DO NOTHING",
            src.join(", "),
            q(&copy.table),
            ruin_core::physical::RANGE_MARK,
            q(&copy.shadow),
            self.quote_list(&keys)
        )
    }

    fn estimate_rows(&self, table: &str) -> Option<String> {
        // A literal, not a parameter: to_regclass takes `cstring` on older servers.
        Some(qualify(&format!(
            "SELECT reltuples::bigint FROM pg_class WHERE oid = to_regclass({})::oid",
            self.quote_literal(&self.quote_ident(table))
        )))
    }

    /// Postgres needs an explicit cast when there is no implicit one (e.g. `text` → `integer`).
    fn alter_column_type(&self, table: &str, col: &Column) -> String {
        let ty = self.render_type(&col.ty);
        format!(
            "{} TYPE {ty} USING {}::{ty}",
            self.alter_column(table, &col.name),
            self.quote_ident(&col.name)
        )
    }
}

impl Dialect for PostgresDialect {
    /// `CREATE OR REPLACE VIEW` refuses a column whose type, typmod or collation changes, so a
    /// derived stand-in is cast to the declared type of the column it stands in for, with its
    /// collation.
    fn view_cast(&self, expr: &str, ty: &LogicalType, collation: Option<&str>) -> Option<String> {
        Some(ruin_core::views::collated_cast(expr, &self.render_type(ty), ty, collation))
    }

    fn view_cast_required(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        "postgres"
    }

    fn version(&self) -> Version {
        self.version
    }

    /// Index names, unique constraints included (they are indexes), share the schema-wide
    /// namespace of tables and views (`pg_class`); identifiers past 63 bytes are truncated.
    fn rules(&self) -> ruin_core::validate::Rules {
        ruin_core::validate::Rules {
            max_identifier_bytes: Some(63),
            index_names_schema_wide: true,
            unique_names_schema_wide: true,
            ..Default::default()
        }
    }

    /// `DROP EXPRESSION` (13+) turns a stored generated column plain, keeping its values; not a
    /// virtual one.
    fn keeps_values_turning_plain(&self, column: &Column) -> bool {
        column.is_stored_generated() && self.supports(Feature::DropExpression)
    }

    /// Generated columns need 12, virtual ones 18.
    fn validate_schema(&self, schema: &Schema) -> Result<()> {
        for table in schema.tables.values() {
            for col in table.columns.values() {
                let Some(g) = &col.generated else { continue };
                let (feature, what, since) = if g.stored {
                    (Feature::GeneratedColumns, "generated columns", 12)
                } else {
                    (Feature::VirtualGeneratedColumns, "virtual generated columns", 18)
                };
                if !self.supports(feature) {
                    let hint =
                        if g.stored { "" } else { " (a stored one works from 12: drop `virtual = true`)" };
                    return Err(Error::Schema(format!(
                        "{}.{}: {what} need Postgres {since} or later (this is {}){hint}",
                        table.name, col.name, self.version
                    )));
                }
                // "cannot use generated column ... in column generation expression"
                let reads = ruin_core::views::referenced_columns(&g.expr);
                if let Some(other) = table
                    .columns
                    .values()
                    .find(|c| c.is_generated() && c.name != col.name && reads.iter().any(|r| r == &c.name))
                {
                    return Err(Error::Schema(format!(
                        "{}.{}: reads generated column {}; Postgres doesn't allow a generated column to read another \
                         (repeat its expression instead)",
                        table.name, col.name, other.name
                    )));
                }
            }
            virtual_columns_unused(schema, table)?;
        }
        Ok(())
    }

    /// Everything but prefix lengths; `INCLUDE` from 11, `NULLS NOT DISTINCT` from 15. Only
    /// b-trees enforce uniqueness.
    fn index_support(&self) -> ruin_core::indexes::IndexSupport {
        use ruin_core::IndexMethod::*;
        ruin_core::indexes::IndexSupport {
            expressions: true,
            predicate: true,
            desc: true,
            nulls: true,
            include: self.version >= Version::new(11, 0, 0),
            methods: &[BTree, Hash, Gin, Gist, Brin, SpGist],
            unique_methods: &[BTree],
            opclass: true,
            collation: true,
            prefix: false,
            nulls_not_distinct: self.version >= Version::new(15, 0, 0),
        }
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            transactional_ddl: true,
            concurrent_index: true,
            native_enums: true,
            rename_rewrites_checks: true,
            rename_constraint: true,
            validate_constraints_separately: true,
            locks_up_front: true,
            roles: true,
            grants_follow_objects: true,
        }
    }

    /// Only an exact `name` or `name(args)` maps to a neutral type, and only with the arguments
    /// that type carries. Anything else (arrays, `timestamp(3)`, `time with time zone`, ...) stays
    /// `native(...)` verbatim, so nothing is silently dropped.
    fn parse_native_type(&self, native: &str) -> LogicalType {
        let native = native.trim();
        let neutral = || {
            let (base, args) = split_type_name(native);
            let open = native.find('(');
            // Nothing may follow the closing parenthesis (`[]`, `with time zone`, ...).
            if open.is_some_and(|_| !native.ends_with(')')) || base.contains(['[', ')']) {
                return None;
            }
            let written = open.map_or(0, |o| native[o + 1..native.len() - 1].split(',').count());
            if args.len() != written {
                return None;
            }
            let family = lookup_alias(ALIASES, &base)?;
            let max_args = match family {
                Family::Decimal => 2,
                Family::Varchar | Family::Char => 1,
                _ => 0,
            };
            (args.len() <= max_args).then(|| family.with_args(&args))
        };
        neutral().unwrap_or_else(|| LogicalType::Native(native.to_string()))
    }

    /// Native types are compared in `format_type`'s spelling, so `native("timestamptz(0)")` or
    /// `native("int[]")` in a schema file matches what the catalog reports.
    fn types_equivalent(&self, a: &LogicalType, b: &LogicalType) -> bool {
        let canonical = |t: &LogicalType| match t {
            LogicalType::Native(s) => match self.parse_native_type(&canonical_native(s)) {
                LogicalType::Native(s) => LogicalType::Native(s.to_ascii_lowercase()),
                neutral => neutral,
            },
            other => other.clone(),
        };
        canonical(a) == canonical(b)
    }

    /// `pg_get_expr` reports defaults with casts and lower-case keywords (`'draft'::text`,
    /// `'5'::bigint`, `true`); reduce both sides to the plain literal.
    fn normalize_default(&self, expr: &str) -> String {
        let mut s = strip_wrapping_parens(expr.trim());
        if let Some(lit) = quoted_literal_prefix(s)
            && s[lit.len()..].starts_with("::")
        {
            s = lit;
        }
        if let Some(inner) = s.strip_prefix('\'').and_then(|r| r.strip_suffix('\''))
            && inner.parse::<f64>().is_ok()
        {
            s = inner;
        }
        let upper = s.to_ascii_uppercase();
        match upper.as_str() {
            "TRUE" | "FALSE" | "NULL" | "CURRENT_TIMESTAMP" | "CURRENT_DATE" | "CURRENT_TIME"
            | "LOCALTIMESTAMP" | "LOCALTIME" => upper,
            _ => s.to_string(),
        }
    }

    fn supports_in_place(&self, op: &LogicalOp, _current: &Schema) -> bool {
        !matches!(op, LogicalOp::RebuildTable { .. })
    }

    /// As the default, knowing whether the plan removes anything (see `whole_transactions`).
    fn lower(&self, plan: &ruin_core::LogicalPlan) -> Result<ruin_core::PhysicalPlan> {
        ruin_core::dialect::lower_plan(&self.for_plan(plan), plan)
    }

    fn explain_lowering_in(&self, op: &LogicalOp, plan: &ruin_core::LogicalPlan) -> Option<String> {
        self.for_plan(plan).explain_lowering(op)
    }

    fn lower_op(&self, op: &LogicalOp) -> Result<Vec<Statement>> {
        match op {
            // The view runs as its owner, so row-level security on the table would check the
            // owner, not the caller: refused (see docs/design/table-replaces.md).
            LogicalOp::RenameToView { from, to, view, .. } => {
                let mut out = vec![self.rls_check(from)];
                let rename = LogicalOp::RenameTable { from: from.clone(), to: to.clone() };
                out.push(Statement::from(self.rename_table(from, to)).locks(self.locks(&rename)));
                out.extend(self.compat_statements(view, false));
                Ok(out)
            }
            // Made again on its own (back from contract): checked as at expand.
            LogicalOp::CreateView { view: v @ ruin_core::View { compat: Some(c), .. } } => {
                let mut out = vec![self.rls_check(&c.table)];
                out.extend(self.compat_statements(v, false));
                Ok(out)
            }
            LogicalOp::ReplaceView { to, .. } if to.compat.is_some() => Ok(self.compat_statements(to, true)),
            LogicalOp::SwapTables { swap } => self.swap_tables(swap),
            LogicalOp::CheckRebuild {
                table,
                feature,
                check: ruin_core::table_copy::RebuildCheck::Carried { views, children, triggers },
            } => Ok(self.rebuild_checks(table, feature, views, children, triggers)),
            // After the swap commits: each key re-pointed `NOT VALID` checked, letting writes
            // through. Every row of the new table was a row of the old one, so it holds; should it
            // not, the key stays `NOT VALID` (still checking new writes) and the apply fails.
            LogicalOp::ValidateForeignKeys { keys, .. } => Ok(keys
                .iter()
                .map(|(table, key)| {
                    Statement::non_transactional(format!(
                        "ALTER TABLE {} VALIDATE CONSTRAINT {}",
                        self.quote_ident(table),
                        self.quote_ident(key)
                    ))
                    .lock(Lock::table(
                        table,
                        SHARE_UPDATE_EXCLUSIVE,
                        Blocks::Nothing,
                        Duration::Scan,
                    ))
                })
                .collect()),
            LogicalOp::AlterColumn { table, from, to } => Ok(self.alter_column_all(table, from, to)),
            // The primary key keeps the name it was created with (renamed tables, adopted
            // databases, names Postgres truncated), so look it up rather than assume
            // `<table>_pkey`.
            LogicalOp::SetPrimaryKey { table, from, to, concurrently } => {
                let mut out = Vec::new();
                // The new key's index is built first, beside the old key, under a name of ruin's
                // own; `USING INDEX` renames it to the key's.
                let built = match to {
                    Some(pk) if *concurrently => {
                        let index = fit_identifier(table, PKEY_INDEX_SUFFIX);
                        out.extend(self.build_unique_index(table, &index, &pk.columns));
                        Some(index)
                    }
                    _ => None,
                };
                if from.is_some() {
                    let body = format!(
                        "BEGIN EXECUTE (SELECT format('ALTER TABLE %I DROP CONSTRAINT %I', {}::text, conname) \
                         FROM pg_constraint WHERE conrelid = {}::regclass::oid AND contype = 'p'); END",
                        self.quote_literal(table),
                        self.quote_literal(&self.quote_ident(table))
                    );
                    let tag = dollar_tag(&body);
                    out.push(
                        Statement::from(qualify(&format!("DO {tag} {body} {tag}")))
                            .lock(exclusive(table, Duration::Brief)),
                    );
                }
                match (to, built) {
                    (Some(_), Some(index)) => out.push(
                        Statement::from(format!(
                            "ALTER TABLE {} ADD CONSTRAINT {} PRIMARY KEY USING INDEX {}",
                            self.quote_ident(table),
                            self.quote_ident(&fit_identifier(table, "_pkey")),
                            self.quote_ident(&index)
                        ))
                        .lock(exclusive(table, Duration::Brief)),
                    ),
                    (Some(pk), None) => {
                        let add = LogicalOp::SetPrimaryKey {
                            table: table.clone(),
                            from: None,
                            to: Some(pk.clone()),
                            concurrently: false,
                        };
                        out.push(
                            Statement::from(self.add_primary_key(table, &pk.columns)).locks(self.locks(&add)),
                        );
                    }
                    (None, _) => {}
                }
                Ok(out)
            }
            LogicalOp::AddUnique { table, unique, concurrently: true } => {
                let mut out = self.build_unique_index(table, &unique.name, &unique.columns);
                let name = self.quote_ident(&unique.name);
                out.push(
                    Statement::from(format!(
                        "ALTER TABLE {} ADD CONSTRAINT {name} UNIQUE USING INDEX {name}",
                        self.quote_ident(table)
                    ))
                    .lock(exclusive(table, Duration::Brief)),
                );
                Ok(out)
            }
            // ADD VALUE cannot be used by later statements in the same transaction (and before 12
            // could not run in one at all), so it runs on its own.
            LogicalOp::AddEnumValue { name, value, after, before } => {
                let position = match (after, before) {
                    (Some(prev), _) => format!(" AFTER {}", self.quote_literal(prev)),
                    (None, Some(next)) => format!(" BEFORE {}", self.quote_literal(next)),
                    (None, None) => String::new(),
                };
                let sql = format!(
                    "ALTER TYPE {} ADD VALUE {}{position}",
                    self.quote_ident(name),
                    self.quote_literal(value)
                );
                Ok(vec![Statement::non_transactional(sql)])
            }
            // In place (10+): rows, defaults and checks holding the value hold the new name.
            LogicalOp::RenameEnumValue { name, from, to } => Ok(vec![Statement::from(format!(
                "ALTER TYPE {} RENAME VALUE {} TO {}",
                self.quote_ident(name),
                self.quote_literal(from),
                self.quote_literal(to)
            ))]),
            LogicalOp::RecreateEnum { from, to, columns } => {
                let old = fit_identifier(&to.name, "__ruin_old");
                let mut sql = vec![
                    Statement::from(format!(
                        "ALTER TYPE {} RENAME TO {}",
                        self.quote_ident(&from.name),
                        self.quote_ident(&old)
                    )),
                    Statement::from(self.create_enum(to)),
                ];
                let ty = self.quote_ident(&to.name);
                for c in columns {
                    let brief = |sql: String| Statement::from(sql).lock(exclusive(&c.table, Duration::Brief));
                    // Typed defaults block the conversion; drop and restore them around it.
                    sql.push(brief(self.set_column_default(&c.table, &c.column, None)));
                    sql.push(
                        Statement::from(format!(
                            "{} TYPE {ty} USING {}::text::{ty}",
                            self.alter_column(&c.table, &c.column),
                            self.quote_ident(&c.column)
                        ))
                        .lock(exclusive(&c.table, Duration::Rewrite)),
                    );
                    if let Some(d) = &c.default {
                        sql.push(brief(self.set_column_default(&c.table, &c.column, Some(d))));
                    }
                }
                sql.push(Statement::from(format!("DROP TYPE {}", self.quote_ident(&old))));
                Ok(sql)
            }
            // Concurrent builds can't run in a transaction. A failed one leaves an INVALID index of
            // the same name behind (introspection ignores those), so clear any leftover first.
            LogicalOp::CreateIndex { table, index, concurrently: true } => {
                let name = self.quote_ident(&index.name);
                let create = self.create_index(table, index).replacen("INDEX", "INDEX CONCURRENTLY", 1);
                let drop =
                    LogicalOp::DropIndex { table: table.clone(), index: index.clone(), concurrently: true };
                Ok(vec![
                    Statement::non_transactional(format!("DROP INDEX CONCURRENTLY IF EXISTS {name}"))
                        .locks(self.locks(&drop)),
                    Statement::non_transactional(create).locks(self.locks(op)),
                ])
            }
            LogicalOp::DropIndex { index, concurrently: true, .. } => Ok(vec![
                Statement::non_transactional(format!(
                    "DROP INDEX CONCURRENTLY {}",
                    self.quote_ident(&index.name)
                ))
                .locks(self.locks(op)),
            ]),
            LogicalOp::AddCheck { table, check, validate_separately: true } => {
                let failure = format!(
                    "{table}: existing rows violate check {}, so it was not added. Fix those rows (or the check) \
                     and apply again",
                    check.name
                );
                Ok(self.add_validated_separately(
                    table,
                    &check.name,
                    &self.check_clause(check),
                    None,
                    failure,
                ))
            }
            LogicalOp::AddForeignKey { table, fk, validate_separately: true } => {
                let name = fk.display_name(table);
                let failure = format!(
                    "{table}: existing rows violate foreign key {name} ({}) -> {}, so it was not added. Fix those \
                     rows and apply again",
                    fk.columns.join(", "),
                    fk.ref_table
                );
                let clause = self.foreign_key_clause(table, fk);
                Ok(self.add_validated_separately(table, &name, &clause, Some(&fk.ref_table), failure))
            }
            // The new expression goes in under a temporary name and is validated before the old
            // check is dropped and the new one renamed (one transaction), so the table is always
            // covered by a validated check. A failed validation leaves the old check in place.
            LogicalOp::ReplaceCheck { table, from, to, validate_separately: true, .. } => {
                let temp = fit_identifier(&to.name, "__ruin_new");
                let clause = self.check_clause(&Check { name: temp.clone(), expr: to.expr.clone() });
                let failure = format!(
                    "{table}: existing rows violate the new expression of check {}; the old one is still in \
                     place. Fix those rows (or the check) and apply again",
                    to.name
                );
                let mut out = self.add_validated_separately(table, &temp, &clause, None, failure);
                out.push(
                    Statement::from(self.drop_check(table, from)).lock(exclusive(table, Duration::Brief)),
                );
                out.push(
                    Statement::from(format!(
                        "ALTER TABLE {} RENAME CONSTRAINT {} TO {}",
                        self.quote_ident(table),
                        self.quote_ident(&temp),
                        self.quote_ident(&to.name)
                    ))
                    .lock(exclusive(table, Duration::Brief)),
                );
                Ok(out)
            }
            // The function locks no table; the trigger does.
            LogicalOp::CreateSync { sync } => {
                let mut parts = self.create_sync(sync)?;
                let trigger = parts.pop().expect("a trigger");
                let mut out: Vec<Statement> = parts.into_iter().map(Statement::from).collect();
                out.push(Statement::from(trigger).locks(self.locks(op)));
                Ok(out)
            }
            LogicalOp::DropSync { sync } => {
                let f = self.quote_ident(&sync.name);
                Ok(vec![
                    Statement::from(format!(
                        "DROP TRIGGER IF EXISTS {f} ON {}",
                        self.quote_ident(&sync.table)
                    ))
                    .locks(self.locks(op)),
                    Statement::from(format!("DROP FUNCTION IF EXISTS {f}()")),
                ])
            }
            _ => lower_standard(self, op),
        }
    }

    /// `pg_input_is_valid` (16+) tests a value's text against a type's input function without
    /// raising. That is exactly the conversion `USING col::type` does from a string type (and
    /// from an enum, which converts through text), and gives the same answer for integers and
    /// decimals to a narrower integer or decimal (their text is a valid literal of the target).
    /// Other conversions (`bool` to `int`, say) are casts of their own, not reparsing.
    fn cast_fails(&self, column: &str, from: &LogicalType, to: &LogicalType) -> Option<String> {
        use LogicalType as T;
        if !self.supports(Feature::InputIsValid) {
            return None;
        }
        let stringly = matches!(from, T::Text | T::Varchar { .. } | T::Char { .. } | T::Enum { .. });
        let numeric = matches!(from, T::Int { .. } | T::Decimal { .. })
            && matches!(to, T::Int { .. } | T::Decimal { .. });
        let target = matches!(
            to,
            T::Int { .. }
                | T::Float { .. }
                | T::Decimal { .. }
                | T::Varchar { .. }
                | T::Char { .. }
                | T::Bool
                | T::Date
                | T::Time
                | T::Timestamp { .. }
                | T::Uuid
                | T::Json
                | T::Enum { .. }
        );
        if !(stringly || numeric) || !target {
            return None;
        }
        Some(format!(
            "NOT pg_catalog.pg_input_is_valid(CAST({column} AS pg_catalog.text), {})",
            self.quote_literal(&self.render_type(to))
        ))
    }

    /// Table lock levels from <https://www.postgresql.org/docs/current/sql-altertable.html> and
    /// <https://www.postgresql.org/docs/current/explicit-locking.html>: `ALTER TABLE` takes
    /// `ACCESS EXCLUSIVE` unless noted; adding a foreign key `SHARE ROW EXCLUSIVE` on both tables;
    /// `VALIDATE CONSTRAINT` `SHARE UPDATE EXCLUSIVE` (and `ROW SHARE` on a key's referenced
    /// table); `CREATE INDEX` `SHARE`, `CONCURRENTLY` `SHARE UPDATE EXCLUSIVE`; `CREATE TRIGGER`
    /// `SHARE ROW EXCLUSIVE`. Dropping a foreign key, or a table that has one, drops its triggers
    /// on the referenced table under `ACCESS EXCLUSIVE` there too (observed in `pg_locks`).
    fn locks(&self, op: &LogicalOp) -> Vec<Lock> {
        use Duration::{Brief, Build, Rows, Scan};
        let brief = |t: &str| vec![exclusive(t, Brief)];
        match op {
            LogicalOp::CreateTable { table } => {
                referenced(table.foreign_keys.iter().map(|fk| &fk.ref_table), &table.name)
                    .map(|parent| Lock::table(parent, SHARE_ROW_EXCLUSIVE, Blocks::Writes, Brief))
                    .collect()
            }
            LogicalOp::DropTable { table } => {
                let mut locks = brief(&table.name);
                locks.extend(referenced(table.foreign_keys.iter().map(|fk| &fk.ref_table), &table.name).map(
                    |parent| exclusive(parent, Brief).with_note("its foreign keys' triggers there go too"),
                ));
                locks
            }
            LogicalOp::RenameTable { from, .. } => brief(from),
            LogicalOp::GrantPrivileges { object, .. } | LogicalOp::RevokePrivileges { object, .. }
                if self.supports(Feature::GrantLocksTable) =>
            {
                vec![Lock::table(object, "ACCESS SHARE", Blocks::Nothing, Brief)]
            }
            LogicalOp::AddColumn { table, column } => vec![self.add_column_lock(table, column)],
            LogicalOp::AlterColumn { table, from, to } => {
                // Asked about one change at a time; `alter_column_all` lowers the real thing.
                let duration =
                    if !self.types_equivalent(&from.ty, &to.ty) && !binary_coercible(&from.ty, &to.ty) {
                        Duration::Rewrite
                    } else if from.nullable && !to.nullable {
                        Scan
                    } else {
                        Brief
                    };
                vec![exclusive(table, duration)]
            }
            LogicalOp::SetPrimaryKey { table, to: Some(_), .. } => vec![exclusive(table, Build)],
            LogicalOp::CreateIndex { table, concurrently: false, .. } => {
                vec![Lock::table(table, "SHARE", Blocks::Writes, Build)]
            }
            LogicalOp::CreateIndex { table, concurrently: true, .. } => {
                vec![
                    Lock::table(table, SHARE_UPDATE_EXCLUSIVE, Blocks::Nothing, Build).with_note(
                        "first waits for transactions already using the table, then reads it twice",
                    ),
                ]
            }
            LogicalOp::DropIndex { table, concurrently: true, .. } => {
                vec![
                    Lock::table(table, SHARE_UPDATE_EXCLUSIVE, Blocks::Nothing, Brief)
                        .with_note("waits for transactions already using the table"),
                ]
            }
            LogicalOp::AddForeignKey { table, fk, .. } => vec![
                Lock::table(table, SHARE_ROW_EXCLUSIVE, Blocks::Writes, Scan),
                Lock::table(&fk.ref_table, SHARE_ROW_EXCLUSIVE, Blocks::Writes, Scan).during(table),
            ],
            LogicalOp::DropForeignKey { table, fk } => {
                let mut locks = brief(table);
                if fk.ref_table != *table {
                    locks.push(exclusive(&fk.ref_table, Brief).with_note("the key's triggers there go too"));
                }
                locks
            }
            LogicalOp::AddUnique { table, .. } => vec![exclusive(table, Build)],
            LogicalOp::AddCheck { table, .. } => vec![exclusive(table, Scan)],
            LogicalOp::SetPrimaryKey { table, .. }
            | LogicalOp::RenameColumn { table, .. }
            | LogicalOp::DropColumn { table, .. }
            | LogicalOp::DropIndex { table, .. }
            | LogicalOp::RenameForeignKey { table, .. }
            | LogicalOp::DropUnique { table, .. }
            | LogicalOp::DropCheck { table, .. }
            | LogicalOp::ReplaceCheck { table, .. }
            | LogicalOp::DropSync { sync: ruin_core::SyncTrigger { table, .. } } => brief(table),
            // `CREATE OR REPLACE VIEW` takes ACCESS EXCLUSIVE on the view alone, as a drop does.
            LogicalOp::DropView { view } | LogicalOp::ReplaceView { to: view, .. } => brief(&view.name),
            LogicalOp::CreateSync { sync } => {
                vec![Lock::table(&sync.table, SHARE_ROW_EXCLUSIVE, Blocks::Writes, Brief)]
            }
            LogicalOp::Backfill { table, .. } | LogicalOp::RewriteValues { table, .. } => vec![
                Lock::table(table, "ROW EXCLUSIVE", Blocks::Writes, Rows)
                    .with_note("one batch at a time, each committed on its own"),
            ],
            LogicalOp::CopyAcross { link, .. } => vec![
                Lock::table(&link.to, "ROW EXCLUSIVE", Blocks::Writes, Rows)
                    .with_note("one batch at a time, each committed on its own"),
                Lock::table(&link.from, "ACCESS SHARE", Blocks::Nothing, Rows).during(&link.to),
            ],
            LogicalOp::VerifyFilled { table, .. } | LogicalOp::VerifyEvaluates { table, .. } => {
                vec![Lock::table(table, "ACCESS SHARE", Blocks::Nothing, Scan)]
            }
            LogicalOp::RunStep { step, .. } => match &step.action {
                ruin_core::steps::Action::Set { table, .. } => {
                    vec![Lock::table(table, "ROW EXCLUSIVE", Blocks::Writes, Rows)]
                }
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    /// Changing the type of a column a foreign key uses (on either side) drops and adds the key
    /// again, re-checking it: `ACCESS EXCLUSIVE` on the other table too (its triggers are
    /// replaced) while the referencing rows are read (observed in `pg_locks`; Postgres skips this
    /// when the old values need no conversion).
    fn schema_locks(&self, op: &LogicalOp, current: &Schema) -> Vec<Lock> {
        let LogicalOp::AlterColumn { table, from, to } = op else { return Vec::new() };
        if self.types_equivalent(&from.ty, &to.ty) || binary_coercible(&from.ty, &to.ty) {
            return Vec::new();
        }
        let mut locks = Vec::new();
        for t in current.tables.values() {
            for fk in &t.foreign_keys {
                let lock = if t.name == *table && fk.columns.contains(&to.name) && fk.ref_table != *table {
                    exclusive(&fk.ref_table, Duration::Scan).during(table)
                } else if fk.ref_table == *table && fk.ref_columns.contains(&to.name) && t.name != *table {
                    exclusive(&t.name, Duration::Scan)
                } else {
                    continue;
                };
                let lock = lock.with_note("the foreign key is checked again");
                if !locks.contains(&lock) {
                    locks.push(lock);
                }
            }
        }
        locks
    }

    fn apply_lock(&self) -> Option<ruin_core::dialect::ApplyLock> {
        Some(ruin_core::dialect::ApplyLock {
            mode: "pg_advisory_lock",
            on: "this schema",
            whole_apply: true,
            blocks: Blocks::Nothing,
        })
    }

    fn lock_note(&self) -> Option<&'static str> {
        Some(
            "A lock that makes reads or writes wait first waits for the transactions already using the table, and \
             the table's other queries queue behind it meanwhile: a long transaction can stall a table even for a \
             brief change. ruin apply bounds each such wait with lock_timeout (--lock-timeout), taking a \
             transaction's locks just before its first long statement under a blocking lock; a transaction that times \
             out rolls back, lets the queue through and is tried again after a pause (--lock-retries).",
        )
    }

    fn explain_lowering(&self, op: &LogicalOp) -> Option<String> {
        match op {
            LogicalOp::ReplaceCheck { validate_separately: true, .. } => Some(
                "the new expression is added NOT VALID under a temporary name (new writes are checked at once), \
                 validated without blocking writes, then the old check is dropped and the new one renamed in one \
                 transaction: the table is always covered by a validated check"
                    .into(),
            ),
            LogicalOp::ReplaceCheck { .. } => {
                Some("the old check is dropped and the new one added in the same transaction".into())
            }
            LogicalOp::AddCheck { validate_separately: true, .. }
            | LogicalOp::AddForeignKey { validate_separately: true, .. } => Some(
                "added NOT VALID (new writes are checked at once), then the existing rows validated outside the \
                 plan's transaction without blocking writes; if some fail, it is dropped again and the apply fails"
                    .into(),
            ),
            LogicalOp::CreateIndex { concurrently: true, .. } => Some(
                "built CONCURRENTLY, outside a transaction; an INVALID index of the same name left by a failed build \
                 is dropped first"
                    .into(),
            ),
            LogicalOp::AddUnique { concurrently: true, .. } => Some(
                "its unique index is built CONCURRENTLY, outside a transaction (an INVALID one left by a failed \
                 build is dropped first), then becomes the constraint with ADD CONSTRAINT ... USING INDEX, a \
                 catalog change"
                    .into(),
            ),
            LogicalOp::SetPrimaryKey { concurrently: true, from, .. } => Some(format!(
                "the new key's unique index is built CONCURRENTLY under a temporary name, outside a transaction, \
                 then {}becomes the key with ADD CONSTRAINT ... PRIMARY KEY USING INDEX, a catalog change",
                if from.is_some() { "in one transaction the old key is dropped and it " } else { "" }
            )),
            LogicalOp::RecreateEnum { .. } => Some(
                "Postgres can't remove or reorder enum values: the type is renamed, the new one created, each column \
                 converted through text (defaults dropped and restored around it), then the old type dropped"
                    .into(),
            ),
            LogicalOp::AlterColumn { from, to, .. } => {
                let mut why = Vec::new();
                if from.default.is_some() && !self.types_equivalent(&from.ty, &to.ty) {
                    why.push(
                        "a default typed for the old type blocks the type change: it is dropped first and set again \
                         after",
                    );
                }
                if self.not_null_via_check(from, to) {
                    why.push(
                        "NOT NULL goes in through a CHECK (c IS NOT NULL) added NOT VALID and validated without \
                         blocking writes, outside the plan's transaction; SET NOT NULL then skips its scan, and the \
                         check is dropped",
                    );
                }
                (!why.is_empty()).then(|| why.join("; "))
            }
            _ => None,
        }
    }

    fn hazards(&self, op: &LogicalOp) -> Vec<Hazard> {
        let mut hazards = op.hazards();
        match op {
            LogicalOp::AddColumn { table, column }
                if column.default.is_some() && !self.supports(Feature::FastColumnDefault) =>
            {
                hazards.push(Hazard::TableRewrite(format!(
                    "{table}: ADD COLUMN with a default rewrites the table before Postgres 11"
                )));
            }
            LogicalOp::AlterColumn { table, from, to } if !binary_coercible(&from.ty, &to.ty) => {
                hazards.push(Hazard::TableRewrite(format!(
                    "{table}.{}: changing {} to {} rewrites the table under an ACCESS EXCLUSIVE lock",
                    to.name, from.ty, to.ty
                )));
            }
            _ => {}
        }
        hazards
    }
}

const SHARE_ROW_EXCLUSIVE: &str = "SHARE ROW EXCLUSIVE";
/// Ends the name of the check that makes a column NOT NULL without a scan (see
/// `PostgresDialect::set_not_null_via_check`).
const NOT_NULL_CHECK_SUFFIX: &str = ruin_core::checks::NOT_NULL_SUFFIX;
/// Ends the name of the index a new primary key is built as before it becomes the key.
const PKEY_INDEX_SUFFIX: &str = "__ruin_pkey";
const SHARE_UPDATE_EXCLUSIVE: &str = "SHARE UPDATE EXCLUSIVE";

/// `ACCESS EXCLUSIVE` on `table`: reads and writes wait.
fn exclusive(table: &str, duration: Duration) -> Lock {
    Lock::table(table, "ACCESS EXCLUSIVE", Blocks::ReadsAndWrites, duration)
}

/// The tables `parents` names other than `table` itself, each once.
fn referenced<'a>(
    parents: impl Iterator<Item = &'a String>,
    table: &'a str,
) -> impl Iterator<Item = &'a str> {
    let mut seen: Vec<&str> = Vec::new();
    parents.map(String::as_str).filter(move |p| {
        let new = *p != table && !seen.contains(p);
        if new {
            seen.push(p);
        }
        new
    })
}

/// Functions a column default may call that Postgres marks volatile: adding a column with such a
/// default rewrites the table to evaluate it for every row.
const VOLATILE_FUNCTIONS: &[&str] = &[
    "random",
    "gen_random_uuid",
    "uuid_generate_v1",
    "uuid_generate_v1mc",
    "uuid_generate_v4",
    "nextval",
    "clock_timestamp",
    "timeofday",
    "txid_current",
    "setseed",
];

/// Functions that are not volatile (`now()` is stable: one value per transaction), so a
/// default calling only these is stored once (Postgres 11+).
const NONVOLATILE_FUNCTIONS: &[&str] = &[
    "now",
    "current_timestamp",
    "current_date",
    "localtimestamp",
    "statement_timestamp",
    "transaction_timestamp",
    "lower",
    "upper",
    "coalesce",
    "concat",
    "make_date",
    "jsonb_build_object",
    "json_build_object",
    "array",
];

/// Whether a default expression is volatile: `Some(true)` calls a volatile function,
/// `Some(false)` calls none or only known non-volatile ones, `None` can't tell.
fn default_is_volatile(expr: &str) -> Option<bool> {
    let lower = expr.to_ascii_lowercase();
    let calls: Vec<&str> = lower
        .match_indices('(')
        .map(|(i, _)| {
            let before = lower[..i].trim_end();
            let start = before
                .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'))
                .map_or(0, |p| p + 1);
            before[start..].rsplit('.').next().unwrap_or("")
        })
        .filter(|name| !name.is_empty())
        .collect();
    if calls.iter().any(|c| VOLATILE_FUNCTIONS.contains(c)) {
        Some(true)
    } else if calls.iter().all(|c| NONVOLATILE_FUNCTIONS.contains(c)) {
        Some(false)
    } else {
        None
    }
}

impl PostgresDialect {
    /// `ADD COLUMN` is a catalog change unless every row needs a value computed for it: an
    /// identity, a volatile default, or (before 11) any default.
    fn add_column_lock(&self, table: &str, column: &Column) -> Lock {
        if column.identity || column.is_stored_generated() {
            return exclusive(table, Duration::Rewrite);
        }
        if column.is_generated() {
            return exclusive(table, Duration::Brief);
        }
        let Some(default) = &column.default else { return exclusive(table, Duration::Brief) };
        if !self.supports(Feature::FastColumnDefault) {
            return exclusive(table, Duration::Rewrite);
        }
        match default_is_volatile(default) {
            Some(true) => exclusive(table, Duration::Rewrite),
            Some(false) => exclusive(table, Duration::Brief),
            None => exclusive(table, Duration::Brief)
                .with_note("rewrites the table instead if the default is volatile"),
        }
    }
}

/// Postgres 18 refuses indexes, unique constraints and foreign keys on virtual generated columns
/// (a primary key is refused for every generated column, before this).
fn virtual_columns_unused(schema: &Schema, table: &ruin_core::Table) -> Result<()> {
    let is_virtual = |t: &str, c: &str| {
        schema
            .tables
            .get(t)
            .and_then(|t| t.columns.get(c))
            .is_some_and(|c| c.is_generated() && !c.is_stored_generated())
    };
    let refuse = |what: String, col: &str, t: &str| {
        Err(Error::Schema(format!(
            "{}: {what} uses {t}.{col}, a virtual generated column; Postgres doesn't support that (make it stored)",
            table.name
        )))
    };
    for index in table.indexes.values() {
        if let Some(c) = index.referenced_columns().iter().find(|c| is_virtual(&table.name, c)) {
            return refuse(format!("index {}", index.name), c, &table.name);
        }
    }
    for unique in table.uniques.values() {
        if let Some(c) = unique.columns.iter().find(|c| is_virtual(&table.name, c)) {
            return refuse(format!("unique {}", unique.name), c, &table.name);
        }
    }
    for fk in &table.foreign_keys {
        let name = format!("foreign key {}", fk.display_name(&table.name));
        if let Some(c) = fk.columns.iter().find(|c| is_virtual(&table.name, c)) {
            return refuse(name, c, &table.name);
        }
        if let Some(c) = fk.ref_columns.iter().find(|c| is_virtual(&fk.ref_table, c)) {
            return refuse(name, c, &fk.ref_table);
        }
    }
    Ok(())
}

/// Postgres silently truncates identifiers to this many bytes.
const MAX_IDENTIFIER: usize = 63;

/// `base` + `suffix` as an identifier Postgres keeps whole: when too long, `base` is shortened
/// and a hash of it keeps the result distinct (truncation could otherwise give back `base`).
fn fit_identifier(base: &str, suffix: &str) -> String {
    if base.len() + suffix.len() <= MAX_IDENTIFIER {
        return format!("{base}{suffix}");
    }
    // FNV-1a: stable across builds and platforms.
    let hash =
        base.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
    let hash = format!("_{:08x}", hash as u32);
    let mut keep = MAX_IDENTIFIER - suffix.len() - hash.len();
    while !base.is_char_boundary(keep) {
        keep -= 1;
    }
    format!("{}{hash}{suffix}", &base[..keep])
}

/// A dollar-quote tag (`$ruin$`, `$ruin1$`, ...) that does not occur in `body`.
impl PostgresDialect {
    /// A compatibility view runs as its owner, so row-level security on its table would check the
    /// owner, not the caller: refused (see docs/design/table-replaces.md).
    fn rls_check(&self, table: &str) -> Statement {
        Statement {
            sql: format!(
                "SELECT CASE WHEN relrowsecurity THEN 'rls' ELSE 'ok' END FROM pg_catalog.pg_class WHERE oid \
                 OPERATOR(pg_catalog.=) {}::pg_catalog.regclass::pg_catalog.oid",
                self.quote_literal(&self.quote_ident(table))
            ),
            transactional: true,
            kind: ruin_core::StepKind::Check {
                expect: "ok".into(),
                message: format!(
                    "table {table} has row-level security enabled: its compatibility view would run as its \
                     owner, so the policies would check the owner, not the caller. Disable row-level security \
                     first, or rename the table with renamed_from"
                ),
            },
            locks: Vec::new(),
        }
    }

    /// A compatibility view's statements (see `create_compat_view`), each with what it locks.
    fn compat_statements(&self, view: &ruin_core::View, replace: bool) -> Vec<Statement> {
        let create = if replace { self.replace_view(view) } else { vec![self.create_view(view)] };
        let mut out: Vec<Statement> = create
            .into_iter()
            .map(|sql| {
                let stmt = Statement::from(sql);
                if replace { stmt.lock(exclusive(&view.name, Duration::Brief)) } else { stmt }
            })
            .collect();
        let extras = self.compat_extras(view);
        for (i, sql) in extras.into_iter().enumerate() {
            let stmt = Statement::from(sql);
            // COMMENT takes SHARE UPDATE EXCLUSIVE on the view (observed in `pg_locks`). The
            // privileges' copy then makes the table's owner the view's (ACCESS EXCLUSIVE on the
            // new view, where that is another role), so the owner keeps its access.
            out.push(if i == 0 {
                stmt.lock(Lock::table(&view.name, SHARE_UPDATE_EXCLUSIVE, Blocks::Nothing, Duration::Brief))
            } else {
                stmt
            });
        }
        out
    }

    /// After creating or replacing a compatibility view: its table's privileges copied onto it
    /// (columns too, where the view has the column), and its comment.
    fn compat_extras(&self, view: &ruin_core::View) -> Vec<String> {
        let Some(compat) = &view.compat else { return Vec::new() };
        let reg = |name: &str| format!("{}::regclass::oid", self.quote_literal(&self.quote_ident(name)));
        let (table, target) = (reg(&compat.table), reg(&view.name));
        let v = format!("{}::text", self.quote_literal(&self.quote_ident(&view.name)));
        let body = format!(
            "DECLARE r record; BEGIN FOR r IN \
             SELECT a.privilege_type AS p, a.is_grantable AS g, a.grantee AS who, NULL::text AS col \
             FROM pg_class c, aclexplode(c.relacl) a WHERE c.oid = {table} AND a.grantee <> c.relowner \
             UNION ALL SELECT a.privilege_type, a.is_grantable, a.grantee, t.attname::text \
             FROM pg_attribute t, aclexplode(t.attacl) a WHERE t.attrelid = {table} AND t.attnum > 0 \
             AND NOT t.attisdropped AND EXISTS (SELECT 1 FROM pg_attribute v WHERE v.attrelid = {target} \
             AND v.attname = t.attname AND NOT v.attisdropped) \
             LOOP {grant} END LOOP; \
             SELECT pg_get_userbyid(relowner) INTO o FROM pg_class WHERE oid = {table}; \
             IF o <> CURRENT_USER THEN BEGIN EXECUTE format('ALTER VIEW %s OWNER TO %I', {v}, o); \
             EXCEPTION WHEN insufficient_privilege THEN EXECUTE format('GRANT ALL ON %s TO %I', {v}, o); END; END IF; END",
            grant = grant_back("%s", &v)
        );
        let body = qualify(&body.replacen("DECLARE r record;", "DECLARE r record; o name;", 1));
        let tag = dollar_tag(&body);
        vec![
            format!(
                "COMMENT ON VIEW {} IS {}",
                self.quote_ident(&view.name),
                self.quote_literal(&format!(
                    "ruin: compatibility view for {} (feature {})",
                    compat.table, compat.feature
                ))
            ),
            format!("DO {tag} {body} {tag}"),
        ]
    }
}

/// A dollar-quote tag from `$ruin<from>$` on that `body` doesn't contain.
/// `a` and `b` (SQL) differ, NULLs equal to each other, for ruin's triggers on Postgres: compared
/// as text (every type has a text form) with `pg_catalog`'s `=`, not `IS DISTINCT FROM` on their
/// own types, which looks `=` up by name, so a role that can create in a schema on the path could
/// plant one that a backfill (run as ruin's role) firing the trigger would run (#89); and an
/// extension's type may have no `=` in `pg_catalog` (`json` has none at all). Text tells apart
/// whatever the app could see as different (`citext`'s `Foo` and `foo`, `1.0` and `1.00`, which are
/// then written again): every type's text form keeps the whole value under any setting a session
/// can change (`DateStyle`, `IntervalStyle`, `TimeZone`, where `timestamptz` carries its offset or
/// zone, `bytea_output`, `lc_monetary`) but `extra_float_digits`, which below 1 rounds `float4` and
/// `float8` (and what is built on them), so the functions pin it to 3 (on Postgres 12 and later,
/// the same as any setting above 0, the default).
///
/// As JSON (`pg_catalog.to_json`) as well as text, where both sides are typed (columns): JSON
/// prints dates and times in ISO form whatever `DateStyle` says, where `SQL` or `Postgres` style
/// print a zone's abbreviation, which two instants an hour apart can share (round 5 of the #95
/// review: `Europe/Moscow` across its 2014 change). A transform's value may be an untyped literal,
/// which `to_json` can't take: compared with it, [`differs_text`].
///
/// Both forms, either differing: a type's cast to `json` (an extension's, PostGIS's GeoJSON) may
/// drop part of the value (the SRID, digits past the ninth), where its text keeps it.
fn differs(a: &str, b: &str) -> String {
    format!(
        "(({a})::pg_catalog.text IS DISTINCT FROM ({b})::pg_catalog.text OR pg_catalog.to_json({a})::pg_catalog.text \
         IS DISTINCT FROM pg_catalog.to_json({b})::pg_catalog.text)"
    )
}

/// [`differs`] with one side a transform's value: as text.
fn differs_text(a: &str, b: &str) -> String {
    format!("({a})::pg_catalog.text IS DISTINCT FROM ({b})::pg_catalog.text")
}

/// The opposite of [`differs`].
fn same(a: &str, b: &str) -> String {
    format!("NOT {}", differs(a, b))
}

/// A key comparison in a trigger function, by an operator looked up when the function is created
/// (see [`PostgresDialect::definer_function`]): `left` and `right` are `(table, column)`.
struct KeyOperator {
    placeholder: String,
    left: (String, String),
    right: (String, String),
}

/// The PL/pgSQL statement putting back a privilege held in record `r` (`p`: the privilege, `g`:
/// grantable, `who`: the grantee's oid, 0 for PUBLIC, `col`: the column, or NULL) on the object
/// `object` names (`format` placeholder `spec`). Every part is checked or quoted: the privilege
/// must be one Postgres has, names go through `%I`.
fn grant_back(spec: &str, object: &str) -> String {
    format!(
        "IF NOT (r.p = ANY (ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE', 'TRUNCATE', 'REFERENCES', 'TRIGGER', \
         'MAINTAIN']::text[])) THEN RAISE EXCEPTION 'ruin: unexpected privilege %', r.p; END IF; EXECUTE \
         format('GRANT %s%s ON {spec} TO %s%s', r.p, CASE WHEN r.col IS NULL THEN '' ELSE format(' (%I)', r.col) END, \
         {object}, CASE WHEN r.who = 0::oid THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(r.who)) END, CASE WHEN \
         r.g THEN ' WITH GRANT OPTION' ELSE '' END);"
    )
}

/// Stands for the managed schema in a trigger function's body, replaced with it when the
/// function is created (see `PostgresDialect::definer_function`).
const SCHEMA: &str = "\"__ruin_schema__\"";

fn dollar_tag_after(body: &str, from: usize) -> String {
    (from..).map(|i| format!("$ruin{i}$")).find(|tag| !body.contains(tag.as_str())).expect("some tag is free")
}

fn dollar_tag(body: &str) -> String {
    (0..)
        .map(|i| if i == 0 { "$ruin$".to_string() } else { format!("$ruin{i}$") })
        .find(|tag| !body.contains(tag.as_str()))
        .expect("some tag is free")
}

/// A native type in `format_type`'s spelling: `timestamptz(0)` → `timestamp(0) with time zone`,
/// `time(3)` → `time(3) without time zone`, `varchar(20)[]` → `character varying(20)[]`.
fn canonical_native(s: &str) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase();
    let mut elem = s.as_str();
    let mut dims = 0;
    while let Some(rest) = elem.strip_suffix("[]") {
        elem = rest.trim_end();
        dims += 1;
    }
    let (base, precision) = match elem.find('(') {
        Some(open) if elem.ends_with(')') => (&elem[..open], &elem[open..]),
        _ => (elem, ""),
    };
    let elem = match base.trim() {
        "timestamptz" => format!("timestamp{precision} with time zone"),
        "timetz" => format!("time{precision} with time zone"),
        "timestamp" | "time" if !precision.is_empty() => {
            format!("{}{precision} without time zone", base.trim())
        }
        _ => match PostgresDialect::default().parse_native_type(elem) {
            LogicalType::Native(_) => elem.to_string(),
            neutral => catalog_spelling(&neutral),
        },
    };
    // Postgres does not enforce array dimensions; `format_type` always says `[]`.
    format!("{elem}{}", if dims > 0 { "[]" } else { "" })
}

/// How `format_type` spells a neutral type (used for array elements).
fn catalog_spelling(ty: &LogicalType) -> String {
    match ty {
        LogicalType::Varchar { len: Some(n) } => format!("character varying({n})"),
        LogicalType::Varchar { len: None } => "character varying".into(),
        LogicalType::Char { len } => format!("character({})", len.unwrap_or(1)),
        LogicalType::Decimal { precision: Some(p), scale } => format!("numeric({p},{})", scale.unwrap_or(0)),
        LogicalType::Timestamp { tz: false } => "timestamp without time zone".into(),
        LogicalType::Timestamp { tz: true } => "timestamp with time zone".into(),
        LogicalType::Time => "time without time zone".into(),
        LogicalType::Float { bits: 64 } => "double precision".into(),
        other => PostgresDialect::default().render_type(other),
    }
}

/// The leading `'...'` string literal of `s` (with `''` escapes), if it starts with one.
fn quoted_literal_prefix(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'\'') {
        return None;
    }
    let mut i = 1;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            if bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            return Some(&s[..=i]);
        }
        i += 1;
    }
    None
}

/// Type changes Postgres performs without rewriting rows: same type, lengthening or unbounding
/// a `varchar`, or `varchar` → `text`.
fn binary_coercible(from: &LogicalType, to: &LogicalType) -> bool {
    match (from, to) {
        _ if from == to => true,
        (LogicalType::Varchar { len: Some(a) }, LogicalType::Varchar { len: Some(b) }) => b >= a,
        (LogicalType::Varchar { .. }, LogicalType::Varchar { len: None } | LogicalType::Text) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(ty: LogicalType, default: Option<&str>) -> Column {
        Column {
            name: "c".into(),
            ty,
            nullable: true,
            default: default.map(Into::into),
            identity: false,
            renamed_from: Vec::new(),
            generated: None,
        }
    }

    #[test]
    fn virtual_generated_columns_need_18() {
        let mut t = ruin_core::Table::new("t");
        let generated = |stored| Column {
            generated: Some(ruin_core::Generated { expr: "a + 1".into(), stored }),
            ..column(LogicalType::Int { bits: 32 }, None)
        };
        t.columns.insert("c".into(), generated(false));
        let mut schema = Schema::default();
        schema.tables.insert("t".into(), t);
        let v17 = PostgresDialect::new(Version::new(17, 2, 0)).unwrap();
        let err = v17.validate_schema(&schema).unwrap_err().to_string();
        assert!(
            err.contains("t.c: virtual generated columns need Postgres 18 or later (this is 17.2.0)"),
            "{err}"
        );
        assert!(PostgresDialect::new(Version::new(18, 0, 0)).unwrap().validate_schema(&schema).is_ok());
        schema.tables.get_mut("t").unwrap().columns.insert("c".into(), generated(true));
        assert!(v17.validate_schema(&schema).is_ok());
        let v11 = PostgresDialect::new(Version::new(11, 0, 0)).unwrap();
        assert!(v11.validate_schema(&schema).unwrap_err().to_string().contains("need Postgres 12"));
    }

    fn durations(d: &PostgresDialect, op: &LogicalOp) -> Vec<(String, Duration)> {
        d.lower_op(op).unwrap().iter().flat_map(|s| &s.locks).map(|l| (l.mode.clone(), l.duration)).collect()
    }

    /// Adding a column rewrites the table only when each row needs its own value.
    #[test]
    fn add_column_rewrites_only_for_volatile_defaults() {
        let add = |default: Option<&str>, version| {
            let op = LogicalOp::AddColumn { table: "t".into(), column: column(LogicalType::Text, default) };
            let d = PostgresDialect::new(Version::new(version, 0, 0)).unwrap();
            let lock = d.locks(&op).remove(0);
            (lock.duration, lock.note.is_some())
        };
        assert_eq!(add(None, 18), (Duration::Brief, false));
        assert_eq!(add(Some("'x'"), 18), (Duration::Brief, false));
        assert_eq!(add(Some("now()"), 18), (Duration::Brief, false));
        assert_eq!(add(Some("gen_random_uuid()::text"), 18), (Duration::Rewrite, false));
        assert_eq!(add(Some("my_func()"), 18), (Duration::Brief, true));
        assert_eq!(add(Some("'x'"), 10), (Duration::Rewrite, false));
    }

    #[test]
    fn column_changes_lock_for_what_they_do() {
        let d = PostgresDialect::default();
        let alter = |from: Column, to: Column| LogicalOp::AlterColumn { table: "t".into(), from, to };
        let varchar = |n| LogicalType::Varchar { len: Some(n) };
        // Longer varchar: catalog only. Shorter: rewrite.
        let longer = alter(column(varchar(5), None), column(varchar(20), None));
        assert_eq!(durations(&d, &longer), [("ACCESS EXCLUSIVE".to_string(), Duration::Brief)]);
        let shorter = alter(column(varchar(20), None), column(varchar(5), None));
        assert_eq!(durations(&d, &shorter), [("ACCESS EXCLUSIVE".to_string(), Duration::Rewrite)]);
        // SET NOT NULL alone scans under ACCESS EXCLUSIVE; from 12 it goes through a check
        // validated under SHARE UPDATE EXCLUSIVE instead, and SET NOT NULL is brief.
        let tighten = alter(
            column(LogicalType::Text, None),
            Column { nullable: false, ..column(LogicalType::Text, None) },
        );
        let ae = |d| ("ACCESS EXCLUSIVE".to_string(), d);
        assert_eq!(
            durations(&PostgresDialect::new(Version::new(11, 0, 0)).unwrap(), &tighten),
            [ae(Duration::Scan)]
        );
        assert_eq!(
            durations(&d, &tighten),
            [
                ae(Duration::Brief),
                ae(Duration::Brief),
                ("SHARE UPDATE EXCLUSIVE".to_string(), Duration::Scan),
                ae(Duration::Brief),
                ae(Duration::Brief),
            ]
        );
        // With a type change it stays in the plan's transaction.
        let retype = alter(column(varchar(5), None), Column { nullable: false, ..column(varchar(20), None) });
        assert_eq!(durations(&d, &retype), [ae(Duration::Brief), ae(Duration::Scan)]);
    }

    #[test]
    fn alias_table_maps_catalog_spellings() {
        let d = PostgresDialect::default();
        assert_eq!(d.parse_native_type("character varying(80)"), LogicalType::Varchar { len: Some(80) });
        assert_eq!(d.parse_native_type("int8"), LogicalType::Int { bits: 64 });
        assert_eq!(d.parse_native_type("timestamp with time zone"), LogicalType::Timestamp { tz: true });
        assert_eq!(d.parse_native_type("citext"), LogicalType::Native("citext".into()));
        assert_eq!(
            d.parse_native_type("numeric(10,2)"),
            LogicalType::Decimal { precision: Some(10), scale: Some(2) }
        );
    }

    /// Anything the neutral types can't hold exactly stays native, verbatim.
    #[test]
    fn keeps_unmodelled_type_details() {
        let d = PostgresDialect::default();
        for ty in [
            "timestamp(0) with time zone",
            "timestamp(3) without time zone",
            "time(3) with time zone",
            "time with time zone",
            "character varying(20)[]",
            "numeric(10,2)[]",
            "integer[]",
            "text[]",
            "bit(1)",
            "interval",
        ] {
            assert_eq!(d.parse_native_type(ty), LogicalType::Native(ty.into()), "{ty}");
        }
    }

    #[test]
    fn generated_names_fit_the_identifier_limit() {
        assert_eq!(fit_identifier("role", "__ruin_old"), "role__ruin_old");
        let long = "e".repeat(63);
        let fitted = fit_identifier(&long, "__ruin_old");
        assert_eq!(fitted.len(), 63);
        assert!(fitted.ends_with("__ruin_old") && fitted != long, "{fitted}");
        assert_ne!(fitted, fit_identifier(&"e".repeat(62), "__ruin_old"));
        // Multi-byte characters are never split.
        assert!(fit_identifier(&"é".repeat(40), "__ruin_old").len() <= 63);
    }

    #[test]
    fn dollar_tag_avoids_the_body() {
        assert_eq!(dollar_tag("x || 'a'"), "$ruin$");
        assert_eq!(dollar_tag("x || '$ruin$'"), "$ruin1$");
        assert_eq!(dollar_tag("'$ruin$' || '$ruin1$'"), "$ruin2$");
    }

    /// Hand-written native spellings match the catalog's, so they converge.
    #[test]
    fn native_spellings_compare_as_the_catalog_reports_them() {
        let d = PostgresDialect::default();
        let n = |s: &str| LogicalType::Native(s.into());
        for (written, catalog) in [
            ("timestamptz(0)", "timestamp(0) with time zone"),
            ("TIMESTAMP(3)", "timestamp(3) without time zone"),
            ("timetz", "time with time zone"),
            ("varchar(20)[]", "character varying(20)[]"),
            ("numeric(10, 2)[]", "numeric(10,2)[]"),
            ("int[]", "integer[]"),
            ("text[][]", "text[]"),
        ] {
            // Postgres doesn't track array dimensions: `text[][]` is `text[]`.
            assert!(d.types_equivalent(&n(written), &n(catalog)), "{written} vs {catalog}");
        }
        assert!(d.types_equivalent(&n("integer"), &LogicalType::Int { bits: 32 }));
        assert!(!d.types_equivalent(&n("timestamptz(0)"), &n("timestamp(0) without time zone")));
        assert!(!d.types_equivalent(&n("varchar(20)[]"), &LogicalType::Varchar { len: Some(20) }));
    }

    #[test]
    fn int_and_bigint_differ_on_postgres() {
        let d = PostgresDialect::default();
        assert!(!d.types_equivalent(&LogicalType::Int { bits: 32 }, &LogicalType::Int { bits: 64 }));
    }

    #[test]
    fn rejects_versions_below_minimum() {
        let err = PostgresDialect::new(Version::new(9, 6, 0)).unwrap_err();
        assert!(err.to_string().contains("postgres 9.6.0 is not supported (minimum 10.0.0)"), "{err}");
    }

    #[test]
    fn normalizes_catalog_defaults() {
        let d = PostgresDialect::default();
        assert_eq!(d.normalize_default("'draft'::text"), "'draft'");
        assert_eq!(d.normalize_default("'it''s'::character varying"), "'it''s'");
        assert_eq!(d.normalize_default("'5'::bigint"), "5");
        assert_eq!(d.normalize_default("(-1)"), "-1");
        assert_eq!(d.normalize_default("true"), "TRUE");
        assert_eq!(d.normalize_default("CURRENT_TIMESTAMP"), "CURRENT_TIMESTAMP");
        assert_eq!(d.normalize_default("(a) + (b)"), "(a) + (b)");
        assert_eq!(d.normalize_default("now()"), "now()");
    }

    #[test]
    fn trigger_syntax_follows_the_version() {
        let sync = SyncTrigger {
            column: "b".into(),
            source: Some(BackfillSource::Column("a".into())),
            columns: vec!["a".into(), "b".into()],
            ..SyncTrigger::named("_ruin_sync_t_b_0", "t")
        };
        let sql = |major| {
            PostgresDialect::new(Version::new(major, 0, 0)).unwrap().create_sync(&sync).unwrap().join("\n")
        };
        assert!(sql(17).contains("EXECUTE FUNCTION"), "{}", sql(17));
        assert!(sql(10).contains("EXECUTE PROCEDURE"), "{}", sql(10));
    }

    /// #82: a bare `CASE` transform inside an `IF` condition ended it at the `CASE`'s own `THEN`.
    #[test]
    fn sql_transforms_are_parenthesized_in_trigger_conditions() {
        let sync = SyncTrigger {
            column: "big".into(),
            source: Some(BackfillSource::Sql("CASE WHEN level > 5 THEN true ELSE false END".into())),
            reverse: Some(ruin_core::schema::SyncReverse {
                column: "level".into(),
                value: BackfillSource::Sql("CASE WHEN big THEN 10 ELSE 1 END".into()),
            }),
            columns: vec!["id".into(), "level".into(), "big".into()],
            ..SyncTrigger::named("_ruin_sync_t_big_0", "t")
        };
        let sql = PostgresDialect::default().create_sync(&sync).unwrap().join("\n");
        assert!(
            sql.contains(
                "IS DISTINCT FROM ((CASE WHEN NEW.level > 5 THEN true ELSE false END))::pg_catalog.text THEN"
            ),
            "{sql}"
        );
        assert!(sql.contains(r#"NEW."level" := (CASE WHEN NEW.big THEN 10 ELSE 1 END);"#), "{sql}");
    }

    #[test]
    fn varchar_widening_is_free() {
        let v = |n| LogicalType::Varchar { len: Some(n) };
        assert!(binary_coercible(&v(10), &v(20)));
        assert!(binary_coercible(&v(10), &LogicalType::Text));
        assert!(!binary_coercible(&v(20), &v(10)));
        assert!(!binary_coercible(&LogicalType::Int { bits: 32 }, &LogicalType::Int { bits: 64 }));
    }
}
