SELECT group_concat(concat(id, ':', user_id, ':', title) ORDER BY id SEPARATOR ',') FROM posts;
