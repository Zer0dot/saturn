-- Rows at schema 001; each expect query must return 1 at head.
INSERT INTO users (id, display_name, timezone, created_at) VALUES ('f001-u', 'F001 User', 'UTC', 1);
INSERT INTO agents (id, title, status, last_activity, model, system_prompt, created_at)
VALUES ('f001-a', 'F001 Agent', 'idle', 10, 'sonnet', 'be terse', 1);
INSERT INTO agents (id, title, status, last_activity, parent_id, ephemeral_parent_id, created_at)
VALUES ('f001-fork', 'F001 Fork', 'terminated', 11, 'f001-a', 'f001-a', 2);
INSERT INTO callbacks (id, sender_kind, sender_id, to_agent, status, created_at, question)
VALUES ('f001-cb', 'agent', 'f001-a', 'f001-fork', 'pending', 3, 'q?');
INSERT INTO messages (id, to_agent, msg_type, payload, callback_id, created_at, sender_kind, sender_id)
VALUES ('f001-m', 'f001-a', 'callback_request', 'hello', 'f001-cb', 4, 'agent', 'f001-fork');
INSERT INTO agent_history (id, agent_id, message_json, from_label, created_at)
VALUES ('f001-h1', 'f001-a', '{"role":"user","content":"one"}', 'user', 5),
       ('f001-h2', 'f001-a', '{"role":"assistant","content":"two"}', NULL, 5);
INSERT INTO file_reads (agent_id, file_path, file_hash, read_at) VALUES ('f001-a', '/w/x.rs', 'abc', 6);
-- 016 rewrites tier aliases to concrete model ids.
INSERT INTO settings (key, value) VALUES ('tier_normal', 'opus'), ('f001-setting', 'kept');
INSERT INTO credentials (id, owner_user_id, name, encrypted_value, created_at)
VALUES ('f001-cred', 'f001-u', 'f001_api_key', x'00ff', 7);
-- 004 links an http integration to the credential its config names.
INSERT INTO integrations (id, kind, node_type, title, config, created_by_kind, created_by_id, created_at, updated_at)
VALUES ('f001-http', 'http', 'http', 'F001 HTTP', '{"url":"https://example.com","credential_lookup_name":"f001_api_key"}', 'agent', 'f001-a', 8, 8);
INSERT INTO integrations (id, kind, node_type, title, config, created_by_kind, created_by_id, created_at, updated_at)
VALUES ('f001-watch', 'watcher', 'watcher', 'F001 Watch', '{"poll_command":"echo hi","interval_seconds":60}', 'agent', 'f001-a', 9, 9);
INSERT INTO integrations (id, kind, node_type, title, webhook_token, created_by_kind, created_by_id, created_at, updated_at)
VALUES ('f001-hook', 'webhook', 'webhook', 'F001 Hook', 'f001-token', 'user', 'f001-u', 9, 9);
INSERT INTO agent_integrations (id, agent_id, integration_id, created_at) VALUES ('f001-ai', 'f001-a', 'f001-watch', 9);
INSERT INTO github_connection (id, access_token, scopes, github_login, connected_by_user_id, created_at)
VALUES (1, 'tok', 'repo', 'octo', 'f001-u', 10);
-- expect
SELECT model = 'claude-sonnet-4-6' AND system_prompt = 'be terse' AND status = 'idle' FROM agents WHERE id = 'f001-a';
SELECT parent_id = 'f001-a' AND ephemeral_parent_id = 'f001-a' FROM agents WHERE id = 'f001-fork';
SELECT status = 'pending' AND question = 'q?' AND resolved_at IS NULL FROM callbacks WHERE id = 'f001-cb';
SELECT msg_type = 'callback_request' AND urgency = 'normal' AND payload = 'hello' FROM messages WHERE id = 'f001-m';
SELECT COUNT(*) = 2 FROM agent_history WHERE id IN ('f001-h1', 'f001-h2') AND origin IS NULL;
SELECT (SELECT seq FROM agent_history WHERE id = 'f001-h1') < (SELECT seq FROM agent_history WHERE id = 'f001-h2');
SELECT message_json = '{"role":"user","content":"one"}' AND from_label = 'user' FROM agent_history WHERE id = 'f001-h1';
SELECT file_hash = 'abc' FROM file_reads WHERE agent_id = 'f001-a';
SELECT value = 'claude-opus-4-8' FROM settings WHERE key = 'tier_normal';
SELECT value = 'kept' FROM settings WHERE key = 'f001-setting';
SELECT hex(encrypted_value) = '00FF' FROM credentials WHERE id = 'f001-cred';
SELECT credential_id = 'f001-cred' FROM integrations WHERE id = 'f001-http';
SELECT config = '{"poll_command":"echo hi","interval_seconds":60}' FROM integrations WHERE id = 'f001-watch';
SELECT webhook_token = 'f001-token' FROM integrations WHERE id = 'f001-hook';
SELECT COUNT(*) = 1 FROM agent_integrations WHERE id = 'f001-ai';
SELECT github_login = 'octo' FROM github_connection WHERE id = 1;
