-- Rows at schema 022; each expect query must return 1 at head.
INSERT INTO agents (id, title, last_activity, created_at) VALUES ('f022-a', 'F022 Agent', 1, 1);
INSERT INTO skills (name, description, source_dir, created_at, updated_at, last_used_at) VALUES ('f022-skill', 'd', 'f022-skill', 1, 1, 5);
INSERT INTO agent_skills (agent_id, skill_name, attached_at, attached_by, use_count) VALUES ('f022-a', 'f022-skill', 2, 'scout', 3);
-- expect
SELECT last_used_at = 5 FROM skills WHERE name = 'f022-skill';
SELECT attached_by = 'scout' AND use_count = 3 FROM agent_skills WHERE agent_id = 'f022-a';
