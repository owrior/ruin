INSERT INTO users (id, email) VALUES (3000000000, 'big@example.com');
INSERT INTO orders (id, user_id) VALUES (12, 3000000000);
UPDATE users SET email = 'a2@example.com' WHERE id = 1;
