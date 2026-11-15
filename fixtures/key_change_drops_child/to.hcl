table "regions" {
  column "id" {
    type = bigint
    null = false
  }
  column "code" {
    type = varchar(8)
    null = false
  }
  primary_key { columns = [column.id, column.code] }
}
