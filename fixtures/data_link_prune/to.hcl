# prune = true deletes link rows no longer declared (free -> export) and the one added by hand
# (free -> legacy), after the new capability and link go in. capabilities is not pruned, so the
# hand-made legacy capability stays.
data "plan_capabilities" {
  table = table.plan_capabilities
  key   = [column.plan_id, column.capability_id]
  prune = true
  rows = [
    { plan_id = ref(table.plans, "pro"), capability_id = ref(table.capabilities, "export") },
    { plan_id = ref(table.plans, "pro"), capability_id = ref(table.capabilities, "api") },
    { plan_id = ref(table.plans, "pro"), capability_id = ref(table.capabilities, "vat.validate") },
  ]
}

data "plans" {
  table = table.plans
  key   = [column.code]
  rows = [
    { code = "free" },
    { code = "pro" },
  ]
}

data "capabilities" {
  table = table.capabilities
  key   = [column.code]
  rows = [
    { code = "export", name = "Export" },
    { code = "api", name = "API access" },
    { code = "vat.validate", name = "VAT validation" },
  ]
}

table "plans" {
  column "id" {
    type     = bigint
    identity = true
  }
  column "code" {
    type = varchar(50)
    null = false
  }
  primary_key { columns = [column.id] }
  unique "plans_code_key" { columns = [column.code] }
}

table "capabilities" {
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
  primary_key { columns = [column.id] }
  unique "capabilities_code_key" { columns = [column.code] }
}

table "plan_capabilities" {
  column "plan_id" {
    type = bigint
    null = false
  }
  column "capability_id" {
    type = bigint
    null = false
  }
  primary_key { columns = [column.plan_id, column.capability_id] }
  foreign_key "plan_capabilities_plan_fk" {
    columns    = [column.plan_id]
    references = [table.plans.column.id]
  }
  foreign_key "plan_capabilities_capability_fk" {
    columns    = [column.capability_id]
    references = [table.capabilities.column.id]
  }
}
