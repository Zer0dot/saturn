-- Rows at schema 019; each expect query must return 1 at head.
INSERT INTO agents (id, title, last_activity, created_at, avatar_path, avatar_source_path, avatar_transform)
VALUES ('f019-a', 'F019 Agent', 1, 1, 'av/f019.png', 'src/f019.png', '{"zoom":2}');
-- expect
SELECT avatar_path = 'av/f019.png' AND avatar_source_path = 'src/f019.png' AND avatar_transform = '{"zoom":2}' FROM agents WHERE id = 'f019-a';
