-- Codex (ChatGPT subscription) OAuth: the access token lives on a managed
-- `custom_providers` row so dispatch reads it through the existing override
-- map; only the refresh half needs its own storage.
--
-- The migration runner (src/db/mod.rs::run_migrations) applies each file with
-- `sqlx::raw_sql` and no enclosing transaction, so wrap the body in
-- BEGIN/COMMIT to keep the multi-statement DDL atomic on a shared DB.

BEGIN;

-- NULL = user-owned. A non-NULL owner tag means an OAuth flow provisioned the
-- row: the custom-provider API refuses edits so a refresh can't be orphaned.
ALTER TABLE custom_providers ADD COLUMN managed_by TEXT;

CREATE TABLE IF NOT EXISTS codex_auth (
    -- Single-row table: one ChatGPT account per canvas.
    id                INTEGER PRIMARY KEY CHECK (id = 1),
    -- ChaCha20-Poly1305 blob (nonce-prefixed), same scheme as credentials.
    encrypted_refresh BLOB NOT NULL,
    account_id        TEXT,
    plan              TEXT,
    -- Unix seconds the access token expires; the refresh loop renews early.
    expires_at        INTEGER NOT NULL,
    -- 1 once a refresh has failed; cleared on the next success. Drives the
    -- re-login prompt — dispatch keeps failing until the user reconnects.
    refresh_failed    INTEGER NOT NULL DEFAULT 0,
    -- Re-minted on every login and refresh. A refresh writes only if this
    -- still matches what it read, so it can't overwrite a newer sign-in.
    generation        TEXT NOT NULL DEFAULT '',
    updated_at        INTEGER NOT NULL
);

COMMIT;
