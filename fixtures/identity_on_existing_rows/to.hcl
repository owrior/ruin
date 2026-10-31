# Making a column with existing rows an identity column: new rows are numbered after the largest
# existing value, not from 1 (which would collide with the primary key).
table "t" {
  column "id" {
    type     = bigint
    identity = true
  }
  column "name" { type = varchar(10) }

  primary_key { columns = [column.id] }
}
