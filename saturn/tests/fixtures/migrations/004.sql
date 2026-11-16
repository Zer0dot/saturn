-- Rows at schema 004; each expect query must return 1 at head.
INSERT INTO users (id, display_name, created_at) VALUES ('f004-u', 'F004 User', 1);
INSERT INTO credentials (id, owner_user_id, name, encrypted_value, created_at) VALUES ('f004-cred', 'f004-u', 'f004_tok', x'01', 1);
INSERT INTO integrations (id, kind, node_type, title, config, created_by_kind, created_by_id, credential_id, created_at, updated_at)
VALUES ('f004-http', 'http', 'http', 'F004 HTTP', '{"url":"https://example.org"}', 'user', 'f004-u', 'f004-cred', 1, 1);
-- expect
SELECT credential_id = 'f004-cred' FROM integrations WHERE id = 'f004-http';
