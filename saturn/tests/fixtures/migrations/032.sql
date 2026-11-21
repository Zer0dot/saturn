INSERT INTO callbacks (id, sender_kind, status, created_at, expected_wait_secs, skill_name)
VALUES ('f032-skill', 'system', 'pending', 1, 60, 'review-build');
-- expect
SELECT skill_name = 'review-build' FROM callbacks WHERE id = 'f032-skill';
