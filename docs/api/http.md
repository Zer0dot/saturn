# AMS HTTP API Reference

All endpoints prefixed with `/api/v1`. See [models.md](models.md) for data schemas, enums, and error format.

**All endpoints except `POST /login` require a valid session cookie (`ams_session`).** Without it, requests return `401 Unauthorized` with `code: "unauthorized"`. See [models.md → Authentication](models.md#authentication) for client integration details (cookies, CORS credentials, EventSource).

## Auth

| Method | Path | Description |
|--------|------|-------------|
| POST | /login | Create or look up a user by display name and start a session |
| POST | /logout | End the current session |
| GET | /me | Return the currently logged-in user |
| GET | /users | List all users that have ever logged in |

### POST /login

**Public** (no session required). Creates the user if no user with that display name exists, otherwise returns the existing one. Always sets the session cookie on success.

**Request:**
```json
{ "display_name": "alice" }
```

- `display_name` is trimmed before validation
- Must be non-empty after trim and ≤ 64 characters
- Display names are unique per AMS instance — repeated logins with the same name return the same `User`

**Response:** `User` (200), with `Set-Cookie: ams_session=...; HttpOnly; SameSite=Lax; Path=/`

**Status:** 200, 400 (`invalid_display_name`), 500

---

### POST /logout

Clears the session cookie. Requires a valid session.

**Response:** `{ "ok": true }` (200), with a removal `Set-Cookie` header

**Status:** 200, 401 (`unauthorized`)

---

### GET /me

Returns the currently authenticated user.

**Response:** `User` (200)

**Status:** 200, 401 (`unauthorized`)

---

### GET /users

Returns all users that have ever logged in to this AMS instance, ordered by `created_at` ascending. Used by the visualizer to resolve sender display names in message history.

**Response:** `User[]` (200)

**Status:** 200, 401 (`unauthorized`), 500

---

## Agents

| Method | Path | Description |
|--------|------|-------------|
| GET | /agents | List agents with optional filters |
| POST | /agents | Create a new agent |
| GET | /agents/{id} | Get single agent |
| PUT | /agents/{id} | Update agent fields |
| POST | /agents/{id}/terminate | Terminate agent |

### GET /agents

**Query params:**
- `status` (optional): filter by AgentStatus (`idle`, `executing`, `terminated`)
- `include_terminated` (optional, bool, default `false`): include terminated agents

**Response:** `Agent[]`

**Status:** 200, 400 (`invalid_status`), 500

---

### POST /agents

Create a new agent via the API. Agents created this way have no parent and default to immortal (never auto-terminate).

**Request:**
```json
{
  "title": "string",
  "role": "string",                // optional
  "idle_timeout_secs": 0,          // optional, default 0 (immortal)
  "system_prompt": "string",       // optional, per-agent system prompt addendum
  "model": "string"                // optional, raw model string (e.g., "claude-opus-4-6")
}
```

**Response:** `Agent` (201)

**Status:** 201, 500

**Behavior:** Creates an idle agent with `parent_id: null`. Emits `agent.spawned` SSE event. If `idle_timeout_secs` is omitted, defaults to `0` (immortal). If `model` is omitted, the agent uses the default tier model. The agent is immediately available for messages and effect connections.

---

### GET /agents/{id}

**Response:** `Agent`

**Status:** 200, 404 (`not_found`), 500

---

### PUT /agents/{id}

Update an agent's mutable fields. Partial update — only provided fields are changed.

**Request:**
```json
{
  "title": "string",               // optional
  "role": "string",                // optional
  "idle_timeout_secs": 0,          // optional
  "system_prompt": "string",       // optional
  "model": "string"                // optional, raw model string
}
```

**Response:** `Agent`

**Status:** 200, 404 (`not_found`), 409 (`agent_terminated`), 500

**Behavior:** Rejects updates to terminated agents. The `system_prompt` field is appended to the agent's system prompt (after the global addendum) at the start of each turn.

---

### POST /agents/{id}/terminate

Terminates the agent and fails any pending callback obligations it holds.

**Response:**
```json
{
  "terminated": true,
  "obligations_failed": 0
}
```

**Status:** 200, 404 (`not_found`), 409 (`already_terminated`), 500

**Behavior:** Emits `agent.terminated` SSE event. Any pending callback obligations (where this agent is `to_agent`) are failed, sending `callback_failed` messages to the waiting agents. Any pending user-facing callbacks (from `ask_user`) are also cancelled.

---

## Messages

| Method | Path | Description |
|--------|------|-------------|
| GET | /agents/{id}/inbox | Get agent's inbox |
| POST | /agents/{id}/inbox | Send standard message |
| GET | /agents/{id}/outbox | Get agent's sent messages |
| POST | /agents/{id}/priority | Send priority message (interrupts agent) |
| DELETE | /agents/{id}/inbox/{msg_id} | Delete unprocessed message |

### GET /agents/{id}/inbox

**Query params:**
- `include_processed` (optional, bool, default `false`)

**Response:** `Message[]`

**Status:** 200, 404 (`not_found`), 500

---

### POST /agents/{id}/inbox

**Request:**
```json
{
  "payload": "string",
  "attachments": ["string"],    // optional, file paths from POST /files
  "callback_id": "string"       // optional, fulfills an ask_user callback
}
```

- `attachments` (optional): ordered array of file paths. All paths must exist and be within the uploads directory. Use `[attachment:N]` markers in `payload` to control where attachments are interleaved with text (1-indexed). If no markers, attachments are appended after text.
- `callback_id` (optional): if provided, fulfills the specified `ask_user` callback. The callback must be user-facing (`to_agent: null`), pending, and belong to this agent. The message is created as `callback_response` type instead of `standard`.

**Response:** `Message` (201)

**Status:** 201, 400 (`invalid_attachment`, `invalid_callback`, `wrong_agent`), 403 (`wrong_user`), 404 (`not_found`, `callback_not_found`), 409 (`agent_terminated`, `callback_already_resolved`), 500

**Behavior:** Without `callback_id`: creates a `standard` type message with `sender: {kind: "user", id: "<current_user_id>"}`. With `callback_id`: validates and fulfills the callback, creates a `callback_response` message. If the callback has a `target_user_id`, only that user can fulfill it (others get 403 `wrong_user`). In both cases, emits `message.sent` with the authenticated user's `MessageSender`. Attachment paths are validated against the uploads directory.

---

### GET /agents/{id}/outbox

**Query params:**
- `limit` (optional, i64, default `50`)
- `offset` (optional, i64, default `0`)

**Response:** `Message[]`

**Status:** 200, 404 (`not_found`), 500

---

### POST /agents/{id}/priority

**Request:**
```json
{
  "payload": "string",
  "attachments": ["string"],    // optional, file paths from POST /files
  "callback_id": "string"       // optional, fulfills an ask_user callback
}
```

- `attachments` (optional): same semantics as POST inbox (see above).
- `callback_id` (optional): same semantics as POST inbox — fulfills an `ask_user` callback, creating a `callback_response` message instead of `user_priority`.

**Response:** `Message` (201)

**Status:** 201, 400 (`invalid_attachment`, `invalid_callback`, `wrong_agent`), 403 (`wrong_user`), 404 (`not_found`, `callback_not_found`), 409 (`agent_terminated`, `callback_already_resolved`), 500

**Behavior:** Without `callback_id`: creates a `user_priority` type message and signals the agent's interrupt channel. With `callback_id`: validates and fulfills the callback, creates a `callback_response` message. If the callback has a `target_user_id`, only that user can fulfill it (others get 403 `wrong_user`). In both cases, emits `message.sent` with the authenticated user's `MessageSender`.

---

### DELETE /agents/{id}/inbox/{msg_id}

Deletes an unprocessed message from the agent's inbox.

**Response:**
```json
{
  "deleted": true
}
```

**Status:** 200, 403 (`wrong_agent`), 404 (`not_found`), 409 (`already_processed`), 500

**Behavior:** If the deleted message was a `callback_request`, the associated callback is failed and a `callback_failed` message is sent to the waiting agent.

---

## Callbacks

| Method | Path | Description |
|--------|------|-------------|
| GET | /agents/{id}/callbacks | Get agent's callback state |
| GET | /callbacks/pending | Get pending user-facing callbacks for the current user |

### GET /agents/{id}/callbacks

**Response:**
```json
{
  "obligations": "Callback[]",
  "awaiting": "Callback[]"
}
```

- `obligations`: callbacks this agent must fulfill (it is the `to_agent`)
- `awaiting`: callbacks this agent is waiting for (it is the `from_agent`)

**Status:** 200, 404 (`not_found`), 500

---

### GET /callbacks/pending

Returns all pending user-facing callbacks (`to_agent` is null) that the current user can answer: untargeted callbacks (any user) plus callbacks specifically targeted at this user. Excludes callbacks targeted at other users.

Used by the visualizer to prepopulate `ask_user` questions on login (since SSE events are ephemeral and missed if the user wasn't connected).

**Response:** `Callback[]`

Each callback includes `question` (the question text) and `options` (array of choices, or `null` for free-form). The `from_agent` field is the agent that asked the question.

**Status:** 200, 401 (`unauthorized`), 500

---

## Workstreams

| Method | Path | Description |
|--------|------|-------------|
| GET | /workstreams | List active workstreams |
| GET | /workstreams/{id}/agents | Get agents in a workstream |

### GET /workstreams

**Response:**
```json
[
  {
    "id": "string",
    "agent_count": 0
  }
]
```

**Status:** 200, 500

---

### GET /workstreams/{id}/agents

**Response:** `Agent[]`

**Status:** 200, 500

---

## Graph

| Method | Path | Description |
|--------|------|-------------|
| GET | /graph | Get agent graph with message edges |

### GET /graph

**Response:**
```json
{
  "nodes": [
    {
      "id": "string",
      "title": "string",
      "role": "string | null",
      "status": "AgentStatus",
      "workstream": "string | null",
      "parent_id": "string | null"
    }
  ],
  "edges": [
    {
      "from": "string",
      "to": "string",
      "message_count": 0,
      "last_message_at": 0
    }
  ]
}
```

- `nodes`: all non-terminated agents
- `edges`: message flow aggregated by sender and recipient. The `from` field is:
  - An agent UUID for agent senders
  - `"user:<user_id>"` for user senders
  - `"system"` for system-generated messages

**Status:** 200, 500

---

## History

| Method | Path | Description |
|--------|------|-------------|
| GET | /agents/{id}/history | Get agent's conversation history |

### GET /agents/{id}/history

**Query params:**
- `limit` (optional, i64, default `200`)
- `offset` (optional, i64, default `0`)

**Response:** Array of ChatMessage JSON objects stored in the agent's history. Each entry has:
```json
{
  "role": "system | user | assistant | tool",
  "content": "string | ContentPart[]",
  "created_at": 0,
  "from": "system | self | user:<user_id>:<display_name> | <agent_id>:<title>"
}
```

- `from`: identifies the source — `"user:<id>:<name>"` for human messages (e.g. `"user:abc123:Alice"`), `"system"` for system-generated messages, `"self"` for the agent's own responses/tool results, or `"<agent_id>:<title>"` for messages from other agents.

Content can be a plain string or an array of structured parts (text, tool_call, tool_response). Binary content (images, PDFs) is never stored in history — it is replaced with `[File: filename (mime/type)]` text placeholders at storage time. Use `GET /files/{filename}` to retrieve the actual file. The `created_at` and `from` fields are added at storage time.

**Status:** 200, 404 (`not_found`), 500

---

## Settings

| Method | Path | Description |
|--------|------|-------------|
| GET | /settings/system-prompt | Get global system prompt addendum |
| PUT | /settings/system-prompt | Set global system prompt addendum |

### GET /settings/system-prompt

**Response:**
```json
{
  "value": "string | null"
}
```

**Status:** 200, 500

---

### PUT /settings/system-prompt

**Request:**
```json
{
  "value": "string"
}
```

**Response:**
```json
{
  "ok": true
}
```

**Status:** 200, 500

**Behavior:** The addendum is appended to every agent's system prompt at the start of each turn. Read fresh from DB each time — changes take effect on the next message any agent processes.

---

## Files

| Method | Path | Description |
|--------|------|-------------|
| POST | /files | Upload a file |
| GET | /files/{filename} | Serve an uploaded file |

### POST /files

Upload a file via multipart/form-data. Files are stored locally and can be referenced in messages by path.

**Content-Type:** `multipart/form-data`

**Form field:** `file` — the file to upload (max 10MB by default)

**Response (201):**
```json
{
  "path": "data/uploads/a1b2c3d4e5f67890.png",
  "size_bytes": 204800,
  "mime_type": "image/png"
}
```

**Status:** 201, 400 (`no_file`, `multipart_error`, `read_error`), 403 (`uploads_disabled`), 413 (`file_too_large`), 500

**Behavior:** Stores the file at `{uploads.dir}/{sha256_prefix}.{ext}` using a content-addressed filename (first 16 hex chars of SHA-256). Uploading identical content returns the same path without writing a new file. The returned `path` should be passed in the `attachments` array when sending messages. The executor resolves attachments to binary content (images) or inline text at processing time. Use `[attachment:N]` markers in the payload to control interleaving.

---

### GET /files/{filename}

Serve an uploaded file by filename. The filename is the content-addressed SHA-256 hash prefix assigned during upload (e.g. `a1b2c3d4e5f67890.png`).

**Response:** Raw file bytes with appropriate `Content-Type` and `Cache-Control: public, max-age=86400` headers.

**Status:** 200, 403 (`access_denied` — path traversal attempt), 404 (`not_found`), 500

**Behavior:** Resolves the filename within the configured uploads directory. Path traversal attempts (e.g. `../secret.txt`) are rejected. MIME type is detected from the file extension.

**Usage:** History entries and SSE events contain `[File: filename (mime/type)]` placeholders where binary content was stripped. Extract the filename from the placeholder to construct the URL: `GET /api/v1/files/{filename}`.

---

## Effects

| Method | Path | Description |
|--------|------|-------------|
| POST | /effects | Create effect node |
| GET | /effects | List all effect nodes |
| GET | /effects/{id} | Get single effect node |
| PUT | /effects/{id} | Update effect node |
| DELETE | /effects/{id} | Delete effect node |
| GET | /effects/{id}/agents | List agents connected to this effect |

### POST /effects

**Request:**
```json
{
  "node_type": "http",
  "title": "string",
  "config": { },
  "discoverable": true             // optional, default true
}
```

**Response:** `EffectNode` (201)

**Status:** 201, 400 (`invalid_tool_name`), 500

**Behavior:** Creates an effect node with the given config. If `discoverable` is `false`, the effect is hidden from the `search_effects` agent tool. Emits `effect.created` SSE event. The node is inert until connected to an agent via `POST /agents/{id}/effects`.

---

### GET /effects

**Response:** `EffectNode[]`

**Status:** 200, 500

---

### GET /effects/{id}

**Response:** `EffectNode`

**Status:** 200, 404 (`not_found`), 500

---

### PUT /effects/{id}

**Request:**
```json
{
  "title": "string",              // optional
  "config": { },                   // optional
  "discoverable": true             // optional
}
```

**Response:** `EffectNode`

**Status:** 200, 400 (`invalid_tool_name`), 404 (`not_found`), 500

**Behavior:** Partial update — only provided fields are changed. Emits `effect.updated` SSE event. Config changes take effect on the next agent turn (tool definitions are resolved at turn start).

---

### DELETE /effects/{id}

**Response:**
```json
{
  "deleted": true
}
```

**Status:** 200, 404 (`not_found`), 500

**Behavior:** Deletes the effect node and all agent connections to it. Emits `effect.deleted` SSE event.

---

### GET /effects/{id}/agents

**Response:** `Agent[]` — agents connected to this effect node.

**Status:** 200, 500

---

## Agent Effects (Connections)

| Method | Path | Description |
|--------|------|-------------|
| POST | /agents/{id}/effects | Connect agent to effect node |
| GET | /agents/{id}/effects | List agent's connected effect nodes |
| DELETE | /agents/{id}/effects/{effect_id} | Disconnect agent from effect |

### POST /agents/{id}/effects

**Request:**
```json
{
  "effect_id": "string"
}
```

**Response:** `AgentEffect` (201)

**Status:** 201, 400 (`missing_tool_name`, `tool_name_collision`), 404 (`not_found`), 409 (`agent_terminated`), 500

**Behavior:** Connects the agent to the effect node. The effect's tool is injected into the agent's tool set on the next turn. Validates that the effect config has a `tool_name` and that it doesn't collide with a built-in tool or an existing effect on the same agent. Emits `agent.effect_connected` SSE event.

---

### GET /agents/{id}/effects

**Response:** `EffectNode[]` — effect nodes connected to this agent.

**Status:** 200, 404 (`not_found`), 500

---

### DELETE /agents/{id}/effects/{effect_id}

**Response:**
```json
{
  "disconnected": true
}
```

**Status:** 200, 404 (`not_found`), 500

**Behavior:** Removes the connection. The tool is removed from the agent's tool set on the next turn. Emits `agent.effect_disconnected` SSE event.

---

## Events

| Method | Path | Description |
|--------|------|-------------|
| GET | /events | Server-Sent Events stream |

### GET /events

See [sse.md](sse.md) for the full event reference.

**Response:** `text/event-stream` (Server-Sent Events)

**Behavior:** Long-lived connection. Sends keepalive comments. Subscribers that fall behind the buffer (4096 events) receive a lagged error and may miss events.
