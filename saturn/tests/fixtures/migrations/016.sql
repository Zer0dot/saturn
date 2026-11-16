-- Rows at schema 016; each expect query must return 1 at head.
INSERT INTO agents (id, title, last_activity, created_at, model) VALUES ('f016-a', 'F016 Agent', 1, 1, 'custom-model-x');
-- expect
SELECT model = 'custom-model-x' FROM agents WHERE id = 'f016-a';
