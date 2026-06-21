-- GitHub App registration: the App identity + signing key this Saturn instance
-- authenticates as. Populated by the App-Manifest provisioning flow — the
-- private key GitHub returns once at App creation is captured here, encrypted
-- at rest, so a self-host instance provisions its own App with no operator PEM
-- handling. When this row is absent, auth falls back to the config/env App
-- credentials (the original provisioning path).
--
-- Singleton (`id = 1`): one App per Saturn instance, mirroring
-- `github_installation`. The private key and the optional client/webhook
-- secrets are encrypted with the instance credential key
-- (ChaCha20-Poly1305) — never stored plaintext, and scrubbed from canvas
-- backups (the PEM is full control of the App).
CREATE TABLE IF NOT EXISTS github_app (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    app_id INTEGER NOT NULL,              -- numeric GitHub App id (JWT `iss`)
    slug TEXT NOT NULL,                   -- App slug (install URL + bot identity)
    client_id TEXT,                       -- OAuth client id (public)
    enc_private_key BLOB NOT NULL,        -- App private key (PEM), encrypted at rest
    enc_client_secret BLOB,               -- OAuth client secret, encrypted at rest
    enc_webhook_secret BLOB,              -- webhook signing secret, encrypted at rest
    source TEXT,                          -- provisioning source: 'manifest' | 'config'
    owner_login TEXT,                     -- account that owns the App
    connected_by_user_id TEXT,            -- Saturn user who provisioned it
    created_at INTEGER NOT NULL,

    FOREIGN KEY (connected_by_user_id) REFERENCES users(id)
);
