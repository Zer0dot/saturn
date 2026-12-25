INSERT INTO prefix_blobs (digest, body) VALUES ('f051-system', 'prompt'), ('f051-tools', '{}');
INSERT INTO agent_prefix (agent_id, reason, system_digest, tools_digest, instructions_digest, baked, created_at)
VALUES ('f049-a', 'new', 'f051-system', 'f051-tools', 'f051-digest', '{}', 51);
INSERT INTO pending_notices (id, agent_id, kind, body, created_at) VALUES ('f051-n', 'f049-a', 'pin', 'pinned', 51);
INSERT INTO media_blobs (sha256, mime, bytes, created_at) VALUES ('f051-sha', 'image/png', x'0102', 51);
INSERT INTO agent_history (id, agent_id, message_json, created_at, notice)
VALUES ('f051-h', 'f049-a', '{}', 51, '{"kind":"github","value":null}');
-- expect
SELECT COUNT(*) = 1 FROM agent_prefix p JOIN prefix_blobs s ON s.digest = p.system_digest JOIN prefix_blobs t ON t.digest = p.tools_digest WHERE p.agent_id = 'f049-a' AND p.binding = 'strict' AND p.sent_len IS NULL AND s.body = 'prompt' AND t.body = '{}';
SELECT COUNT(*) = 1 FROM pending_notices WHERE id = 'f051-n' AND agent_id = 'f049-a' AND kind = 'pin' AND body = 'pinned';
SELECT COUNT(*) = 1 FROM media_blobs WHERE sha256 = 'f051-sha' AND bytes = x'0102';
SELECT COUNT(*) = 1 FROM agent_history WHERE agent_id = 'f049-a' AND notice IS NOT NULL AND id = 'f051-h' AND json_extract(notice, '$.kind') = 'github';
SELECT COUNT(*) = 1 FROM agent_history INDEXED BY idx_agent_history_notice WHERE agent_id = 'f049-a' AND notice IS NOT NULL AND id = 'f051-h';
SELECT COUNT(*) = 1 FROM pending_notices INDEXED BY idx_pending_notices_agent WHERE agent_id = 'f049-a' AND seq > 0;
