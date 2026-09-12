# Saturn Server-Sent Events Reference

## Connection

**Endpoint:** `GET /api/v1/events`
**Content-Type:** `text/event-stream`
**Buffer:** 4096 events. Subscribers that fall behind are dropped.
**Keepalive:** periodic `:keepalive` comments.

**Authentication:** Requires a valid session cookie. Browsers must construct `EventSource` with `withCredentials: true`, otherwise the cookie is not sent and the request is rejected with `401 Unauthorized`.

```ts
const events = new EventSource('/api/v1/events', { withCredentials: true });
```

The visualizer must be served from `http://localhost` or `http://127.0.0.1` (any port) for CORS to allow credentialed requests.

## Event Format

```
event: <event_name>
data: <json>

```

The JSON payload always includes a `type` field (snake_case version of the event variant).

## Event Summary

| Event | Key Fields | Trigger |
|-------|------------|---------|
| `agent.spawned` | id, parent_id, title, role, ephemeral_parent_id, avatar_path | Agent created (root init or spawn_agent tool). `ephemeral_parent_id` is set on ephemeral forks created via `ask_agent` / `POST /agents/{id}/ask` — visualizer renders these as orbital satellites of that target. `avatar_path` is non-null only when the spawn carries an avatar (duplicate/continue). |
| `agent.terminated` | id, reason | Agent terminated (auto-expiry or API terminate) |
| `agent.restored` | id, title, role, avatar_path | Terminated persistent agent brought back to idle via `POST /agents/{id}/restore` |
| `agent.status_changed` | id, status | Agent transitions: idle/executing/reconnecting/errored/terminated |
| `agent.errored` | id, error_message | LLM call failed; agent halted into errored state |
| `agent.provider_error` | id, detail, retrying | A provider call failed. `retrying: true` means the executor is re-issuing it and the agent is **not** halted — it fires once per reconnecting episode (the episode's first failure; `detail` is that first error), not per attempt, and re-arms only after the stream shows real progress. `retrying: false` means this error ended the turn and carries the final error (paired with `agent.errored` when the turn halts the agent). Surface it directly: a retried failure otherwise shows only as a brief flip through `reconnecting`. The same text is also appended as a `"system"` history row. |
| `agent.workstream_entered` | id, workstream | Agent joins workstream |
| `agent.workstream_exited` | id, workstream | Agent leaves workstream (tool or auto-dissolve) |
| `message.sent` | id, sender, to, msg_type, payload, created_at, workstream, attachments | Message created (any source) |
| `message.processed` | id, agent_id | Executor finished processing message |
| `callback.created` | id, from, to | Callback obligation created |
| `callback.fulfilled` | id | Callback response received |
| `callback.failed` | id, reason | Responder terminated or message deleted |
| `agent.history_updated` | agent_id, entry | New entry appended to agent's conversation history |
| `agent.compaction_started` | agent_id, token_count | History compaction beginning |
| `agent.compaction_completed` | agent_id, summary_len | History compaction finished (`summary_len: 0` = attempt made no change) |
| `agent.history_reverted` | agent_id, from_seq, deleted | Conversation rewound: rows `seq >= from_seq` deleted — drop cached history + refetch |
| `agent.compaction_failed` | agent_id, reason | History compaction failed; agent keeps its full history |
| `workstream.dissolved` | workstream | All agents in workstream idle; workstream cleared |
| `message.deleted` | id, agent_id, reason | Inbox message removed (single delete / bulk clear / future cascade) |
| `agent.interrupted` | id, cause | Agent's turn interrupted (priority message / operator stop) |
| `agent.stopped` | id, was_executing | Operator stopped the agent (no termination) |
| `agents.stopped_all` | stopped | Canvas-wide STOP ALL completed |
| `agents.inboxes_cleared` | aggregate counters | Canvas-wide clear-all completed |
| `dispatcher.paused` | paused_since | Operator paused the dispatcher |
| `dispatcher.resumed` | (empty) | Operator resumed the dispatcher |
| `agent.stream_chunk` | agent_id, content | Batched text chunk from streaming LLM response |
| `agent.reasoning_chunk` | agent_id, content | Batched reasoning/thinking chunk from streaming LLM response |
| `agent.stream_end` | agent_id | LLM streaming finished for this turn |
| `agent.ask_user` | agent_id, agent_title, callback_id, question, options, sub_questions, target_user, purpose | Agent is asking the user one or more questions (batched into one callback) |
| `agent.ask_agent` | asker_id, target_id, fork_id, callback_id, question, options | Agent forked another agent via `ask_agent` for an ephemeral one-turn answer |
| `user.ask_agent` | user_id, target_id, fork_id, callback_id, question, options | User forked an agent via `POST /agents/{id}/ask` |
| `schedule.fire_forked` | schedule_id, target_id, fork_id, callback_id, message | Ephemeral schedule fired and forked the target |
| `watcher.fire_forked` | watcher_id, target_id, fork_id, callback_id, message | Ephemeral watcher fired and forked the target |
| `user.callback_fulfilled` | callback_id, user_id, response, options | A user's outbound ask was answered — `response` carries the fork's reply inline |
| `user.callback_failed` | callback_id, user_id, reason | A user's outbound ask failed (responder fork terminated or message deleted before processing) |
| `github.connected` | github_login, by_user_id | The GitHub App got connected (`github_login` carries the installed-on account); tokens now available to agents. `by_user_id` is null when reconcile adopted a GitHub-side install |
| `github.disconnected` | by_user_id | The installation was removed. `by_user_id` is null when reconcile discovered a GitHub-side uninstall |
| `github.app_deprovisioned` | by_user_id | The instance forgot its self-provisioned GitHub App (full reset → not provisioned) |
| `github.app_provisioned` | owner_login, by_user_id | The instance self-provisioned its GitHub App via the manifest flow (`owner_login` = the account it was created under, may be null); refresh the connect panel out of the not-provisioned state |
| `github.pat_updated` | login, by_user_id | A personal access token was saved or replaced (PAT auth now active); `login` = the token owner |
| `github.pat_cleared` | by_user_id | The stored PAT was forgotten; auth falls back to the App |
| `github.auth_mode_changed` | mode, by_user_id | The active GitHub credential flipped (`mode`: `"app"` \| `"pat"`) |
| `integration.created` | id, agent_id, kind, by: { kind: "user"\|"agent", id: "..." } | Integration created via `/agents/{id}/integrations`. `by` carries typed creator provenance. |
| `integration.updated` | id, agent_id, kind, fields_changed, by: { kind: "user"\|"agent", id: "..." } | Integration mutated; lightweight signal — visualizer refetches the affected integration |
| `integration.deleted` | id, agent_id, kind, by: { kind: "user"\|"agent", id: "..." } | Integration removed (row gone). |
| `integration.detached` | id, agent_id, kind, by: { kind: "user"\|"agent", id: "..." } | One agent unhooked from an integration that still exists for other agents. Distinct from `integration.deleted` — the row survives. Emitted by `delete_schedule` when other agents stay attached. |
| `integration.test_failed` | id, agent_id, kind, reason | `/test` endpoint called and the outbound HTTP call failed (non-2xx or transport error) |
| `trigger.fired` | integration_id, agent_id, kind, at, message_preview | A schedule, webhook, or watcher fired. Live for `kind="schedule"`, `kind="webhook"`, and `kind="watcher"` (watcher fires on non-empty stdout from the `poll_command`). Persistent fires queue a message into the agent's inbox and `agent_id` names the recipient (first recipient when multiple agents are attached); ephemeral schedule/watcher fires deliver to a spawned fork and `agent_id` names the fork. Per-recipient detail is in the accompanying `message.sent` events. |
| `skill.created` | agent_id, skill_name | Skill created. `agent_id` is null for operator/REST creation (`POST /skills` / `POST /skills/import`); it carries the authoring agent's id when an agent uses the `create_skill` tool. |
| `skill.updated` | agent_id, skill_name | Skill body/frontmatter updated via `PUT /skills/{name}` (`agent_id` null) or the `update_skill` tool (`agent_id` set). |
| `skill.deleted` | agent_id, skill_name | Skill soft-deleted (directory archived, index row dropped) via `DELETE /skills/{name}` (`agent_id` null) or the `delete_skill` tool (`agent_id` set). |
| `skill.invoked` | caller_id, skill_name, ephemeral, fork_id | A skill was invoked. `caller_id` is the agent id (agent tool) or `"user:<id>"` (REST user invocation). `ephemeral=true` + a `fork_id` for fork modes (isolated/contextual); `ephemeral=false` + null `fork_id` for inline. |
| `skill_scout.ran` | agent_id | A skill scout was dispatched for `agent_id` (a persistent agent) — an ephemeral fork that curates the agent's skill loadout (attach/detach/update, at most one create). Correlate with `skill.created`/`skill.attached`/`skill.detached` carrying the same `agent_id` to read the scout's activity (a scout that changes nothing emits only this event). |
| `skill.attached` | agent_id, skill_name, attached_by | A skill entered `agent_id`'s loadout (prompt-visibility set). `attached_by` is `scout` / `self` / `user`. The agent's SKILLS prompt section reflects it at its next compaction. |
| `skill.detached` | agent_id, skill_name, detached_by | A skill left `agent_id`'s loadout. `detached_by` is `scout` / `self` / `user`. The skill itself still exists (this is not `skill.deleted`). |
| `provider_key.updated` | provider, kind, set_by_user_id | BYOK provider API key set (`kind="set"`) or removed (`kind="removed"`) via `POST/DELETE /provider-keys`. Value NEVER in payload. |
| `host_grant.granted` | agent_id, host | The user approved a `request_private_host` callback, giving that agent reach to a non-public host. Carries the host only — the approved addresses stay out of a payload that fans out to every subscriber. |
| `host_grant.revoked` | agent_id, host | Reach to a private host withdrawn via `DELETE /agents/{id}/host-grants`. Takes effect on the agent's next request; there is no cache to invalidate. |
| `models.updated` | provider | `GET /models` may have shifted — fires alongside `provider_key.updated` on every BYOK set/remove, and (providers `anthropic` / `gemini` / `openai`) after any discovery refresh that changed that provider's model set — background (startup, key POST) or `POST /provider-keys/{provider}/discover`. `provider` names the slot that mutated. Visualizer refetches `/models` (or updates client-side entries with matching `provider`). |
| `settings.tier_models_updated` | tier, model, set_by_user_id | Per-tier model was set (`model` = model string as POSTed) or reverted to `saturn.toml` default (`model = null`) via `POST/DELETE /settings/tier-models`, or re-pointed by the tier self-heal after a provider-key / custom-provider mutation (see http.md). Per-key delta — one event per modified tier. `set_by_user_id` is the acting user for direct POST/DELETE sets, and always `"system"` for heal re-points (clients surface system-attributed changes as a notice). |
| `settings.default_tier_updated` | tier, set_by_user_id | Default-tier selector changed via `POST /settings/models/default`. `tier` is one of `cheap`/`normal`/`powerful`. |
| `settings.reasoning_effort_updated` | value, set_by_user_id | Global default reasoning effort changed via `POST /settings/reasoning-effort`. `value` is one of `off`/`low`/`medium`/`high`. |
| `settings.dispatcher_cap_updated` | value, set_by_user_id | Dispatcher concurrency cap set (POST) or reverted to the `saturn.toml` default (DELETE) via `/settings/dispatcher-cap`. `value` is the post-mutation effective cap either way. |
| `settings.model_context_updated` | model, override, set_by_user_id | Per-model context override set (`override` = stored sparse object) or removed (`override = null`) via `POST/DELETE /settings/model-context`. `model` is the resolved concrete key. Visualizer refetches `GET /settings/model-context`. |
| `web_search.updated` | provider, kind, selected, set_by_user_id | Web-search key set/removed (`kind="key_set"`/`"key_removed"`) or provider selected (`kind="provider_selected"`) via `/web-search`. `selected` = post-mutation effective provider (`null` when none keyed). Value NEVER in payload. |

## Event Details

### agent.spawned

```json
{
  "type": "agent_spawned",
  "id": "uuid",
  "parent_id": "uuid | null",
  "title": "Root",
  "role": "root | null",
  "ephemeral_parent_id": "uuid | null",
  "avatar_path": "/files/… | null"
}
```

`avatar_path` is non-null only when the new agent already has an avatar at spawn time — today that's `POST /agents/{id}/duplicate` and `POST /agents/{id}/continue`, which copy the source's. It rides the event so clients can render the node without a `/graph` round-trip (same rationale as `agent.restored`).

`ephemeral_parent_id` is set when the spawn is an ephemeral fork created via `ask_agent` (agent tool) or `POST /agents/{id}/ask` (user). Its value is the persistent target agent whose history the fork inherited. The visualizer reads this inline (no `/graph` round-trip needed) and renders the fork as an orbital satellite of that target.

For ephemeral forks, `parent_id` mirrors the *target's* `parent_id` (not the asker's) so the fork's system prompt stays byte-identical to the target for prompt-cache stability. The asker is identifiable via the matching `callback.created` or `agent.ask_agent` / `user.ask_agent` event.

