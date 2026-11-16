-- Rows at schema 012; each expect query must return 1 at head.
INSERT INTO github_app (id, app_id, slug, client_id, enc_private_key, source, created_at) VALUES (1, 12, 'saturn-app', 'Iv1.x', x'0c', 'manifest', 1);
-- expect
SELECT app_id = 12 AND hex(enc_private_key) = '0C' AND source = 'manifest' FROM github_app WHERE id = 1;
