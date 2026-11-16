-- Rows at schema 031; each expect query must return 1 at head.
INSERT INTO user_credentials (id, owner_user_id, name, encrypted_value, created_at) VALUES ('f031-key', 'system', 'f031-provider', x'00', 1);
INSERT INTO credentials (id, owner_user_id, name, encrypted_value, created_at) VALUES ('f031-cred', 'f031-nobody', 'f031-token', x'01', 1);
INSERT INTO agents (id, title, last_activity, created_at) VALUES ('f031-agent', 'F031', 1, 1);
INSERT INTO agent_skills (agent_id, skill_name, attached_at, attached_by) VALUES ('f031-agent', 'f031-gone-skill', 1, 'user');
INSERT INTO skills (name, description, source_dir, created_at, updated_at, created_by_canvas) VALUES ('f031-skill', 'd', 'f031-skill', 1, 1, 'work');
-- expect
SELECT COUNT(*) FROM user_credentials WHERE id = 'f031-key' AND owner_user_id = 'system';
SELECT COUNT(*) FROM credentials WHERE id = 'f031-cred';
SELECT COUNT(*) FROM agent_skills WHERE skill_name = 'f031-gone-skill';
SELECT created_by_canvas = 'work' FROM skills WHERE name = 'f031-skill';
