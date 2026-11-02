SELECT (SELECT count(*) FROM user_profiles) * 10 + (SELECT count(*) FROM user_profiles WHERE (user_id = 1 AND bio = 'x') OR (user_id = 3 AND bio = 'hello'));
