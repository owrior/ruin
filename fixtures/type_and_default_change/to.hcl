# Changing a type and its default together: the old default, typed for the old type, is dropped
# before the conversion and the new one set after it.
table "t" {
  column "id" { type = int }
  column "flag" {
    type    = int
    default = 1
  }
  column "n" {
    type    = varchar(10)
    default = "7"
  }

  primary_key { columns = [column.id] }
}
