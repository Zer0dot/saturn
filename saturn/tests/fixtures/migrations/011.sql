-- Rows at schema 011; each expect query must return 1 at head.
INSERT INTO agents (id, title, last_activity, created_at) VALUES ('f011-a', 'F011 Agent', 1, 1);
INSERT INTO github_agent_repo (agent_id, repo_id, repo_full_name, added_at) VALUES ('f011-a', 1011, 'acme/two', 1);
-- expect
SELECT repo_full_name = 'acme/two' FROM github_agent_repo WHERE agent_id = 'f011-a' AND repo_id = 1011;
