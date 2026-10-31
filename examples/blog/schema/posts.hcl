table "posts" {
  column "id" {
    type     = bigint
    identity = true
  }
  column "user_id" {
    type = bigint
    null = false
  }
  column "title" {
    type = text
    null = false
  }
  column "body" { type = text }

  primary_key { columns = [column.id] }

  index "posts_user_idx" { columns = [column.user_id] }

  foreign_key "posts_user_fk" {
    columns    = [column.user_id]
    references = [table.users.column.id]
    on_delete  = cascade
  }
}
