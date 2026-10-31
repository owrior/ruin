# Removing a value recreates the type (Postgres): the column is converted via text, with its
# typed default dropped and restored around the conversion.
enum "post_status" {
  values = ["draft", "published"]
}

table "posts" {
  column "id" { type = int }
  column "status" {
    type    = enum.post_status
    null    = false
    default = "draft"
  }

  primary_key { columns = [column.id] }
}
