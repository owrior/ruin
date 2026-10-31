# Renaming a column without downtime, with expand / migrate / contract.
#
# Each environment moves through the stages independently (see ruin.toml):
#
#   off       only `email` exists
#   expand    `email_address` is added and filled from `email`; both columns accept NULL so
#             old and new app versions can both write
#   migrate   catch-up backfill for rows old app instances wrote meanwhile
#   contract  `email` is dropped and `email_address` becomes NOT NULL
#
# Try: ruin features, ruin plan -e staging, ruin plan -F email_rename=migrate

feature "email_rename" {
  lifecycle   = true
  description = "Rename users.email to email_address"
}

table "users" {
  column "id" {
    type     = bigint
    identity = true
  }

  column "email" {
    type  = varchar(255)
    null  = false
    until = email_rename
  }

  column "email_address" {
    type = varchar(255)
    null = false
    from {
      feature  = email_rename.expand
      backfill = column.email
    }
  }

  primary_key { columns = [column.id] }

  # Constraints follow their columns' lifecycle; no annotation needed.
  unique "users_email_key" { columns = [column.email] }
  unique "users_email_address_key" { columns = [column.email_address] }
}
