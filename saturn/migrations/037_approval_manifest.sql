BEGIN;
-- Launcher pins per owning agent, with the content manifest of the files each
-- launcher's scope holds (JSON). Supersedes approval_launch_pins.
CREATE TABLE approval_launcher_pins (
    kind TEXT NOT NULL CHECK (kind IN ('watcher', 'mcp')),
    owner TEXT NOT NULL,
    key TEXT NOT NULL,
    dirs TEXT NOT NULL,
    approved_at_ns INTEGER NOT NULL,
    manifest TEXT,
    PRIMARY KEY (kind, owner, key)
);
-- Digests of files Saturn itself wrote into launcher scopes.
CREATE TABLE approval_saturn_writes (
    path TEXT NOT NULL PRIMARY KEY,
    sha256 TEXT NOT NULL,
    written_at INTEGER NOT NULL
);
INSERT INTO schema_migrations VALUES (37,unixepoch());
COMMIT;
