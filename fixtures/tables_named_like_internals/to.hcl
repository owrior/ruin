# User tables whose names merely resemble internal prefixes (`_ruin_`, `sqlite_`) are ordinary
# tables: they must be seen, or the next plan tries to create them again.
table "bruins" {
  column "id" { type = int }
  column "name" { type = text }
}

table "sqlites" {
  column "id" { type = int }
}
