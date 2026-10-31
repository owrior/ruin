# Renames keep the data and the foreign key; nothing is dropped or recreated.
table "people" {
  renamed_from = "users"

  column "id" { type = int }
  column "email_address" {
    type         = varchar(255)
    renamed_from = "email"
  }

  primary_key { columns = [column.id] }

  index "users_email_idx" { columns = [column.email_address] }

  # Engines rewrite the check on RENAME COLUMN; ruin mirrors that, so the check doesn't churn.
  check "users_email_has_at" {
    expr = sql("email_address LIKE '%@%'")
  }
}

table "posts" {
  column "id" { type = int }
  column "user_id" { type = int }

  primary_key { columns = [column.id] }

  foreign_key "posts_user_fk" {
    columns    = [column.user_id]
    references = [table.people.column.id]
  }
}
