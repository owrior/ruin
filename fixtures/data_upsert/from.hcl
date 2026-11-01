# Reference rows declared with the schema: inserted along with their table.
table "plans" {
  column "id" {
    type     = bigint
    identity = true
  }
  column "code" {
    type = varchar(50)
    null = false
  }
  column "name" {
    type = varchar(100)
    null = false
  }
  column "monthly_credits" {
    type = int
    null = false
  }
  column "price" {
    type = decimal(10, 2)
  }
  column "active" {
    type    = bool
    null    = false
    default = true
  }
  column "launched_at" {
    type = timestamptz
  }
  column "notes" {
    type = varchar(100)
  }
  primary_key { columns = [column.id] }
  unique "plans_code_key" { columns = [column.code] }
}

data "plans" {
  table = table.plans
  key   = [column.code]
  rows = [
    { code = "free", name = "Free", monthly_credits = 1000, price = 0, active = true, launched_at = "2024-01-01T02:00:00+02:00" },
    { code = "pro", name = "Pro", monthly_credits = 30000, price = 9.90, active = true, launched_at = "2024-06-01 00:00:00Z" },
  ]
}
