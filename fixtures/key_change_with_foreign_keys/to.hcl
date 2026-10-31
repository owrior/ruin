table "tags" {
  column "id" {
    type     = bigint
    identity = true
  }
  primary_key { columns = [column.id] }
}

table "user_tags" {
  column "tag_id" {
    type = bigint
    null = false
  }
  primary_key { columns = [column.tag_id] }
  foreign_key "user_tags_tag_fk" {
    columns    = [column.tag_id]
    references = [table.tags.column.id]
  }
}

table "t" {
  column "a" {
    type = int
    null = false
  }
  column "b" {
    type = int
    null = false
  }
  primary_key { columns = [column.a, column.b] }
  unique "t_a_key" { columns = [column.a] }
}

table "r" {
  column "id" {
    type = int
    null = false
  }
  column "a" { type = int }
  primary_key { columns = [column.id] }
  foreign_key "r_t_fk" {
    columns    = [column.a]
    references = [table.t.column.a]
  }
}
