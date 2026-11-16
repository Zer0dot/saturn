-- Rows at schema 020; each expect query must return 1 at head.
INSERT INTO agents (id, title, last_activity, created_at) VALUES ('f020-a', 'F020 Agent', 1, 1);
INSERT INTO agent_host_grant (agent_id, host, ip, granted_at) VALUES ('f020-a', 'nas.local', '10.0.0.20', 1);
-- expect
SELECT ip = '10.0.0.20' FROM agent_host_grant WHERE agent_id = 'f020-a' AND host = 'nas.local';
