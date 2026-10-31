table "t" {
  column "id" { type = int }
  column "name" { type = varchar(20) }
  column "price" { type = decimal(10, 4) }
  column "n" { type = bigint }
  column "code" { type = text }
  column "wide" { type = varchar(5) }

  primary_key { columns = [column.id] }
}
