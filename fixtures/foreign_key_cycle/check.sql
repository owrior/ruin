SELECT count(*) FROM accounts a JOIN users u ON u.id = a.owner_user_id JOIN teams t ON t.id = 1 JOIN members m ON m.id = t.lead_member_id
