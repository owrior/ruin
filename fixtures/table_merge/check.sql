SELECT (SELECT count(*) FROM users WHERE bio IS NOT NULL) * 10 + (SELECT count(*) FROM users WHERE (id = 1 AND bio = 'a2') OR (id = 2 AND bio = 'b'));
