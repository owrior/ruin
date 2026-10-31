table "users" {
  column "id" {
    type     = bigint
    identity = true
  }
  column "email" {
    type = varchar(255)
    null = false
  }
  column "created_at" {
    type    = timestamp
    default = sql("CURRENT_TIMESTAMP")
  }

  primary_key { columns = [column.id] }

  index "users_email_uq" {
    columns = [column.email]
    unique  = true
  }
}
