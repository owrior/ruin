# The new foreign key references users.email, so its unique constraint must exist first.
table "users" {
  column "id" { type = int }
  column "email" { type = varchar(255) }
  column "handle" { type = varchar(255) }

  primary_key { columns = [column.id] }

  unique "users_handle_key" {
    columns = [column.handle]
  }
  unique "users_email_key" {
    columns = [column.email]
  }
}

table "invites" {
  column "id" { type = int }
  column "inviter_email" { type = varchar(255) }

  primary_key { columns = [column.id] }

  foreign_key "invites_inviter_fk" {
    columns    = [column.inviter_email]
    references = [table.users.column.email]
  }
}
