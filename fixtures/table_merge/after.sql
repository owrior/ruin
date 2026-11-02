INSERT INTO user_profiles (user_id, bio) VALUES (2, 'b'), (3, 'c');
UPDATE user_profiles SET bio = 'a2' WHERE user_id = 1;
DELETE FROM user_profiles WHERE user_id = 3;
