-- GitHub personal-access-token auth: the advanced alternative to the App.
-- Singleton (`id = 1`), coexists with `github_app`/`github_installation`;
-- `active` selects which credential agents use (1 = PAT, 0 = App). The token
-- is encrypted with the instance credential key (ChaCha20-Poly1305), never
-- stored plaintext, and scrubbed from canvas backups.
CREATE TABLE IF NOT EXISTS github_pat (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    enc_token BLOB NOT NULL,        -- the PAT, encrypted at rest
    login TEXT NOT NULL,            -- token owner's login, validated at save
    user_id INTEGER,                -- token owner's id (noreply commit email)
    active INTEGER NOT NULL DEFAULT 1,
    connected_by_user_id TEXT,      -- Saturn user who saved it
    created_at INTEGER NOT NULL,

    FOREIGN KEY (connected_by_user_id) REFERENCES users(id)
);
