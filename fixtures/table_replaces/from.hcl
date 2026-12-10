enum "account_status" {
  values = ["active", "closed"]
}

table "users" {
  column "id" { type = int }
  column "email" { type = varchar(100) }
  column "name" {
    type    = varchar(100)
    null    = false
    default = "anon"
  }
  column "status" {
    type    = enum.account_status
    null    = false
    default = "active"
  }

  primary_key { columns = [column.id] }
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

view "user_emails" {
  sql = "SELECT users.id, users.email FROM users"
}
