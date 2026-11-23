BEGIN;
CREATE TABLE tool_packages (
    name TEXT NOT NULL PRIMARY KEY,
    revision TEXT NOT NULL UNIQUE,
    description TEXT NOT NULL,
    input_schema TEXT NOT NULL,
    requirements TEXT NOT NULL,
    forked_from TEXT,
    fork_revision TEXT,
    idle_since INTEGER NOT NULL,
    protected_until INTEGER NOT NULL DEFAULT 0,
    archive BLOB
);
CREATE TABLE tool_pins (
    canvas TEXT NOT NULL,
    agent TEXT NOT NULL,
    revision TEXT NOT NULL REFERENCES tool_packages(revision),
    PRIMARY KEY (canvas,agent,revision)
);
CREATE INDEX tool_pins_revision ON tool_pins(revision);
CREATE TRIGGER tool_last_detach AFTER DELETE ON tool_pins
WHEN NOT EXISTS (SELECT 1 FROM tool_pins WHERE revision=OLD.revision)
BEGIN
    UPDATE tool_packages SET idle_since=MAX(idle_since,unixepoch()) WHERE revision=OLD.revision;
END;
-- Only loadout metadata is queued here; recommendations and call data stay local.
CREATE TABLE tool_pin_notices (
    seq INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    canvas TEXT NOT NULL,
    agent TEXT NOT NULL,
    body TEXT NOT NULL CHECK(length(CAST(body AS BLOB)) BETWEEN 1 AND 200),
    created_at INTEGER NOT NULL
);
CREATE INDEX tool_pin_notices_canvas ON tool_pin_notices(canvas,seq);
-- Pending ACKs survive compaction of the history row they delivered.
CREATE TABLE tool_applied_notices (id TEXT NOT NULL PRIMARY KEY);
CREATE TABLE tool_local_uses (revision TEXT NOT NULL PRIMARY KEY, successes INTEGER NOT NULL);
INSERT INTO schema_migrations VALUES (34,unixepoch());
COMMIT;
