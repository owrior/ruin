table "accounts" {
  column "id" { type = int }
  column "balance" { type = int }
  column "kind" { type = text }

  primary_key { columns = [column.id] }

  check "balance_sane" {
    expr = sql("balance < 1000000")
  }
}
