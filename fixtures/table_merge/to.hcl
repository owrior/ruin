# A table merge at expand: user_profiles.bio moves into users (the parent). users gains bio; a
# trigger on user_profiles writes it to the user's row, and deleting a profile clears it. The table
# goes at contract. One way (`forward`), so that MySQL can run it too.
feature "profile_merge" {
  lifecycle = true
  default   = "expand"
}

table "users" {
  column "id" { type = bigint }
  column "bio" {
    type = text
    replaces {
      column  = table.user_profiles.column.bio
      feature = profile_merge
      sync    = "forward"
    }
  }

  primary_key { columns = [column.id] }
}

table "user_profiles" {
  until = profile_merge

  column "user_id" { type = bigint }

  primary_key { columns = [column.user_id] }
  foreign_key "user_profiles_user_id_fkey" {
    columns    = [column.user_id]
    references = [table.users.column.id]
    on_delete  = cascade
  }
}
