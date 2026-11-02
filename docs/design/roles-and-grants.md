# Roles and grants in `schema/`

Status: **implemented** (`role` and `grant` blocks; Postgres and MySQL; `ruin_core::roles`).

## Problem

The api-market status page reads the database as a read-only role, `tessera_status`. It was a
`psql` heredoc in `deploy.sh` (`CREATE ROLE ... LOGIN PASSWORD`, `GRANT SELECT ON` six tables),
re-run after every schema step so new tables got their grants. It was invisible to `ruin plan`,
drifted between environments, and had to be kept in step with the schema by the pipeline.

## Syntax

```hcl
role "status_page" {
  login = true            # default false (NOLOGIN / a locked account)
}

grant {
  role       = role.status_page
  privileges = ["select"]
  on         = [table.calls, table.receipts, view.daily_latency]
}
```

- One `grant` block per role and set of privileges; any number of them, in any file (resolved
  after every table and view is known). Privileges: `select`, `insert`, `update`, `delete`,
  `truncate` (Postgres only), `references`, `trigger`. Table-level only.
- A table switched off by a flag, or absent at the current lifecycle stage, takes its privileges
  with it (they are left out, not an error); an unknown table or view is an error.
- `ruin dump` / `ruin init --from-db` write the roles the database manages (and their
  privileges) as `role` and `grant` blocks (`schema/roles.hcl` with init's split).

A separate `grant` block was chosen over a per-table `grants = { role = [...] }` map: the status
page's access reads in one place, and the role's whole footprint is what reviewers ask about.
`on = all_tables` was left out: granting every new table automatically is how a read-only role
ends up reading `users.password_hash`.

## Decisions

### 1. Passwords are out of scope

ruin never handles a password. A `login = true` role is created without a usable one: Postgres
`CREATE ROLE ... LOGIN` (password authentication fails until one is set), MySQL `CREATE USER ...
IDENTIFIED BY RANDOM PASSWORD` (the generated password is discarded, so an empty password never
lets anyone in). Set it outside ruin (`ALTER ROLE ... PASSWORD`, `\password`, the secret
manager). Reasons: a password in a statement lands in server logs (`log_statement = ddl`) and in
saved plan files; ruin cannot read it back to diff it, so it could only re-set it on every apply;
rotation is a secrets concern, not a schema one. A `password` attribute is refused as unknown.

### 2. Roles are the server's: ownership per database, in `_ruin_meta`

Roles are cluster-wide (Postgres) or server-wide (MySQL), while ruin works per database. Each
database records, in `_ruin_meta` key `roles`, the roles ruin created or adopted *from it*. Only
those are "managed" there. Introspection reads every role on the server (Postgres, minus `pg_*`;
MySQL, every `'name'@'%'` account) and every privilege on the database's tables and views (but
the owner's), and marks the recorded ones; everything else is never touched, whatever its
privileges. (A comment on the role was considered as the marker; it is one value per server, so
it cannot say which of several databases manage the role.)

- **Declared, absent** → `create role`.
- **Declared, exists, not recorded** → `adopt role` (made by hand, as `tessera_status` was):
  `login` set if it differs, recorded as managed after the apply, and from then on its privileges
  here are managed (undeclared ones revoked). Refused for a superuser / `SUPER` account, a MySQL
  system account or `root`, and the user ruin connects as: "ruin manages only roles for
  applications".
- **Recorded, no longer declared** → `drop role`, after revoking its privileges here: a `DATA
  LOSS` hazard (whatever connects as it stops working; a password set outside ruin is gone), so it
  needs `--allow-destructive` and `--apply-non-destructive` defers it (role and privileges kept,
  listed under deferred changes).
- **...but something outside this plan depends on it** → `release role` instead: privileges here
  revoked, the record removed, the role kept. Not destructive. "Something" is what the engine
  would refuse to drop (Postgres: `pg_shdepend` — objects it owns anywhere, privileges in other
  databases, on this database itself, on schemas or sequences here) or what dropping would
  silently break (MySQL: database-level, other databases', column and routine privileges, global
  privileges, roles granted to others, being the definer of a view, routine or trigger), plus
  privileges on objects the `ignore` rules leave unmanaged. The plan lists the reasons. This is
  how two databases (or two engineers' personal databases on one server) can declare the same
  role: removing it from one releases it there, and the other keeps managing it.
- A role dropped by hand is forgotten from the record at the next apply.

### 3. Privileges

Compared for managed and declared roles only, on tables and views ruin manages (ignored objects
are left alone, like `ignore` everywhere else). Missing ones are `grant`ed, extra ones
`revoke`d, one operation per role and object. A revoke carries a `revokes access` hazard: not
data loss, but an app relying on it fails; it is shown, not gated.

Engines differ on what happens to privileges when objects change, and the planner follows them
(`Capabilities::grants_follow_objects`):

- **Postgres**: privileges belong to the object. A renamed table keeps them; a dropped view loses
  them, so a view the plan recreates is granted again (a linked step says so).
- **MySQL**: privileges belong to the name (`mysql.tables_priv`). A rename leaves them on the old
  name (the plan revokes there and grants on the new name); a drop leaves them behind for any
  table created later under that name (the plan revokes them; MySQL accepts `REVOKE` on a table
  that is gone), and such leftovers from before are revoked too.

All role and privilege operations run after the plan's DDL (the objects exist by then): role
creation and changes, revokes, grants, then drops and releases. A drop or release is linked with
the revokes before it.

### 4. Locks

Postgres 18 takes `ACCESS SHARE` on the table or view for `GRANT`/`REVOKE`; 14–17 only update
the catalog (observed in `pg_locks`). Plans declare exactly that, checked by
`role_and_grant_locks_match_pg_locks` on every version. Role statements lock no relation. MySQL
privilege statements declare none.

### 5. SQLite: left out with a note

SQLite has no users or privileges. Rather than an error (a project may run SQLite for dev and
Postgres in prod from the same files), plans leave `role` and `grant` blocks out and say so:
"Note: role and grant blocks are left out: sqlite has no roles or privileges." They are still
validated (declared roles, known objects and privileges).

### 6. Out of scope

- Passwords (above), and role attributes beyond `login` (`CREATEDB`, connection limits,
  `ALTER ROLE ... SET default_transaction_read_only`).
- `ALTER DEFAULT PRIVILEGES`, schema `USAGE`, database `CONNECT`: the defaults (granted to
  `PUBLIC`) suffice for the status-page case; a hand-made `GRANT CONNECT` makes the role "used
  elsewhere", so ruin releases rather than drops it.
- Column-level privileges, `WITH GRANT OPTION`, role membership (`GRANT role TO role`), sequences
  and functions.
- MySQL accounts on hosts other than `%` (a role is always `'name'@'%'`); MySQL needs `SELECT` on
  the `mysql` schema to read accounts (without it, a schema declaring roles is refused with that
  reason, and one declaring none is unaffected).

## `ruin init --from-db`

Writes the roles the database already manages to `schema/roles.hcl`. Roles made outside ruin that
hold privileges on adopted tables (the `tessera_status` case) are listed, not declared — adopting
one changes what ruin will revoke and drop, which should be a decision:

```
Roles made outside ruin hold privileges on adopted tables (ruin leaves them alone):
  - tessera_status: select on calls, receipts
To manage one, declare it with `role` and `grant` blocks (in schema/roles.hcl, say); the next apply adopts it.
```

## Possible refinements

- `host` for MySQL accounts; role attributes and per-role settings.
- Default privileges, schema `USAGE` and database `CONNECT` as declarable privileges.
- `on = tables("status_*")` style globs, if a team asks for them.
