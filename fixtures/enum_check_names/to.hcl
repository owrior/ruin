enum "st" { values = ["a", "b", "c"] }

table "a_b" {
  column "c" { type = enum.st }
}

table "a" {
  column "b_c" { type = enum.st }
}

table "tttttttttttttttttttttttttttttttttttttttt" {
  column "ccccccccccccccccccccccccc" { type = enum.st }
}
