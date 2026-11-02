# Seeded rows violate four of the five new constraints (see prechecks.expected); fix.sql repairs
# them, and the change then applies.
table "users" {
  column "id" { type = int }
  column "email" {
    type = varchar(255)
    null = false
  }
  column "age" { type = int }

  primary_key { columns = [column.id] }

  unique "users_email_key" {
    columns = [column.email]
  }
  check "users_age_non_negative" {
    expr = sql("age >= 0")
  }
  check "users_id_positive" {
    expr = sql("id > 0")
  }
}

table "orders" {
  column "id" { type = int }
  column "user_id" { type = int }

  primary_key { columns = [column.id] }

  foreign_key "orders_user_fk" {
    columns    = [column.user_id]
    references = [table.users.column.id]
  }
}