### agent.terminated

```json
{
  "type": "agent_terminated",
  "id": "uuid",
  "reason": "expired | forced | ephemeral_completed | ephemeral_setup_failed | ephemeral_llm_error | ephemeral_orphaned | ephemeral_no_answer | orphaned_skill_fork_after_restart"
}
```

- `"expired"`: auto-terminated by dispatcher (idle, no inbox, no callback obligations)
- `"forced"`: terminated via API `POST /agents/{id}/terminate`
- `"ephemeral_completed"`: ephemeral fork auto-terminated after its spawn callback was fulfilled
- `"ephemeral_setup_failed"`: rollback after a failed ephemeral fork setup (`ask_agent`, user-ask, schedule fork)
- `"ephemeral_llm_error"`: fork's turn hit a fatal LLM/provider error — terminated (spawn callback failed) instead of parked in `errored`, which forks can never leave
- `"ephemeral_orphaned"`: boot-time reap of a fork whose auto-termination could no longer fire (errored, spawn callback missing/already resolved, or idle with nothing left to dispatch)
- `"ephemeral_no_answer"`: a fork's turn ended without producing an answer (tool-round cap, aborted compaction, empty completion, operator stop) — the ask fails rather than delivering silence
- `"orphaned_skill_fork_after_restart"`: boot-time reap of a skill fork whose synchronous `use_skill` waiter died with the previous process

