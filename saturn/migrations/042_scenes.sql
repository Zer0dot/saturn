BEGIN;
CREATE TABLE scenes (
    scene_id TEXT PRIMARY KEY NOT NULL,
    agent_id TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK (revision > 0),
    source TEXT NOT NULL
);
-- Keep replay tombstones even when a queued message is deleted.
CREATE TABLE scene_actions (
    request_id TEXT PRIMARY KEY NOT NULL,
    scene_id TEXT NOT NULL REFERENCES scenes(scene_id) ON DELETE CASCADE,
    revision INTEGER NOT NULL,
    message_id TEXT NOT NULL UNIQUE
);
INSERT INTO schema_migrations VALUES (42,unixepoch());
COMMIT;
