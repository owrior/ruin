# Splitting one column into several, and merging several into one, without downtime
# (multi-column `replaces`; see docs/design/multi-column-replaces.md). SQLite spelling: on
# Postgres use split_part, on MySQL substring_index.
#
#   off       only the old columns exist
#   expand    the new columns are added and filled in one backfill per group; one trigger per
#             group keeps both sides in step whichever app version writes
#   migrate   no catch-up (the triggers already cover new writes)
#   contract  the old columns are dropped
#
# Try: ruin plan -e prod, ruin plan -F name_split=migrate -F name_merge=migrate,
# ruin feature finish name_merge (once every environment is at contract)

feature "name_split" {
  lifecycle   = true
  description = "Split people.name into first and last"
}

feature "name_merge" {
  lifecycle   = true
  description = "Merge users.given and users.family into full_name"
}

table "people" {
  column "id" { type = bigint }

  # The old column stays declared; it goes at name_split's contract.
  column "name" { type = varchar(200) }

  # One replaces per new column, each naming the old column: together they form one group.
  column "first" {
    type = varchar(100)
    replaces {
      column  = column.name
      feature = name_split
      using   = sql("CASE WHEN instr(name, ' ') > 0 THEN substr(name, 1, instr(name, ' ') - 1) ELSE name END")
      reverse = sql("nullif(concat_ws(' ', first, last), '')")
    }
  }

  column "last" {
    type = varchar(100)
    replaces {
      column  = column.name
      feature = name_split
      using   = sql("CASE WHEN instr(name, ' ') > 0 THEN nullif(substr(name, instr(name, ' ') + 1), '') END")
      reverse = sql("nullif(concat_ws(' ', first, last), '')")
    }
  }

  primary_key { columns = [column.id] }
}

table "users" {
  column "id" { type = bigint }

  # The files show the final shape: the old columns live in `before` until contract.
  column "full_name" {
    type = varchar(200)
    null = false
    replaces {
      columns = [column.given, column.family]
      feature = name_merge
      using   = sql("nullif(concat_ws(' ', given, family), '')")
      reverse = {
        given  = sql("CASE WHEN instr(full_name, ' ') > 0 THEN substr(full_name, 1, instr(full_name, ' ') - 1) ELSE full_name END")
        family = sql("CASE WHEN instr(full_name, ' ') > 0 THEN nullif(substr(full_name, instr(full_name, ' ') + 1), '') END")
      }
      before {
        column "given" { type = varchar(100) }
        column "family" { type = varchar(100) }
      }
    }
  }

  primary_key { columns = [column.id] }
}

# Written against the final shape: read from the old columns until expand's backfill.
view "people_names" {
  sql = "SELECT p.id, p.first, p.last FROM people p"
}
