-- Rows at schema 017; each expect query must return 1 at head.
INSERT INTO github_pat (id, enc_token, login, user_id, connected_by_user_id, created_at) VALUES (1, x'11', 'octo', 17, NULL, 1);
INSERT INTO agents (id, title, last_activity, created_at) VALUES ('f017-a', 'F017 Agent', 1, 1);
-- 018 folds legacy msg_type='priority' into urgency.
INSERT INTO messages (id, to_agent, msg_type, payload, created_at, sender_kind) VALUES
    ('f017-urgent', 'f017-a', 'priority', 'now', 1, 'user'),
    ('f017-plain', 'f017-a', 'standard', 'later', 1, 'user');
-- expect
SELECT login = 'octo' AND active = 1 FROM github_pat WHERE id = 1;
SELECT msg_type = 'standard' AND urgency = 'priority' AND payload = 'now' FROM messages WHERE id = 'f017-urgent';
SELECT msg_type = 'standard' AND urgency = 'normal' FROM messages WHERE id = 'f017-plain';
