-- Rows at schema 018; each expect query must return 1 at head.
INSERT INTO agents (id, title, last_activity, created_at) VALUES ('f018-a', 'F018 Agent', 1, 1);
INSERT INTO messages (id, to_agent, msg_type, payload, created_at, sender_kind, urgency) VALUES ('f018-m', 'f018-a', 'standard', 'p', 1, 'user', 'priority');
-- expect
SELECT urgency = 'priority' FROM messages WHERE id = 'f018-m';
