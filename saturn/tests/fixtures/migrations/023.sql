-- Rows at schema 023; each expect query must return 1 at head.
INSERT INTO agents (id, title, last_activity, created_at, skill_scout_reasoning_effort) VALUES ('f023-a', 'F023 Agent', 1, 1, 'low');
-- expect
SELECT skill_scout_reasoning_effort = 'low' FROM agents WHERE id = 'f023-a';
SELECT tool_scout_model IS NULL AND tool_scout_reasoning_effort IS NULL AND approval_scout_model IS NULL AND approval_scout_reasoning_effort IS NULL FROM agents WHERE id = 'f023-a';
