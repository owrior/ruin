# MySQL creates an index for a foreign key when no index covers it, and keeps it when the key is
# dropped; ruin drops that index with the key, so the next plan is empty.
table "parent" {
  column "id" {
    type = int
    null = false
  }
  primary_key { columns = [column.id] }
}

table "child" {
  column "id" {
    type = int
    null = false
  }
  column "parent_id" { type = int }
  primary_key { columns = [column.id] }
  foreign_key "child_parent_fk" {
    columns    = [column.parent_id]
    references = [table.parent.column.id]
  }
}
