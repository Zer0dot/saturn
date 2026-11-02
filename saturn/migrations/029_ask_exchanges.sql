-- A side exchange outlives its one-turn execution forks. Only explicit
-- promotion points at a visible persistent agent. Round admission and request
-- deduplication are committed with the fork, context, callback and inbox row.
CREATE TABLE ask_exchanges (
    exchange_id TEXT PRIMARY KEY REFERENCES callbacks(id),
    target_id TEXT NOT NULL REFERENCES agents(id),
    latest_fork_id TEXT NOT NULL REFERENCES agents(id),
    promoted_agent_id TEXT REFERENCES agents(id)
);
CREATE TABLE ask_rounds (
    fork_id TEXT PRIMARY KEY REFERENCES agents(id),
    exchange_id TEXT NOT NULL REFERENCES ask_exchanges(exchange_id),
    callback_id TEXT NOT NULL UNIQUE REFERENCES callbacks(id),
    round INTEGER NOT NULL,
    request_id TEXT,
    request_body TEXT,
    UNIQUE(exchange_id, round),
    UNIQUE(exchange_id, request_id)
);
