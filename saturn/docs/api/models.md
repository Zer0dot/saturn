# Saturn Data Models & Conventions

## Conventions

- **Base URL**: `/api/v1`
- **Body size limit**: 1MB (1,048,576 bytes)
- **Content-Type**: `application/json` for all request/response bodies
- **Timestamps**: Unix epoch seconds (`i64`)
- **Optional fields**: `null` in JSON when absent
- **Enums**: serialized as snake_case strings
- **CORS**: allowed from `http://localhost` and `http://127.0.0.1` (any port). **Credentials are required** — clients must send the session cookie. CORS is configured with `allow_credentials: true`, so the browser will only honor cookies if the client requests with credentials enabled (`fetch(..., { credentials: 'include' })` and `new EventSource(url, { withCredentials: true })`).

## Authentication

**Two build modes.** Hosted (default cargo features) uses a signed session cookie; open (`--no-default-features`, the selfhost image) uses a plain id cookie with no server-side session state. **All endpoints except `POST /login` require a valid identity cookie in either mode.** Without it, requests return `401 Unauthorized` with `code: "unauthorized"`.

**Hosted mode:** the cookie is `__Host-saturn_session`, HTTP-only, signed with HMAC-SHA256 (key derived from `SATURN_SESSION__SECRET` on the server). The signed value is `<identity>:<nonce>` — the nonce keys a server-side session row, so logout revokes the session everywhere and sessions expire (7d idle / 30d absolute).

**Open mode:** the cookie is `saturn_user=<user uuid>` — plain, unsigned, `HttpOnly; SameSite=Lax; Path=/; Max-Age=34560000` (400 days), no `Secure`, no `__Host-` prefix, no session rows, no revocation. `require_auth` just looks the id up in `users`. The network is the trust boundary — user ids are already public via `GET /users`, so the cookie is a name tag, not a credential.

Clients never construct or read either cookie directly — the browser handles it automatically once `POST /login` returns.

**Visualizer / browser client requirements (both modes):**
- All `fetch` calls to Saturn must use `credentials: 'include'`
- All `EventSource` connections must use `withCredentials: true`
- Cross-origin calls (no proxy in front — e.g. `dx serve` on `:8080` talking to `:3000`) are CORS-allowed only from `http://localhost` / `http://127.0.0.1` origins, in both modes. Behind Caddy the app is same-origin, so any hostname works
- The open `saturn_user` cookie has no `Secure` flag, so plain-HTTP non-localhost origins (VPN/LAN IPs) work; the hosted `__Host-` cookie requires a secure context (localhost or HTTPS)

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
| `tool_name_collision` | HTTP integration tool name collides with a built-in tool or an existing integration on the agent (400) |
| `missing_tool_name` | HTTP integration config missing required `tool_name` field (400) |
| `invalid_tool_name` | `tool_name` contains invalid characters — must be alphanumeric, underscores, hyphens only, max 64 chars (400) |
| `github_not_configured` | Server has no GitHub App credentials (missing `app_id`/`app_slug`/`private_key`/`callback_url`/`post_auth_redirect`) (503) |

