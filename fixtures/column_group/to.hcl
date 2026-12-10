# Column groups at expand (multi-column replaces): `raw` split into `lo` and `hi`, and `tens`
# and `units` merged into `total`. One trigger per group keeps both sides in step; copying the
# existing rows is the lifecycle's backfill, which a plain plan does not run.
feature "raw_split" {
  lifecycle = true
  default   = "expand"
}

feature "total_merge" {
  lifecycle = true
  default   = "expand"
}

table "readings" {
  column "id" { type = bigint }
  column "raw" { type = int }
  column "lo" {
    type = int
    replaces {
      column  = column.raw
      feature = raw_split
      using   = sql("raw % 10")
      reverse = sql("coalesce(hi, 0) + coalesce(lo, 0)")
    }
  }
  column "hi" {
    type = int
    replaces {
      column  = column.raw
      feature = raw_split
      using   = sql("raw - raw % 10")
      reverse = sql("coalesce(hi, 0) + coalesce(lo, 0)")
    }
  }
  column "total" {
    type = int
    replaces {
      columns = [column.tens, column.units]
      feature = total_merge
      using   = sql("coalesce(tens, 0) + coalesce(units, 0)")
      reverse = {
        tens  = sql("total - total % 10")
        units = sql("total % 10")
      }
      before {
        column "tens" { type = int }
        column "units" { type = int }
      }
    }
  }

  primary_key { columns = [column.id] }
}
