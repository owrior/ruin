# An enum name at the 63-byte identifier limit: the temporary name used while recreating it
# must not truncate back to the original name.
enum "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee" {
  values = ["a", "b", "c"]
}

table "t" {
  column "id" { type = int }
  column "v" { type = enum.eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee }

  primary_key { columns = [column.id] }
}
