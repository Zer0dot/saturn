-- Rows at schema 027; each expect query must return 1 at head.
INSERT INTO agents (id, title, last_activity, created_at) VALUES ('f027-a', 'F027 Agent', 1, 1);
INSERT INTO agent_history (id, agent_id, message_json, created_at, origin) VALUES ('f027-h', 'f027-a', '{}', 1, 'compaction');
-- expect
SELECT origin = 'compaction' FROM agent_history WHERE id = 'f027-h';
