-- Rows at schema 025; each expect query must return 1 at head.
INSERT INTO agents (id, title, last_activity, created_at) VALUES ('f025-a', 'F025 Agent', 1, 1);
INSERT INTO agent_history (id, agent_id, message_json, created_at) VALUES ('f025-h', 'f025-a', '{}', 1);
-- expect
SELECT COUNT(*) = 1 FROM agent_history WHERE id = 'f025-h' AND agent_id = 'f025-a';
