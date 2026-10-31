SELECT group_concat(id || ':' || user_id || ':' || title, ',') FROM (SELECT * FROM posts ORDER BY id);
