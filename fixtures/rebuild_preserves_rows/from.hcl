table "users" {
  column "id" { type = int }

  primary_key { columns = [column.id] }
}

table "posts" {
  column "id" { type = int }
  column "user_id" { type = int }
  column "title" { type = varchar(255) }
  column "legacy" { type = text }

  primary_key { columns = [column.id] }

  index "posts_title_idx" { columns = [column.title] }
}
