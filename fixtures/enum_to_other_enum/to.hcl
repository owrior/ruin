# Moving a column to a different enum type converts through text (Postgres has no cast between
# two enum types), with its default dropped and restored around the conversion.
enum "member_role" {
  values = ["member", "admin"]
}

table "m" {
  column "id" { type = int }
  column "role" {
    type    = enum.member_role
    null    = false
    default = "member"
  }

  primary_key { columns = [column.id] }
}
