table "t" {
  column "id" { type = int }
  column "name" { type = varchar(10) }

  primary_key { columns = [column.id] }
}
