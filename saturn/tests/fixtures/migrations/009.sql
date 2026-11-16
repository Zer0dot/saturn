-- Rows at schema 009; each expect query must return 1 at head.
INSERT INTO users (id, display_name, created_at) VALUES ('f009-u', 'F009 User', 1);
INSERT INTO github_installation (id, installation_id, account_login, account_type, app_slug, bot_login, bot_user_id, repository_selection, connected_by_user_id, created_at)
VALUES (1, 42, 'acme', 'Organization', 'saturn-app', 'saturn-app[bot]', 7, 'selected', 'f009-u', 1);
-- expect
SELECT installation_id = 42 AND bot_login = 'saturn-app[bot]' AND connected_by_user_id = 'f009-u' FROM github_installation WHERE id = 1;
