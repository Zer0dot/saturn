-- `seq` is the public ordering/dedup key, so it must be durable — an implicit rowid isn't (reused after DELETE, renumbered by VACUUM). Rebuild with `seq INTEGER PRIMARY KEY AUTOINCREMENT` (aliases rowid) and copy rowids one-for-one. BEGIN/COMMIT keeps the rebuild atomic; the runner wraps files in no transaction.

BEGIN;

CREATE TABLE agent_history_seq (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,
    agent_id TEXT NOT NULL,
    message_json TEXT NOT NULL,  -- JSON-serialized ChatMessage
    message_id TEXT,             -- links to messages.id; only set for user message entries
    from_label TEXT,             -- "user", "system", "self", or "<agent_id>:<title>"
    created_at INTEGER NOT NULL,

    FOREIGN KEY (agent_id) REFERENCES agents(id)
);

INSERT INTO agent_history_seq (seq, id, agent_id, message_json, message_id, from_label, created_at)
SELECT rowid, id, agent_id, message_json, message_id, from_label, created_at
FROM agent_history
ORDER BY rowid ASC;

DROP TABLE agent_history;
ALTER TABLE agent_history_seq RENAME TO agent_history;

CREATE INDEX IF NOT EXISTS idx_agent_history_agent ON agent_history(agent_id, created_at);
CREATE INDEX IF NOT EXISTS idx_agent_history_message_id ON agent_history(agent_id, message_id);

COMMIT;
