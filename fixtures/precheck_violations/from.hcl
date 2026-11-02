table "users" {
  column "id" { type = int }
  column "email" { type = varchar(255) }
  column "age" { type = int }

  primary_key { columns = [column.id] }
}

table "orders" {
  column "id" { type = int }
  column "user_id" { type = int }

  primary_key { columns = [column.id] }
}
