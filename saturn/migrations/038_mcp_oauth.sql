BEGIN;
-- One encrypted OAuth record (metadata, client registration, tokens) per
-- remote MCP integration. No FK: teardown revokes from it after the row goes.
CREATE TABLE mcp_oauth (
    integration_id TEXT PRIMARY KEY,
    encrypted_record BLOB NOT NULL,
    version INTEGER NOT NULL DEFAULT 0,
    updated_at INTEGER NOT NULL
);
-- Pending authorization flows: single-use, expiring, keyed by state digest.
CREATE TABLE mcp_oauth_states (
    state_hash TEXT PRIMARY KEY,
    integration_id TEXT NOT NULL REFERENCES integrations(id) ON DELETE CASCADE,
    nonce_hash TEXT NOT NULL,
    encrypted_verifier BLOB NOT NULL,
    expires_at INTEGER NOT NULL
);
CREATE INDEX idx_mcp_oauth_states_integration ON mcp_oauth_states(integration_id);
INSERT INTO schema_migrations VALUES (38,unixepoch());
COMMIT;
