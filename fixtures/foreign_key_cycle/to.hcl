# Tables that reference each other, created from nothing: accounts and users reference each
# other (with sessions referencing both), teams -> members -> projects -> teams is a cycle of
# three, and categories references itself.

table "accounts" {
  column "id" { type = bigint }
  column "name" {
    type = text
    null = false
  }
  column "owner_user_id" { type = bigint }

  primary_key { columns = [column.id] }

  foreign_key "accounts_owner_fk" {
    columns    = [column.owner_user_id]
    references = [table.users.column.id]
  }
}

table "users" {
  column "id" { type = bigint }
  column "account_id" {
    type = bigint
    null = false
  }
  column "email" {
    type = varchar(255)
    null = false
  }

  primary_key { columns = [column.id] }

  index "users_account_idx" { columns = [column.account_id] }

  foreign_key "users_account_fk" {
    columns    = [column.account_id]
    references = [table.accounts.column.id]
    on_delete  = cascade
  }
}

table "sessions" {
  column "id" { type = bigint }
  column "user_id" {
    type = bigint
    null = false
  }
  column "account_id" { type = bigint }

  primary_key { columns = [column.id] }

  foreign_key "sessions_user_fk" {
    columns    = [column.user_id]
    references = [table.users.column.id]
    on_delete  = cascade
  }
  foreign_key "sessions_account_fk" {
    columns    = [column.account_id]
    references = [table.accounts.column.id]
    on_delete  = set_null
  }
}

table "teams" {
  column "id" { type = int }
  column "lead_member_id" { type = int }

  primary_key { columns = [column.id] }

  foreign_key "teams_lead_fk" {
    columns    = [column.lead_member_id]
    references = [table.members.column.id]
  }
}

table "members" {
  column "id" { type = int }
  column "project_id" { type = int }

  primary_key { columns = [column.id] }

  foreign_key "members_project_fk" {
    columns    = [column.project_id]
    references = [table.projects.column.id]
  }
}

table "projects" {
  column "id" { type = int }
  column "team_id" { type = int }

  primary_key { columns = [column.id] }

  foreign_key "projects_team_fk" {
    columns    = [column.team_id]
    references = [table.teams.column.id]
  }
}

table "categories" {
  column "id" { type = int }
  column "parent_id" { type = int }

  primary_key { columns = [column.id] }

  foreign_key "categories_parent_fk" {
    columns    = [column.parent_id]
    references = [table.categories.column.id]
  }
}
