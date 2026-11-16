BEGIN TRANSACTION;
CREATE TABLE "agent_history" (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,
    agent_id TEXT NOT NULL,
    message_json TEXT NOT NULL,  -- JSON-serialized ChatMessage
    message_id TEXT,             -- links to messages.id; only set for user message entries
    from_label TEXT,             -- "user", "system", "self", or "<agent_id>:<title>"
    created_at INTEGER NOT NULL, origin TEXT CHECK (
    origin IS NULL OR origin IN (
        'unknown', 'user', 'agent', 'runtime', 'schedule', 'watcher',
        'webhook', 'compaction', 'tool_round_limit'
    )
),

    FOREIGN KEY (agent_id) REFERENCES agents(id)
);
CREATE TABLE agent_host_grant (
    agent_id TEXT NOT NULL,
    host TEXT NOT NULL,
    ip TEXT NOT NULL,
    granted_at INTEGER NOT NULL,

    PRIMARY KEY (agent_id, host, ip),
    FOREIGN KEY (agent_id) REFERENCES agents(id)
);
CREATE TABLE agent_integrations (
    id TEXT PRIMARY KEY,
    agent_id TEXT NOT NULL,
    integration_id TEXT NOT NULL,
    created_at INTEGER NOT NULL,

    FOREIGN KEY (agent_id) REFERENCES agents(id),
    FOREIGN KEY (integration_id) REFERENCES integrations(id)
);
CREATE TABLE agent_skills (
    agent_id TEXT NOT NULL,
    skill_name TEXT NOT NULL,
    attached_at INTEGER NOT NULL,
    attached_by TEXT NOT NULL CHECK (attached_by IN ('scout', 'self', 'user')),
    last_used_at INTEGER,
    use_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (agent_id, skill_name),
    FOREIGN KEY (agent_id) REFERENCES agents(id) ON DELETE CASCADE,
    FOREIGN KEY (skill_name) REFERENCES skills(name) ON DELETE CASCADE
);
CREATE TABLE agents (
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
    error_message TEXT, skill_scout_model TEXT, is_skill_scout INTEGER NOT NULL DEFAULT 0, reasoning_effort TEXT, avatar_path TEXT, avatar_source_path TEXT, avatar_transform TEXT, skill_scout_reasoning_effort TEXT,                  -- Populated when status='errored'. Cleared by POST /agents/:id/retry.

    FOREIGN KEY (parent_id) REFERENCES agents(id),
    FOREIGN KEY (spawn_callback_id) REFERENCES callbacks(id),
    FOREIGN KEY (ephemeral_parent_id) REFERENCES agents(id)
);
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
CREATE TABLE callbacks (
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
    response_payload TEXT, resolved_at INTEGER, fail_reason TEXT, sub_questions TEXT, reminder_deferred_until INTEGER,

    CHECK (
        (sender_kind = 'system' AND sender_id IS NULL)
        OR (sender_kind IN ('agent', 'user') AND sender_id IS NOT NULL)
    ),
    FOREIGN KEY (to_agent) REFERENCES agents(id)
);
CREATE TABLE claude_auth (
    id                INTEGER PRIMARY KEY CHECK (id = 1),
    encrypted_refresh BLOB NOT NULL,
    account_id        TEXT,
    plan              TEXT,
    expires_at        INTEGER NOT NULL,
    refresh_failed    INTEGER NOT NULL DEFAULT 0,
    generation        TEXT NOT NULL DEFAULT '',
    updated_at        INTEGER NOT NULL
);
CREATE TABLE codex_auth (
    -- Single-row table: one ChatGPT account per canvas.
    id                INTEGER PRIMARY KEY CHECK (id = 1),
    -- ChaCha20-Poly1305 blob (nonce-prefixed), same scheme as credentials.
    encrypted_refresh BLOB NOT NULL,
    account_id        TEXT,
    plan              TEXT,
    -- Unix seconds the access token expires; the refresh loop renews early.
    expires_at        INTEGER NOT NULL,
    -- 1 once a refresh has failed; cleared on the next success. Drives the
    -- re-login prompt — dispatch keeps failing until the user reconnects.
    refresh_failed    INTEGER NOT NULL DEFAULT 0,
    -- Re-minted on every login and refresh. A refresh writes only if this
    -- still matches what it read, so it can't overwrite a newer sign-in.
    generation        TEXT NOT NULL DEFAULT '',
    updated_at        INTEGER NOT NULL
);
CREATE TABLE credentials (
    id TEXT PRIMARY KEY,
    owner_user_id TEXT NOT NULL,
    name TEXT NOT NULL,
    encrypted_value BLOB NOT NULL,
    created_at INTEGER NOT NULL,
    UNIQUE(owner_user_id, name),
    FOREIGN KEY (owner_user_id) REFERENCES users(id)
);
INSERT INTO "credentials" VALUES('bcd192a7-ed89-40a0-a0bd-29035f02c7a0','system','groq',X'F7672E88484A4396FD689C4C7905AB36E4CE760AB19813B4B49DA238D76270392C38BB9E6C',1794869108);
CREATE TABLE custom_models (
    id            TEXT PRIMARY KEY,
    provider_id   TEXT NOT NULL,
    -- Wire model id sent to the provider, e.g. "gpt-5.5".
    model_id      TEXT NOT NULL,
    display_label TEXT NOT NULL,
    -- UI grouping hint only ('cheap'|'normal'|'powerful'); not the [tiers] system.
    tier_hint     TEXT,
    created_at    INTEGER NOT NULL,
    UNIQUE(provider_id, model_id),
    FOREIGN KEY (provider_id) REFERENCES custom_providers(id) ON DELETE CASCADE
);
CREATE TABLE custom_providers (
    id            TEXT PRIMARY KEY,
    display_name  TEXT NOT NULL,
    base_url      TEXT NOT NULL,
    -- genai adapter namespace the provider speaks ('openai' for OpenAI-compat
    -- /chat/completions; 'anthropic'/'gemini'/'openai_resp' for native).
    wire_protocol TEXT NOT NULL DEFAULT 'openai',
    -- ChaCha20-Poly1305 blob (nonce-prefixed), or NULL for a keyless provider.
    encrypted_key BLOB,
    created_at    INTEGER NOT NULL
, managed_by TEXT);
CREATE TABLE file_reads (
    agent_id TEXT NOT NULL,
    file_path TEXT NOT NULL,     -- Normalized absolute path
    file_hash TEXT NOT NULL,     -- SHA256 of file contents at read time
    read_at INTEGER NOT NULL,    -- Unix timestamp

    PRIMARY KEY (agent_id, file_path),
    FOREIGN KEY (agent_id) REFERENCES agents(id)
);
CREATE TABLE github_agent_repo (
    agent_id TEXT NOT NULL,
    repo_id INTEGER NOT NULL,
    repo_full_name TEXT NOT NULL,
    added_at INTEGER NOT NULL,

    PRIMARY KEY (agent_id, repo_id),
    FOREIGN KEY (agent_id) REFERENCES agents(id)
);
CREATE TABLE github_app (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    app_id INTEGER NOT NULL,              -- numeric GitHub App id (JWT `iss`)
    slug TEXT NOT NULL,                   -- App slug (install URL + bot identity)
    client_id TEXT,                       -- OAuth client id (public)
    enc_private_key BLOB NOT NULL,        -- App private key (PEM), encrypted at rest
    enc_client_secret BLOB,               -- OAuth client secret, encrypted at rest
    enc_webhook_secret BLOB,              -- webhook signing secret, encrypted at rest
    source TEXT,                          -- provisioning source: 'manifest' | 'config'
    owner_login TEXT,                     -- account that owns the App
    connected_by_user_id TEXT,            -- Saturn user who provisioned it
    created_at INTEGER NOT NULL,

    FOREIGN KEY (connected_by_user_id) REFERENCES users(id)
);
CREATE TABLE github_connection (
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
CREATE TABLE github_installation (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    installation_id INTEGER NOT NULL,           -- GitHub App installation id
    account_login TEXT NOT NULL,                -- org/user the app is installed on
    account_type TEXT,                          -- 'User' | 'Organization'
    app_slug TEXT NOT NULL,                      -- App slug (install URL + bot identity)
    bot_login TEXT NOT NULL,                     -- "{app_slug}[bot]"
    bot_user_id INTEGER,                         -- bot account id, for commit noreply email
    repository_selection TEXT,                   -- 'all' | 'selected'
    connected_by_user_id TEXT,                   -- Saturn user who completed the install
    created_at INTEGER NOT NULL,

    FOREIGN KEY (connected_by_user_id) REFERENCES users(id)
);
CREATE TABLE github_pat (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    enc_token BLOB NOT NULL,        -- the PAT, encrypted at rest
    login TEXT NOT NULL,            -- token owner's login, validated at save
    user_id INTEGER,                -- token owner's id (noreply commit email)
    active INTEGER NOT NULL DEFAULT 1,
    connected_by_user_id TEXT,      -- Saturn user who saved it
    created_at INTEGER NOT NULL,

    FOREIGN KEY (connected_by_user_id) REFERENCES users(id)
);
INSERT INTO "github_pat" VALUES(1,X'3DD2F9632D0627448D88D5122A337BCF21EB5A00DDB79B5509C70CA05B168F22E21FC2C85B','probe-octocat',4242,1,'ba179964-f6de-4a66-a964-1b8e6210469d',1794869108);
CREATE TABLE github_repo_pool (
    repo_id INTEGER PRIMARY KEY,
    repo_full_name TEXT NOT NULL,
    added_at INTEGER NOT NULL
);
CREATE TABLE integrations (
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
CREATE TABLE messages (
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
    sender_id TEXT, urgency TEXT NOT NULL DEFAULT 'normal'
    CHECK (urgency IN ('normal', 'priority')),                             -- agent_id or user_id; NULL for system

    FOREIGN KEY (to_agent) REFERENCES agents(id)
);
CREATE TABLE rtk_canvas (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    canvas_id TEXT NOT NULL UNIQUE
);
INSERT INTO "rtk_canvas" VALUES(1,'acf557d09f8e93bcd702d1db3a49c2af');
CREATE TABLE rtk_observations (
    id TEXT PRIMARY KEY,
    filter TEXT NOT NULL CHECK (filter IN ('cargo-test', 'find', 'git-diff', 'git-status')),
    input_bytes INTEGER NOT NULL CHECK (input_bytes > 0 AND input_bytes <= 10485760),
    output_bytes INTEGER NOT NULL CHECK (output_bytes >= 0 AND output_bytes < input_bytes),
    created_at INTEGER NOT NULL
);
CREATE TABLE schema_migrations (id INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL);
INSERT INTO "schema_migrations" VALUES(1,1794869108);
INSERT INTO "schema_migrations" VALUES(2,1794869108);
INSERT INTO "schema_migrations" VALUES(3,1794869108);
INSERT INTO "schema_migrations" VALUES(4,1794869108);
INSERT INTO "schema_migrations" VALUES(5,1794869108);
INSERT INTO "schema_migrations" VALUES(6,1794869108);
INSERT INTO "schema_migrations" VALUES(7,1794869108);
INSERT INTO "schema_migrations" VALUES(8,1794869108);
INSERT INTO "schema_migrations" VALUES(9,1794869108);
INSERT INTO "schema_migrations" VALUES(10,1794869108);
INSERT INTO "schema_migrations" VALUES(11,1794869108);
INSERT INTO "schema_migrations" VALUES(12,1794869108);
INSERT INTO "schema_migrations" VALUES(13,1794869108);
INSERT INTO "schema_migrations" VALUES(14,1794869108);
INSERT INTO "schema_migrations" VALUES(15,1794869108);
INSERT INTO "schema_migrations" VALUES(16,1794869108);
INSERT INTO "schema_migrations" VALUES(17,1794869108);
INSERT INTO "schema_migrations" VALUES(18,1794869108);
INSERT INTO "schema_migrations" VALUES(19,1794869108);
INSERT INTO "schema_migrations" VALUES(20,1794869108);
INSERT INTO "schema_migrations" VALUES(21,1794869108);
INSERT INTO "schema_migrations" VALUES(22,1794869108);
INSERT INTO "schema_migrations" VALUES(23,1794869108);
INSERT INTO "schema_migrations" VALUES(24,1794869108);
INSERT INTO "schema_migrations" VALUES(25,1794869108);
INSERT INTO "schema_migrations" VALUES(26,1794869108);
INSERT INTO "schema_migrations" VALUES(27,1794869108);
INSERT INTO "schema_migrations" VALUES(28,1794869108);
INSERT INTO "schema_migrations" VALUES(29,1794869108);
INSERT INTO "schema_migrations" VALUES(30,1794869108);
CREATE TABLE sessions (
    nonce         TEXT PRIMARY KEY,
    identity      TEXT NOT NULL,
    issued_at     INTEGER NOT NULL,
    last_seen_at  INTEGER NOT NULL,
    revoked_at    INTEGER
);
CREATE TABLE settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
INSERT INTO "settings" VALUES('tier_effort_cheap','medium');
INSERT INTO "settings" VALUES('tier_effort_normal','medium');
INSERT INTO "settings" VALUES('tier_effort_powerful','medium');
CREATE TABLE skills (
    name TEXT PRIMARY KEY,
    description TEXT NOT NULL,
    when_to_use TEXT,
    argument_hint TEXT,
    allowed_tools_json TEXT,                            -- JSON array of tool names
    source_dir TEXT NOT NULL,                           -- relative to config.skills.dir
    disable_model_invocation INTEGER NOT NULL DEFAULT 0,
    user_invocable INTEGER NOT NULL DEFAULT 1,
    model TEXT,                                         -- frontmatter model override
    effort TEXT,                                        -- low|medium|high|xhigh|max
    created_by_agent_id TEXT,                           -- nullable: operator-imported skills have NULL
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL, last_used_at INTEGER,
    FOREIGN KEY (created_by_agent_id) REFERENCES agents(id) ON DELETE SET NULL
);
INSERT INTO "skills" VALUES('fixture-skill','probe skill by old',NULL,NULL,NULL,'fixture-skill',0,1,NULL,NULL,NULL,1794869108,1794869108,NULL);
CREATE TABLE users (
    id TEXT PRIMARY KEY,
    display_name TEXT NOT NULL UNIQUE,
    timezone TEXT,                    -- IANA zone name (e.g. 'America/New_York'); NULL = unset, agent must ask
    created_at INTEGER NOT NULL
);
INSERT INTO "users" VALUES('system','system',NULL,1794869108);
INSERT INTO "users" VALUES('ba179964-f6de-4a66-a964-1b8e6210469d','probe',NULL,1794869108);
CREATE INDEX idx_messages_to_agent ON messages(to_agent, processed);
CREATE INDEX idx_messages_workstream ON messages(to_agent, workstream, processed);
CREATE INDEX idx_agents_status ON agents(status, last_activity);
CREATE UNIQUE INDEX idx_agents_title_active
  ON agents(title)
  WHERE status != 'terminated' AND ephemeral_parent_id IS NULL;
CREATE INDEX idx_callbacks_to_agent ON callbacks(to_agent, status);
CREATE INDEX idx_file_reads_agent ON file_reads(agent_id);
CREATE INDEX idx_callbacks_sender ON callbacks(sender_kind, sender_id, status);
CREATE INDEX idx_messages_sender ON messages(sender_kind, sender_id);
CREATE INDEX idx_integrations_next_fire_at
    ON integrations(next_fire_at) WHERE next_fire_at IS NOT NULL;
CREATE UNIQUE INDEX idx_integrations_webhook_token
    ON integrations(webhook_token) WHERE webhook_token IS NOT NULL;
CREATE INDEX idx_agent_integrations_agent ON agent_integrations(agent_id);
CREATE INDEX idx_agent_integrations_integration ON agent_integrations(integration_id);
CREATE INDEX idx_credentials_owner
    ON credentials(owner_user_id);
CREATE INDEX idx_skills_updated_at ON skills(updated_at);
CREATE INDEX idx_skills_created_by ON skills(created_by_agent_id);
CREATE INDEX idx_integrations_credential_id
    ON integrations(credential_id) WHERE credential_id IS NOT NULL;
CREATE INDEX idx_custom_models_provider_id ON custom_models(provider_id);
CREATE INDEX idx_agents_ephemeral_parent
    ON agents(ephemeral_parent_id)
    WHERE ephemeral_parent_id IS NOT NULL;
CREATE INDEX idx_github_agent_repo_agent
    ON github_agent_repo(agent_id);
CREATE INDEX idx_agent_history_agent ON agent_history(agent_id, created_at);
CREATE INDEX idx_agent_history_message_id ON agent_history(agent_id, message_id);
CREATE INDEX idx_sessions_identity ON sessions (identity);
CREATE INDEX idx_agent_host_grant_agent
    ON agent_host_grant(agent_id);
CREATE INDEX idx_agent_skills_skill ON agent_skills(skill_name);
CREATE INDEX idx_agent_history_seq ON agent_history(agent_id, seq);
DELETE FROM "sqlite_sequence";
INSERT INTO "sqlite_sequence" VALUES('agent_history',0);
COMMIT;
