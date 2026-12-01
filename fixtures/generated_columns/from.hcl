table "order_lines" {
  column "id" { type = int }
  column "price" { type = int }
  column "qty" { type = int }
  column "label" { type = varchar(50) }
  column "note" { type = varchar(50) }

  column "doubled" {
    type      = int
    generated = sql("price * 2")
  }
  column "legacy_total" {
    type      = int
    generated = sql("price + qty")
  }

  primary_key { columns = [column.id] }

  index "order_lines_doubled_idx" {
    columns = [column.doubled]
  }
}
