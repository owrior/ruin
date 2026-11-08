table "accounts" {
  column "id" { type = bigint }
  column "mail" {
    type = varchar(255)
    null = false
  }
  column "closed" {
    type    = boolean
    null    = false
    default = false
  }

  primary_key { columns = [column.id] }

  index "accounts_mail_lower_uq" {
    unique = true
    key { expr = sql("lower(mail)") }
  }
}
