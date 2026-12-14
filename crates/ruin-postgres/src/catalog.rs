//! Keeping ruin's own catalog queries to `pg_catalog` (see `docs/design/security.md`, #89).
//!
//! Postgres resolves a function or operator through the search path, and prefers an exact
//! match for the argument types anywhere on the path over a `pg_catalog` one that needs a cast
//! or is polymorphic (`unnest(anyarray)`, `array_agg(anynonarray)`, `=` on `varchar`, which is
//! `text`'s). A role that can create in a schema on the path can so plant, say,
//! `public.unnest(smallint[])`, and ruin's catalog queries would run it with ruin's privileges.
//! `pg_catalog` is always searched first, so a call with an exact match there is safe; the rest
//! are qualified ([`qualify`]), and comparisons between types with no exact operator of their own
//! (`oid` and `regclass`) cast to the same type first, by hand.

/// The `pg_catalog` functions ruin's own catalog queries call, which [`qualify`] qualifies.
const FUNCTIONS: &[&str] = &[
    "aclexplode",
    "array_agg",
    "array_to_string",
    "col_description",
    "convert_to",
    "count",
    "current_database",
    "current_schema",
    "current_schemas",
    "encode",
    "format",
    "format_type",
    "generate_series",
    "has_function_privilege",
    "has_schema_privilege",
    "hashtext",
    "length",
    "left",
    "lower",
    "max",
    "nextval",
    "obj_description",
    "octet_length",
    "pg_advisory_lock",
    "pg_advisory_unlock",
    "pg_get_constraintdef",
    "pg_get_expr",
    "pg_get_indexdef",
    "pg_get_serial_sequence",
    "pg_get_userbyid",
    "pg_get_viewdef",
    "pg_has_role",
    "pg_input_is_valid",
    "pg_total_relation_size",
    "pg_try_advisory_lock",
    "quote_ident",
    "quote_literal",
    "regexp_replace",
    "replace",
    "set_config",
    "setval",
    "sha256",
    "string_agg",
    "substr",
    "to_regclass",
    "unnest",
];

/// `sql` with every call of a function in [`FUNCTIONS`] qualified with `pg_catalog` (not inside
/// a string literal or a quoted identifier, and not one already qualified). A multi-argument
/// `unnest` in `FROM` is special syntax that only works unqualified: write it as
/// `ROWS FROM (unnest(a), unnest(b))` instead.
pub(crate) fn qualify(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len() + 64);
    let mut i = 0;
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' || b == b'"' {
            // Copy the quoted text through its closing quote (a doubled quote stays inside).
            let mut j = i + 1;
            while j < bytes.len() {
                if bytes[j] == b {
                    if j + 1 < bytes.len() && bytes[j + 1] == b {
                        j += 2;
                        continue;
                    }
                    break;
                }
                j += 1;
            }
            let end = (j + 1).min(bytes.len());
            out.push_str(&sql[i..end]);
            i = end;
            continue;
        }
        if word(b) && (i == 0 || !(word(bytes[i - 1]) || bytes[i - 1] == b'.')) {
            let mut j = i;
            while j < bytes.len() && word(bytes[j]) {
                j += 1;
            }
            let name = &sql[i..j];
            if bytes.get(j) == Some(&b'(') && FUNCTIONS.contains(&name) {
                out.push_str("pg_catalog.");
            }
            out.push_str(name);
            i = j;
            continue;
        }
        out.push(b as char);
        i += 1;
    }
    out
}

/// One thing that would let a role ruin's role doesn't trust run code as it (see
/// [`untrusted`]); `trigger` names a trigger ruin didn't make, which an `ignore` rule may allow.
pub(crate) use ruin_core::Untrusted;

/// `role` (an `oid` expression) is one ruin's role can trust with code it runs (see
/// `docs/design/security.md`): ruin's role itself, a role named in `extra` (an SQL `text[]`,
/// `trusted_roles`), or one that only roles able to act as ruin's role can act as. Those that can
/// act as it are the roles that can log in and are members of it (it too, where it can log in),
/// however indirectly; one of them can act as ruin's role when it is a superuser or can `SET ROLE`
/// to ruin's role or to a superuser (Postgres 16 separates that from membership: a member with
/// `SET FALSE` can't). So a group role owning the tables (`NOLOGIN`, with ruin's role its only
/// member) is trusted, and one the app's role is a member of too is not: the app's role could
/// attach code to its tables that ruin would run. `pg_database_owner` stands for the database's
/// owner. `PUBLIC` (0) never.
fn trusted(role: &str, version: ruin_core::Version, extra: &str) -> String {
    let eq = "OPERATOR(pg_catalog.=)";
    let x = format!(
        "(CASE WHEN {role} {eq} 'pg_database_owner'::pg_catalog.regrole::pg_catalog.oid THEN (SELECT _td.datdba FROM \
         pg_catalog.pg_database _td WHERE _td.datname {eq} pg_catalog.current_database()) ELSE {role} END)"
    );
    let me = format!("(SELECT _tm.oid FROM pg_catalog.pg_roles _tm WHERE _tm.rolname {eq} CURRENT_USER)");
    let reaches = |target: &str, how: &str| acts_as("_ta", target, how, version);
    let to_me = reaches(&me, if version >= ruin_core::Version::new(16, 0, 0) { "SET" } else { "MEMBER" });
    let to_super = format!(
        "EXISTS (SELECT 1 FROM pg_catalog.pg_roles _ts WHERE _ts.rolsuper AND {})",
        reaches("_ts.oid", if version >= ruin_core::Version::new(16, 0, 0) { "SET" } else { "MEMBER" })
    );
    format!(
        "({role} OPERATOR(pg_catalog.<>) 0::pg_catalog.oid AND ({x} {eq} {me} OR \
         pg_catalog.pg_get_userbyid({x})::pg_catalog.text {eq} ANY ({extra}) OR NOT EXISTS (SELECT 1 FROM \
         pg_catalog.pg_roles _ta WHERE _ta.rolcanlogin AND {} AND NOT (_ta.rolsuper OR {to_me} OR {to_super}))))",
        reaches(&x, "MEMBER")
    )
}

