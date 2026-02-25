# AMS Data Models & Conventions

## Conventions

- **Base URL**: `/api/v1`
- **Body size limit**: 1MB (1,048,576 bytes)
- **Content-Type**: `application/json` for all request/response bodies
- **Timestamps**: Unix epoch seconds (`i64`)
- **Optional fields**: `null` in JSON when absent
- **Enums**: serialized as snake_case strings
- **CORS**: allowed from `http://localhost` and `http://127.0.0.1` (any port)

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
| `db_error` | Internal database error (500) |
| `not_found` | Resource does not exist (404) |
| `invalid_status` | Invalid query parameter value (400) |
| `agent_terminated` | Cannot operate on terminated agent (409) |
| `already_terminated` | Agent already terminated (409) |
| `forbidden` | Operation not permitted (403) |
| `wrong_agent` | Resource belongs to a different agent (403) |
| `already_processed` | Message already processed, cannot modify (409) |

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
  "created_at": "i64"
}
```

- `role`: optional tag for discovery via `search_agents` (e.g. `"root"`, `"researcher"`)
- `workstream`: if set, agent only processes messages tagged with this workstream
- `parent_id`: UUID of the agent that spawned this one; `null` for the root agent

## Message

```json
{
  "id": "string (UUID)",
  "from_agent": "string | null",
  "to_agent": "string",
  "msg_type": "MessageType",
  "workstream": "string | null",
  "payload": "string",
  "callback_id": "string | null",
  "processed": "bool",
  "created_at": "i64"
}
```

- `from_agent`: `null` = from user, `"system"` = dispatcher ping, UUID = from another agent
- `workstream`: tag for workstream filtering; messages without matching workstream are invisible to agents in a workstream
- `callback_id`: links callback_response/callback_failed messages back to the original callback_request
- `processed`: `true` once the executor has finished processing this message

## Callback

```json
{
  "id": "string (UUID)",
  "from_agent": "string",
  "to_agent": "string",
  "status": "CallbackStatus",
  "created_at": "i64"
}
```

- `from_agent`: the agent waiting for a response
- `to_agent`: the agent that must respond
- Agents with pending obligations (`to_agent`) cannot be auto-terminated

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
4. All other types matching the agent's current workstream

Within each priority level: FIFO by `created_at`.
