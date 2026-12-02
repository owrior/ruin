# Enum → lookup table, while old and new app versions run: orders.status (an enum) becomes
# orders.status_id, a foreign key to a new `statuses` table seeded with one row per value. (On
# MySQL adding the foreign key copies orders, so writes wait for that one step.)
#
#   off       the enum column, as today; no lookup table (its data block follows the table)
#   expand    statuses created and seeded; status_id added, filled by looking each status up,
#             and kept in step with status both ways while old and new app versions run
#   migrate   new app reads and writes status_id
#   contract  status and its enum dropped; status_id NOT NULL
#
# Written for SQLite and MySQL. On Postgres compare and convert explicitly:
# `s.code = CAST(orders.status AS TEXT)` and `SELECT CAST(s.code AS order_status) FROM ...`.
# Seed every enum value: a code with no row gives NULL, caught only by contract's NOT NULL.

feature "status_lookup" {
  lifecycle   = true
  description = "Replace the order_status enum with the statuses lookup table"
}

enum "order_status" {
  values = ["new", "paid", "shipped"]
  until  = status_lookup
}

table "statuses" {
  from { feature = status_lookup }

  column "id" { type = int }
  column "code" {
    type = varchar(20)
    null = false
  }
  primary_key { columns = [column.id] }
  unique "statuses_code_key" { columns = [column.code] }
}

# Written with the table: at expand, before the backfill below reads it.
data "statuses" {
  table = table.statuses
  key   = [column.code]
  rows = [
    { id = 1, code = "new" },
    { id = 2, code = "paid" },
    { id = 3, code = "shipped" },
  ]
}

table "orders" {
  column "id" { type = int }

  column "status" {
    type = enum.order_status
    null = false
  }

  column "status_id" {
    type = int
    null = false
    replaces {
      column  = column.status
      feature = status_lookup
      using   = sql("(SELECT s.id FROM statuses s WHERE s.code = orders.status)")
      reverse = sql("(SELECT s.code FROM statuses s WHERE s.id = orders.status_id)")
    }
  }

  primary_key { columns = [column.id] }
  foreign_key "orders_status_fk" {
    columns    = [column.status_id]
    references = [table.statuses.column.id]
  }
}
