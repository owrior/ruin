table "invoices" {
  column "id" { type = int }
  column "net" { type = int }
  column "tax" { type = int }

  column "gross" {
    type      = int
    generated = sql("net + tax")
  }
  column "doubled" {
    type      = int
    generated = sql("net * 2")
  }

  primary_key { columns = [column.id] }
}
