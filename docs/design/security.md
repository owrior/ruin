# Security: code other roles can make ruin run (Postgres)

Issues #89 and #88, after PR #86 hardened the table rebuild. Built in five rounds; the second
answers an adversarial review of the first, the third a review of regressions, upgrades and
usability, the fourth a final security pass, the fifth a second regression review (their findings are numbered as the reviews numbered them, in
[Review findings](#review-findings)). This note records the threat, the guarantees,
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
catalog statements resolving only to `pg_catalog`, whenever a role ruin's role can't trust
(decision 1):

- owns, or can create in, a schema on ruin's search path (vectors 1, 2; `$user` included);
- owns a table or view the schema files declare (or a former name, or one of ruin's `_ruin_*`
  tables; with `dump`/`init`, any in the schema) (vectors 2, 3);
- holds `TRIGGER` on one (vector 4);
- owns code one of them runs, directly or through an operator or a column's (domain) type,
  `SECURITY DEFINER` or not (vector 5), or owns or can create in a schema such code's own pinned
  search path names (#97 E);
- may execute one of ruin's trigger functions;
- may execute a `SECURITY DEFINER` function a trusted role owns whose search path isn't safe
  (none of its own, or one not ending in `pg_temp` or naming a schema an untrusted role owns or
  can create in; round 4, below);
- is named in `trusted_roles` but doesn't exist (a role allowed to create roles could make it);
- would get `TRIGGER` on the tables ruin creates through default privileges (round 5);

or a trigger ruin didn't make is on one of them, unless an `ignore` rule allows it or only
trusted roles could have made it (vector 4; round 5, below).
The same checks run again inside every transaction of the plan, and before every batch of a
backfill outside one, once ruin holds `ROW EXCLUSIVE` on the tables (which lets the app's reads
and writes through but no new trigger, owner, constraint or index), so nothing found clean at
the start can change before ruin's statements run. Under these conditions **no role ruin's role
doesn't trust can make ruin run its code**: nothing on ruin's path is theirs, nothing on the
tables is theirs, and nothing can be added.

**Roles trusted by name** (`--trust-role`, or `trusted_roles = [...]` for an environment) are no
finding: for a role that is yours but the model can't see as safe (a platform's admin role, an
owner role some app role is also a member of, on purpose). The guarantee then holds for every
other role.

**With `--allow-untrusted-roles`** (or `allow_untrusted_roles = true` for an environment), the
last resort, the refusals become warnings (loudly, saying what still holds), and the guarantee narrows to **ruin's own statements**: they still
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

**Who is trusted** (third round, finding 4; the first two had the direction wrong for owner
roles). A role X is trusted with code ruin runs when it is ruin's role, is named in
`trusted_roles`, or **every role that can log in and act as X can also act as ruin's role**. The
roles that can act as X are its members, however indirectly (`pg_has_role(r, X, 'MEMBER')`,
INHERIT and SET options aside: being able to use X's privileges at all is enough to attach code
to X's tables), with X itself where it can log in, and the roles that can make themselves members:
those holding `ADMIN OPTION` on X (directly or through a role they're in), and, before Postgres
16, every role with `CREATEROLE`, which could grant itself any role but a superuser one (round 4,
finding A, and #97 F: a member of a `NOLOGIN` group with it, by `SET ROLE`, too; a
`CREATEROLE` login role granted itself the owner group, redefined the group's
function a declared check calls, and dropped the membership again; redefining a function takes no
table lock, so only counting it among the group's actors stops it). One of them can act as ruin's
role when it is a superuser, or can `SET ROLE` to ruin's role or to a superuser (or make itself
able to, the same ways) (`pg_has_role(..., 'SET')` from
Postgres 16, where a member granted with `SET FALSE` can't, and `'MEMBER'` before, where
membership always allows it). `pg_database_owner` stands for the database's owner; `PUBLIC`
never. So:

- a group role owning the tables (`NOLOGIN`, ruin's role `deploy` its only member) is trusted:
  whoever can act as it can act as `deploy` anyway. The refusal's fix for an owner names this
  setup: run ruin as the owner (`options=-c role=app_owner` in the URL, or `SET ROLE` in the
  role's settings), or trust it by name;
- the same group with the app's login role also a member is not: the app could attach a trigger
  to the group's tables that ruin's writes would run;
- a role that can act as ruin's role (ruin's role is a member of nothing it needs) is trusted, as
  before: it gains nothing by making ruin run its code;
- a `NOLOGIN` role nobody can act as (no members) is trusted: no one but a superuser can use it.

Refusing rather than warning: the attack needs nothing but `CREATE` on `public` (every role had
it before Postgres 15) or owning the database (common: `CREATE DATABASE app OWNER app`), and
`plan` already evaluates the schema's own SQL (prechecks, data reads, verify queries), so a
warning would come too late. Each finding comes with its fix (`REVOKE CREATE ON SCHEMA ...`,
`ALTER TABLE ... OWNER TO`, running ruin as the owner, `REVOKE TRIGGER`, dropping or allowing the
trigger, `ALTER FUNCTION ... OWNER TO`, `REVOKE EXECUTE`, trusting a role by name).

**Default installs before Postgres 15** (finding 3): `public` belongs to the bootstrap superuser
and `PUBLIC` holds `CREATE`, through which alone a non-superuser ruin role creates its tables.
Revoking first would leave ruin unable to create anything, so where ruin's role has no `CREATE`
there of its own (owner, or a grant to it or a role whose privileges it has), the fix says to
grant it (`GRANT CREATE ON SCHEMA public TO <ruin's role>`, or `ALTER SCHEMA public OWNER TO`)
first, then revoke `PUBLIC`'s (`default_public_schema_setups_get_a_working_fix` follows it on
14, and finds 15's default clean).

**`SECURITY DEFINER` functions of trusted roles** (round 4, finding B). One with no
`search_path` of its own runs with its caller's: a role that may call it (`PUBLIC`, by default)
sets a path starting with a schema of its own, where a function or operator named as the
definer's body names one takes its place, and runs as the definer, a trusted role, which can then
redefine code ruin runs (or, owned by ruin's role, act as ruin outright). The check reports every
such function in the database (not only those the managed tables use: any one is a way in, and
the schema it lives in needn't be on ruin's path), owned by ruin's role or a role it trusts,
written in a language that resolves names (not C), that an untrusted role or `PUBLIC` may
execute. Extensions' own functions are left out: the user can't change them, and they are the
extension's (and superuser's) to get right. A pinned path counts only when it ends in `pg_temp`
(listed earlier, or left out, a caller's temporary table is found before the function's own,
`search_path = ''` included) and every other schema on it is `pg_catalog` or one that exists, a
trusted role owns, and no untrusted role can create in (`$user` never counts). The path is read as
Postgres reads it (#97 H: split at commas first, a quoted `"logs, pg_temp"` counted as listing
`pg_temp`): quoted names as written, `""` one quote, unquoted ones folded to lower case. The same
test, without the `pg_temp` rule (only ruin's own session runs them, whose temporary tables are
its own), applies to every function the managed tables run (#97 E: a trusted owner's trigger
function pinned to `util, pg_temp`, `util` writable, made the attacker superuser): round 4's
verification reached superuser through `SET search_path = util, pg_catalog` with `util`
writable, and through `SET search_path = logs` with a temporary `audit_log`. Fix: `ALTER
FUNCTION ... SET search_path = pg_catalog, <trusted schemas>, pg_temp`, or revoke `EXECUTE`.

**Policies** (finding 5) run only where ruin's role doesn't bypass row-level security: a
superuser or `BYPASSRLS` role does, and so does the table's owner (or a role with its
privileges) unless the table forces RLS; and only on tables with RLS enabled. Their functions
are reported only where policies would run (a Supabase project's `auth.uid()` policies don't run
for its superuser). Platforms that grant `CREATE` on `public` to their app roles (Supabase's
`anon`, `authenticated`, `service_role`) are still reported: those roles really can plant
operators there; revoke it, or trust them by name if that is the platform's design you accept.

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

**Triggers only trusted roles could have made** (round 5) aren't findings: where the table's
owner, the trigger function's owner and every role holding `TRIGGER` on the table are trusted, the
function pins no search path or a safe one (#97 E), and the trigger has no `WHEN` clause and no
arguments (where a payload could sit for a trusted
function to run), nobody untrusted can have made or changed it (an `updated_at` trigger ruin's
own role added was refused, and `--trust-role` couldn't help). The rest still need an `ignore`
rule, which `init` now writes for each trigger it warns about (the adopted files then plan
without hand edits; dropping a rule makes `plan` refuse that trigger).

**Default privileges** (round 5): ruin's own `CREATE TABLE` takes the defaults set for its role
(`ALTER DEFAULT PRIVILEGES [IN SCHEMA s] GRANT ALL ON TABLES TO app`, as platforms set up), which
include `TRIGGER`; the next transaction's check then refused halfway through an apply, after
ruin had created its tables. Defaults that would give an untrusted role `TRIGGER` on ruin's
tables (everywhere, or in the managed schema) are found up front, with the `ALTER DEFAULT
PRIVILEGES ... REVOKE TRIGGER ON TABLES FROM ...` that fixes them, and the recheck's refusal names
them as a possible cause.

**Schema findings** (round 5) are one per schema and role, `pg_database_owner` resolved to the
database's owner (it owns `public` from Postgres 15, and holds its `CREATE`, which made three
findings with one cause), and the fix names the role as `REVOKE` takes it (it named the display
form, `"app (pg_database_owner)"`, which doesn't exist).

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
build runs as the table's owner anyway).

**No JIT** for ruin's sessions (Postgres 11 and later): ruin sets `jit = off`, whatever the role
or database says. The trust check's catalog queries are cheap to run but costed high (their
subplans), and Postgres 14 compiled them every time (about 200 ms each, against 3 ms), every
transaction of an apply; the statements a plan runs lose next to nothing (#97).

**Between batches, a fingerprint** (round 5: the full check in every batch made a 2,000-row
backfill in batches of 2 ten times slower). The first batch checks in full and records a digest
of everything the check reads (`catalog::fingerprint`): the tables' owners, privileges and
row-level security; the triggers, constraints, indexes, defaults, policies, rules and column types
on them, each by `xmin`, so a redefinition shows; the roles and memberships; the path's schemas;
the default privileges. The tables are those the batch walks and those
it writes (#97 G: a split's batch locked and fingerprinted only the table it walks, not the one it
inserts into), as the plan records them for each batched statement from its operation
(`Step::writes`); a batched statement with none recorded (a plan saved by an older ruin) checks
the whole schema, never nothing (#98 review: a rebuild's copy, which locks nothing and inserts into
the shadow, ran with no check at all). Each later batch is one round trip: `BEGIN`, the plain `LOCK TABLE`, a
session-local guard function (`pg_temp._ruin_guard`, its path pinned, the session's schemas
given as literals) that raises if the digest changed, the change, `COMMIT`. A change rolls the
batch back and checks in full again: refusing, or carrying on from the new digest.
Functions, operators and types aren't in the digest (scanning them each batch cost too much): a
`SECURITY DEFINER` function a trusted role makes callable or unpins mid-backfill is found by the
full check before the next transaction, not the next batch (#97 I; the earlier text here said
"before every batch" of everything). One an untrusted role owns is reported whatever it does, so redefining it changes nothing the check would say, and giving one to another
owner takes membership in that role, which is in it. `batch_rechecks_stay_cheap` holds the
policy's cost within 1.5 times of none; `trust_is_checked_again_inside_each_transaction` grants
`CREATE` on the schema from a trigger during the first batch and expects the second to refuse. The core-level API (tests, the simulator) sets no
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
    where the types are the app's (`_ruin_meta.key`, reference data keys, the triggers); and the
    keys ruin generates comparisons on (round 4, finding C: a foreign key's orphan pre-check, a
    move's backfill joining on the link key, the batches walking a key with `>` and `<=`, the
    rebuild's copy) through `pg_catalog`'s operators (`SqlWriter::key_op`), unless the key's type
    is one only the engine knows (an extension's, `KeyColumn::foreign`; a `native(...)` name of
    Postgres's own types, `varchar(20)` or `uuid`, is the catalog's), whose operator is found by
    name;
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
  (`WALK_SQL`). `keyed_walks` (round 4) adds tables keyed by `varchar` and `uuid` (the fixtures'
  keys are all integers): a foreign key over existing rows, a split through every stage with
  writes, a rebuild; reverting the pre-check's or the backfill's operators makes it report hits.
  Reverting one fix (`coalesce(k.coll, 0) = 0` in index introspection) makes the
  fixture test report 240 problems.

### 4. Ruin's triggers

- **Writing another table** (split/merge links, #88; the rebuild's copies, #86): `SECURITY
  DEFINER`, `SET search_path = pg_catalog, pg_temp`, every relation qualified with the managed
  schema (substituted at creation), `TG_OP` compared with `OPERATOR(pg_catalog.=)`, values as
  text. A link's **keys** (third round, finding 1) are compared with their type's own equality,
  named with its schema: the operator of the default btree class of the key's type (by base
  type, for a domain) against the other side's, looked up when the function is created:
  `pg_catalog.=` for the catalog's types and enums, else the class's (`ltree`'s `public.=`,
  `citext`'s, which matches case-insensitively as the app's lookups do), and only one a superuser
  or ruin's role owns, with its function (an operator class takes a superuser to create, so
  that is the extension's). Anything else is refused when the trigger would be created, before
  it exists (`link_triggers_compare_by_their_types`). An index serves the lookup, which a text
  comparison wouldn't. The rebuild's copy triggers still refuse a key the catalog doesn't order
  (`RebuildCheck::OrderedKey`), as before. Where a moved column has a declared default
  (schema-file SQL; a merge whose old column is declared without one,
  `table_merges_fill_declared_defaults`: the third review thought this path dead, since
  `table_moves::link` leaves `defaults` empty, but the HCL loader fills them in), the path is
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
- **Same-table** (column `replaces`, column groups): `SECURITY INVOKER`, path unpinned (they run
  the schema files' transforms, and write only their own table), but their own comparisons are
  text comparisons and `TG_OP` uses `pg_catalog`'s `=`, so a ruin backfill firing them resolves
  none of ruin's operators through the path (the first round left these as a gap). The enum
  rename trigger compares as text already.
- **Values compared as JSON too** (round 5): column against column, ruin's triggers count two
  values different when their text differs or their `pg_catalog.to_json(x)::text` does. JSON
  prints dates and times in ISO form whatever `DateStyle` says (under `SQL` or `Postgres` style a `timestamptz` prints its zone's abbreviation, which two
  instants an hour apart across Moscow's 2014 offset change share, so the update was lost) and
  is otherwise the type's text (arrays and composites element by element); the text catches what
  a type's own cast to `json` drops (PostGIS's GeoJSON loses the SRID and digits past the ninth:
  compared as JSON alone, an SRID change never reached the other copy, as the regression review of
  6a71362 found). The output function and the casts to `text` and `json` run as ruin's role in its
  triggers, so a column type's own, and their owners, fall under the trust check with the type. A transform's value may
  be an untyped literal, which `to_json` can't take: compared with it, plain text.
- **Values compared as text** (finding 2): text tells apart what the app could see as different
  (`citext`'s `Foo` and `foo`, `1.0` and `1.00`, which are then just written again), works for
  types with no equality at all (`json`, `point`), and resolves nothing by name. Every type's
  output keeps the whole value under the settings a session can change (`DateStyle`,
  `IntervalStyle`, `TimeZone`, where `timestamptz` prints its offset or zone, `bytea_output`,
  `lc_monetary`, which formats `money`'s stored digits), except `extra_float_digits`: at 0 or
  below (the default before Postgres 12) floats print rounded, so an update of `0.1` to
  `0.1 + 3e-16` read as no change and never reached the other copy. Every trigger function now
  pins `extra_float_digits = 3` (from 12, the same output as any setting above 0, so a transform
  that prints a float reads as it does elsewhere; on 10 and 11, with 17 digits).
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

Upgrading (third round, finding 6): a `NOT VALID` check made outside ruin that earlier versions
didn't see is dropped by the first apply after upgrading. The plan's drop line says why and how
to keep it (declare it, or `ignore { constraints = ["table.check"] }`). Dropping a constraint
loses no rows, so it doesn't take `--allow-destructive`, which guards data. Ruin's own
`<table>_<column>__ruin_not_null` check, left by an apply stopped midway through making a column
`NOT NULL`, is named as ruin's own in the plan and counts as the database being behind, not as
an object made outside the files (finding 7).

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

Fourth round's verification:

B'. A pinned path was enough, whatever it held: it must end in `pg_temp` and name only trusted
    schemas.
- `native(...)` keys named Postgres's own types (`varchar(20)`) took bare operators: the
  catalog's now; extension types remain (left open).

Fifth round (second regression review):

1. The per-batch recheck made backfills ten times slower: a fingerprint per batch, in one round
   trip with the change.
2. Default privileges granting `TRIGGER` made applies fail midway: found up front.
3. Every trigger ruin didn't make was refused: those only trusted roles could have made aren't;
   `init` writes `ignore` rules for the rest.
4. `pg_database_owner` fix unrunnable and triplicated: resolved and deduplicated.
5. A `timestamptz` change missed under a non-ISO `DateStyle`: compared as JSON.
6. Drop lines of replaced sync triggers had no feature: they take the replacement's.

Fourth round (final security pass):

A. `CREATEROLE` before 16 could grant itself an owner group and redefine its function: counted
   among the group's actors (and `ADMIN OPTION` holders on every version).
B. Pivot through a trusted role's `SECURITY DEFINER` function without a pinned search path:
   reported, wherever it lives.
C. Generated key joins and walks used bare operators on app types (under the override): the
   catalog's, unless the type is native; `keyed_walks` in the trap test.
D. Names in `trusted_roles` that don't exist are findings; the `$user` hint reads the configured
   path; `pg_input_is_valid` qualified; the resolved key operator uses the operator's own name.
   The column check pre-check's `col IN (...)` stays unqualified: it wraps the check's own
   expression, schema-file SQL that names the same column with the same operators.

Third round (regressions, upgrades, usability):

1. Extension key types broke link triggers (`ltree`: every write failed; `citext`: case-sensitive):
   keys use the type's default btree equality, schema-qualified, trusted owner, else refused.
2. Text comparison lost float updates under `extra_float_digits <= 0`: pinned to 3; other
   settings audited (decision 4).
3. Every default install before 15 refused, and the suggested REVOKE broke ruin: the fix grants
   ruin's role `CREATE` first; a live test on a default 14 setup.
4. Membership direction wrong for owner group roles: trust by who can act as the owner
   (decision 1); the fix mentions running ruin as the owner.
5. RLS policies flagged although ruin bypasses them; all-or-nothing override: policies skipped
   where bypassed; `--trust-role` / `trusted_roles`; the override warns loudly.
6. Hand-added `NOT VALID` checks dropped after upgrading: the plan says why and how to keep them;
   also in the PR's upgrade notes.
7. Ruin's own `__ruin_not_null` check called "made by hand"; `init` saying "should say No changes"
   after warning that plan will refuse: both fixed.

The review's note that the link-default path is dead code did not hold: a merge whose old column
is declared without a default fills them (`table_merges_fill_declared_defaults`), so the path and
its search-path note stay.

Unqualified statements the review listed (introspection's `LIKE`/`!~` on `name`, `conrelid =
'...'::regclass`, `setval(pg_get_serial_sequence(...))`, the rebuild's pkey rename, sequence
carry-over, `only_ruin`, `carry_over`, `rebuild_checks`, the same-table syncs' `IS DISTINCT
FROM`): all rewritten as above, and covered by the trap test. Smaller items: `NOT VALID` checks in
dumps (decision 5), a step's `SET search_path` (re-pinned), link-default path (all configured
schemas).

## Left open

- **Schema-file SQL** resolves through the path by design; with `--allow-untrusted-roles` (or a
  role wrongly trusted by name) and an untrusted role able to create on the path, a declared check, default, view, transform or step
  comparing `varchar` with `=` can be hijacked. The default refusal is the defence.
- **A function a trusted function calls** is not followed: only direct dependencies. Its owner is
  trusted; what it calls dynamically is its business. The same goes for a trusted function that
  sets its own search path in its body (`set_config('search_path', ..., true)`, `SET LOCAL`)
  instead of in its definition: the catalog doesn't show it, and a path naming a writable schema
  there is as unsafe as a pinned one (the #98 review reached superuser this way). One that sets it
  for the session (`set_config(..., false)`) changes ruin's own path too: ruin pins its path again
  after every unit of a plan (and every data step), so the change lasts until the end of the unit
  that ran it, the rest of its batches included.
- **`REFERENCES`** isn't reported: a foreign key's actions run as the referencing table's owner,
  not ruin.
- **Same-table triggers** are `SECURITY INVOKER`: an app role writing runs their transforms as
  itself, as before.
- The check covers the connection's schema; objects in schemas off the path matter only through
  dependencies, which are followed.
- **Operators of column types' default classes** aren't followed by the plan-time check (a
  backfill's plain `=` on an extension's key resolves to it); creating or re-owning one takes a
  superuser, and the link triggers check its owner when created.
- **Extension members** are left out of the `SECURITY DEFINER` check: an extension's definer
  function without a pinned path is a known class of hole (CVE-2022-2625 and its family), but
  the user can't fix it short of the extension's own update.
- **C functions** are left out of it too (only a superuser can create one), but C code running
  SQL through SPI resolves names through the caller's path.
- **Other databases** in the cluster aren't checked: a definer function there can still take
  role-level actions (`ALTER ROLE`, `GRANT` of a role) for whoever may call it.
- **Keys of an extension's type** (`citext`) are compared with the operator their name resolves
  to in ruin's generated joins and walks (under `--allow-untrusted-roles` only: by default no
  untrusted role can create on the path), and a composite key with one such column compares all
  its columns that way; the link triggers resolve theirs to a trusted owner's operator when
  created.
- MySQL and SQLite have no search path; MySQL triggers run as their definer (ruin) already and
  MySQL has no operator overloading; SQLite has no roles.
