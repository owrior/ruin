SELECT (SELECT COUNT(*) FROM user_tags JOIN tags ON tags.id = user_tags.tag_id) + (SELECT COUNT(*) FROM r JOIN t ON t.a = r.a)