**GitHub App callback failures** (`invalid_state`, `missing_installation`, `bad_installation`, `missing_state`, `install_denied`, `session_mismatch`, `session_lost`, `installation_fetch_failed`, `db_error`) are **not** returned as HTTP error responses. They arrive as `?github_auth=error&code=<code>` query parameters on the redirect back to `post_auth_redirect`. See [http.md → GET /auth/github/callback](http.md#get-authgithubcallback) for the full code list.

## User

```json
{
  "id": "string (UUID)",
  "display_name": "string",
  "timezone": "string | null",
  "created_at": "i64"
}
```

A human participant on the canvas. Identity is persistent across Saturn restarts and agent-visible (used as message senders, `ask_user` targets, etc.).

- `display_name`: unique within the Saturn instance, ≤ 64 characters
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
  "reasoning_effort": "string | null",
  "created_at": "i64",
  "auto_terminate_after_callback": "bool",
  "spawn_callback_id": "string | null",
  "ephemeral_parent_id": "string | null",
  "ephemeral_history_snapshot_rowid": "i64 | null",
  "error_message": "string | null",
  "is_skill_scout": "bool",
  "skill_scout_model": "string | null",
  "skill_scout_reasoning_effort": "string | null",
  "avatar_path": "string | null",
  "avatar_source_path": "string | null",
  "avatar_transform": "AvatarTransform | null"
}
```

- `role`: optional tag for discovery via `search_agents` (e.g. `"researcher"`)
- `model`: per-agent model string. `null` = uses the default tier model from config
- `reasoning_effort`: per-agent effort override (`"off"`/`"low"`/`"medium"`/`"high"`/`"xhigh"`/`"max"`). `null` = inherit the global `/settings/reasoning-effort` default
- `workstream`: if set, agent only processes messages tagged with this workstream
- `parent_id`: UUID of the agent that spawned this one; `null` for the root agent or API-created agents
- `idle_timeout_secs`: per-agent auto-termination timeout. `null` = use global default, `0` = immortal (never auto-terminate)
- `system_prompt`: per-agent system prompt addendum appended after the global addendum. `null` = none
- `auto_terminate_after_callback`: when `true`, the agent terminates as soon as its `spawn_callback_id` resolves (fulfilled OR failed). Always `true` for ephemeral forks.
- `spawn_callback_id`: the callback whose resolution auto-terminates this agent. `null` for persistent agents.
- `ephemeral_parent_id`: set on ephemeral forks — points at the persistent target agent whose history this fork inherited. `null` for persistent agents. Forks are answer-only: cannot be revived, are excluded from `search_agents` and `get_agent_by_title`, and reject inbound `ask_agent` requests.
- `ephemeral_history_snapshot_rowid`: parent's max `agent_history.rowid` at fork creation time. The fork's executor reads parent's history WHERE `rowid <= this`, plus the fork's own rows. SQLite ROWID is monotonic so this gives correct insertion-order bounds.
- `error_message`: populated when `status == "errored"`. Holds the `Display` rendering of the halt cause (LLM error, missing provider key, safety refusal, or an unrecoverable history-compaction failure). Cleared atomically with the status transition on `POST /agents/{id}/retry`.
- `is_skill_scout`: `true` only on skill-scout ephemeral forks (grants their curation-tool carve-out).
- `skill_scout_model`: per-agent model override for this agent's skill-scout forks — a tier keyword (`cheap`/`normal`/`powerful`) or concrete model value. `null` = `config.skills.scout.default_model`. Set via `PUT /agents/{id}`.
- `skill_scout_reasoning_effort`: per-agent effort override for this agent's skill-scout forks, same enum as `reasoning_effort`. `null` = the scout inherits the agent's own `reasoning_effort`. Set via `PUT /agents/{id}`.
- `avatar_path`: cropped profile picture — a `POST /files` upload path; serve via `GET /files/{filename}` (basename). `null` = no picture.
- `avatar_source_path`: the original upload the crop was cut from; lets clients re-open the crop editor on the full image.
- `avatar_transform`: crop state over the original (see `AvatarTransform`). All three avatar fields are set/cleared together by clients; the runtime treats them as opaque.

### AvatarTransform

```json
{
  "x": "f64",
  "y": "f64",
  "zoom": "f64"
}
```

- `x`/`y`: crop-square top-left corner in source-image pixels.
- `zoom`: >= 1, multiplier over the minimum "cover" zoom; the crop-square side is `min(width, height) / zoom`.
- Opaque to the runtime — persisted and echoed verbatim for the visualizer's crop editor.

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
  "urgency": "normal | priority",
  "workstream": "string | null",
  "payload": "string",
  "callback_id": "string | null",
  "processed": "bool",
  "created_at": "i64",
  "attachments": "string[] | null"
}
```

- `sender`: typed sender identity — see `MessageSender` above
- `urgency`: delivery class — see `Urgency` below; orthogonal to `msg_type`
- `workstream`: tag for workstream filtering; messages without matching workstream are invisible to agents in a workstream (urgent messages bypass the filter)
- `callback_id`: links callback_response/callback_failed messages back to the original callback_request
- `processed`: `true` once the executor has finished processing this message
- `attachments`: optional array of file paths (from uploads). The executor resolves these to binary/text content at processing time. Use `[attachment:N]` markers in `payload` to control interleaving (1-indexed); if absent, all attachments are appended after text

