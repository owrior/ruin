# A column leaves the primary key, becoming nullable and TEXT, in the same plan: the key changes
# first, since no engine allows NULL in a key column, nor MySQL TEXT (found by ruin-sim).
table "codes" {
  column "id" {
    type = bigint
    null = false
  }
  column "region" {
    type = varchar(16)
    null = false
  }
  column "label" { type = text }
  primary_key { columns = [column.id, column.region] }
}
