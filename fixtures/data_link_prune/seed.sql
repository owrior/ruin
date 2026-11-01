INSERT INTO capabilities (code, name) VALUES ('legacy', 'Legacy');
INSERT INTO plan_capabilities (plan_id, capability_id) SELECT p.id, c.id FROM plans p, capabilities c WHERE p.code = 'free' AND c.code = 'legacy';
