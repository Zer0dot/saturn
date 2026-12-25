BEGIN;
-- Prompt and tool-set bodies, shared by every epoch that names their sha256.
CREATE TABLE prefix_blobs (
    digest TEXT PRIMARY KEY,
    body TEXT NOT NULL
);
-- AUTOINCREMENT: compaction deletes rows, and an epoch number is never reused.
CREATE TABLE agent_prefix (
    epoch INTEGER PRIMARY KEY AUTOINCREMENT,
    agent_id TEXT NOT NULL UNIQUE REFERENCES agents(id) ON DELETE CASCADE,
    reason TEXT NOT NULL,
    system_digest TEXT NOT NULL REFERENCES prefix_blobs(digest),
    tools_digest TEXT NOT NULL REFERENCES prefix_blobs(digest),
    instructions_digest TEXT NOT NULL,
    baked TEXT NOT NULL,
    binding TEXT NOT NULL DEFAULT 'strict',
    sent_adapter TEXT,
    sent_len INTEGER,
    sent_chain TEXT,
    created_at INTEGER NOT NULL
);
CREATE TABLE pending_notices (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,
    agent_id TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    body TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX idx_pending_notices_agent ON pending_notices(agent_id, seq);
CREATE TABLE media_blobs (
    sha256 TEXT PRIMARY KEY,
    mime TEXT NOT NULL,
    bytes BLOB NOT NULL,
    created_at INTEGER NOT NULL
);
ALTER TABLE agent_history ADD COLUMN notice TEXT;
CREATE INDEX idx_agent_history_notice ON agent_history(agent_id, seq)
    WHERE notice IS NOT NULL;
INSERT INTO schema_migrations VALUES (51, unixepoch());
COMMIT;
