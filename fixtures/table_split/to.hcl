# A table split at expand: users.bio moves to user_profiles, keyed one to one by users' primary
# key. The new table appears; a trigger on users writes bio to the same user_profiles row
# (inserted when missing and there is a value). Copying the existing rows is the lifecycle's
# backfill, which a plain plan does not run. One way (`forward`), so that MySQL can run it too.
feature "profile_split" {
  lifecycle = true
  default   = "expand"
}

table "users" {
  column "id" { type = bigint }
  column "email" { type = text }

  primary_key { columns = [column.id] }
}

table "user_profiles" {
  from { feature = profile_split }

  column "user_id" { type = bigint }
  column "bio" {
    type = text
    replaces {
      column  = table.users.column.bio
      feature = profile_split
      sync    = "forward"
    }
  }

  primary_key { columns = [column.user_id] }
  foreign_key "user_profiles_user_id_fkey" {
    columns    = [column.user_id]
    references = [table.users.column.id]
    on_delete  = cascade
  }
}
