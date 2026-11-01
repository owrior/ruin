INSERT INTO plans (code, name, monthly_credits, notes) VALUES ('custom', 'Custom', 5, 'not declared');
UPDATE plans SET notes = 'kept' WHERE code = 'free';
