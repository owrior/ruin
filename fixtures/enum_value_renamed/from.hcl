enum "account_status" {
  values = ["pending", "active", "closed"]
}

table "accounts" {
  column "id" { type = int }
  column "status" {
    type    = enum.account_status
    null    = false
    default = "active"
  }

  primary_key { columns = [column.id] }
}
