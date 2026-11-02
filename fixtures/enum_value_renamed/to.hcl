# A one-shot rename: rows holding "active" hold "enabled" afterwards. Postgres renames the value
# in place (ALTER TYPE ... RENAME VALUE: no row is touched, the default follows). Engines enforcing
# enums with a check rewrite the rows: MySQL widens the check to admit both values, rewrites, then
# narrows it; SQLite rewrites with the old check suspended, then rebuilds with the new one.
enum "account_status" {
  values         = ["pending", "enabled", "closed"]
  renamed_values = { active = "enabled" }
}

table "accounts" {
  column "id" { type = int }
  column "status" {
    type    = enum.account_status
    null    = false
    default = "enabled"
  }

  primary_key { columns = [column.id] }
}