Always preceded by `agent.status_changed { status: "terminated" }` so a single event stream carries both the status flip and the lifecycle marker. Persistent clients use the status-change to flip UI off "executing" without waiting for the (more semantically heavy) `agent.terminated` event.

### agent.restored

```json
{
  "type": "agent_restored",
  "id": "uuid",
  "title": "Researcher",
  "role": "researcher | null",
  "avatar_path": "string | null"
}
```

Emitted by `POST /agents/{id}/restore` when a terminated **persistent** agent is
brought back to `idle`. Mirrors `agent.spawned`'s display fields so the
visualizer can re-add the node without a `/graph` round-trip. The restored agent
keeps its id and full conversation history; only its workspace was lost on
termination (it boots with a fresh empty one). Ephemeral forks are never
restored, so this event never carries a fork. Unlike `agent.spawned`, there is
no `parent_id` — a restored agent re-enters standalone and its edges rebuild as
it communicates.

### agent.status_changed

```json
{
  "type": "agent_status_changed",
  "id": "uuid",
  "status": "idle | executing | reconnecting | errored | terminated"
}
```

Emitted when the dispatcher or executor transitions the agent's lifecycle status:
- `"executing"` — dispatcher picked the agent up; about to call LLM. Also re-emitted mid-turn when a `"reconnecting"` agent's stream re-establishes.
- `"reconnecting"` — mid-turn: the LLM call failed on a retryable class (network unreachable, connection cut mid-stream, provider 5xx/429/529) and the executor is retrying with jittered backoff. Connect-phase failures retry indefinitely; failures that may have billed the request are bounded. The agent leaves this state via `"executing"` (stream restored), `"idle"` (turn ended), `"errored"` (retry budget exhausted / fatal), or `"terminated"`. Interrupts (stop, priority, terminate) still land during the backoff wait.
- `"idle"` — turn complete (success path) OR retry endpoint cleared an errored state.
- `"errored"` — turn halted (LLM error, missing provider key, safety refusal, or a compaction failure with the history already past the window); paired with an `agent.errored` event carrying the error message (see below). Persistent agents stay halted until `POST /agents/{id}/retry`; ephemeral forks are immediately terminated instead (reason `"ephemeral_llm_error"`), so on a fork this status is transient.
- `"terminated"` — emitted by `lifecycle::terminate` immediately before `agent.terminated`. Lets clients flip the status pill without inspecting the heavier termination event.

### agent.errored

```json
{
  "type": "agent_errored",
  "id": "uuid",
  "error_message": "LLM error: HttpError { status: 429, ... }"
}
```

Fires alongside `agent.status_changed { status: "errored" }` when the dispatcher catches a halting `ExecutorError`:
- `Llm(_)` — rate limit, 5xx, auth, malformed stream, schema reject — anything `rust-genai` surfaces as an error.
- `MissingProviderKey` — pre-LLM BYOK gate: no key stored for the model's adapter.
- `Refusal` — Anthropic safety classifier declined the request (HTTP 200 success with `stop_reason: "refusal"` and empty content, not a transport error); terminal only after any configured server-side fallback model also declined. `error_message` reads `LLM error: model '<id>' declined the request (safety refusal)`.
- `Compaction` — history compaction failed in a way that repeats identically, so the turn could not be attempted and idling would just re-run it. Preceded by `agent.compaction_failed`. `error_message` reads `LLM error: history compaction failed and cannot self-recover: <reason>`. This is the one halt `POST /agents/{id}/retry` clears by force-truncating history (see `http.md`).

The agent transitions to the `errored` state, its inbox message stays un-processed, and the agent is excluded from future dispatch ticks until `POST /agents/{id}/retry`. Clients use `error_message` to populate an error banner on the agent panel; the message is also persisted to `agents.error_message` and exposed via `GET /agents/{id}` for late SSE subscribers.

Exception — ephemeral forks: a fork is never left in `errored` (it would be an unreapable ghost — retry is rejected for forks). The halt is immediately followed by `callback.failed` (spawn callback), `agent.status_changed { status: "terminated" }`, and `agent.terminated { reason: "ephemeral_llm_error" }` for the same id.

### agent.workstream_entered

```json
{
  "type": "agent_workstream_entered",
  "id": "uuid",
  "workstream": "workstream-id"
}
```

### agent.workstream_exited

```json
{
  "type": "agent_workstream_exited",
  "id": "uuid",
  "workstream": "workstream-id"
}
```