## Callback

```json
{
  "id": "string (UUID)",
  "asker": { "kind": "agent | user | system", "id": "string (omitted when kind=system)" },
  "to_agent": "string | null",
  "status": "CallbackStatus",
  "created_at": "i64",
  "expected_wait_secs": "i64",
  "last_pinged_at": "i64 | null",
  "target_user_id": "string | null",
  "question": "string | null",
  "options": "string[] | null",
  "purpose": "string | null",
  "purpose_ref": "string | null",
  "response_payload": "string | null",
  "resolved_at": "i64 | null",
  "fail_reason": "string | null",
  "target_id": "string | null",
  "kind": "CallbackKind (ask | spawn | credential | signal)"
}
```

**Asker side** — `asker` is a typed `MessageSender` mirroring the messages table. Exactly one variant per row, enforced by a DB CHECK (`sender_kind` IN `'agent'/'user'/'system'`; `sender_id` non-null when kind is `agent`/`user`, null when kind is `system`):

- `{"kind": "agent", "id": "<agent_id>"}` — agent asking. Set for `ask_user`, `ask_agent`, and `spawn_agent + request_callback=true` callbacks.
- `{"kind": "user", "id": "<user_id>"}` — user asking. Set for `POST /agents/{id}/ask` callbacks. The fork's response is delivered via SSE (`user.callback_fulfilled`) and persisted on `response_payload`, since users have no inbox.
- `{"kind": "system"}` — system asking. Used by ephemeral-schedule fork spawn callbacks: the fork's turn output resolves the callback and terminates it; fulfillment emits `CallbackFulfilled` SSE and fires the auto-terminate hook, with no inbox delivery (system has no inbox).

**Responder side:**

- `to_agent`: the agent that must respond; `null` for user-facing `ask_user` callbacks (paired with `target_user_id` for strict targeting).
- `target_user_id`: if set, only this user can fulfill the callback (`ask_user` targeting); `null` means any user can answer.

**Common fields:**

- `expected_wait_secs`: expected response timeout in seconds; used by the dispatcher to delay the first callback ping
- `last_pinged_at`: timestamp of the last dispatcher callback ping; `null` if never pinged
- `question`: question text from `ask_user` / `ask_agent` / `POST /agents/{id}/ask`; `null` for plain agent-to-agent callbacks (spawn callback without a question) and for **batched** `ask_user` callbacks (use `sub_questions`)
- `options`: array of choices; `null` for free-form questions, batched callbacks, or callbacks without options
- `sub_questions`: a **batched** `ask_user` (2+ questions in one call) carries the full set here as an array of `{"question", "options"}` objects, in order; `null` for single-question and agent-to-agent callbacks. When set, `question`/`options` are `null`. The user answers the whole batch at once (one combined `callback_response` pairing each question to its answer); the answer payload is a JSON `[{"question", "answer"}, …]` array. Each entry's `options` is empty for a free-form sub-question.
- `purpose`: server-side intent that drives special handling on fulfillment. Today's values: `"integration_credential"` (HTTP integration credential collection), `"mcp_credential"` (one per env var the MCP server needs), `"watcher_credential"` (watcher poll-command env credential). `null` for plain `ask_user`. Visualizers should render non-null `_credential` values with masked input + a lock affordance; encryption-at-rest is server-side regardless.
- `purpose_ref`: referenced entity id when `purpose` is set (integration_id for credential callbacks)
- `response_payload`: the fork's answer when the asker is a user. `null` until fulfilled. Populated by `callback_answer` — from a fork's turn output, or from the `send_message` tool when a persistent agent answers.
- `resolved_at`: unix secs when `status` left `pending` (fulfilled or failed); `null` while pending.
- `fail_reason`: wire reason string when `status == "failed"` (e.g. `message_deleted`, `responder_terminated`, `responder_stopped`, `asker_terminated`); `null` otherwise.
- `target_id`: the **persistent** target agent the callback was asked of — the responder fork's `ephemeral_parent_id` (or `to_agent` itself for a non-fork responder; `null` for user-facing callbacks). Lets clients filter "asks of agent X" without joining through forks. Populated on `GET /callbacks/{id}`, `GET /callbacks`, and `GET /agents/{id}/asked-questions`; `null` on the legacy `/callbacks/asked` + `/callbacks/pending` aliases.
- `kind`: derived discriminant, evaluated in **precedence order** — `"credential"` (a `purpose` is set) → `"signal"` (system asker) → `"ask"` (carries a question) → `"spawn"` (bare request-callback). Lets clients classify a callback without reconstructing it from `asker` × `purpose` × `to_agent`.

