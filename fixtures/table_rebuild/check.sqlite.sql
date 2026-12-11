SELECT (SELECT count(*) FROM users) || ':' || (SELECT email FROM users WHERE id = 1) || ':' || (SELECT count(*) FROM orders)
