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
}
