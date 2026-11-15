table "codes" {
  column "id" {
    type = bigint
    null = false
  }
  column "region" { type = text }
  column "label" { type = text }
  primary_key { columns = [column.id] }
}
