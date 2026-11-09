table "nodes" {
  column "id" { type = bigint }
  column "label" {
    type    = text
    null    = false
    default = "x"
  }
  column "parent_id" { type = bigint }

  primary_key { columns = [column.id] }

  index "nodes_label" {
    key {
      column = column.label
      desc   = true
    }
    where = sql("label IS NOT NULL")
  }

  foreign_key "nodes_parent_fk" {
    columns    = [column.parent_id]
    references = [table.nodes.column.id]
    on_delete  = set_null
  }
}
