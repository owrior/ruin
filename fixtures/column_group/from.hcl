# A table with an integer column and two to merge, before the features start.
table "readings" {
  column "id" { type = bigint }
  column "raw" { type = int }
  column "tens" { type = int }
  column "units" { type = int }

  primary_key { columns = [column.id] }
}
