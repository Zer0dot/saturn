BEGIN;
CREATE TABLE thinking_exclusions (
    agent_id TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    digest TEXT NOT NULL,
    PRIMARY KEY (agent_id, digest)
) WITHOUT ROWID;
INSERT INTO schema_migrations VALUES (50, unixepoch());
COMMIT;
