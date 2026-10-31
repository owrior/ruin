table "users" {
  column "id" { type = int }
  column "email" { type = varchar(100) }
  column "active" { type = bool }

  primary_key { columns = [column.id] }
}

view "active_users" {
  sql = "SELECT id, email FROM users WHERE active"
}

view "user_emails" {
  sql = "SELECT email FROM active_users"
}
