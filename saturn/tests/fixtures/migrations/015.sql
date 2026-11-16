-- Rows at schema 015; each expect query must return 1 at head.
INSERT INTO sessions (nonce, identity, issued_at, last_seen_at, revoked_at) VALUES ('f015-n', 'user:f015', 1, 2, 3);
-- expect
SELECT identity = 'user:f015' AND revoked_at = 3 FROM sessions WHERE nonce = 'f015-n';
