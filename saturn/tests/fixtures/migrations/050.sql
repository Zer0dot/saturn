INSERT INTO thinking_exclusions (agent_id, digest) VALUES ('f049-a', 'fixture');
-- expect
SELECT COUNT(*) = 1 FROM thinking_exclusions WHERE agent_id = 'f049-a' AND digest = 'fixture';
