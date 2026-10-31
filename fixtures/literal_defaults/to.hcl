# Literal defaults keep their exact value on every engine: quotes and backslashes (which MySQL
# would read as escapes, `\t` as a tab), and numbers MySQL reports at the column's scale (`0.00`).
table "t" {
  column "id" {
    type = int
    null = false
  }
  column "path" {
    type    = varchar(50)
    default = "O'Brien \\ C:\\temp\\new"
  }
  column "amount" {
    type    = decimal(10, 2)
    null    = false
    default = 0
  }
  column "delta" {
    type    = decimal(8, 3)
    default = -12.5
  }
  primary_key { columns = [column.id] }
}
