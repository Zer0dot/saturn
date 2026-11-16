-- Rows at schema 021; each expect query must return 1 at head.
INSERT INTO codex_auth (id, encrypted_refresh, account_id, expires_at, updated_at) VALUES (1, x'21', 'acct', 99, 1);
INSERT INTO custom_providers (id, display_name, base_url, created_at, managed_by) VALUES ('f021-p', 'F021', 'https://codex.example', 1, 'codex');
-- expect
SELECT account_id = 'acct' AND refresh_failed = 0 AND generation = '' FROM codex_auth WHERE id = 1;
SELECT managed_by = 'codex' FROM custom_providers WHERE id = 'f021-p';
