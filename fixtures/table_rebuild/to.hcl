# A table rebuilt through a lifecycle feature, at expand: a shadow table in the new shape
# (`id` widened to bigint, the email index unique) is created next to it, kept in step by
# triggers (after.sql writes through the table) and filled by a batched copy. Existing rows are
# checked against the new unique index first. On SQLite nothing happens until contract.
feature "widen_user_id" {
  lifecycle = true
  default   = "expand"
}

table "users" {
  rebuild {
    feature    = widen_user_id
    batch_size = 2
    before {
      column "id" { type = int }
      index "users_email_idx" {
        columns = [column.email]
      }
    }
  }

  column "id" { type = bigint }
  column "email" { type = varchar(100) }
  column "name" {
    type    = varchar(100)
    null    = false
    default = "anon"
  }

  primary_key { columns = [column.id] }

  index "users_email_idx" {
    columns = [column.email]
    unique  = true
  }
}

table "orders" {
  column "id" { type = int }
  column "user_id" { type = bigint }

  primary_key { columns = [column.id] }

  foreign_key "orders_user_fk" {
    columns    = [column.user_id]
    references = [table.users.column.id]
    on_delete  = cascade
  }
}

view "user_emails" {
  sql = "SELECT users.id, users.email FROM users"
}
