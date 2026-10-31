# Engines rewrite check expressions (Postgres: kind = ANY (ARRAY['a'::text, ...])); convergence
# relies on _ruin_meta. credit_non_negative must wait for its column to be added.
table "accounts" {
  column "id" { type = int }
  column "balance" { type = int }
  column "kind" { type = text }
  column "credit" {
    type    = int
    null    = false
    default = 0
  }

  primary_key { columns = [column.id] }

  check "balance_sane" {
    expr = sql("balance < 1000000")
  }
  check "balance_non_negative" {
    expr = sql("balance >= 0")
  }
  check "kind_known" {
    expr = sql("kind IN ('a', 'b')")
  }
  check "credit_non_negative" {
    expr = sql("credit >= 0")
  }
}
