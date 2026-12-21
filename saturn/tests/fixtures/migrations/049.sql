INSERT INTO agents (id, title, workstream, status, last_activity, created_at)
VALUES ('f049-a', 'F049 Agent', 'f049-w', 'idle', 49, 49);
INSERT INTO messages (id, to_agent, msg_type, payload, callback_id, created_at, sender_kind)
VALUES ('f049-m', 'f049-a', 'system', 'ping', 'f044-skill', 49, 'system');
-- expect
SELECT COUNT(*) = 1 FROM messages INDEXED BY idx_messages_callback WHERE callback_id = 'f044-skill' AND id = 'f049-m';
SELECT COUNT(*) = 1 FROM agents INDEXED BY idx_agents_live_workstream WHERE workstream = 'f049-w' AND status != 'terminated';
SELECT COUNT(*) = 1 FROM agents INDEXED BY idx_agents_live WHERE status IS NOT 'terminated' AND id = 'f049-a';
SELECT COUNT(*) = 0 FROM sqlite_master WHERE name = 'idx_agent_history_agent';
