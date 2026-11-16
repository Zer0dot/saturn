-- Rows at schema 010; each expect query must return 1 at head.
INSERT INTO github_repo_pool (repo_id, repo_full_name, added_at) VALUES (1010, 'acme/one', 1);
-- expect
SELECT repo_full_name = 'acme/one' FROM github_repo_pool WHERE repo_id = 1010;
