table "users" {
  column "id" { type = int }

  primary_key { columns = [column.id] }
}

table "posts" {
  column "id" { type = int }
  column "user_id" {
    type = int
    null = false
  }
  column "title" {
    type    = varchar(255)
    null    = false
    default = "untitled"
  }

  primary_key { columns = [column.id] }

  index "posts_title_idx" { columns = [column.title] }

  foreign_key "posts_user_fk" {
    columns    = [column.user_id]
    references = [table.users.column.id]
  }
}
