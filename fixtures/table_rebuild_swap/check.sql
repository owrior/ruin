SELECT (SELECT count(*) FROM users) || ':' || (SELECT count(*) FROM _ruin_old_users) || ':' || (SELECT email FROM users WHERE id = 1) || ':' || (SELECT count(*) FROM orders)
