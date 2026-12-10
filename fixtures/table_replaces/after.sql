INSERT INTO users (id, email) VALUES (2, 'b@example.com');
UPDATE users SET email = 'a2@example.com' WHERE id = 1;
INSERT INTO accounts (id, email, name) VALUES (3, 'c@example.com', 'carol');
DELETE FROM users WHERE id = 3;
INSERT INTO posts (id, user_id) VALUES (11, 2);
