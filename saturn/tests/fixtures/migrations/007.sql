-- Rows at schema 007; each expect query must return 1 at head.
INSERT INTO callbacks (id, sender_kind, status, created_at, resolved_at, fail_reason) VALUES ('f007-cb', 'system', 'failed', 1, 5, 'timeout');
-- expect
SELECT status = 'failed' AND resolved_at = 5 AND fail_reason = 'timeout' AND sub_questions IS NULL AND reminder_deferred_until IS NULL FROM callbacks WHERE id = 'f007-cb';
