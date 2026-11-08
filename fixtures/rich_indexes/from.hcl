# Indexes beyond plain ascending columns (docs/design/rich-indexes.md). to.hcl holds what every
# engine builds; to.<dialect>.hcl adds what only that engine supports.
table "users" {
  column "id" { type = bigint }
  column "email" {
    type = varchar(255)
    null = false
  }
  column "name" { type = varchar(100) }
  column "created_at" { type = timestamp }
  column "deleted_at" { type = timestamp }

  primary_key { columns = [column.id] }

  index "users_name_idx" { columns = [column.name] }
}
