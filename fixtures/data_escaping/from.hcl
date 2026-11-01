# Strings keep their exact value on every engine: quotes, backslashes (MySQL would read `\t` as
# a tab), newlines, `${` and non-ASCII text.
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
  rows = [
    { code = "path", body = "O'Brien \\ C:\\temp\\new" },
    { code = "quote", body = "say \"hi\"" },
    { code = "template", body = "$${not interpolated} 100%" },
    { code = "lines", body = "one\ntwo" },
    { code = "it's", body = "Grüße, 日本" },
    { code = "empty", body = "" },
    { code = "nothing", body = null },
  ]
}
