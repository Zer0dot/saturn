BEGIN;
-- Recent reads only standard user sends. Keep processed and payload out of
-- this index: processing the inbox must not rewrite historical send keys.
CREATE INDEX idx_messages_recent ON messages(sender_id, to_agent, created_at)
    WHERE sender_kind = 'user' AND msg_type = 'standard';
-- Work and graph snapshots need open waits, not years of resolved callbacks.
CREATE INDEX idx_callbacks_pending_flow ON callbacks(status, sender_kind, sender_id, to_agent)
    WHERE status = 'pending';
INSERT INTO schema_migrations VALUES (45, unixepoch());
COMMIT;
