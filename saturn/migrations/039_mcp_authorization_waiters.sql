BEGIN;
CREATE TABLE mcp_authorization_waiters (
    integration_id TEXT NOT NULL REFERENCES integrations(id) ON DELETE CASCADE,
    agent_id TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    PRIMARY KEY (integration_id, agent_id)
);
INSERT INTO schema_migrations VALUES (39,unixepoch());
COMMIT;
