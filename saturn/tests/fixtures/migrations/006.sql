-- Rows at schema 006; each expect query must return 1 at head.
INSERT INTO agents (id, title, last_activity, created_at, reasoning_effort) VALUES ('f006-a', 'F006 Agent', 1, 1, 'high');
-- expect
SELECT reasoning_effort = 'high' FROM agents WHERE id = 'f006-a';
