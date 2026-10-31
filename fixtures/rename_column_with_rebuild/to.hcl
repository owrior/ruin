# A column rename plus a change that rebuilds the table on SQLite (NOT NULL): the rename runs
# first, the rebuild copies the renamed column, and the index, check and view follow it.
table "users" {
  column "id" { type = int }
  column "email_address" {
    type         = varchar(255)
    null         = false
    renamed_from = "email"
  }

  primary_key { columns = [column.id] }

  index "users_email_idx" { columns = [column.email_address] }

  check "users_email_has_at" {
    expr = sql("email_address LIKE '%@%'")
  }
}

view "user_emails" {
  sql = "SELECT id, email_address FROM users"
}
