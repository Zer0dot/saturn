BEGIN;
CREATE TABLE telegram_reply_events (
    message_id TEXT PRIMARY KEY NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    watcher_id TEXT NOT NULL,
    credential_digest BLOB NOT NULL CHECK (length(credential_digest) = 32),
    chat_id INTEGER NOT NULL CHECK (chat_id > 0),
    update_id INTEGER NOT NULL CHECK (update_id > 0),
    sent_at INTEGER NOT NULL CHECK (sent_at > 0),
    text TEXT NOT NULL,
    consumed INTEGER NOT NULL DEFAULT 0 CHECK (consumed IN (0, 1)),
    UNIQUE (watcher_id, credential_digest, update_id)
);
INSERT INTO schema_migrations VALUES (40,unixepoch());
COMMIT;
