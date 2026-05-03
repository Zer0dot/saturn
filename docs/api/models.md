# AMS Data Models & Conventions

## Conventions

- **Base URL**: `/api/v1`
- **Body size limit**: 1MB (1,048,576 bytes)
- **Content-Type**: `application/json` for all request/response bodies
- **Timestamps**: Unix epoch seconds (`i64`)
- **Optional fields**: `null` in JSON when absent
- **Enums**: serialized as snake_case strings
- **CORS**: allowed from `http://localhost` and `http://127.0.0.1` (any port). **Credentials are required** — clients must send the session cookie. CORS is configured with `allow_credentials: true`, so the browser will only honor cookies if the client requests with credentials enabled (`fetch(..., { credentials: 'include' })` and `new EventSource(url, { withCredentials: true })`).

## Authentication

**All endpoints except `POST /login` require a valid session cookie.** Without it, requests return `401 Unauthorized` with `code: "unauthorized"`.

The session cookie is `ams_session`, HTTP-only, signed with HMAC-SHA256 (key derived from `AMS_SESSION__SECRET` on the server). It carries the authenticated `user_id`. Clients never construct or read this cookie directly — the browser handles it automatically once `POST /login` returns.

**Visualizer / browser client requirements:**
- All `fetch` calls to AMS must use `credentials: 'include'`
- All `EventSource` connections must use `withCredentials: true`
- The visualizer must serve from `http://localhost` or `http://127.0.0.1` for CORS to allow the request (any port is fine)
- The cookie is `SameSite=Lax`, `Path=/`, no `Secure` flag (so it works on plain HTTP localhost; this changes for production HTTPS deployments)

**Example (TypeScript):**
```ts
// login
await fetch('/api/v1/login', {
  method: 'POST',
  headers: { 'Content-Type': 'application/json' },
  credentials: 'include',
  body: JSON.stringify({ display_name: 'alice' }),
});

// any subsequent request
await fetch('/api/v1/agents', { credentials: 'include' });

// SSE
const events = new EventSource('/api/v1/events', { withCredentials: true });
```

## Error Response

All error responses use this shape:

```json
{
  "error": "Human-readable message",
  "code": "error_code"
}
```

| Code | Meaning |
|------|---------|
| `unauthorized` | Missing or invalid session cookie (401) |
| `invalid_display_name` | Login `display_name` is empty after trim or > 64 chars (400) |
| `db_error` | Internal database error (500) |
| `not_found` | Resource does not exist (404) |
| `invalid_status` | Invalid query parameter value (400) |
| `agent_terminated` | Cannot operate on terminated agent (409) |
| `already_terminated` | Agent already terminated (409) |
| `forbidden` | Operation not permitted (403) |
| `wrong_agent` | Resource belongs to a different agent (403) |
| `already_processed` | Message already processed, cannot modify (409) |
| `invalid_attachment` | Attachment path invalid or outside uploads directory (400) |
| `invalid_query_param` | Query parameter failed validation (e.g. negative `offset`, zero/oversized `limit`) (400) |
| `callback_not_found` | Callback ID does not exist (404) |
| `invalid_callback` | Callback is not user-facing (400) |
| `callback_already_resolved` | Callback already fulfilled or failed (409) |
| `wrong_user` | Callback is targeted to a different user (403) |
| `tool_name_collision` | Effect tool name collides with a built-in tool or an existing effect on the agent (400) |
| `missing_tool_name` | Effect config missing required `tool_name` field (400) |
| `invalid_tool_name` | Effect `tool_name` contains invalid characters — must be alphanumeric, underscores, hyphens only, max 64 chars (400) |
| `github_not_configured` | Server has no GitHub OAuth credentials (missing `client_id`/`client_secret`/`callback_url`/`post_auth_redirect`) (503) |

