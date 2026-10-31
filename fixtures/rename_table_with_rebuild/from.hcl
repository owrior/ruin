table "orgs" {
  column "id" { type = int }
  column "name" { type = varchar(50) }

  primary_key { columns = [column.id] }
}

table "members" {
  column "id" { type = int }
  column "org_id" { type = int }

  primary_key { columns = [column.id] }

  foreign_key "members_org_fk" {
    columns    = [column.org_id]
    references = [table.orgs.column.id]
  }
}

view "org_names" {
  sql = "SELECT id, name FROM orgs"
}