/// Login role `a` (a `pg_roles` alias) can come to act as `target` (an `oid` expression): it is a
/// member as `pg_has_role(.., how)` says, or it can make itself one: it holds `ADMIN OPTION` on
/// `target` (itself or through a role it is a member of), or, before Postgres 16, it has
/// `CREATEROLE`, which could grant any role but a superuser one (round 4 of the #95 review), or
/// can `SET ROLE` to a role that has (#97 F: a `NOLOGIN` group with `CREATEROLE`).
fn acts_as(a: &str, target: &str, how: &str, version: ruin_core::Version) -> String {
    let eq = "OPERATOR(pg_catalog.=)";
    let createrole = if version < ruin_core::Version::new(16, 0, 0) {
        format!(
            " OR (({a}.rolcreaterole OR EXISTS (SELECT 1 FROM pg_catalog.pg_roles _tc WHERE _tc.rolcreaterole AND \
             pg_catalog.pg_has_role({a}.oid, _tc.oid, 'MEMBER'::pg_catalog.text))) AND NOT coalesce((SELECT _tr.rolsuper \
             FROM pg_catalog.pg_roles _tr WHERE _tr.oid {eq} {target}), false))"
        )
    } else {
        String::new()
    };
    format!(
        "(pg_catalog.pg_has_role({a}.oid, {target}, '{how}'::pg_catalog.text) OR EXISTS (SELECT 1 FROM \
         pg_catalog.pg_auth_members _tam WHERE _tam.roleid {eq} {target} AND _tam.admin_option AND \
         pg_catalog.pg_has_role({a}.oid, _tam.member, 'MEMBER'::pg_catalog.text)){createrole})"
    )
}

/// `role` (an `oid` expression) by name, `pg_database_owner` as the database's owner.
fn role_name(role: &str) -> String {
    format!(
        "CASE WHEN {role} OPERATOR(pg_catalog.=) 0::pg_catalog.oid THEN 'PUBLIC'::pg_catalog.text WHEN {role} \
         OPERATOR(pg_catalog.=) 'pg_database_owner'::pg_catalog.regrole::pg_catalog.oid THEN \
         pg_catalog.pg_get_userbyid((SELECT d.datdba FROM pg_catalog.pg_database d WHERE d.datname \
         OPERATOR(pg_catalog.=) pg_catalog.current_database()))::pg_catalog.text || ' (pg_database_owner)'::pg_catalog.text \
         ELSE pg_catalog.pg_get_userbyid({role})::pg_catalog.text END"
    )
}

