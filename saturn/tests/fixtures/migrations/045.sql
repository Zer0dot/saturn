INSERT INTO messages (id, to_agent, msg_type, payload, created_at, sender_kind, sender_id)
VALUES ('f045-m', 'f001-a', 'standard', 'new', 45, 'user', 'f001-u');
-- expect
SELECT COUNT(*) = 1 FROM messages INDEXED BY idx_messages_recent WHERE sender_kind = 'user' AND msg_type = 'standard' AND id = 'f045-m';
SELECT COUNT(*) = 1 FROM callbacks INDEXED BY idx_callbacks_pending_flow WHERE status = 'pending' AND id = 'f044-skill';
