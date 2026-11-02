SELECT (SELECT count(*) FROM accounts WHERE owner_id IS NOT NULL AND email = lower(email)) * 10 + (SELECT count(*) FROM capabilities WHERE status = 'retired')