/// The relations the checks cover: `$1` (the schema files' tables and views and their former
/// names; NULL for every one in the managed schema) and ruin's own `_ruin_*` tables.
const RELATIONS: &str = "SELECT c.oid, c.relname, c.relowner, c.relacl FROM pg_catalog.pg_class c
  WHERE c.relnamespace OPERATOR(pg_catalog.=) pg_catalog.current_schema()::pg_catalog.regnamespace::pg_catalog.oid
    AND c.relkind OPERATOR(pg_catalog.=) ANY ('{r,p,v,m,f}'::\"char\"[])
    AND ($1::pg_catalog.text[] IS NULL OR c.relname::pg_catalog.text OPERATOR(pg_catalog.=) ANY ($1::pg_catalog.text[])
         OR c.relname::pg_catalog.text OPERATOR(pg_catalog.~~) '\\_ruin\\_%'::pg_catalog.text)";

/// Every role that can create in a schema on ruin's search path: its owner and the roles granted
/// `CREATE` on it. The schema, the role, whether it is the owner, and whether the role is trusted.
fn creators(version: ruin_core::Version, extra: &str) -> String {
    let eq = "OPERATOR(pg_catalog.=)";
    // One row per schema and role, `pg_database_owner` resolved to the database's owner (who
    // owns `public` from Postgres 15 through it, and holds its CREATE): the role by name, whether
    // it owns the schema (itself or through `pg_database_owner`), the grantees as `REVOKE` takes
    // them, and whether that was through `pg_database_owner` (round 5 of the #95 review: the
    // display name went into the fix, and one cause made three findings).
    let dbo = "'pg_database_owner'::pg_catalog.regrole::pg_catalog.oid";
    let resolved = format!(
        "CASE WHEN h.who {eq} {dbo} THEN (SELECT d.datdba FROM pg_catalog.pg_database d WHERE d.datname {eq} \
         pg_catalog.current_database()) ELSE h.who END"
    );
    format!(
        "SELECT h.nspname::pg_catalog.text, CASE WHEN {resolved} {eq} 0::pg_catalog.oid THEN 'PUBLIC'::pg_catalog.text \
           ELSE pg_catalog.pg_get_userbyid({resolved})::pg_catalog.text END, pg_catalog.bool_or(h.owner), {kept},
           pg_catalog.array_agg(DISTINCT CASE WHEN h.who {eq} 0::pg_catalog.oid THEN 'PUBLIC'::pg_catalog.text ELSE \
             pg_catalog.pg_get_userbyid(h.who)::pg_catalog.text END) FILTER (WHERE NOT h.owner),
           pg_catalog.bool_or(h.who {eq} {dbo})
         FROM (
           SELECT n.nspname, n.nspowner AS who, true AS owner FROM pg_catalog.pg_namespace n
             WHERE n.nspname OPERATOR(pg_catalog.=) ANY (pg_catalog.current_schemas(false))
           UNION SELECT n.nspname, a.grantee, false FROM pg_catalog.pg_namespace n
             CROSS JOIN LATERAL pg_catalog.aclexplode(n.nspacl) a
             WHERE n.nspname OPERATOR(pg_catalog.=) ANY (pg_catalog.current_schemas(false))
               AND a.privilege_type OPERATOR(pg_catalog.=) 'CREATE'::pg_catalog.text
         ) h WHERE NOT {ok} GROUP BY h.nspname, {resolved} ORDER BY 1, 2",
        ok = trusted("h.who", version, extra),
        kept = kept()
    )
}

/// Whether ruin's role can create in schema `h.nspname` other than through `PUBLIC`: it owns it,
/// or holds `CREATE` itself or through a role whose privileges it has.
fn kept() -> String {
    let eq = "OPERATOR(pg_catalog.=)";
    format!(
        "(SELECT pg_catalog.pg_has_role(n.nspowner, 'USAGE'::pg_catalog.text) OR EXISTS (SELECT 1 FROM \
         pg_catalog.aclexplode(n.nspacl) b WHERE b.privilege_type {eq} 'CREATE'::pg_catalog.text AND b.grantee \
         OPERATOR(pg_catalog.<>) 0::pg_catalog.oid AND pg_catalog.pg_has_role(b.grantee, 'USAGE'::pg_catalog.text)) FROM \
         pg_catalog.pg_namespace n WHERE n.nspname {eq} h.nspname)"
    )
}

/// Relations owned by an untrusted role: the relation, its kind, its owner.
fn owners(version: ruin_core::Version, extra: &str) -> String {
    format!(
        "WITH rel AS ({RELATIONS}) SELECT r.relname::pg_catalog.text, CASE WHEN c.relkind OPERATOR(pg_catalog.=) ANY \
         ('{{v,m}}'::\"char\"[]) THEN 'view'::pg_catalog.text ELSE 'table'::pg_catalog.text END, {name}
         FROM rel r JOIN pg_catalog.pg_class c ON c.oid OPERATOR(pg_catalog.=) r.oid WHERE NOT {ok} ORDER BY 1",
        name = role_name("r.relowner"),
        ok = trusted("r.relowner", version, extra)
    )
}

/// Default privileges that would give an untrusted role `TRIGGER` on the tables ruin's role
/// creates (`ALTER DEFAULT PRIVILEGES [IN SCHEMA s] GRANT ALL ON TABLES TO r`, as platforms set
/// up): everywhere, or in the managed schema. Found before ruin creates anything (round 5 of the
/// #95 review: ruin's own `CREATE TABLE` handed the grant out, and the next transaction's check
/// refused, halfway through an apply). The schema (NULL: everywhere), the role by name, and the
/// role as `REVOKE` takes it.
fn default_triggers(version: ruin_core::Version, extra: &str) -> String {
    let eq = "OPERATOR(pg_catalog.=)";
    format!(
        "SELECT n.nspname::pg_catalog.text, {name}, CASE WHEN a.grantee {eq} 0::pg_catalog.oid THEN \
           NULL ELSE pg_catalog.pg_get_userbyid(a.grantee)::pg_catalog.text END
         FROM pg_catalog.pg_default_acl d CROSS JOIN LATERAL pg_catalog.aclexplode(d.defaclacl) a
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid {eq} d.defaclnamespace
         WHERE d.defaclrole {eq} (SELECT m.oid FROM pg_catalog.pg_roles m WHERE m.rolname {eq} CURRENT_USER)
           AND d.defaclobjtype {eq} 'r'::\"char\" AND a.privilege_type {eq} 'TRIGGER'::pg_catalog.text
           AND (d.defaclnamespace {eq} 0::pg_catalog.oid OR d.defaclnamespace {eq} \
               pg_catalog.current_schema()::pg_catalog.regnamespace::pg_catalog.oid)
           AND NOT {ok} ORDER BY 1, 2",
        name = role_name("a.grantee"),
        ok = trusted("a.grantee", version, extra)
    )
}

/// Untrusted roles holding `TRIGGER` on the relations: the relation and the role.
fn trigger_holders(version: ruin_core::Version, extra: &str) -> String {
    format!(
        "WITH rel AS ({RELATIONS}) SELECT DISTINCT r.relname::pg_catalog.text, {name} FROM rel r
         CROSS JOIN LATERAL pg_catalog.aclexplode(r.relacl) a
         WHERE a.privilege_type OPERATOR(pg_catalog.=) 'TRIGGER'::pg_catalog.text AND NOT {ok} ORDER BY 1, 2",
        name = role_name("a.grantee"),
        ok = trusted("a.grantee", version, extra)
    )
}

/// Triggers on the relations that ruin didn't make. Ruin's are named `_ruin_sync_*` after their
/// function, which is in the same schema and owned by a trusted role, and have no `WHEN` clause
/// and no arguments. Another trigger is left out too where only trusted roles could have made it
/// (round 5 of the #95 review: an `updated_at` trigger ruin's own superuser added was refused):
/// the table's owner, the function's and every role holding `TRIGGER` on the table trusted, and
/// no `WHEN` clause or arguments (where a payload could sit for a trusted function to run). The relation, the trigger, its function and the function's owner.
fn triggers(version: ruin_core::Version, extra: &str) -> String {
    format!(
        "WITH rel AS ({RELATIONS}) SELECT r.relname::pg_catalog.text, t.tgname::pg_catalog.text,
           p.oid::pg_catalog.regprocedure::pg_catalog.text, {name}
         FROM rel r JOIN pg_catalog.pg_trigger t ON t.tgrelid OPERATOR(pg_catalog.=) r.oid
         JOIN pg_catalog.pg_proc p ON p.oid OPERATOR(pg_catalog.=) t.tgfoid
         JOIN pg_catalog.pg_class c ON c.oid OPERATOR(pg_catalog.=) r.oid
         WHERE NOT t.tgisinternal AND NOT (
           t.tgname::pg_catalog.text OPERATOR(pg_catalog.~~) '\\_ruin\\_sync\\_%'::pg_catalog.text
           AND p.proname OPERATOR(pg_catalog.=) t.tgname AND p.pronamespace OPERATOR(pg_catalog.=) c.relnamespace
           AND t.tgqual IS NULL AND t.tgnargs OPERATOR(pg_catalog.=) 0::pg_catalog.int2 AND {ok})
         AND NOT (t.tgqual IS NULL AND t.tgnargs OPERATOR(pg_catalog.=) 0::pg_catalog.int2 AND {ok} AND {table_ok}
           AND (SELECT fp.path IS NULL OR {fn_safe} FROM (SELECT {fn_path} AS path) fp)
           AND NOT EXISTS (SELECT 1 FROM pg_catalog.aclexplode(c.relacl) g
               WHERE g.privilege_type OPERATOR(pg_catalog.=) 'TRIGGER'::pg_catalog.text AND NOT {holder_ok}))
         ORDER BY 1, 2",
        name = role_name("p.proowner"),
        ok = trusted("p.proowner", version, extra),
        table_ok = trusted("c.relowner", version, extra),
        holder_ok = trusted("g.grantee", version, extra),
        fn_path = pinned_path("p"),
        fn_safe = path_safe("fp.path", false, version, extra)
    )
}

/// Code an untrusted role owns that the relations run: functions (`SECURITY DEFINER` or not:
/// such a role can make one `SECURITY INVOKER` at any moment), operators (or their functions)
/// and types a trigger, constraint, index, column default or generated expression, policy or
/// rule (a view's query) depends on, and the types of their columns (a domain's checks run on
/// every write) with what the domain's constraints depend on. The relation, what runs it, the
/// object and its owner.
fn code(version: ruin_core::Version, extra: &str) -> String {
    format!(
        "WITH RECURSIVE rel AS ({RELATIONS}),
         obj AS (
           SELECT r.relname, 'trigger '::pg_catalog.text || t.tgname::pg_catalog.text AS what,
                  'pg_trigger'::pg_catalog.regclass::pg_catalog.oid AS classid, t.oid AS objid
             FROM pg_catalog.pg_trigger t JOIN rel r ON t.tgrelid OPERATOR(pg_catalog.=) r.oid WHERE NOT t.tgisinternal
           UNION ALL SELECT r.relname, 'constraint '::pg_catalog.text || o.conname::pg_catalog.text,
                  'pg_constraint'::pg_catalog.regclass::pg_catalog.oid, o.oid
             FROM pg_catalog.pg_constraint o JOIN rel r ON o.conrelid OPERATOR(pg_catalog.=) r.oid
           UNION ALL SELECT r.relname, 'index '::pg_catalog.text || i.relname::pg_catalog.text,
                  'pg_class'::pg_catalog.regclass::pg_catalog.oid, i.oid
             FROM pg_catalog.pg_index x JOIN pg_catalog.pg_class i ON i.oid OPERATOR(pg_catalog.=) x.indexrelid
             JOIN rel r ON x.indrelid OPERATOR(pg_catalog.=) r.oid
           UNION ALL SELECT r.relname, 'the default of column '::pg_catalog.text || a.attname::pg_catalog.text,
                  'pg_attrdef'::pg_catalog.regclass::pg_catalog.oid, d.oid
             FROM pg_catalog.pg_attrdef d JOIN rel r ON d.adrelid OPERATOR(pg_catalog.=) r.oid
             JOIN pg_catalog.pg_attribute a ON a.attrelid OPERATOR(pg_catalog.=) d.adrelid
              AND a.attnum OPERATOR(pg_catalog.=) d.adnum
           UNION ALL SELECT r.relname, 'policy '::pg_catalog.text || p.polname::pg_catalog.text,
                  'pg_policy'::pg_catalog.regclass::pg_catalog.oid, p.oid
             FROM pg_catalog.pg_policy p JOIN rel r ON p.polrelid OPERATOR(pg_catalog.=) r.oid
             JOIN pg_catalog.pg_class pc ON pc.oid OPERATOR(pg_catalog.=) r.oid
             WHERE pc.relrowsecurity AND NOT (SELECT m.rolsuper OR m.rolbypassrls FROM pg_catalog.pg_roles m
                 WHERE m.rolname OPERATOR(pg_catalog.=) CURRENT_USER)
               AND (pc.relforcerowsecurity OR NOT pg_catalog.pg_has_role(pc.relowner, 'USAGE'::pg_catalog.text))
           UNION ALL SELECT r.relname, 'rule '::pg_catalog.text || w.rulename::pg_catalog.text,
                  'pg_rewrite'::pg_catalog.regclass::pg_catalog.oid, w.oid
             FROM pg_catalog.pg_rewrite w JOIN rel r ON w.ev_class OPERATOR(pg_catalog.=) r.oid
           UNION ALL SELECT r.relname, 'column '::pg_catalog.text || a.attname::pg_catalog.text,
                  'pg_type'::pg_catalog.regclass::pg_catalog.oid, a.atttypid
             FROM pg_catalog.pg_attribute a JOIN rel r ON a.attrelid OPERATOR(pg_catalog.=) r.oid
             WHERE a.attnum OPERATOR(pg_catalog.>) 0::pg_catalog.int2 AND NOT a.attisdropped
         ),
         -- What each object depends on, following types to their domain constraints.
         dep(relname, what, classid, objid) AS (
           SELECT o.relname, o.what, d.refclassid, d.refobjid FROM obj o JOIN pg_catalog.pg_depend d
             ON d.classid OPERATOR(pg_catalog.=) o.classid AND d.objid OPERATOR(pg_catalog.=) o.objid
           UNION SELECT o.relname, o.what, o.classid, o.objid FROM obj o
             WHERE o.classid OPERATOR(pg_catalog.=) 'pg_type'::pg_catalog.regclass::pg_catalog.oid
           UNION SELECT d.relname, d.what, x.refclassid, x.refobjid FROM dep d
             JOIN pg_catalog.pg_constraint k ON d.classid OPERATOR(pg_catalog.=) 'pg_type'::pg_catalog.regclass::pg_catalog.oid
              AND k.contypid OPERATOR(pg_catalog.=) d.objid
             JOIN pg_catalog.pg_depend x ON x.classid OPERATOR(pg_catalog.=) 'pg_constraint'::pg_catalog.regclass::pg_catalog.oid
              AND x.objid OPERATOR(pg_catalog.=) k.oid
         ),
         owned(relname, what, object, owner, fn) AS (
           SELECT d.relname, d.what, 'function '::pg_catalog.text || p.oid::pg_catalog.regprocedure::pg_catalog.text, p.proowner,
                  p.oid
             FROM dep d JOIN pg_catalog.pg_proc p ON d.classid OPERATOR(pg_catalog.=) 'pg_proc'::pg_catalog.regclass::pg_catalog.oid
              AND p.oid OPERATOR(pg_catalog.=) d.objid
           UNION SELECT d.relname, d.what, 'operator '::pg_catalog.text || o.oid::pg_catalog.regoperator::pg_catalog.text, o.oprowner,
                  NULL::pg_catalog.oid
             FROM dep d JOIN pg_catalog.pg_operator o ON d.classid OPERATOR(pg_catalog.=) 'pg_operator'::pg_catalog.regclass::pg_catalog.oid
              AND o.oid OPERATOR(pg_catalog.=) d.objid
           UNION SELECT d.relname, d.what, 'function '::pg_catalog.text || p.oid::pg_catalog.regprocedure::pg_catalog.text, p.proowner,
                  p.oid
             FROM dep d JOIN pg_catalog.pg_operator o ON d.classid OPERATOR(pg_catalog.=) 'pg_operator'::pg_catalog.regclass::pg_catalog.oid
              AND o.oid OPERATOR(pg_catalog.=) d.objid JOIN pg_catalog.pg_proc p ON p.oid OPERATOR(pg_catalog.=) o.oprcode::pg_catalog.oid
           UNION SELECT d.relname, d.what, 'type '::pg_catalog.text || t.oid::pg_catalog.regtype::pg_catalog.text, t.typowner,
                  NULL::pg_catalog.oid
             FROM dep d JOIN pg_catalog.pg_type t ON d.classid OPERATOR(pg_catalog.=) 'pg_type'::pg_catalog.regclass::pg_catalog.oid
              AND t.oid OPERATOR(pg_catalog.=) d.objid
           -- A column type's output function and its casts to text and json: ruin's triggers
           -- compare values through them, as ruin's role.
           UNION SELECT d.relname, d.what, 'function '::pg_catalog.text || p.oid::pg_catalog.regprocedure::pg_catalog.text, p.proowner
             FROM dep d JOIN pg_catalog.pg_type t ON d.classid OPERATOR(pg_catalog.=) 'pg_type'::pg_catalog.regclass::pg_catalog.oid
              AND t.oid OPERATOR(pg_catalog.=) d.objid JOIN pg_catalog.pg_proc p ON p.oid OPERATOR(pg_catalog.=) t.typoutput::pg_catalog.oid
           UNION SELECT d.relname, d.what, 'function '::pg_catalog.text || p.oid::pg_catalog.regprocedure::pg_catalog.text, p.proowner
             FROM dep d JOIN pg_catalog.pg_cast k ON d.classid OPERATOR(pg_catalog.=) 'pg_type'::pg_catalog.regclass::pg_catalog.oid
              AND k.castsource OPERATOR(pg_catalog.=) d.objid
              AND k.casttarget OPERATOR(pg_catalog.=) ANY (ARRAY['pg_catalog.text'::pg_catalog.regtype::pg_catalog.oid,
                'pg_catalog.json'::pg_catalog.regtype::pg_catalog.oid, 'pg_catalog.jsonb'::pg_catalog.regtype::pg_catalog.oid])
              JOIN pg_catalog.pg_proc p ON p.oid OPERATOR(pg_catalog.=) k.castfunc
         )
         SELECT DISTINCT o.relname::pg_catalog.text, o.what, o.object, {name}, NULL::pg_catalog.text FROM owned o
           WHERE NOT {ok}
         UNION SELECT DISTINCT o.relname::pg_catalog.text, o.what, o.object, {name},
             pg_catalog.array_to_string(pp.path, ', '::pg_catalog.text)
           FROM owned o CROSS JOIN LATERAL (SELECT {path} AS path FROM pg_catalog.pg_proc f
             WHERE f.oid OPERATOR(pg_catalog.=) o.fn) pp
           WHERE o.fn IS NOT NULL AND pp.path IS NOT NULL AND {ok} AND NOT {safe}
         ORDER BY 1, 2, 3",
        name = role_name("o.owner"),
        ok = trusted("o.owner", version, extra),
        path = pinned_path("f"),
        safe = path_safe("pp.path", false, version, extra)
    )
}

/// The search path function `f` (a `pg_proc` alias) pins, as Postgres reads it (round 4's
/// verification: split at commas first, a quoted `"logs, pg_temp"` read as two schemas): a
/// quoted name as written, its `""` one quote; an unquoted one folded to lower case. NULL where
/// it pins none; `''` pins one empty name.
fn pinned_path(f: &str) -> String {
    format!(
        "(SELECT pg_catalog.array_agg(CASE WHEN pg_catalog.left(pg_catalog.btrim(m.part[1]), 1) OPERATOR(pg_catalog.=) \
           '\"'::pg_catalog.text THEN pg_catalog.replace(pg_catalog.substr(pg_catalog.btrim(m.part[1]), 2, \
           pg_catalog.length(pg_catalog.btrim(m.part[1])) OPERATOR(pg_catalog.-) 2), '\"\"'::pg_catalog.text, \
           '\"'::pg_catalog.text) ELSE pg_catalog.lower(pg_catalog.btrim(m.part[1])) END ORDER BY c.n, m.n)
         FROM pg_catalog.unnest({f}.proconfig) WITH ORDINALITY c(setting, n)
         CROSS JOIN LATERAL pg_catalog.regexp_matches(pg_catalog.substr(c.setting, 13),
           '\\s*(\"(?:[^\"]|\"\")*\"|[^,]*)\\s*(,|$)'::pg_catalog.text, 'g'::pg_catalog.text) WITH ORDINALITY m(part, n)
         WHERE c.setting OPERATOR(pg_catalog.~~) 'search\\_path=%'::pg_catalog.text
           AND pg_catalog.btrim(m.part[1]) OPERATOR(pg_catalog.<>) ''::pg_catalog.text)"
    )
}

