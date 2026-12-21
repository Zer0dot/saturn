-- Rows at schema 013; each expect query must return 1 at head.
INSERT INTO agents (id, title, last_activity, created_at) VALUES ('f013-a', 'F013 Agent', 1, 1);
INSERT INTO callbacks (id, sender_kind, sender_id, status, created_at, sub_questions) VALUES ('f013-cb', 'agent', 'f013-a', 'pending', 1, '[{"question":"a"}]');
-- 014 rebuilds agent_history keyed by insertion order; created_at ties on purpose.
INSERT INTO agent_history (id, agent_id, message_json, message_id, from_label, created_at)
VALUES ('f013-h3', 'f013-a', '{"n":1}', 'f013-msg', 'user', 9),
       ('f013-h1', 'f013-a', '{"n":2}', NULL, 'self', 9),
       ('f013-h2', 'f013-a', '{"n":3}', NULL, NULL, 9);
-- Rowids become seq verbatim, gaps included, and AUTOINCREMENT resumes past them.
INSERT INTO agents (id, title, last_activity, created_at) VALUES ('f013-g', 'F013 Gap', 1, 1);
INSERT INTO agent_history (rowid, id, agent_id, message_json, created_at)
VALUES (1013, 'f013-g1', 'f013-g', '{}', 9), (1015, 'f013-g2', 'f013-g', '{}', 9);
-- expect
SELECT sub_questions = '[{"question":"a"}]' FROM callbacks WHERE id = 'f013-cb';
SELECT group_concat(id, ',') = 'f013-h3,f013-h1,f013-h2' FROM (SELECT id FROM agent_history WHERE agent_id = 'f013-a' ORDER BY seq);
SELECT message_id = 'f013-msg' AND from_label = 'user' AND message_json = '{"n":1}' FROM agent_history WHERE id = 'f013-h3';
SELECT group_concat(seq, ',') = '1013,1015' FROM (SELECT seq FROM agent_history WHERE agent_id = 'f013-g' ORDER BY seq);
SELECT seq >= 1015 FROM sqlite_sequence WHERE name = 'agent_history';
