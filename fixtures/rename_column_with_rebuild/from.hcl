table "users" {
  column "id" { type = int }
  column "email" { type = varchar(255) }

  primary_key { columns = [column.id] }

  index "users_email_idx" { columns = [column.email] }

  check "users_email_has_at" {
    expr = sql("email LIKE '%@%'")
  }
}

view "user_emails" {
  sql = "SELECT id, email FROM users"
}
