table "users" {
  column "id" { type = bigint }

  primary_key { columns = [column.id] }
}

table "user_profiles" {
  column "user_id" { type = bigint }
  column "bio" { type = text }

  primary_key { columns = [column.user_id] }
  foreign_key "user_profiles_user_id_fkey" {
    columns    = [column.user_id]
    references = [table.users.column.id]
    on_delete  = cascade
  }
}
