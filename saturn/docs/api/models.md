# Saturn Data Models & Conventions

## Conventions

- **Base URL**: `/api/v1`
- **Body size limit**: 1MB (1,048,576 bytes)
- **Content-Type**: `application/json` for all request/response bodies
- **Timestamps**: Unix epoch seconds (`i64`)
- **Optional fields**: `null` in JSON when absent
- **Enums**: serialized as snake_case strings
- **CORS**: `http://localhost` and `http://127.0.0.1` (any port), with credentials. Browsers must
  enable them on `fetch` and `EventSource` as shown below.

## Authentication

Saturn has two build modes. Within `/api/v1`, `POST /login`, `GET /auth/github/callback`, and
`GET /auth/github/app/callback` are public; every other endpoint requires an identity cookie and
otherwise returns `401 Unauthorized` with `code: "unauthorized"`. The GitHub callbacks resolve the
session themselves and redirect rather than returning ordinary authenticated API responses.

- **Hosted** (default features): HTTP-only `__Host-saturn_session`, HMAC-SHA256-signed with a key
  derived from `SATURN_SESSION__SECRET`. Its `<identity>:<nonce>` value keys a server-side session;
  logout revokes it everywhere, with 7-day idle and 30-day absolute expiry. The `__Host-` cookie
  needs localhost or HTTPS.
- **Open** (`--no-default-features`; selfhost image): plain, unsigned `saturn_user=<user uuid>` with
  `HttpOnly; SameSite=Lax; Path=/; Max-Age=34560000` (400 days), but no `Secure`, `__Host-`, session
  rows, or revocation. User IDs are already exposed by `GET /users`, so this cookie is a name tag,
  not a credential; the network is the trust boundary, and plain-HTTP VPN/LAN origins work.

The browser handles the cookie after `POST /login`; clients neither construct nor read it. Every
`fetch` needs `credentials: 'include'`, and every `EventSource` needs `withCredentials: true`.
Without a same-origin Caddy proxy, only `http://localhost` and `http://127.0.0.1` origins (any port)
are CORS-allowed in either mode.

**TypeScript:**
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

All HTTP errors use `{"error":"Human-readable message","code":"error_code"}`.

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

A persistent, agent-visible human identity on the canvas.

- `display_name`: instance-unique, ≤64 characters.
- `timezone`: IANA name (for example, `"America/New_York"`) or `null`; set via `POST /login` or `PUT
  /me/timezone`. `get_timezone` uses it to convert local times to UTC cron expressions. With `null`,
  the tool returns null time/offset fields and agents should ask the user.
