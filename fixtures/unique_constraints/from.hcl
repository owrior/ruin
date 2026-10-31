table "users" {
  column "id" { type = int }
  column "email" { type = text }
  column "handle" { type = text }

  primary_key { columns = [column.id] }

  unique "users_handle_key" {
    columns = [column.handle]
  }
}
