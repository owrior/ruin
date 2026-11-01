# Changed values are updated and new rows inserted; columns added in the same plan are filled
# once they exist. Rows not declared (custom) and columns no row names (notes) are left alone, and
# free, unchanged, plans nothing: engine spellings (9.90, the offset, 1/0 for bools) compare equal.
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
  column "tier" {
    type = varchar(20)
  }
  column "ratio" {
    type = real
  }
  column "launch_day" {
    type = date
  }
  column "settings" {
    type = json
  }
  primary_key { columns = [column.id] }
  unique "plans_code_key" { columns = [column.code] }
}

data "plans" {
  table = table.plans
  key   = [column.code]
  rows = [
    { code = "free", name = "Free", monthly_credits = 1000, price = 0, active = true, launched_at = "2024-01-01T02:00:00+02:00" },
    { code = "pro", name = "Pro", monthly_credits = 40000, price = 9.9, active = true, launched_at = "2024-06-01 00:00:00Z", tier = "paid", ratio = 0.1, launch_day = "2024-06-01", settings = { seats = 5, features = ["export", "api"] } },
    { code = "team", name = "Team", monthly_credits = 100000, price = 49.5, active = false, tier = "paid", settings = "{\"seats\": 20}" },
  ]
}