- There is no color field; the visualizer hashes `id` (or `display_name`) to assign one.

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
  "tool_scout_model": "string | null",
  "tool_scout_reasoning_effort": "string | null",
  "approval_scout_model": "string | null",
  "approval_scout_reasoning_effort": "string | null",
  "avatar_path": "string | null",
  "avatar_source_path": "string | null",
  "avatar_transform": "AvatarTransform | null"
}
```

- `role`: optional tag for discovery via `search_agents` (e.g. `"researcher"`)
- `model`: per-agent model string. `null` = uses the default tier model from config
- `reasoning_effort`: per-agent effort override (`"off"`/`"low"`/`"medium"`/`"high"`/`"xhigh"`/`"max"`). `null` = inherit (no model → default tier's effort; a tier's model → that tier's effort; any other model → its middle level)
- `workstream`: if set, agent only processes messages tagged with this workstream
- `parent_id`: UUID of the agent that spawned this one; `null` for the root agent or API-created agents
- `idle_timeout_secs`: per-agent auto-termination timeout. `null` = use global default, `0` = immortal (never auto-terminate)
- `system_prompt`: per-agent system prompt addendum appended after the global addendum. `null` = none
- `auto_terminate_after_callback`: when `true`, the agent terminates as soon as its `spawn_callback_id` resolves (fulfilled OR failed). Always `true` for ephemeral forks.
- `spawn_callback_id`: the callback whose resolution auto-terminates this agent. `null` for persistent agents.
- `ephemeral_parent_id`: set on ephemeral forks — points at the persistent target agent whose history this fork inherited. `null` for persistent agents. Forks are answer-only: cannot be revived, are excluded from `search_agents` and `get_agent_by_title`, and reject inbound `ask_agent` requests.
- `ephemeral_history_snapshot_rowid`: optional inherited-row bound used by trigger/skill and legacy forks. Side Asks instead copy a frozen public context into owned history and leave this null, so receiver compaction or later output cannot change an existing exchange.
- `error_message`: populated when `status == "errored"`. Holds the `Display` rendering of the halt cause (LLM error, missing provider key, safety refusal, or an unrecoverable history-compaction failure). Cleared atomically with the status transition on `POST /agents/{id}/retry`.
- `is_skill_scout`: `true` only on skill-scout ephemeral forks (grants their curation-tool carve-out).
- Skill, Tool and Approval scouts have independent overrides. Each `*_scout_model` accepts a
  model value, `cheap`/`normal`/`powerful`, or `@chat` to follow the chat's model at dispatch
  even when the canvas pins a model. `null` inherits that scout's canvas setting (`GET /settings/scouts`).
  Each `*_scout_reasoning_effort` accepts the `reasoning_effort` enum; `null` uses the chat’s explicit effort, otherwise the selected model or tier’s default.
  Approval Scout overrides do not change the tool approval judge.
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

`x`/`y` are the crop square's top-left source-image pixels. `zoom` is ≥1 over minimum "cover" zoom;
the square side is `min(width, height) / zoom`. The runtime persists and echoes this opaque
visualizer state.

## MessageSender

```json
{"kind": "agent", "id": "uuid"}
{"kind": "user", "id": "uuid"}
{"kind": "system"}
```

Tagged sender identity for `Message` and `message.sent` SSE events. `agent` and `user` carry their
UUID; `system` omits `id` (for example, a dispatcher callback ping).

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

`asker` is a typed `MessageSender`; a DB CHECK requires `sender_id` for `agent`/`user` and forbids
it for `system`:

- `agent`: `ask_user`, `ask_agent`, and `spawn_agent` with `request_callback=true`.
- `user`: `POST /agents/{id}/ask`; because users lack inboxes, the fork answer emits
  `user.callback_fulfilled` and persists in `response_payload`.
- `system`: ephemeral-schedule fork callbacks; turn output resolves the callback, emits
  `CallbackFulfilled`, triggers auto-termination, and has no inbox delivery.

`to_agent` identifies the responder; it is `null` for `ask_user`. Then `target_user_id` restricts
fulfillment to one user, or `null` allows any user.

**Fields:**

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

**Lifecycle:** agents with pending obligations (`to_agent`) or outbound asks (matching agent
`asker`) cannot auto-terminate. Termination fails outgoing asks with `asker_terminated`;
`auto_terminate_after_callback` cascades through chained ephemeral responder forks.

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

**`auth_kind`:** `none` is unauthenticated; `bearer`, `bot`, and `api_key` set `Authorization` to
respectively `Bearer <decrypted>`, `Bot <decrypted>` (for Discord-style APIs), or raw `<decrypted>`;
`basic` derives `Basic <base64(user:pass)>` from a `user:password` credential. `url_inline` instead
substitutes into a required `{{$credential}}` URL placeholder (for example, Telegram's
`https://api.telegram.org/bot{{$credential}}/sendMessage`); a missing placeholder is rejected at
request time.

**`credential_lookup_name`** (catalog β): when set, `http_integration` resolves the credential by name lookup against the `credentials` table instead of via the FK column on the `integrations` row. Used when an HTTP integration shares a credential collected by a sibling integration — e.g., the catalog β Telegram entry's `telegram_send_message` HTTP integration reuses the watcher's `TELEGRAM_BOT_TOKEN` collection at `watcher:<watcher_id>:TELEGRAM_BOT_TOKEN`. **Mutually exclusive with the `credential_id` FK semantically — if both are set, lookup-by-name wins** so catalog-installed integrations can't fall back to a stale FK row.

