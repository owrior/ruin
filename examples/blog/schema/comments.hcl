feature "comments" {
  default     = false
  description = "Post comments (in development)"
}

table "comments" {
  enabled = feature.comments

  column "id" {
    type     = bigint
    identity = true
  }
  column "post_id" {
    type = bigint
    null = false
  }
  column "body" {
    type = text
    null = false
  }

  primary_key { columns = [column.id] }

  foreign_key "comments_post_fk" {
    columns    = [column.post_id]
    references = [table.posts.column.id]
    on_delete  = cascade
  }
}
