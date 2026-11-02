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

step "retire_payments_request" {
  description = "Retire payments.request (D-021)"
  sql         = <<-SQL
    UPDATE capabilities SET status = 'retired' WHERE slug = 'payments.request'
  SQL
}

# Runs after normalise_emails, although it sorts first by name.
step "backfill_owners" {
  table      = table.accounts
  set        = { owner_id = sql("(SELECT min(users.id) FROM users WHERE users.account_id = accounts.id)") }
  where      = sql("owner_id IS NULL")
  batch_size = 2
  after      = [step.normalise_emails]
}

step "normalise_emails" {
  table  = table.accounts
  set    = { email = sql("lower(email)") }
  where  = sql("email <> lower(email)")
  verify = sql("SELECT count(*) = 0 FROM accounts WHERE email <> lower(email)")
}
