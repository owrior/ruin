# A check whose expression changes (not a widening) is one "± replace check" that may fail, done
# with the other additions. One reading a column whose type changes is dropped before the change
# and added after it instead.
table "items" {
  column "id" { type = int }
  column "price" { type = int }
  column "qty" { type = bigint }

  primary_key { columns = [column.id] }

  check "items_price_sane" {
    expr = sql("price >= 0 AND price < 1000000")
  }
  check "items_qty_positive" {
    expr = sql("qty >= 1")
  }
}
