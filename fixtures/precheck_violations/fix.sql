UPDATE users SET email = 'c@example.com' WHERE id = 2;
UPDATE users SET email = 'd@example.com' WHERE id = 3;
UPDATE users SET email = 'e@example.com' WHERE id = 5;
UPDATE users SET email = 'f@example.com' WHERE id = 6;
UPDATE users SET email = 'g@example.com' WHERE id = 7;
UPDATE users SET age = 0 WHERE age < 0;
DELETE FROM orders WHERE user_id IN (98, 99);
