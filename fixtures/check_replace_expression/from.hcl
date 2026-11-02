table "items" {
  column "id" { type = int }
  column "price" { type = int }
  column "qty" { type = int }

  primary_key { columns = [column.id] }

  check "items_price_sane" {
    expr = sql("price >= 0")
  }
  check "items_qty_positive" {
    expr = sql("qty > 0")
  }
}
