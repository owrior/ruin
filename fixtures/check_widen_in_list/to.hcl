# Widening a check's list of values admits every row it admitted before: a "~ widen check" with
# no hazard, done in place (Postgres: the new check is added NOT VALID under a temporary name,
# validated without blocking writes, then swapped in; MySQL: one ALTER TABLE). SQLite rebuilds.
table "orders" {
  column "id" { type = int }
  column "status" { type = varchar(20) }
  column "priority" { type = int }

  primary_key { columns = [column.id] }

  check "orders_status_known" {
    expr = sql("status IN ('new', 'paid', 'shipped')")
  }
  check "orders_priority_known" {
    expr = sql("priority IN (1, 2, 3)")
  }
}
