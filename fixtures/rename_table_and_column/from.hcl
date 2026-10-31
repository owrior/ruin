table "users" {
  column "id" { type = int }
  column "email" { type = varchar(255) }

  primary_key { columns = [column.id] }

  index "users_email_idx" { columns = [column.email] }

  check "users_email_has_at" {
    expr = sql("email LIKE '%@%'")
  }
}

table "posts" {
  column "id" { type = int }
  column "user_id" { type = int }

  primary_key { columns = [column.id] }

  foreign_key "posts_user_fk" {
    columns    = [column.user_id]
    references = [table.users.column.id]
  }
}