/// Whether search path `path` (a `text[]`, see [`pinned_path`]) is safe for a function trusted
/// code runs: every schema on it is `pg_catalog`, `pg_temp`, or one that exists, a trusted role
/// owns and no untrusted role may create in (`$user` never). With `temp_last` (a function callers
/// ruin doesn't trust may run, whose temporary tables would be found first), `pg_temp` must be
/// listed, last.
fn path_safe(path: &str, temp_last: bool, version: ruin_core::Version, extra: &str) -> String {
    let eq = "OPERATOR(pg_catalog.=)";
    let last = format!("pg_catalog.array_length({path}, 1)");
    let temp = if temp_last {
        format!("{path}[{last}] {eq} 'pg_temp'::pg_catalog.text AND ")
    } else {
        String::new()
    };
    let temp_ok = if temp_last {
        format!("(q.name {eq} 'pg_temp'::pg_catalog.text AND q.n {eq} {last})")
    } else {
        format!("q.name {eq} 'pg_temp'::pg_catalog.text")
    };
    format!(
        "({path} IS NOT NULL AND {temp}NOT EXISTS (SELECT 1 FROM pg_catalog.unnest({path}) WITH ORDINALITY q(name, n)
            WHERE NOT (q.name {eq} 'pg_catalog'::pg_catalog.text OR {temp_ok}
              OR EXISTS (SELECT 1 FROM pg_catalog.pg_namespace s WHERE s.nspname::pg_catalog.text {eq} q.name
                AND {owner_trusted} AND NOT EXISTS (SELECT 1 FROM pg_catalog.aclexplode(s.nspacl) g
                  WHERE g.privilege_type {eq} 'CREATE'::pg_catalog.text AND NOT {grantee_trusted})))))",
        owner_trusted = trusted("s.nspowner", version, extra),
        grantee_trusted = trusted("g.grantee", version, extra)
    )
}

