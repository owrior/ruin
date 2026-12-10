SELECT (SELECT count(*) FROM accounts) || ':' || (SELECT email FROM users WHERE id = 1) || ':' || (SELECT name FROM users WHERE id = 2) || ':' || (SELECT count(*) FROM user_emails)
