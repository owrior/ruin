table "users" {
  column "id" { type = int }
  column "email" { type = text }

  primary_key { columns = [column.id] }
}
