INSERT INTO callbacks (id, sender_kind, status, created_at, skill_name, skill_step_blocked)
VALUES ('f044-skill', 'system', 'pending', 1, 'review-build', 1);
-- expect
SELECT skill_step_blocked = 1 FROM callbacks WHERE id = 'f044-skill';
SELECT skill_step_blocked = 0 FROM callbacks WHERE id = 'f032-skill';
