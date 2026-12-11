table "users" {
  column "id" { type = int }
  column "email" { type = varchar(100) }
  column "name" {
    type    = varchar(100)
    null    = false
    default = "anon"
  }

  primary_key { columns = [column.id] }

  index "users_email_idx" {
    columns = [column.email]
  }
}

table "orders" {
  column "id" { type = int }
  column "user_id" { type = int }

  primary_key { columns = [column.id] }

  foreign_key "orders_user_fk" {
    columns    = [column.user_id]
    references = [table.users.column.id]
    on_delete  = cascade
  }
}

view "user_emails" {
  sql = "SELECT users.id, users.email FROM users"
}
