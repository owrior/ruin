# Security: code other roles can make ruin run (Postgres)

Issues #89 and #88, after PR #86 hardened the table rebuild. Built in two rounds; the second
answers an adversarial review of the first (its findings are numbered as the review numbered
them, in [Review findings](#review-findings)). This note records the threat, the guarantees,
the decisions and what is left open.

## The threat

ruin usually runs as a privileged role: the owner of the managed tables, often a superuser.
Apps and people run as other roles. Any of these lets such a role run code **as ruin's role**:

1. **Search path hijack.** Postgres resolves operators and functions through the search path,
   and prefers an *exact* match for the argument types anywhere on the path over a `pg_catalog`
   one that needs a cast, is polymorphic or variadic. A role that can create in a schema on the
   path (it was granted `CREATE`, or it owns the schema: the database's owner owns `public`
   from Postgres 15, through `pg_database_owner`) plants `public.=(varchar, varchar)`,
   `public.~~(name, name)`, `public.=(oid, regclass)`, `public.unnest(smallint[])`,
   `public.format(text, regclass)`, ... and it runs inside ruin's own statements: state reads
   (`_ruin_meta`), introspection, reference data, the rebuild's machinery, and the triggers.
2. **Tables made beforehand.** A role with `CREATE` makes a table under a name the schema files
   declare, with a trigger, before ruin does; ruin adopted it ("No changes").
3. **Tables another role owns.** The owner can attach code at any time: a `NOT VALID` check
   calling its function (which ruin didn't see), an expression index over a function it later
   redefines, a trigger, a policy. ruin's writes ran all of it as ruin's role, and since #86 so
   did the rebuild's `SECURITY DEFINER` copy triggers on ordinary app writes.
4. **Triggers another role adds** with the `TRIGGER` privilege (which `GRANT ALL` includes),
   whatever function they call: the payload can sit in the `WHEN` clause or the arguments.
5. **Functions another role owns** that a managed table runs (trigger, check, index, default,
   policy, view, a domain's check): the owner can redefine them, or make a `SECURITY DEFINER`
   one `SECURITY INVOKER`, whenever it likes.
6. **#88**: the split/merge sync triggers write the *other* table, but were `SECURITY INVOKER`: an
   app role with DML on only its own side got `permission denied`.

## Guarantees

**By default** (no `--allow-untrusted-roles`), Postgres `plan`, `apply`, `feature set/advance`,
`dump` and `init --from-db` refuse before reading anything but the catalog, and with ruin's own
catalog statements resolving only to `pg_catalog`, whenever a role that can't already act as
ruin's role:

- owns, or can create in, a schema on ruin's search path (vectors 1, 2; `$user` included);
- owns a table or view the schema files declare (or a former name, or one of ruin's `_ruin_*`
  tables; with `dump`/`init`, any in the schema) (vectors 2, 3);
- holds `TRIGGER` on one (vector 4);
- owns code one of them runs, directly or through an operator or a column's (domain) type,
  `SECURITY DEFINER` or not (vector 5);
- may execute one of ruin's trigger functions;

or a trigger ruin didn't make is on one of them, unless an `ignore` rule allows it (vector 4).
The same checks run again inside every transaction of the plan, and before every batch of a
backfill outside one, once ruin holds `ROW EXCLUSIVE` on the tables (which lets the app's reads
and writes through but no new trigger, owner, constraint or index), so nothing found clean at
the start can change before ruin's statements run. Under these conditions **no role ruin's role
doesn't trust can make ruin run its code**: nothing on ruin's path is theirs, nothing on the
tables is theirs, and nothing can be added.

**With `--allow-untrusted-roles`** (or `allow_untrusted_roles = true` for an environment) the
refusals become warnings, and the guarantee narrows to **ruin's own statements**: they still
resolve only to `pg_catalog`, the trigger functions that write another table still run pinned
and locked down, and ruin's temporary tables can't be shadowed. What it does *not* cover then:

- the schema files' own SQL (defaults, checks, views, transforms, `using`/`reverse`, data steps,
  verify queries) resolves through the path, by design (it calls the schema's own functions and
  types unqualified): a planted `=(varchar, varchar)` in a declared check or a step runs;
- code attached to the tables (by their owner, or through `TRIGGER`) runs as ruin's role when
  ruin writes them, and as the trigger's definer when the app does.

`features --live` and reading a recorded stage only warn: they run nothing but ruin's own
statements there.

## Decisions

### 1. Refuse by default, with an override

"Can act as ruin's role" is `pg_has_role(role, current_user, 'SET')` on Postgres 16 and later
(where a member granted with `SET FALSE` can't `SET ROLE`, and may also lack `INHERIT`), and
`'MEMBER'` before (where membership always allows `SET ROLE`); `pg_database_owner` stands for
the database's owner; `PUBLIC` never. Such a role gains nothing by making ruin run its code.

Refusing rather than warning: the attack needs nothing but `CREATE` on `public` (every role had
it before Postgres 15) or owning the database (common: `CREATE DATABASE app OWNER app`), and
`plan` already evaluates the schema's own SQL (prechecks, data reads, verify queries), so a
warning would come too late. Each finding comes with its fix (`REVOKE CREATE ON SCHEMA ...`,
`ALTER TABLE ... OWNER TO`, `REVOKE TRIGGER`, dropping or allowing the trigger, `ALTER FUNCTION
... OWNER TO`, `REVOKE EXECUTE`).

**Schema owners count** (first round left them out, review finding 1): an operator in a schema
on the path needs no table to hijack ruin's statements, so an untrusted owner of such a schema
is as dangerous as a grantee. **`$user`** (finding 2) resolves to a schema named after ruin's
role; if another role made it, it owns it and is reported (the message says the schema is on the
path through `$user`). ruin still manages whatever schema the connection's path names first (a
role-named schema is a common setup); refusing an untrusted owner is what keeps a hijacked
`$user` from mattering.

**Triggers ruin didn't make** (finding 3) are reported whatever their function: checking only
the function (first round) missed a payload in the `WHEN` clause, a domain cast or a trusted
dynamic-SQL function fed by `TG_ARGV`. ruin's own are named `_ruin_sync_*` after their function,
in the same schema, owned by a trusted role, with no `WHEN` clause and no arguments. Audit
triggers are common, so a trigger can be allowed with an `ignore` rule (`ignore { triggers =
["table.trigger"] }`): the schema files then say the user trusts it. Roles holding `TRIGGER` are
reported too, since they could add one at any moment. Code a table runs is found through
`pg_depend` from its triggers, constraints, indexes, defaults and generated expressions,
policies, rules and columns' types (following domains to their constraints), as functions,
operators (and their functions) and types; `SECURITY DEFINER` functions are no longer exempt.

### 2. Checked again inside each transaction (finding 4)

The check at the start of a command can be raced: an apply waits for a lock, and meanwhile a
trigger is added, or a table changes hands. `Database::set_trust` hands the policy (allowed or
not, and the `ignore` rules) to the connection; Postgres then, in each transaction of the plan,
takes `ROW EXCLUSIVE` on the tables the transaction's statements lock (`LOCK TABLE`, in oid
order) and runs the checks for them before anything else, and wraps each batch of a backfill
outside a transaction in one doing the same; a data step's transaction checks every table.
`ROW EXCLUSIVE` conflicts with `CREATE TRIGGER`, `ALTER TABLE ... OWNER`, adding a constraint and
building an index (`SHARE ROW EXCLUSIVE` and up), and with nothing the app does. Functions need
no lock: one an untrusted role owns is reported whatever it is. A step outside a transaction
that isn't batched (`CREATE INDEX CONCURRENTLY`, a check) is checked just before it (an index
build runs as the table's owner anyway). The core-level API (tests, the simulator) sets no
policy and checks nothing.

### 3. ruin's own statements resolve only to `pg_catalog`

- **Session.** On connecting, ruin pins `search_path` to the schemas the connection was
  configured with, in order, without `pg_catalog` (searched first when not listed; a configured
  `app, pg_catalog` would have searched `app` first) and with `pg_temp` last. The managed schema
  stays the current schema (the target of unqualified `CREATE`, and what introspection reads).
  A data step's SQL may `SET search_path`; the path is pinned again after each.
- **Why not `pg_catalog, pg_temp` for ruin's own statements** (the review's suggestion): ruin's
  generated SQL is schema-agnostic. Its DDL names relations unqualified (and is shown and
  snapshotted that way, and planned offline by `ruin diff`), its DO blocks run the schema's own
  SQL (a recreated view) and dynamic DDL by name, and introspection's `format_type`,
  `pg_get_viewdef`, `pg_get_expr` and `pg_get_constraintdef` print names qualified unless they
  are on the path, so every plan would change. Search-path order can't stop an exact-match hijack
  anyway: only resolving to `pg_catalog` can. So ruin's statements are written to:
  - call every function qualified (`catalog::qualify` rewrites a known list, skipping literals
    and quoted identifiers; a multi-argument `unnest` in `FROM` becomes `ROWS FROM (...)`, the
    special form working only unqualified);
  - use operators only between types `pg_catalog` has an exact operator for: `regclass` and
    `regnamespace` cast to `oid`, `name` cast to `text` before `||`, `LIKE` and `!~` (an unknown
    literal takes the other side's type, and `pg_catalog` has `~~(name, text)`, not `(name,
    name)`), `0::oid`, `= ANY (ARRAY[...])` rather than `IN`; or `OPERATOR(pg_catalog.=)`
    where the types are the app's (`_ruin_meta.key`, reference data keys, the triggers);
  - compare the app's values in triggers as text (below).
- **The proof is the trap test** (`fixtures_resist_planted_operators`,
  `lifecycles_resist_planted_operators`, `ruin_testkit::trap_set_sql`): before ruin first
  connects, the database's owner plants a trap for every comparison, pattern and concatenation
  operator (`=`, `<>`, `<`, `>`, `<=`, `>=`, `~~`, `!~~`, `~~*`, `!~~*`, `~`, `!~`, `||`) over
  every pair of `name`, `text`, `varchar`, `bpchar`, `oid`, `regclass`, `regnamespace`,
  `regproc`, `regtype`, `int2`, `int4`, `int8` and `"char"` (2,197 operators), and for the
  functions ruin's statements call where `pg_catalog`'s match is inexact (`unnest`, `format` with
  one to three arguments of several types, `quote_ident`, `quote_literal`, `setval(text, ...)`,
  `col_description`, `left`, `convert_to`, `to_regclass`, `array_to_string`, `octet_length`,
  `length`, `lower`, `upper`, `replace`, `regexp_replace`, `substr`). Each records the statement
  and call stack when it runs as a superuser while armed. Every fixture is then planned,
  pre-checked, applied (from, then to), re-planned and dumped, once with ruin managing `public`
  and once managing its own schema with `public` after it on the path; and the lifecycle walks
  (rebuild through swap and back, splits and merges, column rename and tighten, enum rename,
  table rename, view switching, data steps, published features, roles and grants) run armed
  through every stage, the app's writes included. No trap may fire in ruin's statements. Hits in
  the schema files' own SQL are listed by fixture (`SCHEMA_SQL_HITS`: a data step's `lower(email)`
  and `slug = '...'` on varchar, a declared `IN` check on varchar) and in the walks' own test SQL
  (`WALK_SQL`). Reverting one fix (`coalesce(k.coll, 0) = 0` in index introspection) makes the
  fixture test report 240 problems.

### 4. Ruin's triggers

- **Writing another table** (split/merge links, #88; the rebuild's copies, #86): `SECURITY
  DEFINER`, `SET search_path = pg_catalog, pg_temp`, every relation qualified with the managed
  schema (substituted at creation), keys and `TG_OP` compared with `OPERATOR(pg_catalog.=)`,
  values as text. Where a moved column has a declared default (schema-file SQL), the path is
  `pg_catalog` then the session's (every configured schema, not only the managed one: a default
  may call a function in `public`). Each starts by checking `TG_RELID` against the table it was
  made for (by oid, substituted at creation, so renames don't matter) and raises otherwise
  (finding 8: a role that may execute it could attach it to a temporary table of its own and
  write through it as the definer). `EXECUTE` is revoked from `PUBLIC` and from every role
  granted it, default privileges and `GRANT ... ON ALL FUNCTIONS` included; a grant appearing
  later is reported.
- **Definer.** A link trigger runs as the owner of the tables it touches where one role owns
  them all (the function is handed over with `ALTER FUNCTION ... OWNER TO`), else as ruin's role:
  code that owner attaches to its tables then runs as the owner, who could run it anyway
  (`link_triggers_run_as_the_tables_owner`). The copy triggers stay ruin's: the tables they write
  are the shadow and the old table, which `only_ruin` hands to ruin's role alone. In the default
  configuration the owner is trusted either way; an untrusted one is refused.
- **Same-table** (column `replaces`, column groups): `SECURITY INVOKER`, unpinned (they run the
  schema files' transforms, and write only their own table), but their own comparisons are text
  comparisons and `TG_OP` uses `pg_catalog`'s `=`, so a ruin backfill firing them resolves none of
  ruin's operators through the path (the first round left these as a gap). The enum rename
  trigger compares as text already.
- **Temporary tables** (finding 7): the swap's `_ruin_view_acl` and `_ruin_view_owner` are created
  and read as `pg_temp.` (with `pg_temp` last on the path, a table of that name in `public` was
  read instead); the grants it, `carry_over` and the compatibility views put back are built with
  `%I` from the grantee's oid and the column's name, the privilege checked against the ones
  Postgres has (`rebuild_temp_tables_are_never_shadowed`).

### 5. `NOT VALID` checks are schema differences

ruin never leaves a `NOT VALID` check (a failed validation drops it). Introspection reads one
with ` NOT VALID` after its expression (`ruin_core::checks::NOT_VALID`), which no declared check
equals: an undeclared one is dropped by the next plan, a declared one added again and
validated. `ruin dump` and `init` now write it as a declared check, and say so: the first apply
validates it (or fails on the rows that break it), so it can't stay unseen (the first round put
it in `ignore`).

### 6. Upgrades

Changed trigger bodies are renamed, so the first apply on an older database replaces them
once, in one transaction. The rules versions moved: link triggers `LINK_RULES` 2 → 3, copy
triggers `COPY_RULES` 3 → 4, column and group triggers `SAME_TABLE_RULES` 3 (was `SYNC_RULES`
2). Only Postgres' bodies changed, so `adopt_sync_names` keeps a trigger made under the previous
rules on MySQL and SQLite (`link_triggers_under_older_rules_are_replaced_on_postgres_only`, and
the upgrade tests `legacy_sync_names_are_kept`, `shadowed_lookup_names_survive_upgrade_and_rename`
and `single_column_sync_names_are_unchanged`, which now expect the one replacement on Postgres).
On Postgres an older database mid-feature plans only `- drop sync trigger` / `+ create sync
trigger` pairs, then "No changes"; everything else plans "No changes" on every engine (checked
with databases built by the previous `main`, see the PR).

## Review findings

1. Schema owner never reported (`pg_database_owner`, `AUTHORIZATION`): owners count, resolved.
2. `$user` hijack: its owner is reported; the message names `$user`.
3. `TRIGGER` privilege enough: any trigger ruin didn't make is reported (allowable by `ignore`);
   `TRIGGER` holders, domain constraints, columns' types and operators' functions are followed;
   no `SECURITY DEFINER` exemption.
4. Time of check to time of use: checked again inside every transaction and batch, under
   `ROW EXCLUSIVE`.
5. `pg_has_role(..., 'MEMBER')` on 16+: `'SET'` there.
6. `dump` and `init` skipped the check: both check first (init before `dump_state`); `features`
   and reading a stage warn.
7. Temporary tables shadowed with `pg_temp` last: `pg_temp.` everywhere; grants built with `%I`
   and checked privileges.
8. Definer functions callable through default privileges and attachable elsewhere: every
   `EXECUTE` grant revoked, `TG_RELID` checked.

Unqualified statements the review listed (introspection's `LIKE`/`!~` on `name`, `conrelid =
'...'::regclass`, `setval(pg_get_serial_sequence(...))`, the rebuild's pkey rename, sequence
carry-over, `only_ruin`, `carry_over`, `rebuild_checks`, the same-table syncs' `IS DISTINCT
FROM`): all rewritten as above, and covered by the trap test. Smaller items: `NOT VALID` checks in
dumps (decision 5), a step's `SET search_path` (re-pinned), link-default path (all configured
schemas). The reported "dependency cycle" for a moved column with a default the old column lacks
did not reproduce on `main` (PG 17, SQLite) with a split of one or two moved columns; it needs a
repro before it is filed.

## Left open

- **Schema-file SQL** resolves through the path by design; with `--allow-untrusted-roles` and an
  untrusted role able to create on the path, a declared check, default, view, transform or step
  comparing `varchar` with `=` can be hijacked. The default refusal is the defence.
- **A function a trusted function calls** is not followed: only direct dependencies. Its owner is
  trusted; what it calls dynamically is its business.
- **`REFERENCES`** isn't reported: a foreign key's actions run as the referencing table's owner,
  not ruin.
- **Same-table triggers** are `SECURITY INVOKER`: an app role writing runs their transforms as
  itself, as before.
- The check covers the connection's schema; objects in schemas off the path matter only through
  dependencies, which are followed.
- MySQL and SQLite have no search path; MySQL triggers run as their definer (ruin) already and
  MySQL has no operator overloading; SQLite has no roles.
