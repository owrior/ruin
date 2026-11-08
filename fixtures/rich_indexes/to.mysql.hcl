table "users" {
  column "id" { type = bigint }
  column "email" {
    type = varchar(255)
    null = false
  }
  column "name" { type = varchar(100) }
  column "created_at" { type = timestamp }
  column "deleted_at" { type = timestamp }
  column "bio" { type = text }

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

  index "users_bio_prefix" {
    key {
      column = column.bio
      prefix = 32
    }
  }

  index "users_name_fulltext" {
    using   = fulltext
    columns = [column.name]
  }
}
