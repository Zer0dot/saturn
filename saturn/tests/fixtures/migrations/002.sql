-- Rows at schema 002; each expect query must return 1 at head.
INSERT INTO agents (id, title, last_activity, created_at, skill_scout_model) VALUES ('f002-a', 'F002 Agent', 1, 1, 'kimi');
INSERT INTO skills (name, description, source_dir, model, created_by_agent_id, created_at, updated_at)
VALUES ('f002-skill', 'd', 'f002-skill', 'haiku', 'f002-a', 1, 2);
-- expect
SELECT skill_scout_model = 'kimi-k2.6' FROM agents WHERE id = 'f002-a';
SELECT model = 'claude-haiku-4-5' AND created_by_agent_id = 'f002-a' AND last_used_at IS NULL FROM skills WHERE name = 'f002-skill';
