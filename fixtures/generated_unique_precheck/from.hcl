table "people" {
  column "id" { type = int }
  column "name" { type = varchar(50) }

  column "handle" {
    type      = varchar(50)
    generated = sql("substr(name, 1, 50)")
  }

  primary_key { columns = [column.id] }

  unique "people_handle_key" { columns = [column.handle] }
}
