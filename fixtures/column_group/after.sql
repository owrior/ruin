INSERT INTO readings (id, raw) VALUES (1, 47);
INSERT INTO readings (id, lo, hi) VALUES (2, 3, 50);
INSERT INTO readings (id, tens, units) VALUES (3, 20, 5);
INSERT INTO readings (id, total) VALUES (4, 61);
UPDATE readings SET raw = 12 WHERE id = 1;
