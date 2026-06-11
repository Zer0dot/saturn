-- Index for the asked-questions lookup: callbacks are joined to agents and
-- filtered by `agents.ephemeral_parent_id = ?`. Fork rows are never deleted,
-- so without this index that filter is a full agents scan that grows by one
-- row per ask for the lifetime of the canvas. Partial: persistent agents
-- (ephemeral_parent_id IS NULL) are never matched by the query.
CREATE INDEX IF NOT EXISTS idx_agents_ephemeral_parent
    ON agents(ephemeral_parent_id)
    WHERE ephemeral_parent_id IS NOT NULL;
