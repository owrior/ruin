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
