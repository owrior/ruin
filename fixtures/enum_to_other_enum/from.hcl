enum "role" {
  values = ["member", "admin"]
}

table "m" {
  column "id" { type = int }
  column "role" {
    type    = enum.role
    null    = false
    default = "member"
  }

  primary_key { columns = [column.id] }
}
