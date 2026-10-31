table "t" {
  column "id" { type = int }
  column "flag" {
    type    = bool
    default = true
  }
  column "n" {
    type    = int
    default = 7
  }

  primary_key { columns = [column.id] }
}
