-- Saturn Initial Schema

-- Users: human participants on the canvas. Identity is persistent and
-- agent-visible (messages reference users as senders, ask_user can target
-- specific users). Auth gate is a signed session cookie; see config.session.
-- Note: no color column — colors are pure presentation and belong to the
-- visualizer, which hashes user_id client-side for deterministic assignment.
CREATE TABLE IF NOT EXISTS users (
    id TEXT PRIMARY KEY,
    display_name TEXT NOT NULL UNIQUE,
    timezone TEXT,                    -- IANA zone name (e.g. 'America/New_York'); NULL = unset, agent must ask
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS agents (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    role TEXT,
    workstream TEXT,
    status TEXT NOT NULL DEFAULT 'idle',  -- 'idle', 'executing', 'errored', 'terminated'
    last_activity INTEGER NOT NULL,
    parent_id TEXT,
    idle_timeout_secs INTEGER,           -- NULL = global default, 0 = immortal
    system_prompt TEXT,                  -- per-agent system prompt addendum
    model TEXT,                          -- per-agent model string (NULL = default tier)
    created_at INTEGER NOT NULL,
    auto_terminate_after_callback INTEGER NOT NULL DEFAULT 0,  -- ephemeral agents
    spawn_callback_id TEXT,              -- pins which callback's fulfillment terminates an ephemeral agent
    ephemeral_parent_id TEXT,            -- NULL = persistent agent. Set = ephemeral fork of this agent (the target whose history was inherited).
                                          -- INVARIANT: future "revive" feature must check this is NULL — ephemeral agents are NOT revivable.
    ephemeral_history_snapshot_rowid INTEGER,  -- The parent's max `agent_history.rowid` at fork time. Fork's executor reads parent's history WHERE rowid <= this value. SQLite ROWID is monotonic so this gives correct insertion-order bounds (agent_history.id is a UUIDv4 and is NOT sortable).
    error_message TEXT,                  -- Populated when status='errored'. Cleared by POST /agents/:id/retry.

    FOREIGN KEY (parent_id) REFERENCES agents(id),
    FOREIGN KEY (spawn_callback_id) REFERENCES callbacks(id),
    FOREIGN KEY (ephemeral_parent_id) REFERENCES agents(id)
);

CREATE TABLE IF NOT EXISTS messages (
    id TEXT PRIMARY KEY,
    to_agent TEXT NOT NULL,
    msg_type TEXT NOT NULL,   -- 'standard', 'callback_request', 'callback_response', 'callback_failed', 'workstream_invite', 'system' (legacy 'priority' folded into urgency by 018)
    workstream TEXT,
    payload TEXT NOT NULL,
    callback_id TEXT,
    processed INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    attachments TEXT,              -- JSON array of file paths, NULL if none
    sender_kind TEXT NOT NULL DEFAULT 'user',  -- 'agent', 'user', 'system'
    sender_id TEXT,                             -- agent_id or user_id; NULL for system

    FOREIGN KEY (to_agent) REFERENCES agents(id)
);

CREATE TABLE IF NOT EXISTS callbacks (
    id TEXT PRIMARY KEY,
    -- Asker identity, mirroring messages.(sender_kind, sender_id). The agent
    -- and user variants set `sender_id` to the corresponding row id; system
    -- leaves it NULL (used by ephemeral-schedule fork spawn callbacks).
    -- FKs are intentionally omitted because `sender_id` is polymorphic
    -- (agents.id OR users.id depending on kind); same trade-off as messages.
    sender_kind TEXT NOT NULL CHECK (sender_kind IN ('agent', 'user', 'system')),
    sender_id TEXT,
    to_agent TEXT,             -- responder agent; NULL = the user (ask_user case, paired with target_user_id)
    status TEXT NOT NULL DEFAULT 'pending',  -- 'pending', 'fulfilled', 'failed'
    created_at INTEGER NOT NULL,
    expected_wait_secs INTEGER NOT NULL DEFAULT 30,  -- delay before first ping
    last_pinged_at INTEGER,                          -- NULL = never pinged
    target_user_id TEXT,       -- NULL = any user can answer; set = only this user
    question TEXT,             -- question text from ask_user; NULL for agent-to-agent callbacks
    options TEXT,              -- JSON array of choices from ask_user; NULL if free-form or agent-to-agent
    purpose TEXT,              -- 'integration_credential' | 'mcp_credential' | NULL for plain ask_user
    purpose_ref TEXT,          -- referenced entity id (integration_id for both purposes above); NULL when purpose IS NULL
    -- The fork's response when the asker is a user. Users don't have an inbox,
    -- so we can't deliver via the messages table — `send_message` stores the
    -- response here and emits `UserCallbackFulfilled` SSE. `GET /callbacks/asked`
    -- reads this for users reconnecting after the SSE event fired.
    response_payload TEXT,

    CHECK (
        (sender_kind = 'system' AND sender_id IS NULL)
        OR (sender_kind IN ('agent', 'user') AND sender_id IS NOT NULL)
    ),
    FOREIGN KEY (to_agent) REFERENCES agents(id)
);

CREATE TABLE IF NOT EXISTS agent_history (
    id TEXT PRIMARY KEY,
    agent_id TEXT NOT NULL,
    message_json TEXT NOT NULL,  -- JSON-serialized ChatMessage
    message_id TEXT,             -- links to messages.id; only set for user message entries
    from_label TEXT,             -- "user", "system", "self", or "<agent_id>:<title>"
    created_at INTEGER NOT NULL,

    FOREIGN KEY (agent_id) REFERENCES agents(id)
);

-- Tracks file reads for optimistic concurrency in edit_file/write_file.
-- Agents must read a file before editing it, and the hash must match.
CREATE TABLE IF NOT EXISTS file_reads (
    agent_id TEXT NOT NULL,
    file_path TEXT NOT NULL,     -- Normalized absolute path
    file_hash TEXT NOT NULL,     -- SHA256 of file contents at read time
    read_at INTEGER NOT NULL,    -- Unix timestamp

    PRIMARY KEY (agent_id, file_path),
    FOREIGN KEY (agent_id) REFERENCES agents(id)
);

-- Indexes for efficient dispatcher queries
CREATE INDEX IF NOT EXISTS idx_messages_to_agent ON messages(to_agent, processed);
CREATE INDEX IF NOT EXISTS idx_messages_workstream ON messages(to_agent, workstream, processed);
CREATE INDEX IF NOT EXISTS idx_agents_status ON agents(status, last_activity);
-- Active agent titles must be globally unique so `ask_agent`/`send_message`/
-- `spawn_agent.parent` can address agents by name. Excludes terminated agents
-- (operator can spawn a new "Helper" after the old one ends) and ephemeral
-- forks (which inherit the parent's title byte-identically per the prompt-
-- cache invariant + aren't addressable by tools). Cross-namespace check
-- against `users.display_name` is enforced app-side in `db::create_agent` and
-- `db::create_user` — SQLite partial indexes can't span tables.
CREATE UNIQUE INDEX IF NOT EXISTS idx_agents_title_active
  ON agents(title)
  WHERE status != 'terminated' AND ephemeral_parent_id IS NULL;
CREATE INDEX IF NOT EXISTS idx_callbacks_to_agent ON callbacks(to_agent, status);
CREATE INDEX IF NOT EXISTS idx_agent_history_agent ON agent_history(agent_id, created_at);
CREATE INDEX IF NOT EXISTS idx_agent_history_message_id ON agent_history(agent_id, message_id);
CREATE INDEX IF NOT EXISTS idx_file_reads_agent ON file_reads(agent_id);
CREATE INDEX IF NOT EXISTS idx_callbacks_sender ON callbacks(sender_kind, sender_id, status);
CREATE INDEX IF NOT EXISTS idx_messages_sender ON messages(sender_kind, sender_id);

CREATE TABLE IF NOT EXISTS settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- Integrations: server-side configs for tool-providing endpoints. The current
-- `kind = 'http'` matches the legacy effect-node shape; future kinds include
-- 'schedule', 'webhook', 'mcp' (see Stream 4+ in the kanban). `scope` controls
-- visibility — 'self_only' is the default (creator only). `created_by_kind` +
-- `created_by_id` are polymorphic provenance, mirroring messages.sender_kind.
CREATE TABLE IF NOT EXISTS integrations (
    id TEXT PRIMARY KEY,
    -- The `kind` CHECK list grows by table-recreate, not ALTER: SQLite
    -- can't ALTER a CHECK constraint, so adding a new kind (watcher was
    -- the most recent, Stream 5 / Phase 3) requires editing the literal
    -- here and rebuilding on dev resets. Single source of truth lives
    -- in this enum — keep it in sync with `Integration::kind` consumers.
    kind TEXT NOT NULL DEFAULT 'http' CHECK (kind IN ('http','mcp','schedule','webhook','watcher')),
    node_type TEXT NOT NULL,                    -- legacy field; for kind='http' this echoes kind. Kept for shape parity during transition.
    title TEXT NOT NULL,
    config TEXT NOT NULL DEFAULT '{}',          -- kind-specific JSON blob
    discoverable INTEGER NOT NULL DEFAULT 1,    -- 1 = visible to search_integrations-style discovery
    scope TEXT NOT NULL DEFAULT 'self_only' CHECK (scope IN ('self_only','shared','pending_review')),    -- 'self_only' | 'shared' | 'pending_review' (Stream 6)
    created_by_kind TEXT NOT NULL CHECK (created_by_kind IN ('user','agent')),              -- 'user' | 'agent'
    created_by_id TEXT NOT NULL,                -- user.id or agent.id (no FK — polymorphic)
    credential_id TEXT REFERENCES credentials(id),  -- NULL if auth_kind='none' or credential pending; set after Stream 4a credential collection
    -- `next_fire_at` is shared by schedule + watcher. The column was
    -- originally schedule-only; watcher reuses it (rather than a parallel
    -- `next_poll_at` + matching index) so the dispatcher's due-row scan
    -- stays a single SQL path against one partial index.
    next_fire_at INTEGER,
    last_fire_at INTEGER,                       -- schedule + watcher: epoch seconds of most recent fire; NULL for never-fired or non-trigger kinds
    webhook_token TEXT,                         -- webhook kind only: URL-as-capability random token; NULL for non-webhook. Plaintext at rest, filesystem-protected (mirrors github_connection.access_token).
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

-- Partial index — only the rows where `next_fire_at IS NOT NULL` get
-- indexed. Keeps non-trigger kinds (http/mcp) out of the index entirely,
-- saving space and cutting the scheduler/watcher tick's due-row scan to
-- the rows that can actually fire.
CREATE INDEX IF NOT EXISTS idx_integrations_next_fire_at
    ON integrations(next_fire_at) WHERE next_fire_at IS NOT NULL;

-- Partial UNIQUE index — uniqueness is enforced only on present tokens
-- (non-webhook rows are NULL and excluded from the index), so the
-- thousands of NULLs across other kinds don't collide and don't bloat
-- the B-tree. Webhook receiver lookup by token uses this index.
CREATE UNIQUE INDEX IF NOT EXISTS idx_integrations_webhook_token
    ON integrations(webhook_token) WHERE webhook_token IS NOT NULL;

-- Agent-to-integration connections: each row grants the agent the integration's tool.
CREATE TABLE IF NOT EXISTS agent_integrations (
    id TEXT PRIMARY KEY,
    agent_id TEXT NOT NULL,
    integration_id TEXT NOT NULL,
    created_at INTEGER NOT NULL,

    FOREIGN KEY (agent_id) REFERENCES agents(id),
    FOREIGN KEY (integration_id) REFERENCES integrations(id)
);

-- Both directions are indexed: `_agent` answers "what integrations is
-- this agent attached to?" (list_X tools, agent dispatch); `_integration`
-- answers "which agents are attached to this integration?" (detach
-- cascades on delete, dependent-watcher scans after credential lands).
CREATE INDEX IF NOT EXISTS idx_agent_integrations_agent ON agent_integrations(agent_id);
CREATE INDEX IF NOT EXISTS idx_agent_integrations_integration ON agent_integrations(integration_id);

-- GitHub OAuth: single-row connection table. One GitHub account connected
-- per Saturn canvas (one-process-per-canvas model). The `id = 1` check
-- constraint enforces the singleton. Use INSERT OR REPLACE to connect or
-- reconnect.
--
-- The access_token is a bearer credential. It is never returned in API
-- responses, never logged, and its owning struct has a redacted Debug impl.
-- Filesystem protection on /app/data (0700, root-owned in Docker) is the
-- at-rest protection; no separate encryption at this time.
CREATE TABLE IF NOT EXISTS github_connection (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    access_token TEXT NOT NULL,
    scopes TEXT NOT NULL,
    github_login TEXT NOT NULL,
    github_name TEXT,
    github_email TEXT,
    connected_by_user_id TEXT,
    created_at INTEGER NOT NULL,

    FOREIGN KEY (connected_by_user_id) REFERENCES users(id)
);

-- User-owned credentials for HTTP integrations (bearer tokens, API keys,
-- webhook shared secrets). Encrypted at rest with ChaCha20-Poly1305; key
-- derived from SATURN_CREDENTIALS__KEY (SHA-256). Standalone entities — one
-- credential can back multiple integrations via FK on the integration side.
CREATE TABLE IF NOT EXISTS credentials (
    id TEXT PRIMARY KEY,
    owner_user_id TEXT NOT NULL,
    name TEXT NOT NULL,
    encrypted_value BLOB NOT NULL,
    created_at INTEGER NOT NULL,
    UNIQUE(owner_user_id, name),
    FOREIGN KEY (owner_user_id) REFERENCES users(id)
);

CREATE INDEX IF NOT EXISTS idx_credentials_owner
    ON credentials(owner_user_id);
