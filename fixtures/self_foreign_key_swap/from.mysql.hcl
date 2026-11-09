table "nodes" {
  column "id" { type = bigint }
  column "label" {
    type    = varchar(64)
    null    = false
    default = "x"
  }
  column "parent_id" { type = bigint }

  primary_key { columns = [column.id] }

  # MySQL has no partial indexes: an expression index exercises the same ordering rule.
  index "nodes_label" {
    key { expr = sql("lower(label)") }
  }

  foreign_key "nodes_parent_fk" {
    columns    = [column.parent_id]
    references = [table.nodes.column.id]
    on_delete  = set_null
  }
}
