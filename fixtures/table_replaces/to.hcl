# A table renamed through a lifecycle feature, at expand: the table takes its new name, and a
# compatibility view under the old name serves the old app version (written through: after.sql
# writes through it). The foreign key follows the table; the view over it reads the new name; the
# enum check (MySQL, SQLite) keeps its name, so the table is not rebuilt or copied.
feature "rename_users" {
  lifecycle = true
  default   = "expand"
}

enum "account_status" {
  values = ["active", "closed"]
}

table "accounts" {
  replaces {
    table   = table.users
    feature = rename_users
  }

  column "id" { type = int }
  column "email" { type = varchar(100) }
  column "name" {
    type    = varchar(100)
    null    = false
    default = "anon"
  }
  column "status" {
    type    = enum.account_status
    null    = false
    default = "active"
  }

  primary_key { columns = [column.id] }
}

table "posts" {
  column "id" { type = int }
  column "user_id" { type = int }

  primary_key { columns = [column.id] }

  foreign_key "posts_user_fk" {
    columns    = [column.user_id]
    references = [table.accounts.column.id]
  }
}

view "user_emails" {
  sql = "SELECT accounts.id, accounts.email FROM accounts"
}
