table "users" {
  column "id" { type = bigint }
  column "email" {
    type = varchar(255)
    null = false
  }
  column "name" { type = varchar(100) }
  column "created_at" { type = timestamp }
  column "deleted_at" { type = timestamp }
  column "prefs" { type = native("jsonb") }

  primary_key { columns = [column.id] }

  # Plain to descending: dropped and created again.
  index "users_name_idx" {
    key {
      column = column.name
      desc   = true
    }
  }

  index "users_email_lower_uq" {
    unique = true
    key { expr = sql("lower(email)") }
  }

  index "users_recent_idx" {
    key {
      column = column.created_at
      desc   = true
    }
    key { column = column.id }
  }

  index "users_live_email_idx" {
    columns = [column.email]
    include = [column.name]
    where   = sql("deleted_at IS NULL")
  }

  index "users_prefs_gin" {
    using = gin
    key {
      column  = column.prefs
      opclass = "jsonb_path_ops"
    }
  }

  index "users_created_brin" {
    using   = brin
    columns = [column.created_at]
  }

  index "users_email_hash" {
    using   = hash
    columns = [column.email]
  }

  index "users_name_pattern" {
    key {
      column    = column.name
      opclass   = "text_pattern_ops"
      collation = "C"
    }
  }

  index "users_created_nulls_first" {
    key {
      column = column.created_at
      nulls  = first
    }
  }
}
