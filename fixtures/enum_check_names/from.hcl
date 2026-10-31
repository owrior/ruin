# Engines without enum types get a generated check per enum column. MySQL check names are
# unique per database and at most 64 characters: `a_b`.`c` and `a`.`b_c` must not collide, and
# long table and column names must still fit.
enum "st" { values = ["a", "b"] }

table "a_b" {
  column "c" { type = enum.st }
}

table "a" {
  column "b_c" { type = enum.st }
}

table "tttttttttttttttttttttttttttttttttttttttt" {
  column "ccccccccccccccccccccccccc" { type = enum.st }
}
