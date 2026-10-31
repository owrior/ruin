# Shorthands for common zero-downtime changes. Each expands to the full
# expand / migrate / contract form (see examples/rename-column for the long version).

feature "email_rename" {
  lifecycle   = true
  description = "Rename users.email to email_address"
}

feature "status_required" {
  lifecycle   = true
  description = "Make posts.status NOT NULL"
}

table "users" {
  column "id" { type = int }

  # Rename: the old column is derived from this one, backfilled, kept in sync both ways,
  # removed at contract. Views reading `email` switch automatically.
  column "email_address" {
    type = text
    null = false
    replaces {
      column  = column.email
      feature = email_rename
    }
  }

  primary_key { columns = [column.id] }
}

table "posts" {
  column "id" { type = int }

  # Add NOT NULL: existing NULLs filled at expand and migrate, checked and enforced at contract.
  column "status" {
    type = text
    null = false
    tighten {
      feature = status_required
      fill    = "draft"
    }
  }

  primary_key { columns = [column.id] }
}

view "user_emails" {
  sql = "SELECT id, email FROM users"
}
