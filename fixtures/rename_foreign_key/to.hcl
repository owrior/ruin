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
  foreign_key "orders_customer_ref" {
    columns    = [column.customer_id]
    references = [table.customers.column.id]
    on_delete  = cascade
  }
  foreign_key "orders_referrer_fk" {
    columns    = [column.referrer_id]
    references = [table.customers.column.id]
  }
}
