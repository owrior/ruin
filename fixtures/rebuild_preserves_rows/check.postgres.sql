SELECT string_agg(id || ':' || user_id || ':' || title, ',' ORDER BY id) FROM posts;
