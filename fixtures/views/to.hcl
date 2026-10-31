# Changing users.email forces both views (user_emails reads active_users, which reads users) to
# be dropped first, in dependency order, and recreated afterwards.
table "users" {
  column "id" { type = int }
  column "email" {
    type = text
    null = false
  }
  column "active" { type = bool }

  primary_key { columns = [column.id] }
}

view "active_users" {
  sql = "SELECT id, email FROM users WHERE active"
}

view "user_emails" {
  sql = "SELECT email FROM active_users"
}

view "inactive_users" {
  sql = <<-SQL
    SELECT id, email
    FROM users
    WHERE NOT active
  SQL
}
