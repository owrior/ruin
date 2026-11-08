# Renaming a column that an expression index reads: the expression follows the rename, and the
# plan converges without rebuilding the index from scratch where the engine rewrites it.
table "accounts" {
  column "id" { type = bigint }
  column "email" {
    type         = varchar(255)
    null         = false
    renamed_from = ["mail"]
  }
  column "closed" {
    type    = boolean
    null    = false
    default = false
  }

  primary_key { columns = [column.id] }

  index "accounts_mail_lower_uq" {
    unique = true
    key { expr = sql("lower(email)") }
  }
}
