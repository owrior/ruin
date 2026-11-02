table "users" {
  column "id" { type = bigint }
  column "email" { type = text }
  column "bio" { type = text }

  primary_key { columns = [column.id] }
}
