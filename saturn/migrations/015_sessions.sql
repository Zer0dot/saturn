-- Server-side session tracking keyed by the per-login nonce embedded in the
-- signed cookie value. Enables real logout (revocation) + idle/absolute
-- expiry with no shared edge store: the edge stays stateless, the runtime
-- upserts a row the first time it sees a nonce.
CREATE TABLE IF NOT EXISTS sessions (
    nonce         TEXT PRIMARY KEY,
    identity      TEXT NOT NULL,
    issued_at     INTEGER NOT NULL,
    last_seen_at  INTEGER NOT NULL,
    revoked_at    INTEGER
);

CREATE INDEX IF NOT EXISTS idx_sessions_identity ON sessions (identity);
