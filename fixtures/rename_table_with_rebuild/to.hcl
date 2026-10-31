# Renames on a table that is also rebuilt (on SQLite, for the new NOT NULL): the renames run
# first, then the rebuild copies rows from the renamed table. The referenced key column and the
# referencing column are renamed too, and the view is recreated around it all.
table "organizations" {
  renamed_from = "orgs"

  column "org_key" {
    type         = int
    renamed_from = "id"
  }
  column "name" {
    type = varchar(50)
    null = false
  }

  primary_key { columns = [column.org_key] }
}

table "members" {
  column "id" { type = int }
  column "organization_id" {
    type         = int
    renamed_from = "org_id"
  }

  primary_key { columns = [column.id] }

  foreign_key "members_org_fk" {
    columns    = [column.organization_id]
    references = [table.organizations.column.org_key]
  }
}

view "org_names" {
  sql = "SELECT org_key, name FROM organizations"
}
