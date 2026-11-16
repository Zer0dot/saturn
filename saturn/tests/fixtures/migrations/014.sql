-- Rows at schema 014; each expect query must return 1 at head.
INSERT INTO agents (id, title, last_activity, created_at) VALUES ('f014-a', 'F014 Agent', 1, 1);
INSERT INTO agent_history (seq, id, agent_id, message_json, created_at) VALUES (100014, 'f014-h', 'f014-a', '{}', 1);
-- expect
SELECT seq = 100014 FROM agent_history WHERE id = 'f014-h';
