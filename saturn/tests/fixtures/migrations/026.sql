-- Rows at schema 026; each expect query must return 1 at head.
INSERT INTO callbacks (id, sender_kind, status, created_at, reminder_deferred_until) VALUES ('f026-cb', 'system', 'pending', 1, 600);
-- expect
SELECT reminder_deferred_until = 600 FROM callbacks WHERE id = 'f026-cb';
