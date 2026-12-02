# A stored generated column turning plain keeps its values on every engine (Postgres 13+
# `DROP EXPRESSION`, MySQL `MODIFY`, a SQLite rebuild copying them): not data loss. Writes after
# that are the application's (the after.sql update shows `gross` no longer follows `net`).
table "invoices" {
  column "id" { type = int }
  column "net" { type = int }
  column "tax" { type = int }

  column "gross" {
    type = int
    null = false
  }
  column "doubled" {
    type      = int
    generated = sql("net * 2")
  }

  primary_key { columns = [column.id] }
}
