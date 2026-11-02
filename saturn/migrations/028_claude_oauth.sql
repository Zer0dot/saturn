BEGIN;

CREATE TABLE IF NOT EXISTS claude_auth (
    id                INTEGER PRIMARY KEY CHECK (id = 1),
    encrypted_refresh BLOB NOT NULL,
    account_id        TEXT,
    plan              TEXT,
    expires_at        INTEGER NOT NULL,
    refresh_failed    INTEGER NOT NULL DEFAULT 0,
    generation        TEXT NOT NULL DEFAULT '',
    updated_at        INTEGER NOT NULL
);

COMMIT;