**Lifecycle invariants:**

- Agents with pending obligations (`to_agent`) cannot be auto-terminated.
- Agents with pending outbound asks (where the agent appears as `asker.kind = "agent"` with matching `asker.id`) cannot be auto-terminated.
- When an agent terminates, its pending outgoing asks are failed (reason `asker_terminated`); ephemeral responder forks cascade down chained subtrees via `auto_terminate_after_callback`.

## Integration

Stored in the `integrations` table; surfaced via `/agents/{id}/integrations`. Five kinds, discriminated by the `kind` field on the envelope and on the nested `config`.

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

- `kind`: `"http" | "mcp" | "schedule" | "webhook" | "watcher"`. **Creatable via REST `POST /agents/{id}/integrations`:** `http` only. **Creatable via agent tools:** `http` (via `create_http_integration`), `schedule` (via `create_schedule` — recurring or one-shot), `webhook` (via `create_inbound_webhook`), `mcp` (via `create_mcp_integration`), and `watcher` (via `create_watcher` and the catalog one-shot `install_common_integration`). REST POST for `schedule` / `webhook` / `mcp` / `watcher` returns `422 use_agent_tool`. Shapes for all five are defined here so the visualizer's types lock in.
- `scope`: `"self_only" | "shared" | "pending_review"`. Default on create is `self_only`. Promotion to `shared` is gated on the reviewer flow (not yet shipped).
- `created_by` and `created_by_agent` are mutually exclusive — exactly one populated. User-created → `created_by`; agent-created via tool → `created_by_agent`.

### `HttpIntegrationConfig`

```json
{
  "kind": "http",
  "url": "string (templated, may contain {{placeholders}} and optionally {{$credential}})",
  "method": "GET | POST | PUT | PATCH | DELETE",
  "headers": { "key": "value" },
  "body_schema": "JSON schema describing the request body",
  "auth_kind": "none | bearer | bot | api_key | basic | url_inline",
  "credential_status": "set | missing | n_a",
  "tool_name": "string (agent-callable tool name)",
  "tool_description": "string",
  "credential_lookup_name": "string | null"
}
```

**`auth_kind` semantics:**

- `none` — unauthenticated request.
- `bearer` — `Authorization: Bearer <decrypted>` header.
- `bot` — `Authorization: Bot <decrypted>` header. Used by Discord and a handful of other bot-style APIs that pick this scheme over `Bearer`. Same plumbing as Bearer; only the literal prefix differs.
- `api_key` — `Authorization: <decrypted>` header (raw, no scheme prefix).
- `basic` — `Authorization: Basic <base64(user:pass)>` derived from a `user:password` plaintext credential.
- `url_inline` — substitute the decrypted credential into the URL via the `{{$credential}}` placeholder; no `Authorization` header added. Used by APIs that authenticate via URL path (Telegram bot API: `https://api.telegram.org/bot{{$credential}}/sendMessage`). The URL **must** contain `{{$credential}}` when this auth_kind is set; Saturn rejects at request time if missing.

**`credential_lookup_name`** (catalog β): when set, `http_integration` resolves the credential by name lookup against the `credentials` table instead of via the FK column on the `integrations` row. Used when an HTTP integration shares a credential collected by a sibling integration — e.g., the catalog β Telegram entry's `telegram_send_message` HTTP integration reuses the watcher's `TELEGRAM_BOT_TOKEN` collection at `watcher:<watcher_id>:TELEGRAM_BOT_TOKEN`. **Mutually exclusive with the `credential_id` FK semantically — if both are set, lookup-by-name wins** so catalog-installed integrations can't fall back to a stale FK row.

