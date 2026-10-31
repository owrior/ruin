# Foreign keys are matched by name: renaming one in the schema renames it in the database
# (Postgres `RENAME CONSTRAINT`), or drops and re-adds it (MySQL; a rebuild on SQLite), keeping
# the rows. The untouched key stays as it is.
table "customers" {
  column "id" {
    type = int
    null = false
  }
  primary_key { columns = [column.id] }
}

table "orders" {
  column "id" {
    type = int
    null = false
  }
  column "customer_id" { type = int }
  column "referrer_id" { type = int }
  primary_key { columns = [column.id] }
  foreign_key "orders_customer_fk" {
    columns    = [column.customer_id]
    references = [table.customers.column.id]
    on_delete  = cascade
  }
  foreign_key "orders_referrer_fk" {
    columns    = [column.referrer_id]
    references = [table.customers.column.id]
  }
}
