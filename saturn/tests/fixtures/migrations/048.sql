INSERT INTO agents (id, title, last_activity, created_at, tool_scout_model, tool_scout_reasoning_effort, approval_scout_model, approval_scout_reasoning_effort)
VALUES ('f048-a', 'F048 Agent', 1, 1, 'normal', 'medium', 'powerful', 'high');
-- expect
SELECT tool_scout_model = 'normal' AND tool_scout_reasoning_effort = 'medium' AND approval_scout_model = 'powerful' AND approval_scout_reasoning_effort = 'high' FROM agents WHERE id = 'f048-a';
