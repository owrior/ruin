# A generated column's expression changes under a unique constraint: the column is dropped and
# added again, and the unique with it. The pre-checks compute the new expression over today's
# rows, so duplicates are found before anything changes (MySQL would otherwise fail after the
# column was replaced, its unique gone).
table "people" {
  column "id" { type = int }
  column "name" { type = varchar(50) }

  column "handle" {
    type      = varchar(50)
    null      = false
    generated = sql("substr(name, 1, 1)")
  }

  primary_key { columns = [column.id] }

  unique "people_handle_key" { columns = [column.handle] }
}
