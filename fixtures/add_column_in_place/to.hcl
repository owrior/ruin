table "users" {
  column "id" { type = int }
  column "email" { type = text }
  column "nickname" { type = varchar(255) }
  column "karma" {
    type    = int
    null    = false
    default = 0
  }

  primary_key { columns = [column.id] }

  index "users_nickname_idx" { columns = [column.nickname] }
}
