-- Rows at schema 008; each expect query must return 1 at head.
INSERT INTO agents (id, title, last_activity, created_at) VALUES ('f008-a', 'F008 Agent', 1, 1);
INSERT INTO agents (id, title, last_activity, created_at, ephemeral_parent_id, ephemeral_history_snapshot_rowid)
VALUES ('f008-fork1', 'F008 Agent', 1, 1, 'f008-a', 3), ('f008-fork2', 'F008 Agent', 1, 1, 'f008-a', 4);
-- expect
SELECT COUNT(*) = 2 FROM agents WHERE ephemeral_parent_id = 'f008-a';
SELECT ephemeral_history_snapshot_rowid = 4 FROM agents WHERE id = 'f008-fork2';