**GitHub OAuth callback failures** (`invalid_state`, `missing_code`, `missing_state`, `oauth_denied`, `session_lost`, `oauth_exchange_failed`, `github_user_fetch_failed`, `db_error`) are **not** returned as HTTP error responses. They arrive as `?github_auth=error&code=<code>` query parameters on the redirect back to `post_auth_redirect`. See [http.md → GET /auth/github/callback](http.md#get-authgithubcallback) for the full code list.

## User

```json
{
  "id": "string (UUID)",
  "display_name": "string",
  "timezone": "string | null",
  "created_at": "i64"
}
```

A human participant on the canvas. Identity is persistent across AMS restarts and agent-visible (used as message senders, `ask_user` targets, etc.).

- `display_name`: unique within the AMS instance, ≤ 64 characters
- `timezone`: IANA zone name (e.g. `"America/New_York"`) or `null` if the user hasn't set one. Set via `POST /login` body or `PUT /me/timezone`. Read by the `get_timezone` agent tool to convert local-time scheduling requests ("9am") into UTC cron expressions. When `null`, agents calling `get_timezone` get null time/offset fields back and are expected to `ask_user` for clarification.
- **No color field.** Colors are visualizer-side state; the visualizer hashes `id` (or `display_name`) deterministically to assign one.

## Agent

```json
{
  "id": "string (UUID)",
  "title": "string",
  "role": "string | null",
  "workstream": "string | null",
  "status": "AgentStatus",
  "last_activity": "i64",
  "parent_id": "string | null",
  "idle_timeout_secs": "i64 | null",
  "system_prompt": "string | null",
  "model": "string | null",
  "created_at": "i64"
}
```

- `role`: optional tag for discovery via `search_agents` (e.g. `"researcher"`)
- `model`: per-agent model string. `null` = uses the default tier model from config
- `workstream`: if set, agent only processes messages tagged with this workstream
- `parent_id`: UUID of the agent that spawned this one; `null` for the root agent or API-created agents
- `idle_timeout_secs`: per-agent auto-termination timeout. `null` = use global default, `0` = immortal (never auto-terminate)
- `system_prompt`: per-agent system prompt addendum appended after the global addendum. `null` = none

## MessageSender

```json
{"kind": "agent", "id": "uuid"}
{"kind": "user", "id": "uuid"}
{"kind": "system"}
```

A tagged enum identifying who sent a message. Used in both the `Message` model and `message.sent` SSE events.

| Kind | `id` | Description |
|------|------|-------------|
| `agent` | agent UUID | Message from another agent |
| `user` | user UUID | Message from a logged-in human user |
| `system` | *(absent)* | System-generated message (e.g. dispatcher callback ping) |

## Message

```json
{
  "id": "string (UUID)",
  "sender": "MessageSender",
  "to_agent": "string",
  "msg_type": "MessageType",
  "workstream": "string | null",
  "payload": "string",
  "callback_id": "string | null",
  "processed": "bool",
  "created_at": "i64",
  "attachments": "string[] | null"
}
```

- `sender`: typed sender identity — see `MessageSender` above
- `workstream`: tag for workstream filtering; messages without matching workstream are invisible to agents in a workstream
- `callback_id`: links callback_response/callback_failed messages back to the original callback_request
- `processed`: `true` once the executor has finished processing this message
- `attachments`: optional array of file paths (from uploads). The executor resolves these to binary/text content at processing time. Use `[attachment:N]` markers in `payload` to control interleaving (1-indexed); if absent, all attachments are appended after text

## Callback

```json
{
  "id": "string (UUID)",
  "from_agent": "string",
  "to_agent": "string | null",
  "status": "CallbackStatus",
  "created_at": "i64",
  "expected_wait_secs": "i64",
  "last_pinged_at": "i64 | null",
  "target_user_id": "string | null",
  "question": "string | null",
  "options": "string[] | null"
}
```

- `from_agent`: the agent waiting for a response
- `to_agent`: the agent that must respond; `null` for user-facing callbacks (from `ask_user` tool)
- `expected_wait_secs`: expected response timeout in seconds; used by the dispatcher to delay the first callback ping
- `last_pinged_at`: timestamp of the last dispatcher callback ping; `null` if never pinged
- `target_user_id`: if set, only this user can fulfill the callback (strict targeting); `null` means any user can answer
- `question`: question text from `ask_user` tool; `null` for agent-to-agent callbacks
- `options`: array of choices from `ask_user` tool; `null` for free-form questions or agent-to-agent callbacks
- Agents with pending obligations (`to_agent`) cannot be auto-terminated
- Agents with pending `from_agent` callbacks (awaiting responses) cannot be auto-terminated

## EffectNode

```json
{
  "id": "string (UUID)",
  "node_type": "string",
  "title": "string",
  "config": "object",
  "discoverable": "bool",
  "created_at": "i64",
  "updated_at": "i64"
}
```

- `node_type`: the effect type — `"http"` for Phase 1. Future: `"schedule"`, `"timer"`, `"webhook"`
- `config`: type-specific JSON configuration. For HTTP effects:
  ```json
  {
    "tool_name": "speak",
    "tool_description": "Send text to the robot's speech endpoint",
    "url": "http://localhost:8080/speak",
    "method": "POST",
    "headers": { "Content-Type": "application/json" },
    "payload_template": "{\"text\": \"{{message}}\"}"
  }
  ```
  `tool_name` becomes the LLM-visible tool name when connected to an agent. `{{key}}` placeholders in `payload_template` and `url` become tool parameters.
- `discoverable`: if `true` (default), the effect is visible to the `search_effects` agent tool. Set to `false` to hide from agent discovery while still allowing manual API connections.

## AgentEffect

```json
{
  "id": "string (UUID)",
  "agent_id": "string",
  "effect_node_id": "string",
  "created_at": "i64"
}
```

A connection granting an agent access to an effect node's tool. When connected, the effect's tool definition is injected into the agent's tool set at the start of each turn. Disconnecting removes the tool on the next turn.

## Integration (Stream 3)

The successor to `EffectNode`. Stored in the `integrations` table; surfaced via `/agents/{id}/integrations`. Four kinds, discriminated by the `kind` field on the envelope and on the nested `config`.

```json
{
  "id": "string (UUID)",
  "agent_id": "string",
  "kind": "http",
  "name": "string",
  "scope": "self_only",
  "created_by": { "id": "user-id", "display_name": "Alice" },
  "created_by_agent": null,
  "created_at": 1714000000,
  "config": { "kind": "http", "url": "...", "method": "POST", "...": "..." }
}
```

- `kind`: `"http" | "mcp" | "schedule" | "webhook"`. **Creatable via REST `POST /agents/{id}/integrations`:** `http` only. **Creatable via agent tools:** `http` (via `create_http_integration`, Stream 4a) and `schedule` (via `create_schedule`, Stream 4b). `mcp` and `webhook` ship in Streams 4c/4d/5; for now they return `422 kind_not_yet_implemented` on REST POST. Shapes for all four are defined here so the visualizer's types lock in.
- `scope`: `"self_only" | "shared" | "pending_review"`. Default on create is `self_only`. Promotion to `shared` is gated on the reviewer flow (Stream 6).
- `created_by` and `created_by_agent` are mutually exclusive — exactly one populated. User-created → `created_by`; agent-created via tool → `created_by_agent`.

### `HttpIntegrationConfig`

```json
{
  "kind": "http",
  "url": "string (templated, may contain {{placeholders}})",
  "method": "GET | POST | PUT | PATCH | DELETE",
  "headers": { "key": "value" },
  "body_schema": "JSON schema describing the request body",
  "auth_kind": "none | bearer | api_key | basic",
  "credential_status": "set | missing | n_a",
  "tool_name": "string (agent-callable tool name)",
  "tool_description": "string"
}
```

Note: no `credential_handling` field — HTTP integrations are always AMS-substituted (the secret never enters the agent's bash). If/when bash-env credentials become a real kind, they get a separate variant.

### `McpIntegrationConfig`

```json
{
  "kind": "mcp",
  "server_target": "string (stdio command path | http URL | sse URL)",
  "server_kind": "stdio | http | sse",
  "available_tools": ["tool1", "tool2"],
  "status": "connecting | connected | disconnected | error",
  "credential_status": "set | missing | n_a",
  "last_error": "string | null"
}
```

`status: "connecting"` is the in-flight handshake state — without it, child-process MCP servers flicker disconnected→connected on bootstrap.

### `ScheduleConfig`

Two flavors share the same kind. Recurring (`oneshot: false`, with `cron`) and one-shot (`oneshot: true`, with `fire_at`). Exactly one of `cron` / `fire_at` is present per row.

**Recurring** (most common):

```json
{
  "kind": "schedule",
  "oneshot": false,
  "cron": "0 0 8 * * *",
  "message": "string sent to agent on fire",
  "enabled": true
}
```

`cron` uses the 6-field `cron` crate format: `sec min hour day-of-month month day-of-week`, evaluated in UTC. **Standard 5-field POSIX cron is NOT accepted.**

**One-shot:**

```json
{
  "kind": "schedule",
  "oneshot": true,
  "fire_at": 1714000000,
  "message": "string sent to agent on fire"
}
```

`fire_at` is the epoch second (UTC) at which the schedule fires once and then deletes itself (and its `agent_integrations` rows). One-shots have no `enabled` toggle — to cancel, call `delete_schedule`.

**Both flavors** also expose `next_fire_at` and `last_fire_at` columns in the `Integration` envelope's surrounding fields (not in `config`). For one-shots, `next_fire_at == fire_at` until the row is deleted.

### `WebhookConfig`

```json
{
  "kind": "webhook",
  "context_prefix": "User said:",
  "url": "https://ams.example.com/webhooks/abc123",
  "shared_secret_set": true,
  "last_received_at": 1714000000
}
```

The shared-secret value is never returned over the wire; only `shared_secret_set: bool`.

## GithubConnectionStatus

The response shape of `GET /auth/github/status`.

```json
{
  "configured": "bool",
  "connected": "bool",
  "github_login": "string | absent",
  "github_name": "string | absent",
  "scopes": "string | absent",
  "connected_by": {
    "id": "string (UUID)",
    "display_name": "string"
  }
}
```

- `configured`: `true` when the server has full GitHub OAuth credentials (`client_id`, `client_secret`, `callback_url`, `post_auth_redirect` all set). When `false`, Connect / Disconnect won't work — the UI should hide them. Clients can rely on a single `/status` call to decide what to render.
- `connected`: `true` when a GitHub account is currently linked.
- `github_login`: the GitHub account's login handle (e.g. `"octocat"`). Never prefixed with `@`. Present iff `connected: true`.
- `github_name`: GitHub profile display name. **Omitted (not `null`)** when the connected account has not set a name. Clients should use `github_login` as the fallback display.
- `scopes`: the scope string GitHub returned after authorization (space- or comma-separated, per GitHub's own formatting). Present iff `connected: true`.
- `connected_by`: the AMS user who performed the OAuth flow. **Omitted** if that user no longer exists (was deleted) — this can happen on long-lived canvases.
- **Never contains** `access_token` or any credential material. The token is exposed to agents only via the bash tool's environment (`GH_TOKEN`).

Agents receive live GitHub identity via their system prompt — the visualizer does not need to forward status to the AMS runtime. For real-time UI updates, subscribe to `github.connected` / `github.disconnected` SSE events (see [sse.md](sse.md)).

## Enums

### AgentStatus

| Value | Meaning |
|-------|---------|
| `idle` | Ready for next message |
| `executing` | Currently processing a message (LLM call or tool execution) |
| `terminated` | Permanently stopped; cannot receive messages |

### MessageType

| Value | Meaning |
|-------|---------|
| `standard` | Normal agent-to-agent or user-to-agent message |
| `callback_request` | Sender expects a response; creates a callback obligation |
| `callback_response` | Response fulfilling a callback obligation |
| `callback_failed` | System notification: responder terminated without responding |
| `user_priority` | User message that bypasses workstream filtering and interrupts executing agents |
| `workstream_invite` | Invitation to join a workstream |
| `system` | System-generated message (e.g., dispatcher callback ping to remind an agent of pending obligations) |

### CallbackStatus

| Value | Meaning |
|-------|---------|
| `pending` | Awaiting response |
| `fulfilled` | Response received |
| `failed` | Responder terminated without responding |

## Message Ordering

Messages are dequeued by the executor in this priority order (highest first):

1. `user_priority` (bypasses workstream filter)
2. `callback_response` (bypasses workstream filter)
3. `callback_failed` (bypasses workstream filter)
4. `system` (bypasses workstream filter)
5. All other types matching the agent's current workstream

Within each priority level: FIFO by `created_at`.
