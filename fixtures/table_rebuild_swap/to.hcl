# The rebuild at contract: the shadow is swapped in under the table's name in one step (Postgres:
# one transaction taking every lock first; MySQL: re-pointing and widening the child's key column,
# then one RENAME TABLE), the foreign key re-pointed, the view rebound, privileges carried over,
# and the old table kept as _ruin_old_users, kept current by reverse triggers until `feature
# finish`. SQLite rebuilds the table in the plan's transaction, keeping the old one.
feature "widen_user_id" {
  lifecycle = true
  default   = "contract"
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
