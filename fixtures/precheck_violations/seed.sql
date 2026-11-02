INSERT INTO users (id, email, age) VALUES
  (1, 'a@example.com', 30),
  (2, 'a@example.com', -1),
  (3, NULL, NULL),
  (4, 'b@example.com', 20),
  (5, 'b@example.com', -5),
  (6, 'a@example.com', 41),
  (7, NULL, 18);
INSERT INTO orders (id, user_id) VALUES (1, 1), (2, 99), (3, NULL), (4, 98), (5, 4);
