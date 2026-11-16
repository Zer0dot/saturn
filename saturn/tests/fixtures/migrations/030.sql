-- Rows at schema 030; each expect query must return 1 at head.
-- 030 is the code-only stock-Telegram watcher upgrade; custom rows stay byte-identical.
INSERT INTO agents (id, title, last_activity, created_at) VALUES ('f030-a', 'F030 Agent', 1, 1);
INSERT INTO integrations (id, kind, node_type, title, config, created_by_kind, created_by_id, created_at, updated_at)
VALUES ('f030-watch', 'watcher', 'watcher', 'F030 Watch', '{"poll_command":"curl -s example.com","interval_seconds":30}', 'agent', 'f030-a', 1, 1);
INSERT INTO agent_integrations (id, agent_id, integration_id, created_at) VALUES ('f030-ai', 'f030-a', 'f030-watch', 1);
-- expect
SELECT config = '{"poll_command":"curl -s example.com","interval_seconds":30}' FROM integrations WHERE id = 'f030-watch';
