BEGIN;
CREATE TABLE communication_reply_events (
    message_id TEXT PRIMARY KEY NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    watcher_id TEXT NOT NULL,
    credential_digest BLOB NOT NULL CHECK (length(credential_digest) = 32),
    operation TEXT NOT NULL CHECK (length(operation) > 0),
    destination TEXT NOT NULL CHECK (length(destination) > 0),
    update_id TEXT NOT NULL CHECK (length(update_id) > 0),
    sent_at INTEGER NOT NULL CHECK (sent_at > 0),
    text TEXT NOT NULL,
    consumed INTEGER NOT NULL DEFAULT 0 CHECK (consumed IN (0, 1)),
    UNIQUE (watcher_id, credential_digest, update_id)
);
-- Preserve replay protection without carrying authority across the upgrade.
INSERT INTO communication_reply_events
    (message_id, watcher_id, credential_digest, operation, destination, update_id, sent_at, text, consumed)
SELECT message_id, watcher_id, credential_digest, 'telegram.sendMessage.v1',
       CAST(chat_id AS TEXT), CAST(update_id AS TEXT), sent_at, text, 1
FROM telegram_reply_events;
DROP TABLE telegram_reply_events;
DELETE FROM settings WHERE key GLOB 'approval_telegram_destination:*';
INSERT INTO schema_migrations VALUES (41,unixepoch());
COMMIT;
