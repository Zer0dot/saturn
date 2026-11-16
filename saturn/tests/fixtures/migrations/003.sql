-- Rows at schema 003; each expect query must return 1 at head.
INSERT INTO agents (id, title, last_activity, created_at, is_skill_scout) VALUES ('f003-scout', 'F003 Scout', 1, 1, 1);
-- expect
SELECT is_skill_scout = 1 FROM agents WHERE id = 'f003-scout';
