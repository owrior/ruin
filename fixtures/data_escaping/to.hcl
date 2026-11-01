# The same rows from a CSV file (quoted fields, doubled quotes, an embedded newline; an empty
# unquoted field is NULL, "" the empty string), plus one change: only `quote` is updated.
table "messages" {
  column "code" {
    type = varchar(50)
    null = false
  }
  column "body" {
    type = text
  }
  primary_key { columns = [column.code] }
}

data "messages" {
  table = table.messages
  key   = [column.code]
  rows  = file("messages.csv")
}
