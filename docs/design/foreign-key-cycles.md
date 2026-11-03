# Foreign-key cycles between new tables

Status: **implemented** (`optimizer::BreakForeignKeyCycles`, `linked::foreign_key_cycles`).

## Problem

api-market's `identity.hcl` has `accounts.owner_user_id -> users.id` and
`users.account_id -> accounts.id`. On an existing database the keys were added to existing
tables as separate steps and applied fine, but building the schema from nothing (test templates,
`dev-db-reset`, restore tests, a new environment) failed with `dependency cycle in plan
involving: accounts, ...`: each `CREATE TABLE` carried its keys inline and so had to follow the
table it references. The workaround was applying a copy of the schema without `foreign_key`
blocks first.

## Behaviour

- **Postgres and MySQL**: the tables a plan creates are ordered so each comes after the tables
  it references. Where a cycle leaves no table ready, the keys closing it come out of
  `CREATE TABLE` and become `add foreign key` operations after all the tables exist. Every
  other key stays inline, so plans and snapshots for acyclic schemas don't change.
- The keys are plain `ALTER TABLE ... ADD CONSTRAINT`: the tables are new and empty, so there is
  no `NOT VALID` + `VALIDATE` (that rule only applies to tables that exist before the plan) and
  no lock worth declaring (locks on tables the plan creates are left out, as before).
- **Dropping** tables in a cycle is the mirror image: the keys closing it are dropped first
  (`drop foreign key`), then the tables, each after the tables referencing it.
- **SQLite** checks foreign keys as rows change, not at `CREATE TABLE` (a key may name a table
  that doesn't exist yet), and ruin applies with `foreign_keys = OFF` anyway. SQLite can't add a
  key with `ALTER TABLE` either, so the keys stay inline and the ordering simply ignores the
  ones closing the cycle (for creates, rebuilds and drops). The plan has no extra steps: the
  first table of the cycle references a table created after it.
- A self-referencing table was never a cycle (references to the table itself don't order
  anything) and is unchanged.
- **Linked steps** (Postgres, MySQL): one group per cycle, `foreign key cycle accounts, users`,
  listing the tables and the split-out keys: "these tables reference each other, so none can be
  created after every table it references: they are created without accounts_owner_fk, which
  is added once they all exist" (or, for drops, "... is dropped first, then the tables"). It is
  recomputed from a saved plan: a key added to a table the same plan creates (or dropped from
  one it drops) only arises this way.
- A split-out key on a column a lifecycle feature retires is labelled with that feature, like
  any foreign-key operation (the label comes from the key's binding, not from the table).

## Which keys

Fewest keys, deterministically: tables are placed as soon as everything they reference is
placed. When none is ready, the next table comes from a cycle that references nothing outside
itself (so no key leaving the cycle is cut, e.g. `sessions -> accounts` stays inline), choosing
the table with the fewest references to unplaced tables, then by name; its keys to unplaced
tables are cut. For accounts/users that cuts `accounts_owner_fk`; for a cycle of three, one key.
This is a greedy feedback-arc-set: minimal for the cycles schemas actually have (pairs, short
rings), not guaranteed minimum for dense tangles, which only adds a key or two more.

## Decisions

- Break only cycles, not every reference between new tables: moving all keys out of
  `CREATE TABLE` would churn every existing plan and snapshot and make simple plans longer.
- The split happens in the optimizer (a rule before `DependencyOrder`), not in the differ, so
  the differ still states one `create table` per table and saved plans carry the result.
- Whether to split is the dialect's answer to "can you add this foreign key in place"
  (`supports_in_place`), which is exactly what tells SQLite apart; no new capability flag.

## Tests

Fixtures `foreign_key_cycle` (from empty: a pair with a third table referencing both, a cycle of
three, a self-reference; rows inserted around the cycle afterwards) and `drop_foreign_key_cycle`
(the same tables, with rows, all dropped) run on SQLite, Postgres 14–18 and MySQL 8.0/8.4,
including the live lock and algorithm checks; lowering snapshots for Postgres and MySQL;
`foreign_key_cycle_lifecycle` (the key closing the cycle on a column a feature retires: created
from nothing, keys enforced, walked to contract, everything dropped); a CLI test (apply from
empty, `plan` and `dump --check` clean, the dump builds the same database from nothing).
