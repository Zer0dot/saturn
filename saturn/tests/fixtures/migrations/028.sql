-- Rows at schema 028; each expect query must return 1 at head.
INSERT INTO claude_auth (id, encrypted_refresh, plan, expires_at, generation, updated_at) VALUES (1, x'28', 'max', 99, 'g1', 1);
-- expect
SELECT plan = 'max' AND generation = 'g1' AND refresh_failed = 0 FROM claude_auth WHERE id = 1;
