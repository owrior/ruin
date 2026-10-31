# Values inserted in place (Postgres: ALTER TYPE ... ADD VALUE, run outside a transaction);
# a new enum is created before the column that uses it. SQLite stores enums as text.
enum "post_status" {
  values = ["idea", "draft", "review", "published"]
}

enum "visibility" {
  values = ["public", "private"]
}

table "posts" {
  column "id" { type = int }
  column "status" {
    type    = enum.post_status
    null    = false
    default = "draft"
  }
  column "visibility" {
    type    = enum.visibility
    null    = false
    default = "public"
  }

  primary_key { columns = [column.id] }
}
