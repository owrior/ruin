table "users" {
  column "id" { type = int }
  column "email" { type = varchar(255) }
  column "handle" { type = varchar(255) }

  primary_key { columns = [column.id] }

  unique "users_handle_key" {
    columns = [column.handle]
  }
}
