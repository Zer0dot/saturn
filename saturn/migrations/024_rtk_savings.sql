CREATE TABLE IF NOT EXISTS rtk_canvas (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    canvas_id TEXT NOT NULL UNIQUE
);
INSERT OR IGNORE INTO rtk_canvas (singleton, canvas_id) VALUES (1, lower(hex(randomblob(16))));

CREATE TABLE IF NOT EXISTS rtk_observations (
    id TEXT PRIMARY KEY,
    filter TEXT NOT NULL CHECK (filter IN ('cargo-test', 'find', 'git-diff', 'git-status')),
    input_bytes INTEGER NOT NULL CHECK (input_bytes > 0 AND input_bytes <= 10485760),
    output_bytes INTEGER NOT NULL CHECK (output_bytes >= 0 AND output_bytes < input_bytes),
    created_at INTEGER NOT NULL
);
