# A table referencing another is dropped while the other's primary key changes: the child goes
# first, since its foreign key holds the old key (found by ruin-sim).
table "regions" {
  column "id" {
    type = bigint
    null = false
  }
  column "code" {
    type = varchar(8)
    null = false
  }
  primary_key { columns = [column.id] }
}
table "offices" {
  column "id" {
    type = bigint
    null = false
  }
  column "region_id" { type = bigint }
  primary_key { columns = [column.id] }
  foreign_key "offices_region" {
    columns     = [column.region_id]
    references  = [table.regions.column.id]
    on_delete   = set_null
  }
}
