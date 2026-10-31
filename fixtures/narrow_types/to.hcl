# Narrowing types. Where an engine converts in place, truncating a string or rounding a decimal
# is DATA LOSS (plain apply refuses it); a conversion that can only fail (bigint -> int,
# text -> int) is "may fail"; widening (varchar(5) -> varchar(20)) carries no hazard. The seeded
# values all fit, so every engine applies it.
table "t" {
  column "id" { type = int }
  column "name" { type = varchar(5) }
  column "price" { type = decimal(10, 2) }
  column "n" { type = int }
  column "code" { type = int }
  column "wide" { type = varchar(20) }

  primary_key { columns = [column.id] }
}