Note: no `credential_handling` field — HTTP integrations are always Saturn-substituted (the secret never enters the agent's bash). The plaintext lives only on the request-handler stack frame; never logged, returned, or surfaced to the agent.

### `McpIntegrationConfig`

```json
{
  "kind": "mcp",
  "server_target": "npx",
  "server_kind": "stdio",
  "available_tools": ["send_message", "list_chats"],
  "status": "pending_credentials | needs_authorization | connecting | connected | disconnected | error",
  "credential_status": "missing | n_a",
  "command": "npx",
  "args": ["-y", "@modelcontextprotocol/server-telegram"],
  "env_var_names": ["TELEGRAM_BOT_TOKEN"],
  "last_error": "string | null"
}
```

**Status:** `pending_credentials` means one `ask_user` per requested env var is awaiting answers;
`connecting` is the transient child-spawn handshake; `connected` populates `available_tools`,
exposed next turn as `mcp_<integration_name>_<tool>`; `error` records a failed handshake or crash in
`last_error` and permits recreation with corrected inputs; `disconnected` is set by
`supervisor.deregister` (currently only on deletion).

`create_mcp_integration` stores the PATH-resolved spawn `command` (usually `npx`) and `args`.
`env_var_names` contains names only; values live encrypted under `mcp:{integration_id}:{env_var}`
and are decrypted into the child environment. `available_tools` is a handshake snapshot:
`tools/list_changed` is unsupported, so later additions require recreation.

**Remote servers** (`create_remote_mcp_integration`) use `server_kind: "http"` (Streamable HTTP),
`server_target` = the server URL (`{credential:NAME}` placeholders kept as written; never the
secret value), and `auth: "oauth" | "bearer"`. `needs_authorization` means the
server answered 401 and only a user OAuth grant can fix it — see `POST
/integrations/{id}/mcp/authorize`. Bearer servers collect one `MCP_BEARER_TOKEN` credential like a
stdio env var. OAuth metadata, client registration and tokens live in one encrypted record per
integration, never in `config`, never shown to agents or the approval judge, and are revoked
(RFC 7009, best effort) when the integration is deleted.

### `ScheduleConfig`

Exactly one timing form appears per row.

**Recurring:**

```json
{
  "kind": "schedule",
  "oneshot": false,
  "cron": "0 0 8 * * *",
  "message": "prompt",
  "enabled": true,
  "ephemeral": true
}
```

**One-shot:**

```json
{
  "kind": "schedule",
  "oneshot": true,
  "fire_at": 1714000000,
  "message": "prompt",
  "ephemeral": true
}
```

Recurring `cron` is the UTC, six-field `cron`-crate format (`sec min hour day-of-month month
day-of-week`), **not** five-field POSIX. One-shot `fire_at` is a UTC epoch second; after firing, the
integration and its `agent_integrations` rows are deleted. One-shots have no `enabled`; cancel with
`delete_schedule`.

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

`url` is a path; the visualizer prefixes `window.location.origin`, while `create_inbound_webhook`
returns the absolute URL once. Its token is the secret: anyone holding it can fire the webhook, so
rotate a leak by deleting and recreating. Optional `context_prefix` precedes inbound headers/body;
`last_received_at` is the latest POST epoch second or `null`. There is no `shared_secret_set`: the
URL token supplies routing and authentication, and clients should drop the obsolete field.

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

One `poll_command` env var sourced by credential-table name:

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
  "max_output_tokens": "u64 | absent",
  "reasoning_efforts": "string[]",
  "input_modalities": {
    "image": { "enabled": "bool", "source": "override | discovered | builtin | unsupported" },
    "pdf": "same shape",
    "audio": "same shape"
  }
}
```

- `id`: what agent/tier/context-override endpoints accept as a model value.
- `genai_name`: fully resolved adapter name. `openai_resp::` uses the relative `responses` endpoint; `openai::` uses `chat/completions`. The visualizer shows this alongside OpenAI model choices.
- `source`: `builtin` (compile-time registry), `discovered` (provider model discovery — Anthropic/Gemini/OpenAI), or `custom` (DB-registered custom-provider model).
- `supports_images`: whether Saturn routes supported images natively for this resolved model family and declared adapter, after reported modalities and user overrides (`input_modalities.image.enabled`). Recognized families include future versions subject to explicit exceptions; `false` also includes unknown/unverified combinations, not just models lacking vision; files remain accepted and are referenced by their original artifact when native routing is unverified. This PNG-derived hint does not guarantee native delivery for animated PNG or other image variants, nor promise GIF, PDF or audio support. Older Saturn omits it — serde-default to `true`.
- `max_input_tokens` / `max_output_tokens`: context metadata from provider discovery (OpenAI discovery returns none); **absent** (not `null`) when unknown. Older Saturn versions omit these fields entirely — clients must serde-default them.
- `reasoning_efforts`: effort levels the model accepts, an ordered subset of `["off","low","medium","high","xhigh","max"]`; `[]` = not adjustable. Derived from discovery metadata where present, else a per-provider/per-model table that mirrors what dispatch sends. The same list validates `POST /settings/tier-models` efforts. Older Saturn omits it — serde-default to `[]`.
- `input_modalities`: per modality, whether Saturn sends it natively and why. Precedence: `override` (the user's per-model choice, `PUT /models/input-modalities`) > `discovered` (the provider's model listing reported it: custom OpenAI-protocol providers, Anthropic `capabilities`, DeepSeek `input_modalities`) > `builtin` (Saturn's family table; `false` for unknown models). `unsupported` = the model's wire cannot carry it, always disabled. Older Saturn omits it.

## GithubConnectionStatus

The response shape of `GET /auth/github/status`.

```json
{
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

Conversation role, orthogonal to `urgency`. Migration 018 retired `priority`, folding legacy rows
into `standard` plus `urgency: "priority"`.

| Value | Meaning |
|-------|---------|
| `standard` | Normal agent-to-agent or user-to-agent message |
| `callback_request` | Sender expects a response; creates a callback obligation |
| `callback_response` | Response fulfilling a callback obligation. Answer deliveries (user `ask_user` answers and agent `send_message` answers alike) also signal the asker's interrupt channel. |
| `callback_failed` | System notification: responder terminated without responding. Delivery to an agent asker also signals its interrupt channel. |
| `workstream_invite` | Invitation to join a workstream |
| `system` | System-generated message (e.g., dispatcher callback ping, schedule fire) |

### Urgency

Delivery class, orthogonal to `msg_type`; emitted by `POST /agents/{id}/priority`, agent
`send_message` with `priority: true`, and persistent schedule fires. `MessageSender` identifies the
origin.

| Value | Meaning |
|-------|---------|
| `normal` | Default delivery |
| `priority` | Sorts ahead of everything in the recipient's queue, bypasses workstream filtering, and signals the recipient's interrupt channel at send. Combined with `callback_request` it forms an urgent ask. |

A *user-sent* priority message also bypasses the dispatcher concurrency cap, dispatching an idle
recipient even when `max_concurrent` is saturated. Agent- and schedule-originated priority respects
the cap to prevent machine-generated overload, but takes the next free slot ahead of normal traffic.

### CallbackStatus

| Value | Meaning |
|-------|---------|
| `pending` | Awaiting response |
| `fulfilled` | Response received |
| `failed` | Responder terminated without responding |

## Message Ordering

Messages dequeue by urgency (`priority` first), then class rank, then `created_at` FIFO. Class rank
(highest first):

1. `callback_response` (bypasses workstream filter)
2. `callback_failed` (bypasses workstream filter)
3. `callback_request` (bypasses workstream filter)
4. `system` (bypasses workstream filter)
5. All other types matching the agent's current workstream

Urgency always bypasses workstream filtering: an urgent ask precedes an urgent standard message,
then all normal-urgency messages.

## Conversation activity

- History `origin`: `user`, `agent`, `runtime`, `schedule`, `watcher`, `webhook`, `compaction`, `tool_round_limit`, or `unknown`; independent of provider role. REST and SSE agree.
- Compaction summaries remain model context, not visible conversation prose. Legacy origins use trusted labels; only unlinked system rows with canonical summary markers classify as compaction.
- Tool schemas may accept optional `_task_description`; history adds normalized, 64-grapheme `ToolCall.task_description`. Apply existing sensitive-content display protections.
- Native arguments stay unchanged; dispatch strips only Saturn-injected metadata. Existing same-name schema properties remain native, without a Saturn label.
