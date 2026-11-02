table "orders" {
  column "id" { type = int }
  column "status" { type = varchar(20) }
  column "priority" { type = int }

  primary_key { columns = [column.id] }

  check "orders_status_known" {
    expr = sql("status IN ('new', 'paid')")
  }
  check "orders_priority_known" {
    expr = sql("priority = 1 OR priority = 2")
  }
}
