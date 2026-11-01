# A link table between two reference tables with identity ids, declared before its parents:
# rows go in parents first, and link rows name their parents by key with ref().
data "plan_capabilities" {
  table = table.plan_capabilities
  key   = [column.plan_id, column.capability_id]
  prune = true
  rows = [
    { plan_id = ref(table.plans, "free"), capability_id = ref(table.capabilities, "export") },
    { plan_id = ref(table.plans, "pro"), capability_id = ref(table.capabilities, "export") },
    { plan_id = ref(table.plans, "pro"), capability_id = ref(table.capabilities, "api") },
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
