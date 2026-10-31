# Engines store these defaults in rewritten form (Postgres: ('a'::text || 'b'::text),
# lower('ABC'::text)); convergence relies on _ruin_meta mapping them back.
table "labels" {
  column "id" { type = int }
  column "name" { type = text }
  column "code" {
    type    = text
    default = sql("'a' || 'b'")
  }
  column "slug" {
    type    = text
    default = sql("lower('ABC')")
  }

  primary_key { columns = [column.id] }
}
