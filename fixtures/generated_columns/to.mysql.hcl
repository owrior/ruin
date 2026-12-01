# Generated columns (with a virtual one, added in place): a stored column added to a table with rows (computed for every row, a table
# rewrite), an expression change (dropped and added again, its index with it), a plain column
# turning generated (DATA LOSS: its values are dropped), a generated column dropped (not data
# loss), and a rename of a column a generated column read (MySQL refuses that rename until the
# generated column is gone).
table "order_lines" {
  column "id" { type = int }
  column "price" { type = int }
  column "quantity" {
    type         = int
    renamed_from = ["qty"]
  }
  column "label" { type = varchar(50) }
  column "note" {
    type      = varchar(50)
    generated = sql("lower(label)")
  }

  column "doubled" {
    type      = int
    generated = sql("price * 3")
  }
  column "total" {
    type      = int
    null      = false
    generated = sql("price * quantity")
  }

  column "label_length" {
    type      = int
    generated = sql("char_length(label)")
    virtual   = true
  }

  primary_key { columns = [column.id] }

  index "order_lines_doubled_idx" {
    columns = [column.doubled]
  }
}
