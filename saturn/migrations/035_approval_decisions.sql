BEGIN;
CREATE TABLE approval_decisions (
    id TEXT NOT NULL PRIMARY KEY,
    agent_id TEXT NOT NULL,
    tool TEXT NOT NULL,
    summary TEXT NOT NULL,
    decision TEXT NOT NULL CHECK (decision IN ('allow', 'block')),
    reason TEXT NOT NULL,
    source TEXT NOT NULL CHECK (source IN ('rule', 'classifier', 'fail_closed')),
    created_at INTEGER NOT NULL
);
CREATE INDEX approval_decisions_created ON approval_decisions(created_at DESC);
-- Script digests approved with a watcher poll command; polls refuse drift.
CREATE TABLE approval_script_hashes (
    command TEXT NOT NULL,
    path TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    approved_at INTEGER NOT NULL,
    PRIMARY KEY (command, path)
);
-- Approval time and directories of long-lived launchers (watchers, MCP).
CREATE TABLE approval_launch_pins (
    kind TEXT NOT NULL CHECK (kind IN ('watcher', 'mcp')),
    key TEXT NOT NULL,
    dirs TEXT NOT NULL,
    approved_at_ns INTEGER NOT NULL,
    PRIMARY KEY (kind, key)
);
INSERT INTO schema_migrations VALUES (35,unixepoch());
COMMIT;