/// `SECURITY DEFINER` functions of a trusted role (ruin's included) with no search path of their
/// own that an untrusted role (or `PUBLIC`, as by default) may execute: the caller picks the path,
/// so a name in the function can resolve to the caller's object, which then runs as the owner,
/// who can change code ruin runs (round 4 of the #95 review). Every such function in the
/// database, not only those the managed tables use: any one is a way in. An extension's own
/// functions, and those in C, are left out (their names don't resolve through the caller's path
/// as SQL's do, or the user can't change them). The function, its owner, and who may call it.
fn pivots(version: ruin_core::Version, extra: &str) -> String {
    let eq = "OPERATOR(pg_catalog.=)";
    let path = pinned_path("f");
    let safe = path_safe("p.path", true, version, extra);
    // The cheap conditions first, fenced (`OFFSET 0`) so the trust checks run only on what they
    // leave (a handful of functions, where the whole catalog took a second).
    format!(
        "SELECT p.oid::pg_catalog.regprocedure::pg_catalog.text, {owner}, pg_catalog.string_agg(DISTINCT {who}, \
           ', '::pg_catalog.text), pg_catalog.array_to_string(p.path, ', '::pg_catalog.text)
         FROM (SELECT f.oid, f.proowner, f.proacl, {path} AS path FROM pg_catalog.pg_proc f
               JOIN pg_catalog.pg_language l ON l.oid {eq} f.prolang
               WHERE f.prosecdef AND NOT (l.lanname OPERATOR(pg_catalog.=) ANY ('{{c,internal}}'::pg_catalog.name[]))
                 AND f.pronamespace OPERATOR(pg_catalog.<>) ALL (ARRAY['pg_catalog'::pg_catalog.regnamespace::pg_catalog.oid,
                     'information_schema'::pg_catalog.regnamespace::pg_catalog.oid])
                 AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid {eq} \
                     'pg_proc'::pg_catalog.regclass::pg_catalog.oid AND d.objid {eq} f.oid AND d.deptype {eq} 'e'::\"char\")
               OFFSET 0) p
         CROSS JOIN LATERAL pg_catalog.aclexplode(coalesce(p.proacl, pg_catalog.acldefault('f'::\"char\", p.proowner))) a
         WHERE a.privilege_type {eq} 'EXECUTE'::pg_catalog.text AND NOT {safe} AND {owner_ok} AND NOT {who_ok}
         GROUP BY 1, 2, 4 ORDER BY 1",
        owner = role_name("p.proowner"),
        who = role_name("a.grantee"),
        owner_ok = trusted("p.proowner", version, extra),
        who_ok = trusted("a.grantee", version, extra)
    )
}

/// ruin's trigger functions in the managed schema that a role but their owner may execute.
const EXECUTABLE: &str = "SELECT p.oid::pg_catalog.regprocedure::pg_catalog.text,
       CASE WHEN a.grantee OPERATOR(pg_catalog.=) 0::pg_catalog.oid THEN 'PUBLIC'::pg_catalog.text
            ELSE pg_catalog.pg_get_userbyid(a.grantee)::pg_catalog.text END
  FROM pg_catalog.pg_proc p CROSS JOIN LATERAL pg_catalog.aclexplode(p.proacl) a
  WHERE p.pronamespace OPERATOR(pg_catalog.=) pg_catalog.current_schema()::pg_catalog.regnamespace::pg_catalog.oid
    AND p.proname::pg_catalog.text OPERATOR(pg_catalog.~~) '\\_ruin\\_sync\\_%'::pg_catalog.text
    AND a.privilege_type OPERATOR(pg_catalog.=) 'EXECUTE'::pg_catalog.text
    AND a.grantee OPERATOR(pg_catalog.<>) p.proowner
  ORDER BY 1, 2";

/// A digest of everything [`untrusted`] reads about the relations `names` (an SQL `text[]`, or
/// NULL for every one in the managed schema): their owners, privileges and row-level security, the
/// triggers, constraints, indexes, defaults, policies, rules and column types on them (each
/// redefinition too, by `xmin`), the roles and memberships, the search path's schemas and the
/// default privileges. While it is unchanged so is the check's answer (see `database::guard`).
/// Other functions, operators and types need no part in it: one an untrusted role owns is
/// reported whatever it does, so redefining it changes nothing, and giving it to another owner
/// takes membership in that role, which the memberships show. `SECURITY DEFINER` functions are in
/// it (#97 I): one a trusted role makes callable, or unpins, is a new finding.
pub(crate) fn fingerprint(names: &str, frozen: Option<(u32, &[String])>) -> String {
    // Inside a function whose search path is pinned, the session's schemas are given (`frozen`):
    // the managed schema's oid and the path's schemas.
    let (schema, schemas) = match frozen {
        Some((oid, path)) => (
            format!("{oid}::pg_catalog.oid"),
            format!(
                "ARRAY[{}]::pg_catalog.name[]",
                path.iter().map(|p| format!("'{}'", p.replace('\'', "''"))).collect::<Vec<_>>().join(", ")
            ),
        ),
        None => (
            "pg_catalog.current_schema()::pg_catalog.regnamespace::pg_catalog.oid".to_string(),
            "pg_catalog.current_schemas(false)".to_string(),
        ),
    };
    let eq = "OPERATOR(pg_catalog.=)";
    let agg = |cols: &str, from: &str| {
        format!(
            "(SELECT pg_catalog.string_agg(q.v, ';'::pg_catalog.text ORDER BY q.v) FROM (SELECT \
             pg_catalog.concat_ws(','::pg_catalog.text, {cols}) AS v FROM {from}) q)"
        )
    };
    let on_rel = |table: &str, col: &str| format!("{table} JOIN rel ON rel.oid {eq} {col}");
    let parts = [
        agg(
            "c.oid, c.relowner, c.relacl, c.relrowsecurity, c.relforcerowsecurity",
            "pg_catalog.pg_class c JOIN rel ON rel.oid OPERATOR(pg_catalog.=) c.oid",
        ),
        agg("t.oid, t.xmin, t.tgenabled", &on_rel("pg_catalog.pg_trigger t", "t.tgrelid")),
        agg("k.oid, k.xmin", &on_rel("pg_catalog.pg_constraint k", "k.conrelid")),
        agg("x.indexrelid, x.xmin", &on_rel("pg_catalog.pg_index x", "x.indrelid")),
        agg("d.oid, d.xmin", &on_rel("pg_catalog.pg_attrdef d", "d.adrelid")),
        agg("p.oid, p.xmin", &on_rel("pg_catalog.pg_policy p", "p.polrelid")),
        agg("w.oid, w.xmin", &on_rel("pg_catalog.pg_rewrite w", "w.ev_class")),
        agg(
            "a.attrelid, a.attnum, a.atttypid",
            &format!(
                "{} WHERE a.attnum OPERATOR(pg_catalog.>) 0::pg_catalog.int2",
                on_rel("pg_catalog.pg_attribute a", "a.attrelid")
            ),
        ),
        agg(
            "r.oid, r.rolname, r.rolsuper, r.rolcreaterole, r.rolcanlogin, r.rolbypassrls",
            "pg_catalog.pg_roles r",
        ),
        agg("m.roleid, m.member, m.admin_option, m.xmin", "pg_catalog.pg_auth_members m"),
        agg(
            "s.oid, s.nspowner, s.nspacl",
            &format!("pg_catalog.pg_namespace s WHERE s.nspname OPERATOR(pg_catalog.=) ANY ({schemas})"),
        ),
        agg("da.oid, da.xmin", "pg_catalog.pg_default_acl da"),
        // Definer functions (#97 I): a pivot made or loosened mid-backfill shows at the next batch.
        agg(
            "pf.oid, pf.xmin, pf.proowner, pf.proacl, pf.proconfig",
            "pg_catalog.pg_proc pf WHERE pf.prosecdef AND pf.pronamespace OPERATOR(pg_catalog.<>) \
             'pg_catalog'::pg_catalog.regnamespace::pg_catalog.oid",
        ),
    ];
    format!(
        "WITH rel AS (SELECT c.oid FROM pg_catalog.pg_class c WHERE c.relnamespace {eq} {schema} AND ({names} IS NULL OR \
         c.relname::pg_catalog.text {eq} ANY ({names}) OR c.relname::pg_catalog.text OPERATOR(pg_catalog.~~) \
         '\\_ruin\\_%'::pg_catalog.text)) SELECT pg_catalog.md5(pg_catalog.concat_ws('|'::pg_catalog.text, {}))",
        parts.join(", ")
    )
}

/// What lets a role that can't act as ruin's role run code as ruin's role here (see
/// `ruin_core::Database::untrusted_roles` and `docs/design/security.md`). `relations` are the
/// tables and views ruin works with (`None`: every one in the managed schema). Every statement
/// here resolves only to `pg_catalog`, so it is safe to run before anything else.
pub(crate) fn untrusted(
    client: &mut impl postgres::GenericClient,
    version: ruin_core::Version,
    relations: Option<&[String]>,
    trusted_roles: &[String],
    configured_path: &str,
) -> ruin_core::Result<Vec<Untrusted>> {
    use crate::database::pg_err;
    let me: String = client.query_one("SELECT CURRENT_USER::pg_catalog.text", &[]).map_err(pg_err)?.get(0);
    // The path as configured (before ruin pinned it, which resolves `$user`), or as set since.
    let path: String =
        client.query_one("SELECT pg_catalog.current_setting('search_path')", &[]).map_err(pg_err)?.get(0);
    let rels: Option<Vec<String>> = relations.map(<[String]>::to_vec);
    let extra = if trusted_roles.is_empty() {
        "'{}'::pg_catalog.text[]".to_string()
    } else {
        let names: Vec<String> =
            trusted_roles.iter().map(|r| format!("'{}'", r.replace('\'', "''"))).collect();
        format!("ARRAY[{}]::pg_catalog.text[]", names.join(", "))
    };
    let extra = extra.as_str();
    let mut out = Vec::new();
    let mut say = |message: String| out.push(Untrusted { message, trigger: None });
    // A role trusted by name that doesn't exist: a role allowed to create roles could make it.
    for name in trusted_roles {
        let exists = client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname OPERATOR(pg_catalog.=) $1::pg_catalog.text)",
                &[name],
            )
            .map_err(pg_err)?
            .get::<_, bool>(0);
        if !exists {
            say(format!(
                "role {name} is trusted by name (trusted_roles, --trust-role) but doesn't exist: a role allowed to \
                 create roles could create it and be trusted. Fix: drop it from the list, or create it"
            ));
        }
    }
    for row in client.query(&creators(version, extra), &[]).map_err(pg_err)? {
        let (schema, role, owner, kept, grantees, via_dbo): (
            String,
            String,
            bool,
            bool,
            Option<Vec<String>>,
            bool,
        ) = (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4), row.get(5));
        let grantees = grantees.unwrap_or_default();
        let user = if (configured_path.contains("$user") || path.contains("$user")) && schema == me {
            " (it is on the path through \"$user\", which names it after ruin's role)"
        } else {
            ""
        };
        let trust = if role == "PUBLIC" {
            String::new()
        } else {
            format!("; or, if {role} is yours, trust it (trusted_roles in ruin.toml, or --trust-role {role})")
        };
        let fix = if owner {
            format!(
                "make ruin's role the schema's owner (ALTER SCHEMA \"{schema}\" OWNER TO \"{me}\"), or manage another \
                 schema{trust}"
            )
        } else {
            let from: Vec<String> = grantees
                .iter()
                .map(|g| if g == "PUBLIC" { g.clone() } else { format!("\"{}\"", g.replace('"', "\"\"")) })
                .collect();
            let revoke = format!("REVOKE CREATE ON SCHEMA \"{schema}\" FROM {}", from.join(", "));
            if kept {
                revoke
            } else {
                // Ruin's role creates its tables there through this very grant (`public` before
                // Postgres 15): it needs its own first.
                format!(
                    "first let ruin's role create there itself (GRANT CREATE ON SCHEMA \"{schema}\" TO \"{me}\", or \
                     ALTER SCHEMA \"{schema}\" OWNER TO \"{me}\", as the schema's owner or a superuser), since it \
                     creates its tables there through this grant now; then {revoke}"
                )
            }
        };
        let fix = if owner { fix } else { format!("{fix}{trust}") };
        let via = if via_dbo { " (as the database's owner, through pg_database_owner)" } else { "" };
        let how = if owner { "owns schema" } else { "can create objects in schema" };
        say(format!(
            "role {role} {how} {schema}{via}, which is on ruin's search path{user}: an operator, function or table it \
             makes there can take the place of what ruin's statements and the schema's own SQL mean, and run as \
             ruin's role ({me}). Fix: {fix}"
        ));
    }
    for row in client.query(&owners(version, extra), &[&rels]).map_err(pg_err)? {
        let (name, kind, owner): (String, String, String) = (row.get(0), row.get(1), row.get(2));
        let what = if kind == "view" {
            "a function its query calls runs as whoever reads it, ruin's role included"
        } else {
            "it can attach code to it (a trigger, a check, an index expression, a policy) that runs as ruin's \
             role whenever ruin writes it"
        };
        say(format!(
            "{kind} {name} is owned by role {owner}, which ruin's role ({me}) can't trust: {owner}, or a role that \
             can log in and act as it, can't act as ruin's role, and {what}. Fix: run ruin as {owner} (add \
             `options=-c%20role%3D{owner}` to the database URL, or SET ROLE in the role's settings), with every role \
             that can act as {owner} able to act as ruin's; or make ruin's role the owner (ALTER {} \"{name}\" OWNER \
             TO \"{me}\"); or, if {owner} is yours, trust it (trusted_roles in ruin.toml, or --trust-role {owner})",
            kind.to_uppercase()
        ));
    }
    for row in client.query(&default_triggers(version, extra), &[]).map_err(pg_err)? {
        let (schema, role, grantee): (Option<String>, String, Option<String>) =
            (row.get(0), row.get(1), row.get(2));
        let grantee = grantee.map_or("PUBLIC".to_string(), |g| format!("\"{}\"", g.replace('"', "\"\"")));
        let (where_, in_schema) = match &schema {
            Some(s) => (format!("in schema {s}"), format!(" IN SCHEMA \"{s}\"")),
            None => ("anywhere".to_string(), String::new()),
        };
        say(format!(
            "default privileges give role {role} TRIGGER on every table ruin's role ({me}) creates {where_}: \
             the tables ruin creates would let {role} add a trigger that runs as ruin's role when ruin writes them. \
             Fix: ALTER DEFAULT PRIVILEGES FOR ROLE \"{me}\"{in_schema} REVOKE TRIGGER ON TABLES FROM {grantee}"
        ));
    }
    for row in client.query(&trigger_holders(version, extra), &[&rels]).map_err(pg_err)? {
        let (name, role): (String, String) = (row.get(0), row.get(1));
        say(format!(
            "role {role} holds TRIGGER on {name} (GRANT ALL includes it): it can add a trigger at any moment, \
             which runs as ruin's role when ruin writes {name}. Fix: REVOKE TRIGGER ON \"{name}\" FROM {role}"
        ));
    }
    for row in client.query(&code(version, extra), &[&rels]).map_err(pg_err)? {
        let (name, what, object, owner, path): (String, String, String, String, Option<String>) =
            (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4));
        if let Some(path) = path {
            // Its owner is trusted, but its pinned path names a schema an untrusted role owns or
            // can create in (#97 E): what it calls by name can be planted there.
            say(format!(
                "{what} on {name} uses {object}, whose search path `{path}` names a schema a role ruin's role \
                 ({me}) doesn't trust owns or can create in: a function, operator or table planted there takes the \
                 place of what it names, and runs as ruin's role when ruin writes (or reads) {name}. Fix: ALTER \
                 FUNCTION {} SET search_path = pg_catalog, <trusted schemas it uses>, pg_temp; or fix the schema's \
                 owner and grants",
                object.trim_start_matches("function ")
            ));
            continue;
        }
        say(format!(
            "{what} on {name} uses {object}, owned by role {owner}, which ruin's role ({me}) can't trust (it, or a \
             role that can log in and act as it, can't act as ruin's role): {owner} can change what it does, and \
             it runs as ruin's role when ruin writes (or reads) {name}. Fix: give it to ruin's role (ALTER ... \
             OWNER TO \"{me}\"), or, if {owner} is yours, trust it (trusted_roles in ruin.toml, or --trust-role \
             {owner})"
        ));
    }
    for row in client.query(&pivots(version, extra), &[]).map_err(pg_err)? {
        let (function, owner, who, path): (String, String, String, Option<String>) =
            (row.get(0), row.get(1), row.get(2), row.get(3));
        let how = match path {
            None => "with no search path of its own (a caller picks it)".to_string(),
            Some(p) => format!(
                "with search path `{p}`, which doesn't end in pg_temp (where a caller's temporary tables are found \
                 first) or names a schema a role ruin's role doesn't trust owns or can create in"
            ),
        };
        say(format!(
            "function {function} is SECURITY DEFINER, owned by {owner} (which ruin's role trusts), {how}, and {who} \
             may execute it: a name in it can resolve to the caller's own function, operator or table, which then \
             runs as {owner}, who can change code ruin runs. Fix: ALTER FUNCTION {function} SET search_path = \
             pg_catalog, <trusted schemas it uses>, pg_temp; or REVOKE EXECUTE ON FUNCTION {function} FROM {who}"
        ));
    }
    for row in client.query(EXECUTABLE, &[]).map_err(pg_err)? {
        let (function, role): (String, String) = (row.get(0), row.get(1));
        say(format!(
            "role {role} may execute ruin's trigger function {function} (granted by default privileges or ON ALL \
             FUNCTIONS): it runs as a fixed role. Fix: REVOKE EXECUTE ON FUNCTION {function} FROM {role}"
        ));
    }
    for row in client.query(&triggers(version, extra), &[&rels]).map_err(pg_err)? {
        let (name, trigger, function, owner): (String, String, String, String) =
            (row.get(0), row.get(1), row.get(2), row.get(3));
        out.push(Untrusted {
            message: format!(
                "trigger {trigger} on {name} (function {function}, owned by {owner}) wasn't made by ruin: it runs, \
                 with its WHEN clause and arguments, as ruin's role whenever ruin writes {name}. Fix: drop it, or, \
                 if a role ruin's role trusts made it, allow it with an `ignore {{ triggers = [\"{name}.{trigger}\"] }}` \
                 rule in the schema files"
            ),
            trigger: Some((name, trigger)),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::qualify;

    #[test]
    fn print_fingerprint() {
        if std::env::var("RUIN_PRINT_FP").is_ok() {
            println!("{}", super::fingerprint("ARRAY['users']::pg_catalog.text[]", None));
            println!("{}", super::pivots(ruin_core::Version::new(17, 0, 0), "'{}'::pg_catalog.text[]"));
        }
    }

    #[test]
    fn qualifies_calls_outside_quotes() {
        assert_eq!(
            qualify("SELECT unnest(x), pg_catalog.lower(y), my_lower(z), format('lower(%L)', \"unnest\"(w))"),
            "SELECT pg_catalog.unnest(x), pg_catalog.lower(y), my_lower(z), pg_catalog.format('lower(%L)', \
             \"unnest\"(w))"
        );
        assert_eq!(qualify("SELECT 'it''s unnest(' || lower (a)"), "SELECT 'it''s unnest(' || lower (a)");
    }
}