Note: no `credential_handling` field — HTTP integrations are always Saturn-substituted (the secret never enters the agent's bash). The plaintext lives only on the request-handler stack frame; never logged, returned, or surfaced to the agent.

### `McpIntegrationConfig`

```json
{
  "kind": "mcp",
  "server_target": "npx",
  "server_kind": "stdio",
  "available_tools": ["send_message", "list_chats"],
  "status": "pending_credentials | connecting | connected | disconnected | error",
  "credential_status": "missing | n_a",
  "command": "npx",
  "args": ["-y", "@modelcontextprotocol/server-telegram"],
  "env_var_names": ["TELEGRAM_BOT_TOKEN"],
  "last_error": "string | null"
}
```

**Status flow:**

- `pending_credentials` — agent called `create_mcp_integration` with `env_credentials`; Saturn opened one `ask_user` callback per env var and is waiting on user answers.
- `connecting` — handshake in flight (transient; observable when credentials had been collected and Saturn is spawning the child).
- `connected` — handshake succeeded; tool catalog populated in `available_tools`. The agent sees these tools next turn prefixed as `mcp_<integration_name>_<tool>`.
- `error` — handshake failed or server crashed; `last_error` carries the message. Agent can call `create_mcp_integration` again with corrected args / credentials.
- `disconnected` — set by `supervisor.deregister` (currently only on `delete_integration`).

**Fields written by `create_mcp_integration`:**

- `command`, `args` — the spawn target. `command` is resolved via PATH (typically `npx`).
- `env_var_names` — the names of env vars the user is being / was asked for via `ask_user`. The values themselves never appear in the config — they live in the `credentials` table under deterministic names (`mcp:{integration_id}:{env_var}`) and are decrypted + injected into the server's env at spawn time.

**Tool catalog**: `available_tools` is a snapshot of the server's tool list captured at handshake. `tools/list_changed` notifications are not yet handled; a server that adds tools after handshake won't be visible until the integration is recreated.

### `ScheduleConfig`

Two flavors share the same kind. Recurring (`oneshot: false`, with `cron`) and one-shot (`oneshot: true`, with `fire_at`). Exactly one of `cron` / `fire_at` is present per row.

**Recurring** (most common):

```json
{
  "kind": "schedule",
  "oneshot": false,
  "cron": "0 0 8 * * *",
  "message": "string sent to agent on fire",
  "enabled": true,
  "ephemeral": true
}
```

`cron` uses the 6-field `cron` crate format: `sec min hour day-of-month month day-of-week`, evaluated in UTC. **Standard 5-field POSIX cron is NOT accepted.**

**One-shot:**

```json
{
  "kind": "schedule",
  "oneshot": true,
  "fire_at": 1714000000,
  "message": "string sent to agent on fire",
  "ephemeral": true
}
```

`fire_at` is the epoch second (UTC) at which the schedule fires once and then deletes itself (and its `agent_integrations` rows). One-shots have no `enabled` toggle — to cancel, call `delete_schedule`.

**`ephemeral`** (default `true`): each fire spawns an ephemeral fork of the target agent that processes the trigger in one turn and then terminates. The target's permanent `agent_history` is untouched. Set `ephemeral: false` only when the fire's output should land in the target's ongoing record (weekly planning, review compilations). Persistent fires create an urgent `system` message (`urgency: "priority"`) in the target's inbox and signal its interrupt channel; ephemeral fires create a fork with a system-asker spawn callback and do not signal the target. Absent from older config rows defaults to `true`.

**Both flavors** also expose `next_fire_at` and `last_fire_at` columns in the `Integration` envelope's surrounding fields (not in `config`). For one-shots, `next_fire_at == fire_at` until the row is deleted.

### `WebhookConfig`

```json
{
  "kind": "webhook",
  "context_prefix": "User said:",
  "url": "/webhooks/abc123def456…",
  "last_received_at": 1714000000
}
```

**`url`** is the path-form URL (`/webhooks/<token>`); the visualizer composes the absolute URL by prefixing `window.location.origin`. The agent receives the absolute URL exactly once, when the `create_inbound_webhook` tool returns successfully. The token in the path is the secret — anyone who can read this string can fire the webhook (URL-as-capability pattern, mirroring Slack/Discord incoming webhooks). If the URL leaks, delete + recreate the integration to rotate.

**`context_prefix`** is prepended to inbound payloads before the headers/body section. Optional.

**`last_received_at`** is the epoch second of the most-recent inbound POST, or `null` if the webhook has never received one.

There is no `shared_secret_set` field. The design is URL-as-capability — the URL token serves both routing and authentication; an additional header-based shared secret would be redundant. Visualizers using the old field should drop it.

### `WatcherConfig`

Agent-defined polling primitive. Saturn runs `poll_command` in the agent's sandbox on a cadence; exit 0 + non-empty stdout = fire, empty stdout = no fire = no LLM cost. By default a fire spawns an ephemeral fork of the target (spawn-callback ask, `watcher.fire_forked` SSE) — the target's permanent history is untouched; `persistent: true` opts into queueing a system message in the target's inbox instead. Fills the gap between `schedule` (every fire = full LLM dispatch — wrong for chat) and `webhook` (the service pushes to your URL — needs a public URL).

```json
{
  "kind": "watcher",
  "poll_command": "curl -sS -m 30 \"https://api.telegram.org/bot$TG_TOKEN/getUpdates?timeout=25&offset=$(cat .offset)\" | jq -c ...",
  "interval_seconds": 0,
  "on_fire_message": "Telegram message at {timestamp}: {stdout}",
  "timeout_seconds": 35,
  "description": "Telegram bot inbox poller",
  "persistent": false,
  "enabled": true,
  "last_polled_at": 1714000005,
  "consecutive_errors": 0,
  "last_errors": ["exit 1: Connection refused", "..."],
  "credential_refs": [
    { "name": "TG_TOKEN", "source_credential_name": "watcher:abc-123:TELEGRAM_BOT_TOKEN" }
  ]
}
```

**Timing**:

- `interval_seconds = 0` is the headline mode: re-issue the poll command immediately after exit. Combined with a long-poll API (Telegram's `getUpdates?timeout=25`), this lands chat alerts at sub-3-second latency.
- `interval_seconds > 0` waits that many wall-clock seconds between exits and the next start (suitable for RSS / GitHub PR list polling).
- `timeout_seconds` is the per-poll hard cap (default 60, max 600). Long-poll watchers typically set 30+ to cover the API's poll window.
- `last_polled_at` is the epoch second of the most recent poll completion (whether it fired or not). Distinct from `last_fire_at` (top-level integration-row column, only updates on actual fire).

**Status flow** (surfaced via the integration summary's `status` field; derived on read, not stored):

- `idle` — enabled but never polled (newly created, before first dispatcher tick).
- `enabled` — enabled and successfully polling (`consecutive_errors == 0`).
- `errors` — enabled but `consecutive_errors > 0`. Backoff is `max(interval_seconds, 1) * 2^N` capped at 300s.
- `disabled` — `enabled = false`. Either the agent paused it via `update_watcher`, or auto-disabled after 20 consecutive errors. Auto-disable posts a `[watcher-auto-disabled:<id>]` system message to the owning agent's inbox naming the watcher and last error; agent re-enables via `update_watcher(enabled=true)` (resets `consecutive_errors=0` but preserves `last_errors` as audit trail).

**`credential_refs`** is a list of `CredentialRef` objects (see below) that map env var names to credentials in the `credentials` table. At poll time, Saturn decrypts each and injects via the spawn env. Plaintext lives only on the spawned task's stack — agent never sees it; SATURN_* env vars stay scrubbed; safe-env whitelist still applies.

**`on_fire_message`** is the entire prompt body the recipient sees on each fire (mirrors `create_schedule`'s `message`). Saturn auto-prepends `[trigger:watcher:<integration_id>]\n` and substitutes five placeholders before delivery: `{stdout}` (4KB-inline-truncated), `{timestamp}` (ISO 8601 UTC), `{watcher_name}`, `{watcher_id}`, `{overflow_path}` (absolute path to the full-payload file).

**`persistent`** (default `false`, omitted on pre-existing configs = `false`): delivery mode for fires. `false` — each fire spawns an ephemeral fork of the target (same spawn-callback shape as ephemeral schedules; `watcher.fire_forked` + `trigger.fired`-naming-the-fork SSE); the target's history and inbox are untouched. `true` — the fire lands as a system message in the target's inbox (permanent history).

**Overflow file**: the full uncapped stdout is written per-fire to `<workspace>/.watcher/<integration_id>.last_output`. The agent reads it via `read_file` if the inline 4KB head isn't enough (Telegram batch with 30 messages, GitHub PR list with 50 results, etc.). `delete_watcher` removes the file as part of cleanup.

**`last_errors`** is a 5-entry FIFO ring buffer of stderr-truncated entries (4KB cap each). New errors push to the back; the oldest gets dropped at length 5. **Not** reset on success — it's a sliding window for diagnostic continuity even after `consecutive_errors` resets.

#### `CredentialRef`

One env var the watcher's `poll_command` will see, sourced from the `credentials` table by name.

```json
{
  "name": "TG_TOKEN",
  "source_credential_name": "watcher:<integration_id>:<env_var>"
}
```

- **`name`** — env var name the spawned `poll_command` sees (e.g., `TG_TOKEN`).
- **`source_credential_name`** — lookup key in the `credentials` table. Two shapes:
  - `mcp:<integration_id>:<env_var>` — reused from an MCP integration the agent already collected credentials for (`env_credentials_to_reuse` on `create_watcher`).
  - `watcher:<integration_id>:<env_var>` — collected by this watcher's own `create_watcher` flow via a `watcher_credential` callback (`env_credentials_to_collect`).

**Reference, not snapshot**: rotation in the source MCP propagates; deletion of the source MCP causes the next poll to error cleanly with the named env var so the agent can fix the reference.

## ModelEntry

One element of the `models` array returned by `GET /models` (full endpoint semantics in [http.md](http.md#model-discovery)).

```json
{
  "id": "string",
  "genai_name": "string",
  "provider": "string",
  "label": "string",
  "group": "string",
  "source": "builtin | discovered | custom",
  "tier_hint": "string | null",
  "recommended": "bool",
  "dispatchable": "bool",
  "supports_images": "bool",
  "max_input_tokens": "u64 | absent",
  "max_output_tokens": "u64 | absent"
}
```

- `id`: what agent/tier/context-override endpoints accept as a model value.
- `genai_name`: fully resolved adapter name. `openai_resp::` uses the relative `responses` endpoint; `openai::` uses `chat/completions`. The visualizer shows this alongside OpenAI model choices.
- `source`: `builtin` (compile-time registry), `discovered` (provider model discovery — Anthropic/Gemini/OpenAI), or `custom` (DB-registered custom-provider model).
- `supports_images`: `false` when the model rejects image/audio content parts; the runtime degrades attachments to a text path reference. Older Saturn omits it — serde-default to `true`.
- `max_input_tokens` / `max_output_tokens`: context metadata from provider discovery (OpenAI discovery returns none); **absent** (not `null`) when unknown. Older Saturn versions omit these fields entirely — clients must serde-default them.

## GithubConnectionStatus

The response shape of `GET /auth/github/status`.

```json
{
  "configured": "bool",
  "connected": "bool",
  "account_login": "string | absent",
  "bot_login": "string | absent",
  "repository_selection": "string | absent",
  "connected_by": {
    "id": "string (UUID)",
    "display_name": "string"
  },
  "auth_mode": "\"app\" | \"pat\"",
  "pat_configured": "bool",
  "pat_login": "string | absent",
  "pat_invalid": "bool",
  "pat_key_error": "bool",
  "pat_stale": "bool"
}
```

- `configured`: `true` when the server has full GitHub App credentials (`app_id`, `app_slug`, `private_key`, `callback_url`, `post_auth_redirect` all set). When `false`, Connect / Disconnect won't work — the UI should hide them. Clients can rely on a single `/status` call to decide what to render.
- `connected`: `true` when an App installation is currently linked.
- `account_login`: the org/user account the App is installed on (e.g. `"acme-org"`). Never prefixed with `@`. Present iff `connected: true`.
- `bot_login`: the `{slug}[bot]` identity agents act as (e.g. `"saturn-app[bot]"`). Present iff `connected: true`.
- `repository_selection`: `"all"` or `"selected"` — how the user scoped the App at install time. **Omitted** if GitHub didn't report it.
- `connected_by`: the Saturn user who completed the install. **Omitted** if that user no longer exists (was deleted) — this can happen on long-lived canvases.
- `auth_mode`: which credential agents use — `"pat"` when a stored PAT is active, else `"app"`. The full field list is documented under [http.md → GET /auth/github/status](http.md#get-authgithubstatus).
- `pat_configured` / `pat_login` / `pat_invalid` / `pat_key_error` / `pat_stale`: the PAT half of the panel — stored?, token owner, definitive-401 probe result, undecryptable at rest, probe unreachable.
- **Never contains** an access token or any credential material. Tokens are minted on demand, scoped to the installed repos, and exposed to agents only via the bash tool's environment (`GH_TOKEN`). Under PAT auth the stored token itself is `GH_TOKEN` — still never returned by any endpoint.

Agents receive live GitHub identity via their system prompt — the visualizer does not need to forward status to the Saturn runtime. For real-time UI updates, subscribe to `github.connected` / `github.disconnected` / `github.pat_updated` / `github.pat_cleared` / `github.auth_mode_changed` SSE events (see [sse.md](sse.md)).

## Enums

### AgentStatus

| Value | Meaning |
|-------|---------|
| `idle` | Ready for next message |
| `executing` | Currently processing a message (LLM call or tool execution) |
| `reconnecting` | Mid-turn: LLM unreachable (network loss, stream cut, provider 5xx); executor is retrying with jittered backoff — unbounded for connect-phase failures (nothing billed), bounded for failures that may have billed the request (post-connect transport, provider-side). Still occupies a dispatch-concurrency slot; interrupts still land. |
| `errored` | LLM call failed and the agent is halted. `error_message` column is populated. Excluded from dispatch until `POST /agents/{id}/retry` clears the state. Transient for ephemeral forks — they are immediately terminated (`ephemeral_llm_error`) and cannot be retried. |
| `terminated` | Permanently stopped; cannot receive messages |

### MessageType

Conversation role of a message; orthogonal to `urgency` (below). The
`priority` value was retired by migration 018 — legacy rows are folded into
`standard` + `urgency: "priority"`.

| Value | Meaning |
|-------|---------|
| `standard` | Normal agent-to-agent or user-to-agent message |
| `callback_request` | Sender expects a response; creates a callback obligation |
| `callback_response` | Response fulfilling a callback obligation. Answer deliveries (user `ask_user` answers and agent `send_message` answers alike) also signal the asker's interrupt channel. |
| `callback_failed` | System notification: responder terminated without responding. Delivery to an agent asker also signals its interrupt channel. |
| `workstream_invite` | Invitation to join a workstream |
| `system` | System-generated message (e.g., dispatcher callback ping, schedule fire) |

### Urgency

Delivery class on every message, orthogonal to `msg_type`. Source-agnostic —
emitted by `POST /agents/{id}/priority`, by the agent-side `send_message` tool
with `priority: true`, and by persistent schedule fires. `MessageSender`
distinguishes origin.

| Value | Meaning |
|-------|---------|
| `normal` | Default delivery |
| `priority` | Sorts ahead of everything in the recipient's queue, bypasses workstream filtering, and signals the recipient's interrupt channel at send. Combined with `callback_request` it forms an urgent ask. |

One urgency behavior is sender-scoped: a *user-sent* priority message also
bypasses the dispatcher concurrency cap — an idle recipient dispatches
immediately even when `max_concurrent` is saturated. Agent- and
schedule-originated priority respects the cap (unbounded machine-generated
bypass could swamp the host) but takes freed slots ahead of normal traffic.

### CallbackStatus

| Value | Meaning |
|-------|---------|
| `pending` | Awaiting response |
| `fulfilled` | Response received |
| `failed` | Responder terminated without responding |

## Message Ordering

Messages are dequeued two-key: urgency first (`priority` beats everything),
then class rank, then FIFO by `created_at`. Class rank (highest first):

1. `callback_response` (bypasses workstream filter)
2. `callback_failed` (bypasses workstream filter)
3. `callback_request` (bypasses workstream filter)
4. `system` (bypasses workstream filter)
5. All other types matching the agent's current workstream

Urgent messages bypass the workstream filter regardless of class, so an
urgent ask precedes an urgent standard message, which precedes any
normal-urgency message.