Emitted both when an agent voluntarily exits and when its workstream is auto-dissolved.

### message.sent

```json
{
  "type": "message_sent",
  "id": "uuid",
  "sender": { "kind": "user", "id": "user-uuid" },
  "to": "uuid",
  "msg_type": "standard | callback_request | callback_response | callback_failed | workstream_invite | system",
  "urgency": "normal | priority",
  "payload": "string",
  "created_at": 1708700000,
  "workstream": "string | null",
  "attachments": ["string"]
}
```

- `sender`: typed sender identity — see [models.md → MessageSender](models.md#messagesender)
  - `{"kind": "user", "id": "uuid"}`: message from a logged-in human user
  - `{"kind": "agent", "id": "uuid"}`: message from another agent
  - `{"kind": "system"}`: dispatcher callback ping or system-generated message
- `attachments`: file paths attached to this message (empty array if none)

**Trigger-prefix conventions** (system-sender messages with `msg_type: "system"`):

- `[trigger:schedule:<integration_id>]\n...` — a schedule fired (recurring or one-shot).
- `[trigger:webhook:<integration_id>]\n...` — a webhook receiver delivered an inbound POST.
- `[trigger:watcher:<integration_id>]\n...` — a watcher's `poll_command` fired (exit 0 + non-empty stdout).
- `[watcher-auto-disabled:<integration_id>] ...` — distinct prefix used by the watcher runtime when a watcher hits 20 consecutive errors and gets auto-disabled. Not a trigger; a notification telling the agent to diagnose + re-enable. Distinguished from `[trigger:watcher:...]` so the agent's NORMS reply rule doesn't fire on it.

These prefixes are also a `trigger.fired` SSE event surface (see below) — but the inbox payload is the canonical record; SSE is the live notification.

### message.processed

```json
{
  "type": "message_processed",
  "id": "uuid",
  "agent_id": "uuid"
}
```

### message.deleted

```json
{
  "type": "message_deleted",
  "id": "<msg_uuid>",
  "agent_id": "<agent_uuid>",
  "reason": "user_deleted"
}
```

Emitted when an unprocessed inbox message is removed before the agent processed it. Clients use this to drop the message bubble from the inbox panel without re-polling.

Known `reason` values:

- `"user_deleted"` — operator hit `DELETE /agents/{id}/inbox/{msg_id}`.
- `"cleared"` — operator hit `POST /agents/{id}/inbox/clear`; one event fires per drained row (no separate aggregate event — the response body carries the count).

Treat `reason` as an open enum — future cascade paths (e.g. `schedule_deleted` / `watcher_deleted` when an integration with attached targets is removed) may add values. Cascade `callback.failed` events on the same callback (e.g. `reason: "message_deleted"`) fire alongside `message.deleted` for `callback_request`-typed messages; both shapes use `message_deleted` as the cascade-reason string but the events serve different purposes — `message.deleted` is the row-removal signal, `callback.failed` is the obligation-cancel signal.

### callback.created

```json
{
  "type": "callback_created",
  "id": "uuid",
  "from": "uuid",
  "to": "uuid"
}
```

### callback.fulfilled

```json
{
  "type": "callback_fulfilled",
  "id": "uuid",
  "response": "string",
  "options": ["string", ...]
}
```

Emitted when a pending callback transitions to `fulfilled`. The same shape fires for every asker kind (agent, user, system); the user-asker case ALSO emits a sibling `user.callback_fulfilled` carrying `user_id` so per-user UIs can filter cheaply.

- `response` — the responder's answer payload, identical to the string stored on the callback's `response_payload` column.
- `options` — the original options list from the `ask_user` / `ask_agent` call. Empty array for free-form callbacks.

### callback.failed

```json
{
  "type": "callback_failed",
  "id": "uuid",
  "reason": "string"
}
```

Emitted when a pending callback transitions to `failed`. Known `reason` values:

- `"responder_terminated"` — the agent that owed a response was terminated (via `POST /agents/{id}/terminate` or auto-termination). The asking agent is also sent a `callback_failed` message so its next turn sees the failure inline.
- `"responder_stopped"` — the agent that owed a response was stopped (via `POST /agents/{id}/stop` or `POST /agents/stop-all`). The agent stays alive — only this obligation is failed. The asking agent's inbox receives a cascade `callback_failed` message; user/system askers are notified via SSE only.
- `"asker_terminated"` — the asking agent was terminated before receiving a response. Agent responders get a cascade `callback_failed` inbox message; for `ask_user` questions the question disappears from `GET /callbacks/pending`.
- `"message_deleted"` — a user deleted a pending `callback_request` message from the inbox before it was processed.

Clients should treat `reason` as a hint for UI copy, not a closed set; future reasons may be added.

### agent.history_updated

```json
{
  "type": "agent_history_updated",
  "agent_id": "uuid",
  "entry": {
    "role": "user | assistant | tool",
    "content": "...",
    "created_at": 1708700000,
    "seq": 42,
    "from": "system | self | user:<user_id>:<display_name> | <agent_id>:<title>"
  }
}
```

The `entry` is a serialized ChatMessage with `created_at`, `seq`, and `from` fields added. `seq` is the monotonic per-agent insertion order — the authoritative ordering/dedup key (not dense; never reused, even across compaction and backup/restore) — and `created_at` equals the persisted row's timestamp, so both fields match what `GET /agents/{id}/history` returns for the same row. The `from` field identifies the source: `"user:<id>:<name>"` for human messages (e.g. `"user:abc123:Alice"`), `"system"` for system-generated messages, `"self"` for the agent's own responses/tool results, or `"<agent_id>:<title>"` for messages from other agents. Content can be a string or an array of structured content parts (text, tool_call, tool_response). Binary content (images, PDFs) is replaced with `[File: filename (mime/type)]` text placeholders — base64 data is never broadcast over SSE. Use `GET /api/v1/files/{filename}` to fetch the actual file.

This is the **authoritative** complete message. During streaming turns, `stream_chunk` events provide a real-time preview, but `history_updated` contains the final, complete entry.

### agent.compaction_started

```json
{
  "type": "compaction_started",
  "agent_id": "uuid",
  "token_count": 185000
}
```

### agent.compaction_completed

```json
{
  "type": "compaction_completed",
  "agent_id": "uuid",
  "summary_len": 2400
}
```

### agent.compaction_failed

```json
{
  "type": "compaction_failed",
  "agent_id": "uuid",
  "reason": "model 'claude-fable-5' declined to summarize (safety refusal)"
}
```

Every `compaction_started` is followed by exactly one terminal event — `compaction_completed` (with `summary_len: 0` when the attempt changed nothing) or `compaction_failed`. History is untouched on failure, so clients should clear any in-progress indicator without invalidating cached history. The pair is also emitted when `POST /agents/{id}/retry` force-truncates a compaction-halted agent (`history_rows_dropped > 0`): rows below the truncation marker are gone, so treat `compaction_completed` as the signal to drop cached history in both cases. A pre-turn failure with the prompt already past the model's window is also followed by `agent.errored`; mid-turn and post-turn failures are not.

### agent.history_reverted

```json
{
  "type": "history_reverted",
  "agent_id": "uuid",
  "from_seq": 42,
  "deleted": 7
}
```

Emitted by `POST /agents/{id}/revert` after own history rows with `seq >= from_seq` were deleted. Same client contract as `agent.compaction_completed`: drop cached history and refetch. Preceded by `agent.stopped` (revert always runs the stop path first) and, when the agent was errored, an `agent.status_changed` to `idle`.

### workstream.dissolved

```json
{
  "type": "workstream_dissolved",
  "workstream": "workstream-id"
}
```

Preceded by `agent.workstream_exited` for each agent in the dissolved workstream.

### agent.interrupted

```json
{
  "type": "agent_interrupted",
  "id": "uuid",
  "cause": "priority_message"
}
```

The agent's current execution was interrupted at one of the five executor check points (pre-LLM, stream-connection, per-chunk, reconnect-backoff wait, during tool execution). When interrupted mid-tool, the in-flight tool future is dropped (`kill_on_drop` kills any spawned process; `reqwest` connections close) and a synthetic `tool_result` with `{"interrupted": true, "cause": "..."}` is persisted for the in-flight call and every un-started call in the same round — keeping `tool_use ↔ tool_result` balance for the next prompt. Partial work is saved to history with a `[Turn interrupted ...]` assistant entry whose wording matches `cause`. Known cause values:

- `"priority_message"` — an urgent message (`urgency: "priority"`) landed in the agent's inbox (`POST /agents/{id}/priority`, an agent `send_message` with `priority: true`, or a schedule fire), or a callback answer/failure notice was delivered to it mid-turn. The agent will process the new message next turn.
- `"operator_stop"` — an operator hit Stop via `POST /agents/{id}/stop` or canvas-wide `POST /agents/stop-all`. The current turn ends; the agent stays alive and resumes if there's queued work.

**Only fires for interruptions** — when the agent will run again. **Terminations are silent**: `lifecycle::terminate` halts the in-flight turn without emitting `agent.interrupted` or appending a `[Turn ...]` entry to history. Clients should rely on `agent.terminated` (and the preceding `agent.status_changed { status: "terminated" }`) for teardown notification. Treat the cause field as an open-ended enum — future interruption causes may be added.

### agent.stopped

```json
{
  "type": "agent_stopped",
  "id": "uuid",
  "was_executing": true
}
```

Operator stopped the agent via `POST /agents/{id}/stop` or `POST /agents/stop-all`. `was_executing` is `true` iff the agent was mid-turn (`executing` or `reconnecting`) at stop time — clients use it to predict whether a follow-on `agent.interrupted { cause: "operator_stop" }` will arrive. Per-obligation cascade events (`callback.failed` / `user.callback_failed` with `reason: "responder_stopped"`) fire separately.

### agents.stopped_all

```json
{
  "type": "agents_stopped_all",
  "stopped": 3
}
```

Fired once after `POST /agents/stop-all` completes its fan-out. `stopped` is the number of agents the call actually stopped (excludes already-terminated rows). Per-agent `agent.stopped` events still fire individually.

### agents.inboxes_cleared

```json
{
  "type": "agents_inboxes_cleared",
  "agents_cleared": 5,
  "messages_deleted_total": 27,
  "outbound_callbacks_failed": 3,
  "awaiting_user_callbacks_failed": 1,
  "inbound_callbacks_failed": 12,
  "auto_terminated_forks": 2
}
```

Fired once after `POST /agents/clear-all` completes its two-pass drain. Aggregate counters across the whole canvas. Per-message `message.deleted { reason: "cleared" }` events still fire during the inbox-drain pass. Terminated agents are not counted.

### dispatcher.paused

```json
{
  "type": "dispatcher_paused",
  "paused_since": 1747984000
}
```

Emitted when an operator pauses the dispatcher via `POST /dispatcher/pause`. Fires **only on actual state flip** — repeated pause calls return 200 but don't re-emit. While paused, the dispatcher's per-tick body (scheduler, watcher, auto-terminate, pings, dispatch) is fully skipped. Visualizer typically renders a "PAUSED <duration>" banner using `paused_since`.

### dispatcher.resumed

```json
{
  "type": "dispatcher_resumed"
}
```

Emitted when an operator resumes the dispatcher via `POST /dispatcher/resume`. Fires **only on actual state flip**. Schedules that became due during the pause fire in a single sweep on the next tick (no double-fires).

### agent.stream_chunk

```json
{
  "type": "agent_stream_chunk",
  "agent_id": "uuid",
  "content": "Hello, I'll help you"
}
```

Batched text from a streaming LLM response. Emitted every 4 chunks or 80 bytes (whichever comes first). Multiple `stream_chunk` events fire per LLM call.

### agent.reasoning_chunk

```json
{
  "type": "agent_reasoning_chunk",
  "agent_id": "uuid",
  "content": "The user is asking about"
}
```

Batched reasoning/thinking text from a streaming LLM response. Emitted every 4 chunks or 80 bytes (whichever comes first), same batching as `stream_chunk` but on a separate channel so clients can render live thinking distinctly from the answer. Finalized reasoning lands in history as a `ReasoningContent` part on `agent.history_updated`.

### agent.stream_end

```json
{
  "type": "agent_stream_end",
  "agent_id": "uuid"
}
```

Signals the LLM stream has finished. An `agent.history_updated` event with the complete message follows shortly after.

### agent.ask_user

```json
{
  "type": "agent_ask_user",
  "agent_id": "uuid",
  "agent_title": "Research Agent",
  "callback_id": "uuid",
  "question": "Which database should we use?",
  "options": ["PostgreSQL", "SQLite", "MongoDB"],
  "sub_questions": [],
  "target_user": "user-uuid | null",
  "purpose": "string | null"
}
```

An agent is asking the human user one or more questions via the `ask_user` tool. **One `ask_user` call emits exactly ONE event and creates ONE callback**, regardless of how many questions it carries — the user answers them all at once and the agent receives a single combined `callback_response`.

- **Single question** (the common case): `question`/`options` carry it and `sub_questions` is empty (or absent). The `options` array may be empty for free-form questions.
- **Batched** (2+ questions in one call): `sub_questions` is a non-empty array of `{"question", "options"}` objects (one per question, in order); `question` is `""` and top-level `options` is empty. Render all sub-questions as ONE grouped form and submit a single combined answer (see below). Each sub-question carries its own `options` (empty for free-form). Batched asks never carry a credential `purpose`.

To answer a **batch**, send the combined answer as a JSON array of `{"question", "answer"}` objects (one per sub-question, in order) in the message `payload`, with `callback_id` set — the server frames it into one `callback_response` pairing each question to its answer. To answer a **single** ask, send the plain answer text as before.

- `target_user`: if set, only this user (by ID) can answer. Canvas-wide SSE subscribers still receive the event, so visualizers must ignore it for other users rather than showing an unanswerable ask indicator. If `null`, any user can answer. Note: agents pass a display name to the `ask_user` tool's `target_user` param; the server resolves it to a user ID before storing and emitting.
- `purpose`: server-side intent hint. `null` for plain `ask_user` (the common case). For credential-collection callbacks one of `"integration_credential"`, `"mcp_credential"`, `"watcher_credential"`. Visualizers should treat any non-null value ending in `_credential` as a credential ask (masked input + lock affordance); fall back to plain text input for `null` or unknown values. The wire shape is a free-form string so future credential subtypes appear as new string values without a protocol bump.

To respond, send a message via `POST /agents/{agent_id}/inbox` (or `/priority`) with `callback_id` set. This fulfills the callback and delivers the answer as a `callback_response` message. The agent continues working while waiting — it is not blocked.

**Credential-collection variants.** Some `ask_user` callbacks carry a `purpose` server-side that triggers special handling on answer:

- **`integration_credential`**: emitted by `create_http_integration`. The user's answer is encrypted at rest and linked to the integration's `credential_id`. The agent's history shows `Answer: [credential supplied; Saturn will substitute at request time]` rather than the plaintext.
- **`mcp_credential`**: emitted by `create_mcp_integration` — one event per env var the MCP server needs (`SLACK_BOT_TOKEN`, `SLACK_TEAM_ID`, etc.). Answers are encrypted under the deterministic name `mcp:{integration_id}:{env_var}`. When the *last* `mcp_credential` callback for an integration is fulfilled, Saturn spawns the MCP server and flips its `config.status` from `pending_credentials` to `connected` (or `error`). The agent's history shows `Answer: [credential supplied; Saturn will inject into the MCP server's env at spawn time]`.
- **`watcher_credential`**: emitted by `create_watcher` (and by `install_common_integration`'s watcher half for catalog entries that bundle a watcher). One event per credential the watcher's `poll_command` needs. Answers are encrypted under `watcher:{integration_id}:{env_var}`. The agent's history shows `Answer: [credential supplied; Saturn will inject into the watcher's poll_command env at poll time]`.

Visualizers may use `purpose` to render credential asks with a lock affordance + masked input (`<input type="password">` or equivalent). Encryption-at-rest is server-side and happens regardless of how the visualizer renders the input — `purpose` is a UX hint, not a security control. The same `purpose` field is mirrored on the `Callback` shape returned from `GET /callbacks/pending` so a user logging in mid-flow gets the same hint via REST bootstrap.

### agent.ask_agent

```json
{
  "type": "agent_ask_agent",
  "asker_id": "uuid",
  "target_id": "uuid",
  "fork_id": "uuid",
  "callback_id": "uuid",
  "question": "what's in the README?",
  "options": []
}
```

An agent forked another agent for a one-turn answer via the `ask_agent` tool. The fork inherits the target's history virtually (up to a snapshot rowid), answers with its turn output, and auto-terminates. Multiple parallel asks to the same target run as concurrent forks.

Visualizer guidance: render the fork (`fork_id`) as a dashed/translucent orbital satellite of `target_id`, plus a transient dotted "asked" edge from `asker_id` → `target_id` (NOT to the fork). Both fade on the matching `callback.fulfilled` / `callback.failed` + `agent.terminated`.

### user.ask_agent

```json
{
  "type": "user_ask_agent",
  "user_id": "uuid",
  "target_id": "uuid",
  "fork_id": "uuid",
  "callback_id": "uuid",
  "question": "what's the weather?",
  "options": ["sunny", "cloudy", "rainy"]
}
```

User-as-asker mirror of `agent.ask_agent`. Emitted on `POST /agents/{id}/ask`. The visualizer renders the same orbital satellite, but the dotted "asked" edge originates at the user node rather than an agent. `user_id` lets clients filter for their own asks (forward-compatible with per-user SSE gating).

### schedule.fire_forked

```json
{
  "type": "schedule_fire_forked",
  "schedule_id": "uuid",
  "target_id": "uuid",
  "fork_id": "uuid",
  "callback_id": "uuid",
  "message": "weekly report"
}
```

Schedule-as-asker mirror of `agent.ask_agent` / `user.ask_agent`. Emitted when an ephemeral schedule fires (`ephemeral: true`, default) and spawns a fork against the persistent target. The visualizer renders the same orbital satellite; the "asked" edge originates from the schedule integration node (or its visual representative on the canvas) rather than an agent or user. The eventual `callback.fulfilled` carries the fork's response payload, keyed by `callback_id` — so the "Asked" tab on the target's panel can agglomerate agent-asked, user-asked, and schedule-fired forks in one list.

The persistent path (`ephemeral: false`) emits the existing `trigger.fired` + `message.sent` events instead; no fork is created.

### watcher.fire_forked

```json
{
  "type": "watcher_fire_forked",
  "watcher_id": "uuid",
  "target_id": "uuid",
  "fork_id": "uuid",
  "callback_id": "uuid",
  "message": "New Telegram message: ..."
}
```

Watcher-fire mirror of `schedule.fire_forked`, emitted when an ephemeral watcher fire (`persistent: false`, the default) spawns a fork against the target. `message` is the rendered `on_fire_message` body (placeholders substituted, no trigger prefix). Same fork lifecycle and "Asked"-tab agglomeration as schedule forks; the accompanying `trigger.fired` names the fork in `agent_id`.

The persistent path (`persistent: true`) delivers a system message into the target's inbox and emits `trigger.fired` + `message.sent` instead; no fork is created.

### user.callback_fulfilled

```json
{
  "type": "user_callback_fulfilled",
  "callback_id": "uuid",
  "user_id": "uuid",
  "response": "The README describes...",
  "options": ["sunny", "cloudy", "rainy"]
}
```

A user's outbound ask was answered. `response` carries the fork's reply inline so the UI can render the answer without a follow-up fetch. Also persisted on `callbacks.response_payload` and surfaced via `GET /callbacks/asked` for users who reconnect after the event fired. `options` echoes the original options array (for UIs that render constrained choices).

### user.callback_failed

```json
{
  "type": "user_callback_failed",
  "callback_id": "uuid",
  "user_id": "uuid",
  "reason": "responder_terminated"
}
```

A user's outbound ask failed before being answered. Reasons:
- `"responder_terminated"`: the fork (or any agent in its cascade chain) was terminated before fulfilling.
- `"Message deleted before processing"`: the queued question message was deleted before the fork picked it up.

### github.connected

```json
{
  "type": "github_connected",
  "github_login": "acme-org",
  "by_user_id": "user-uuid"
}
```

`github_login` carries the installed-on account (the wire field name is retained for back-compat). Emitted after a successful `GET /auth/github/callback`, `POST /auth/github/installation`, or when status reconciliation adopts an installation made on GitHub directly — in that last case `by_user_id` is `null` (no acting Saturn user). Fires once, for all canvas subscribers — any logged-in user watching the SSE stream sees it. The visualizer should:

1. Refresh GitHub status (`GET /auth/github/status`) for the full installation info (bot_login, repository_selection, connected_by)
2. Show a toast to the installing user ("GitHub connected as @acme-org") and a subtler one to others ("Alice connected GitHub as @acme-org")
3. Flip any "Connect GitHub" buttons to "Disconnect" / show the connected account

Agents pick up a freshly minted token on their next bash-tool invocation — this event is purely for UI purposes on the visualizer side.

### github.disconnected

```json
{
  "type": "github_disconnected",
  "by_user_id": "user-uuid"
}
```

Emitted after a successful `POST /auth/github/disconnect`, or with `by_user_id: null` when status reconciliation finds the installation gone on GitHub (uninstalled there). Visualizer should flip UI back to disconnected state. Already-running bash commands that captured `GH_TOKEN` complete normally — Saturn does not interrupt them.

### github.app_provisioned

```json
{
  "type": "github_app_provisioned",
  "owner_login": "acme-org",
  "by_user_id": "user-uuid"
}
```

Emitted after the manifest flow stores a self-provisioned GitHub App (`GET /auth/github/app/callback`). `owner_login` is the account the App was created under (null if GitHub didn't return one). The App is provisioned but not yet installed — the visualizer should advance the connect panel from "not provisioned" to "install on repos".

### github.app_deprovisioned

```json
{
  "type": "github_app_deprovisioned",
  "by_user_id": "user-uuid"
}
```

Emitted after `POST /auth/github/app/deprovision` forgets a self-provisioned App (full reset — drops the stored key + installation). The visualizer should drop the connect panel back to "not provisioned".

### github.pat_updated

```json
{
  "type": "github_pat_updated",
  "login": "octocat",
  "by_user_id": "user-uuid"
}
```

Emitted after `PUT /auth/github/pat` stores (or replaces) a personal access token — PAT is now the active auth mode. `login` is the validated token owner. The visualizer should refresh GitHub status.

### github.pat_cleared

```json
{
  "type": "github_pat_cleared",
  "by_user_id": "user-uuid"
}
```

Emitted after `DELETE /auth/github/pat`. Auth falls back to the App (if one is connected); the visualizer should refresh GitHub status.

### github.auth_mode_changed

```json
{
  "type": "github_auth_mode_changed",
  "mode": "pat",
  "by_user_id": "user-uuid"
}
```

Emitted after `POST /auth/github/mode` flips the active credential. Non-destructive — both configurations survive the switch; agents pick the new credential up on their next turn.

### trigger.fired

```json
{
  "type": "trigger_fired",
  "integration_id": "uuid",
  "agent_id": "uuid",
  "kind": "schedule",
  "at": 1714000000,
  "message_preview": "good morning — running daily summary…"
}
```

Emitted when a schedule or inbound webhook successfully delivered at least one message into an agent's inbox. `kind` is `"schedule"` or `"webhook"`. `at` is the epoch second of the fire. `message_preview` is the first 80 chars of the delivered payload (UTF-8-safe truncation, `…` appended when longer) — useful for canvas tooltips like "this agent was woken by trigger X at Y".

When multiple agents are attached to the same trigger, `agent_id` names the **first** delivered recipient; per-recipient detail is in the accompanying `message.sent` events fired alongside.

The event is **not** emitted when zero agents end up receiving the message (orphan triggers, all-attached-agents-terminated). Subscribers can rely on the event meaning "at least one agent saw this trigger."

### provider_key.updated

```json
{
  "type": "provider_key_updated",
  "provider": "anthropic",
  "kind": "set",
  "set_by_user_id": "user-xyz"
}
```

Emitted when a BYOK provider key is set or removed via `POST /provider-keys` / `DELETE /provider-keys/{provider}`. `provider` is one of `anthropic`, `openai`, `groq`, `gemini`, `cohere`, `xai`, `deepseek`. `kind` is `"set"` (POST) or `"removed"` (DELETE). The key value is **never** part of the payload — visualizer should re-call `GET /provider-keys` only if it needs the updated boolean summary; the wire shape carries enough state to update inline.

### web_search.updated

```json
{
  "type": "web_search_updated",
  "provider": "exa",
  "kind": "key_set",
  "selected": "exa",
  "set_by_user_id": "user-xyz"
}
```

Emitted on every `/web-search` mutation (key upsert/delete, provider selection). `provider` is `tavily` or `exa`; `kind` is `"key_set"` / `"key_removed"` / `"provider_selected"`; `selected` carries the post-mutation effective provider (`null` when no provider has a key) so clients can update inline without a follow-up GET. The key value is **never** part of the payload.

### skill.created / skill.updated / skill.deleted

```json
{
  "type": "skill_created",
  "agent_id": null,
  "skill_name": "release-notes"
}
```

Fired on skill mutations. `agent_id` is `null` for operator/REST-driven changes (`POST /skills`, `POST /skills/import`, `PUT /skills/{name}`, `DELETE /skills/{name}`); it carries the authoring agent's id when an agent drives the change via the `create_skill` / `update_skill` / `delete_skill` tools. The visualizer can refetch `GET /skills` (or the single skill) on any of these — the payload is a lightweight signal, not the full skill.

### skill.invoked

```json
{
  "type": "skill_invoked",
  "caller_id": "user:user-xyz",
  "skill_name": "reviewer",
  "ephemeral": true,
  "fork_id": "uuid"
}
```

Emitted when a skill is invoked. `caller_id` is the calling agent's id (agent-side `use_skill` tool) or `"user:<id>"` (the `POST /agents/{id}/use_skill` user-invocation endpoint). For fork modes (`isolated` / `contextual`) `ephemeral` is `true` and `fork_id` names the skill-execution fork — the eventual result arrives on that fork's callback (`callback.fulfilled` for an agent caller, `user.callback_fulfilled` for a user caller). For `inline` mode `ephemeral` is `false` and `fork_id` is `null` (the procedure ran in the caller's own turn — no fork). Accompanied by `agent.spawned` + `callback.created` + `message.sent` for fork modes.

### skill_scout.ran

```json
{
  "type": "skill_scout_ran",
  "agent_id": "agent-abc"
}
```

Emitted when a **skill scout** is dispatched for a persistent agent — an ephemeral fork that curates the agent's skill loadout on its behalf: attaching relevant catalog skills, detaching never-used ones, updating skills the agent owns, and authoring at most one new skill. The scout is accompanied by the usual fork-spawn events (`agent.spawned` + `callback.created` + `message.sent`). Its actions emit `skill.created` / `skill.updated` / `skill.attached` / `skill.detached` with the **same `agent_id`** (everything is attributed to the parent, not the fork); a scout that changes nothing emits only `skill_scout.ran`. The scout's closing one-line summary lands in the parent's history as a `[Skill scout]` system row.

### skill.attached / skill.detached

```json
{
  "type": "skill_attached",
  "agent_id": "agent-abc",
  "skill_name": "release-notes",
  "attached_by": "scout"
}
```

A skill entered/left `agent_id`'s **loadout** — the per-agent attachment set that controls which skills render in its system-prompt SKILLS section (invocation is never gated by attachment). `attached_by` / `detached_by` is `scout` (the agent's skill scout), `self` (the agent's own `attach_skill`/`detach_skill` call, also `create_skill`'s auto-attach), or `user` (the REST endpoints). The prompt section reflects the change at the agent's next compaction; refetch `GET /agents/{id}/skills` for the live loadout. `skill.detached` is not `skill.deleted` — the skill still exists in the catalog. A skill deletion cascades its attachment rows without per-agent `skill.detached` events.

## Event Lifecycles

### Agent lifecycle

```
agent.spawned
agent.status_changed {status: "executing"}
  agent.stream_chunk (repeated)
  agent.stream_end
  agent.history_updated (user message)
  agent.history_updated (assistant response)
agent.status_changed {status: "idle"}
message.processed
  ... (repeat for each message)
agent.terminated {reason: "expired"}
```

### Message flow

```
message.sent {sender: {kind: "user", id: "..."}, msg_type: "standard"}
agent.status_changed {status: "executing"}
  agent.stream_chunk (repeated)
  agent.stream_end
  agent.history_updated
agent.status_changed {status: "idle"}
message.processed
```

### Streaming with tool calls

```
agent.status_changed {status: "executing"}
  -- Round 1: LLM responds with tool calls --
  agent.stream_chunk (repeated, may contain text before tool calls)
  agent.stream_end
  agent.history_updated (assistant message with tool_call parts)
  agent.history_updated (tool results message)
  -- Round 2: LLM responds with final text --
  agent.stream_chunk (repeated)
  agent.stream_end
  agent.history_updated (final assistant text)
agent.status_changed {status: "idle"}
message.processed
```

### Priority interrupt

```
  -- Agent is mid-stream on message A --
  agent.stream_chunk (partial)
  agent.stream_end
  agent.interrupted
agent.status_changed {status: "idle"}
message.processed {id: A}
  -- Agent picks up priority message B --
agent.status_changed {status: "executing"}
  agent.stream_chunk (repeated)
  agent.stream_end
  agent.history_updated
agent.status_changed {status: "idle"}
message.processed {id: B}
```

### Workstream dissolve

```
agent.workstream_exited {id: agent1, workstream: ws}
agent.workstream_exited {id: agent2, workstream: ws}
workstream.dissolved {workstream: ws}
```

### ask_user flow

```
callback.created {from: agent-uuid, to: "user"}
agent.ask_user {agent_id, callback_id, question, options, sub_questions, target_user, purpose}
  -- Agent continues working on other tasks --
  -- User responds via POST /agents/{id}/inbox with callback_id --
  --   (batched ask: payload is a JSON [{question, answer}, …] array) --
callback.fulfilled {id: callback-uuid}
message.sent {sender: {kind: "user", id: "..."}, msg_type: "callback_response"}
  -- Agent processes callback_response when next dispatched --
```

### Compaction

```
agent.compaction_started {token_count: 185000}
agent.compaction_completed {summary_len: 2400}
agent.history_updated (compacted summary entry)
```

### GitHub App

```
  -- User clicks "Connect GitHub" → full-page navigation to /auth/github/start
  -- GitHub redirects back to /auth/github/callback, Saturn finishes the install
github.connected {github_login: "acme-org", by_user_id: "alice-uuid"}
  -- All subscribers refresh status + update UI --
  -- Later, someone clicks Disconnect
github.disconnected {by_user_id: "alice-uuid"}
github.app_provisioned {owner_login: "acme-org", by_user_id: "alice-uuid"}
github.app_deprovisioned {by_user_id: "alice-uuid"}
```
