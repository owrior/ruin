SELECT (SELECT count(*) FROM _ruin_copy_users) || ':' || (SELECT email FROM _ruin_copy_users WHERE id = 1) || ':' || (SELECT count(*) FROM orders)
