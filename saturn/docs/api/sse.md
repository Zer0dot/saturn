# Saturn Server-Sent Events

Types and enums: [models.md](models.md). Routes: [http.md](http.md).

## Connection

| Topic | Rule |
|---|---|
| Route | `GET /api/v1/events` → `text/event-stream`; same auth and gates as other routes |
| Browser | `new EventSource('/api/v1/events', {withCredentials: true})` |
| Frame | `event: <name>\ndata: <json>\n\n`; keepalive comment after 15 s of silence |
| `data.type` | Event name with `.` → `_`, except `agent.compaction_started\|completed\|failed` → `compaction_started\|completed\|failed` and `agent.history_reverted` → `history_reverted` |
| Order | One queue per connection: all classes keep their emission order |
| Replay | None. REST rebuilds state: `/graph`, `/callbacks/pending`, `/callbacks/asked`, `/agents/{id}/history` |
| Open enums | `reason`, `cause`, `purpose`: treat unknown values as hints |

## Delivery classes

| Class | Events | Reaches |
|---|---|---|
| Connection | [`stream.reset`, `agent.stream_snapshot`](#connection-events) | That connection |
| Detail | [`agent.stream_chunk`, `agent.reasoning_chunk`, `agent.stream_end`, `agent.history_updated`](#detail-events) | Connections subscribed to the event's agent |
| Targeted | `agent.ask_user` with `purpose: "tool_approval"` and the `callback.fulfilled` / `callback.failed` that resolves it | Every connection of the targeted user; session and membership rechecked per event |
| Global | Everything else | Every member |

### Connection events

| Event | Payload | When · notes |
|---|---|---|
| `stream.reset` | `connection_id, reason` | `connected`: first frame of every response. `lagged`: the queue overflowed (4,096 events or 16 MiB) and was dropped; the response stays open with the same `connection_id`. Either way: subscriptions are empty and known state may be stale, so refetch it and subscribe again |
| `agent.stream_snapshot` | `agent_id, content, reasoning` | One per agent a subscription adds: replaces its live text. Later chunks continue exactly where it ends; both strings are empty when nothing is streaming |

### Detail events

| Event | Payload | When · notes |
|---|---|---|
| `agent.stream_chunk` | `agent_id, content` | Live text preview, every 4 provider chunks or 80 bytes |
| `agent.reasoning_chunk` | `agent_id, content` | Live reasoning preview, same batching; final reasoning arrives in history |
| `agent.stream_end` | `agent_id` | Stream done; the full `agent.history_updated` follows |
| `agent.history_updated` | `agent_id, entry` (`HistoryEntry`) | Authoritative row; same `seq`/`created_at` as REST. Binary content as `[File: …]` placeholders. [Runtime notices](models.md#runtime-notices) come here too. No event says that a live fork's rows were [renumbered](http.md#history) |

### Subscriptions

`PUT /api/v1/events/subscriptions` replaces the connection's agent set; request and errors in [http.md](http.md#events).

| Topic | Rule |
|---|---|
| `agent_ids` | ≤16 agents of the canvas, in any status; the 200 lists the accepted ids and omits unknown ones |
| `revision` | Starts at 1 and strictly increases per connection, also across a `lagged` reset; a late older request is refused |
| Overflow | Snapshots can overflow the queue: a `lagged` reset then follows in-band and overrides the 200. Ignore replies to requests sent before a reset |
| Kept agent | Unaffected by the request |
| Removed agent | Queued frames may still arrive: drop them |
| History gap | A `history/sync` started after the 200 returns every row the stream skipped. A row may arrive both ways; dedupe on `seq` |

## Agents

| Event | Payload | When · notes |
|---|---|---|
| `agent.spawned` | `id, parent_id, title, role, ephemeral_parent_id, avatar_path` | Agent created. `ephemeral_parent_id` set on forks (render as satellites of that target); a fork's `parent_id` is the target's parent, not the asker. `avatar_path` set by duplicate/continue |
| `agent.updated` | `id, title` | `PUT /agents/{id}` changed a visible field; refetch the agent |
| `agent.restored` | `id, title, role, avatar_path` | `POST …/restore`; no `parent_id` |
| `agent.status_changed` | `id, status` | Any AgentStatus change; `executing` re-sent when a `reconnecting` stream recovers; `idle` also after retry and revert |
| `agent.terminated` | `id, reason` | Always after `status_changed{terminated}`; remove the node |
| `agent.errored` | `id, error_message` | With `status_changed{errored}`; also persisted on the agent. A fork instead gets `callback.failed`, `status_changed{terminated}`, `agent.terminated{ephemeral_llm_error}` |
| `agent.provider_error` | `id, detail, retrying` | `retrying: true`: first failure of a reconnecting episode, agent not halted. `false`: this error ended the turn (with `agent.errored` when it halts). `detail` = provider code and message, or `Invalid provider response: <≈300-char masked excerpt>`. Auth, non-retryable 4xx and parse failures arrive directly as `false`. Also written as a `system` history row |
| `agent.interrupted` | `id, cause` | Turn stopped at a checkpoint and the agent can run again. Active and unstarted tool calls get `{"interrupted":true,"cause":"…"}` results. Not sent on termination |
| `agent.stopped` | `id, was_executing` | `POST …/stop`, stop-all, revert. `was_executing` → expect `agent.interrupted{operator_stop}` |
| `agents.stopped_all` | `stopped` | After stop-all; counts agents actually stopped |
| `agents.inboxes_cleared` | `agents_cleared, messages_deleted_total, outbound_callbacks_failed, awaiting_user_callbacks_failed, inbound_callbacks_failed, auto_terminated_forks` | After clear-all |
| `agent.workstream_entered` | `id, workstream` | |
| `agent.workstream_exited` | `id, workstream` | Voluntary exit or dissolve |
| `workstream.dissolved` | `workstream` | After `workstream_exited` for each member |
| `dispatcher.paused` | `paused_since` | State change only |
| `dispatcher.resumed` | — | State change only |

| `agent.terminated.reason` | Cause |
|---|---|
| `expired` | Idle timeout; no inbox or obligations |
| `forced` | `POST …/terminate` |
| `ephemeral_completed` | Fork's spawn callback resolved |
| `ephemeral_setup_failed` | Fork setup rolled back |
| `ephemeral_llm_error` | Fork hit a fatal provider error |
| `ephemeral_orphaned` | Boot reap of a fork that could never auto-terminate |
| `ephemeral_no_answer` | Fork turn ended without an answer (round cap, failed compaction, empty reply, stop) |
| `orphaned_skill_fork_after_restart` | Boot reap of a skill fork whose waiter died |
| `skill_setup_failed`, `skill_sync_timeout` | Skill fork setup failed / synchronous wait timed out |
| `scout_setup_failed` | Skill-scout fork setup failed |

| `agent.interrupted.cause` | Cause |
|---|---|
| `priority_message` | Priority message, or a callback answer or failure, reached the agent; partial output saved silently |
| `model_changed` | The agent's model changed mid-compaction, or a model that the turn, a tier or the approval judge uses now belongs to another account; a running tool call is cut off and the batch reruns |
| `operator_stop` | Stop or stop-all, or the turn's model was removed; adds a `[Turn stopped by operator. This turn's work is saved to history.]` row |

## Messages and history

| Event | Payload | When · notes |
|---|---|---|
| `message.sent` | `id, sender, to, msg_type, urgency, payload, created_at, workstream, attachments` | Any message created. `attachments` is `[]` when none |
| `message.processed` | `id, agent_id` | Executor finished the message |
| `message.deleted` | `id, agent_id, reason` | Unprocessed row removed: `user_deleted` (DELETE), `cleared` (inbox clear, restore, clear-all, revert) |
| `agent.compaction_started` | `agent_id, token_count` | |
| `agent.compaction_completed` | `agent_id, summary_len` | `0` = no change. Drop cached history and refetch |
| `agent.compaction_failed` | `agent_id, reason` | History kept; an over-window pre-turn failure also emits `agent.errored` |
| `agent.history_reverted` | `agent_id, from_seq, deleted` | Rows `seq ≥ from_seq` deleted; drop cached history and refetch |

## Callbacks and asks

| Event | Payload | When · notes |
|---|---|---|
| `callback.created` | `id, from, to` | `from` = asking agent; `to` = responder or `"user"`; raw ids (forks not normalized) |
| `callback.fulfilled` | `id, response, options` | Any asker kind; `response` = `response_payload`; `options` empty when free-form |
| `callback.failed` | `id, reason` | Pending → failed |
| `agent.ask_user` | `agent_id, agent_title, callback_id, question, options, sub_questions?, target_user, purpose` | One per `ask_user` call |
| `agent.ask_agent` | `asker_id, target_id, fork_id, callback_id, question, options, exchange_id?` | `ask_agent` fork; draw a dotted asker→target edge until the callback resolves and the fork terminates |
| `user.ask_agent` | `user_id, target_id, fork_id, callback_id, question, options, exchange_id?` | `POST …/ask` and follow-ups (same `exchange_id`); replayed follow-ups emit nothing |
| `schedule.fire_forked` | `schedule_id, target_id, fork_id, callback_id, message` | Ephemeral schedule fire |
| `watcher.fire_forked` | `watcher_id, target_id, fork_id, callback_id, message` | Ephemeral watcher fire; `message` = rendered `on_fire_message` without prefix |
| `user.callback_fulfilled` | `callback_id, user_id, response, options` | A user's ask answered |
| `user.callback_failed` | `callback_id, user_id, reason` | A user's ask failed |

| `callback.failed.reason` | Cause |
|---|---|
| `responder_terminated` | Responder terminated; agent asker gets a `callback_failed` inbox message |
| `responder_stopped` | Responder stopped; agent stays alive |
| `asker_terminated` | Asker terminated; agent responders get a `callback_failed` message |
| `message_deleted` | The `callback_request` was deleted before processing |
| `tool_approval_cancelled`, `tool_approval_expired` | Tool-approval card withdrawn |
| `Integration uninstalled` | Pending `watcher_credential`/`mcp_credential` ask dismissed by `uninstall_common_integration` (not snake_case) |

- `user.callback_failed.reason` uses the same values.

| `agent.ask_user` field | Rule |
|---|---|
| `question`, `options` | Single ask; `sub_questions` absent |
| `sub_questions` | Batch, in order: `[{question, options}]`, with `question: ""`, `options: []`, `purpose: null`; answer format in [http.md](http.md#messages) |
| `target_user` | User id that may answer, or `null` for anyone. Other users ignore targeted asks |
| `purpose` | `*_credential` → masked input; `github_repo_grant` → plain Approve/Deny; `tool_approval` → `question` is a redacted preview, answer via `POST …/tool-approvals/{callback_id}` |

- Answer other asks via `/inbox` or `/priority` with `callback_id`; the agent keeps working meanwhile.
- Trigger forks: `trigger.fired.agent_id` names the fork; the fork's answer arrives as `callback.fulfilled`.

## Integrations, triggers, skills

| Event | Payload | When · notes |
|---|---|---|
| `integration.created` | `id, agent_id, kind, by` | |
| `integration.updated` | `id, agent_id, kind, fields_changed, by` | Refetch. `fields_changed`: `name`, `config`, `attachments`, status changes |
| `integration.deleted` | `id, agent_id, kind, by` | Row gone (incl. one-shot schedule expiry, `by.kind: "system"`) |
| `integration.detached` | `id, agent_id, kind, by` | One agent unhooked; row survives |
| `integration.test_failed` | `id, agent_id, kind, reason` | `/test` failed; `reason` = `failure_category` only |
| `integration.authorization_required` | `id, agent_id, integration_name, inline?` | Remote MCP needs OAuth; `inline: true` = chat shows the action |
| `trigger.fired` | `integration_id, agent_id, kind, at, message_preview` | Schedule, webhook or watcher delivered to ≥1 agent. `agent_id`: first recipient, or the fork. `message_preview`: first 80 chars + `…` |
| `host_grant.granted` | `agent_id, host` | Private host approved (addresses never sent) |
| `host_grant.revoked` | `agent_id, host` | `DELETE …/host-grants` |
| `skill.created` | `agent_id, skill_name` | `agent_id` null for REST, author id for tools |
| `skill.updated` | `agent_id, skill_name` | |
| `skill.deleted` | `agent_id, skill_name` | Attachments cascade without `skill.detached` |
| `skill.invoked` | `caller_id, skill_name, ephemeral, fork_id` | `use_skill` (agent tool or REST) started fork `fork_id`; `caller_id`: agent id or `user:<id>`; `ephemeral` is always `true`. `read_skill` emits nothing |
| `skill.attached` | `agent_id, skill_name, attached_by` | `scout`, `self`, `user`; refetch `GET /agents/{id}/skills` |
| `skill.detached` | `agent_id, skill_name, detached_by` | Skill still exists |
| `skill_scout.ran` | `agent_id` | Scout fork dispatched; its actions emit skill events with the same `agent_id` |
| `tool.blocked` | `agent_id, tool, summary, reason, source, decision_id, created_at` | Auto mode blocked a call; `source`: `rule`, `classifier`, `fail_closed`; `summary` ≤500 bytes; `decision_id` matches `GET /tool-approval/decisions` |

- `by`: `{"kind":"user","id":…}`, `{"kind":"agent","id":…}` or `{"kind":"system"}`.

## GitHub

| Event | Payload | When |
|---|---|---|
| `github.connected` | `github_login, by_user_id` | Install callback, `POST …/installation`, or reconcile adoption (`by_user_id: null`). `github_login` = installed-on account |
| `github.disconnected` | `by_user_id` | `POST …/disconnect`, or reconcile found it gone (`null`) |
| `github.app_provisioned` | `owner_login, by_user_id` | Manifest App stored (`owner_login` may be null) |
| `github.app_deprovisioned` | `by_user_id` | App forgotten |
| `github.pat_updated` | `login, by_user_id` | PAT saved; PAT now active |
| `github.pat_cleared` | `by_user_id` | PAT forgotten |
| `github.auth_mode_changed` | `mode, by_user_id` | `app` or `pat` |

- On any: refetch `GET /auth/github/status`.

## Settings and models

| Event | Payload | When |
|---|---|---|
| `provider_key.updated` | `provider, kind, set_by_user_id` | `kind`: `set` or `removed`; never the key |
| `models.updated` | `provider` | `GET /models` may have changed: key set/removed, discovery change, hide/show, modality override, custom-provider change (`custom`) |
| `settings.tier_models_updated` | `tier, model, effort?, provider_name?, from_sign_in?, set_by_user_id` | One per changed tier; `model: null` = reverted to default; `set_by_user_id: "system"` = self-heal, which alone sends `provider_name` (the new model's provider, as `group` in `GET /models`; absent when unknown) and `from_sign_in: true` (the tier left the Codex sign-in and now spends an API key) |
| `settings.default_tier_updated` | `tier, set_by_user_id` | Default tier changed |
| `settings.reasoning_effort_updated` | `value, set_by_user_id` | Default tier's effective effort changed (any route or self-heal) |
| `settings.dispatcher_cap_updated` | `value, set_by_user_id` | Effective cap after POST or DELETE |
| `settings.model_context_updated` | `model, override, set_by_user_id` | `override: null` on DELETE; `model` = resolved key |
| `web_search.updated` | `provider, kind, selected, set_by_user_id` | `kind`: `key_set`, `key_removed`, `provider_selected`; never the key |
| `codex.auth_invalidated` | — | Codex refresh rejected (400/401); credential needs re-login |

## Sequences

| Flow | Events |
|---|---|
| Turn | `message.sent` → `status_changed{executing}` → (`stream_chunk`… → `stream_end` → `history_updated`…) per round → `status_changed{idle}` → `message.processed` |
| Opening an agent mid-stream | `PUT /events/subscriptions` → `agent.stream_snapshot` (text so far) → `stream_chunk`… → `stream_end` → `history_updated` |
| Priority interrupt | `stream_end` → `agent.interrupted` → `status_changed{idle}` → `message.processed{A}` → next turn on `B` |
| Termination | `status_changed{terminated}` → `agent.terminated` |
| Restore | `message.deleted{cleared}`… → `agent.restored` → `status_changed{idle}` |
| Revert | `agent.stopped` → `message.deleted{cleared}`… → `status_changed{idle}` → `agent.history_reverted` |
| Compaction | `agent.compaction_started` → exactly one of `compaction_completed` / `compaction_failed` |
| `ask_user` | `callback.created{to:"user"}` → `agent.ask_user` → (answer) `callback.fulfilled` → `message.sent{callback_response}` |
| User ask | `agent.spawned` → `callback.created` → `message.sent` → `user.ask_agent` → `callback.fulfilled` + `user.callback_fulfilled` → `agent.terminated{ephemeral_completed}` |
| Dissolve | `agent.workstream_exited`… → `workstream.dissolved` |
