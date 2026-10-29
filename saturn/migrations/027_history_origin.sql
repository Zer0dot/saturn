ALTER TABLE agent_history ADD COLUMN origin TEXT CHECK (
    origin IS NULL OR origin IN (
        'unknown', 'user', 'agent', 'runtime', 'schedule', 'watcher',
        'webhook', 'compaction', 'tool_round_limit'
    )
);
