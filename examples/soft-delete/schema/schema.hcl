# Rolling out soft deletes without downtime, with expand / migrate / contract.
#
# Deleting a user becomes `UPDATE users SET deleted_at = now()`, and a deleted user's email can
# sign up again: uniqueness moves from every row to the live rows only.
#
#   off       users_email_key: email unique across all rows
#   expand    `deleted_at` is added (nullable; NULL means live), with the partial unique index
#             users_email_live_key beside the full one; both hold, since nothing is deleted yet.
#             Deploy the app version that soft-deletes and filters on `deleted_at IS NULL`.
#   migrate   nothing to backfill (every existing row is live); the stage exists for the rollout
#   contract  users_email_key is dropped (--allow-destructive=soft_delete): a deleted user's
#             email can now be reused
#
# Partial indexes exist on Postgres and SQLite, not MySQL (there, keep the full unique key and
# add deleted_at to it, or use a generated column that is NULL for deleted rows).
#
# A foreign key cannot reference a partial unique index: the database needs a key unique across
# every row. Point foreign keys at the primary key (as `sessions` does), not at `email`: one
# referencing users.email loses its key at contract, and ruin does not catch that yet (Postgres
# refuses the foreign key; SQLite fails writes with "foreign key mismatch").
#
# Try: ruin plan -e prod -F soft_delete=expand, ruin feature advance soft_delete -e prod

feature "soft_delete" {
  lifecycle   = true
  description = "Soft-delete users; emails unique among live users only"
}

table "users" {
  column "id" {
    type     = bigint
    identity = true
  }

  column "email" {
    type = varchar(255)
    null = false
  }

  column "deleted_at" {
    type = timestamp
    null = true
    from { feature = soft_delete }
  }

  primary_key { columns = [column.id] }

  # Unique across every row until contract.
  unique "users_email_key" {
    columns = [column.email]
    until   = soft_delete
  }

  # Unique among live rows; appears with deleted_at at expand.
  index "users_email_live_key" {
    columns = [column.email]
    unique  = true
    where   = sql("deleted_at IS NULL")
  }
}

table "sessions" {
  column "id" {
    type     = bigint
    identity = true
  }

  column "user_id" {
    type = bigint
    null = false
  }

  primary_key { columns = [column.id] }

  foreign_key "sessions_user_fk" {
    columns    = [column.user_id]
    references = [table.users.column.id]
    # Users are soft-deleted, so nothing cascades; a hard delete (a data-erasure request) has to
    # remove the user's sessions first.
    on_delete = restrict
  }
}
