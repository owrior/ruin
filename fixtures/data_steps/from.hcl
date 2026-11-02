# One-off data changes: plain SQL, batched in-place updates and their order.
table "capabilities" {
  column "id" {
    type = int
  }
  column "slug" {
    type = varchar(100)
    null = false
  }
  column "status" {
    type    = varchar(20)
    null    = false
    default = "active"
  }
  primary_key { columns = [column.id] }
}

table "users" {
  column "id" {
    type = int
  }
  column "account_id" {
    type = int
    null = false
  }
  primary_key { columns = [column.id] }
}

table "accounts" {
  column "id" {
    type = int
  }
  column "email" {
    type = varchar(255)
    null = false
  }
  column "owner_id" {
    type = int
  }
  primary_key { columns = [column.id] }
}
