# Found by ruin-sim (seed 17573836342009158318 on Postgres): in one plan, rename a column a
# self-referencing foreign key uses, drop that foreign key, add a new column with a new
# self-referencing foreign key, and drop an index on the table. Planning refused it with
# "dependency cycle in plan".
table "nodes" {
  column "id" { type = bigint }
  column "label" {
    type    = varchar(64)
    null    = false
    default = "x"
  }
  column "old_parent_id" {
    type         = bigint
    renamed_from = ["parent_id"]
  }
  column "owner_id" { type = bigint }

  primary_key { columns = [column.id] }

  foreign_key "nodes_owner_fk" {
    columns    = [column.owner_id]
    references = [table.nodes.column.id]
    on_delete  = set_null
  }
}
