BEGIN;
CREATE INDEX IF NOT EXISTS idx_messages_callback ON messages(callback_id)
    WHERE callback_id IS NOT NULL;
-- One key column: rows within a workstream stay in rowid order.
CREATE INDEX IF NOT EXISTS idx_agents_live_workstream ON agents(workstream)
    WHERE workstream IS NOT NULL AND status != 'terminated';
-- Constant key keeps rowid order; IS NOT keeps `!=` reads on their plans.
CREATE INDEX IF NOT EXISTS idx_agents_live ON agents(status IS NOT 'terminated')
    WHERE status IS NOT 'terminated';
DROP INDEX IF EXISTS idx_agent_history_agent;
INSERT INTO schema_migrations VALUES (49, unixepoch());
COMMIT;
