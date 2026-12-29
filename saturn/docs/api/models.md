# Saturn Data Models

Routes: [http.md](http.md). Events: [sse.md](sse.md).

## Conventions

- JSON field names and enum values are snake_case.
- IDs are UUID strings; show `title` / `display_name`, not ids.
- Timestamps are Unix epoch seconds (`i64`), except RFC 3339 strings in `GET /work`, `GET /me/recent` and schedule `next_run_at`.
- Optional fields are `null`; "absent" means the key is omitted.

## Enums

### AgentStatus

| Value | Meaning |
|---|---|
| `idle` | Ready |
| `executing` | Running a turn (LLM call or tool) |
| `reconnecting` | Mid-turn LLM retry with jittered backoff (network loss, stream cut, 5xx/429/529). Unbounded for connect failures, bounded once a request may have billed. Holds a dispatch slot; stop, terminate and priority still interrupt (priority waits out compaction). Leaves via `executing`, `idle`, `errored` or `terminated` |
| `errored` | Halted; `error_message` set; not dispatched until `POST /agents/{id}/retry`. Forks never stay here: they terminate (`ephemeral_llm_error`) |
| `terminated` | Permanent; receives nothing. Always emitted before `agent.terminated` |

`errored` causes: LLM error (rate limit, 5xx, auth, bad stream, schema), missing provider key, safety refusal (`LLM error: model '<id>' declined the request (safety refusal)`), unrecoverable compaction (`LLM error: history compaction failed and cannot self-recover: <reason>`).

### MessageSender

| Shape | Use |
|---|---|
| `{"kind":"user","id":"<user uuid>"}` | REST sends, answers |
| `{"kind":"agent","id":"<agent uuid>"}` | Agent sends |
| `{"kind":"system"}` | Pings, schedule, webhook and watcher fires, runtime notices |

### MessageType (`msg_type`)

| Value | Meaning |
|---|---|
| `standard` | Ordinary message |
| `callback_request` | Sender expects an answer; creates a callback |
| `callback_response` | Answers a callback; interrupts the asker |
| `callback_failed` | Responder failed to answer; interrupts an agent asker |
| `workstream_invite` | Invitation to a workstream |
| `system` | Runtime-generated (pings, trigger fires, notices) |

### Urgency

| Value | Meaning |
|---|---|
| `normal` | Default |
| `priority` | Dequeues first, bypasses the workstream filter, interrupts the recipient's turn |

- Sources of `priority`: `POST /agents/{id}/priority`, agent `send_message(priority: true)`, persistent schedule fires, opted-in watchers.
- A user's priority message (not a callback answer) also dispatches past `max_concurrent`; machine priority waits for the next slot.
- Dequeue order: urgency, then class (`callback_response`, `callback_failed`, `callback_request`, `system`, then other types in the agent's workstream), then `created_at`. The first four classes bypass the workstream filter.

### Callback enums

| Enum | Values |
|---|---|
| `CallbackStatus` | `pending`, `fulfilled`, `failed` |
| `CallbackKind` (first match) | `credential` (`purpose` set), `signal` (system asker), `ask` (has a question), `spawn` |
| `purpose` | `null`, `integration_credential`, `mcp_credential`, `watcher_credential`, `github_repo_grant`, `mcp_command_approval`, `tool_approval`; values ending `_credential` need masked input |
| `fail_reason` | Open set: the [`callback.failed` reasons](sse.md#callbacks-and-asks) |

## User

| Field | Type | Notes |
|---|---|---|
| `id` | string | |
| `display_name` | string | Unique, ≤64 chars |
| `timezone` | string or null | IANA; read by the `get_timezone` tool |
| `created_at` | i64 | |

## Agent

| Field | Type | Notes |
|---|---|---|
| `id`, `title` | string | |
| `role` | string or null | Discovery tag for `search_agents` |
| `workstream` | string or null | Set → only matching messages are processed |
| `status` | AgentStatus | |
| `last_activity`, `created_at` | i64 | |
| `parent_id` | string or null | Spawner; null for REST-created agents |
| `idle_timeout_secs` | i64 or null | null = global default, `0` = never auto-terminate |
| `system_prompt` | string or null | Appended after the global addendum |
| `model` | string or null | Direct pin; null = tier |
| `model_tier` | string or null | `cheap`, `normal`, `powerful` |
| `reasoning_effort` | string or null | `off`…`max`; null inherits |
| `auto_terminate_after_callback` | bool | True on forks |
| `spawn_callback_id` | string or null | Its resolution terminates the agent |
| `ephemeral_parent_id` | string or null | Set on forks: the persistent target. Forks cannot be restored or asked, and are hidden from search |
| `ephemeral_history_snapshot_rowid` | i64 or null | Inherited-history bound for trigger and skill forks; `0` = the fork owns copies of the inherited rows |
| `error_message` | string or null | Set while `errored` |
| `is_skill_scout` | bool | |
| `skill_scout_model`, `tool_scout_model`, `approval_scout_model` | string or null | Model, tier, `@chat`, or null (canvas setting) |
| `skill_scout_reasoning_effort`, `tool_scout_reasoning_effort`, `approval_scout_reasoning_effort` | string or null | |
| `avatar_path` | string or null | Cropped upload; serve by basename via `GET /files/{name}` |
| `avatar_source_path` | string or null | Original upload |
| `avatar_transform` | `{x, y, zoom}` or null | Opaque crop state: top-left source pixels; `zoom ≥ 1`, side = `min(w, h) / zoom` |

- Agents with pending obligations or outbound asks never auto-terminate.

## Message

| Field | Type | Notes |
|---|---|---|
| `id` | string | |
| `sender` | MessageSender | |
| `to_agent` | string | |
| `msg_type` | MessageType | |
| `urgency` | Urgency | |
| `workstream` | string or null | |
| `payload` | string | |
| `callback_id` | string or null | Links requests, responses and failures |
| `processed` | bool | |
| `created_at` | i64 | |
| `attachments` | string[] or null | Upload paths; `[attachment:N]` markers place them |

- Trigger payload prefixes (`system` messages): `[trigger:schedule:<id>]`, `[trigger:webhook:<id>]`, `[trigger:watcher:<id>]`. `[watcher-auto-disabled:<id>]` is a notice, not a trigger.

## HistoryEntry

`GET /agents/{id}/history` rows and `agent.history_updated.entry`.

| Field | Type | Notes |
|---|---|---|
| `role` | string | `System`, `User`, `Assistant`, `Tool` (genai `ChatRole`, PascalCase) |
| `content` | string or part[] | Parts are single-key objects: `Text`, `ToolCall`, `ToolResponse`, `ReasoningContent`. Reasoning state only the provider can read (signatures, encrypted or redacted blocks) is never included. A `use_tool` call that runs `tool:<name>` shows as a `ToolCall` of `<name>` with its arguments |
| `seq` | i64 | Per-agent order and dedup key; sparse, never reused, survives backup |
| `created_at` | i64 | Can tie |
| `origin` | string | `user`, `agent`, `runtime`, `schedule`, `watcher`, `webhook`, `compaction`, `tool_round_limit`, `unknown` |
| `from` | string (absent when unknown) | `user:<id>:<name>`, `<agent_id>:<title>`, `system`, `self`, `self:delivered`. Names are those at delivery; match by id |
| `message_id`, `msg_type` | string (absent when unknown) | Linked delivery |
| `integration_ids` | string[] | Optional; resolve via `GET /agents/{id}/integration-embeds` |

- Binary content is never inlined: `[File: name (mime)]` placeholders.
- Tool calls may carry `task_description` (normalized, ≤64 graphemes) from the optional `_task_description` argument.
- Provider failures add a `system` notice saying whether Saturn retries; discard partial previews of a retried call.
- Output-limit cutoff: the fragment is kept, a `system` notice (user role) is added, and the turn continues once; incomplete tool calls get `{}` arguments and an error asking for a smaller resend. A fork's answer still truncated ends with `[Reply cut off at the output limit.]`.
- Content-filtered reply: the text is kept, a `system` notice that names the filter is added and the turn ends. A fork's answer ends with `[Reply cut off by the provider's content filter.]`.
- A tool call whose arguments are not a complete JSON object never runs, whatever the stop reason: it is stored with `{}` arguments and an error result. Empty or `null` arguments are a valid no-argument call.
- Compaction summaries are model context with `origin: "compaction"`, not conversation prose.

### Runtime notices

Rows with `role: "System"`, `from: "system"`, `origin: "runtime"` and no `message_id`. The model gets each as a user message that starts with `[runtime] `; the row has no such tag. Rows from older versions may start with `[runtime]` or `[SYSTEM NOTICE]`: strip both for display.

| Notice | Tells | Written |
|---|---|---|
| Identity | New name or role, restore, what a duplicate or promoted fork is | With the change |
| User | New name of a user, for each live non-fork agent with a message of theirs since its last compaction or an open ask to or from them | With the change |
| Instructions | The global or the agent's own instructions changed | With the change |
| Skill, pin, scout, workstream | Skill attached or detached, tool pinned or unpinned, what a scout did, workstream dissolved | With the change |
| Integration tools | Tools that came (with input schema), changed or went since the prompt was stored | Before the next message, or after the tool round that changed them |
| GitHub access | Account and repositories the agent's token now covers | Before the next message |
| Environment | Mounts, uploads path and platform now | Before the next message |
| Background processes | What still runs, and handles lost in a restart | Before the next message |
| Continue | Go on with the message being answered | After a compaction within a turn, or when an answered message runs again |
| Provider error | Why a call failed and whether Saturn retries | At once; the model never gets it |

- Names, commands and what integrations say are quoted there on one line, with invisible characters and tags escaped, and in a user's name also `"`. In the name on a `From:` line, and in a user's name in a notice, a `(` that could open an id is escaped as well.
- An agent that was terminated during a user rename gets no notice when it is restored: it reads the new name on the next message of that user.
- A revert or a rewind takes notices away, and results of tools that change the agent itself. In the same commit it gets one notice for each fact that the rows left do not state as it is now: name, role, what a copy is, attached skills, pinned tools, its workstream, and the name of each user whom those rows show. A duplicate or a promoted fork gets one for each of these facts that its rows and the prompt it took over do not state as it is, whether or not its source still has the notice of it. Tools, GitHub, environment and processes are compared with the rows left before the next message. Events (scout suggestions, continue, provider errors) are not repeated.

The model reads a user's message under `From: <name> (human user:<id>)`: the first 8 characters of a UUID, any other id whole. `ask_user` and `get_timezone` accept it; if it fits several users they fail and list the full ids. Rows from older versions have no id.

## Callback

| Field | Type | Notes |
|---|---|---|
| `id` | string | |
| `asker` | MessageSender | agent: `ask_user`, `ask_agent`, `spawn_agent(request_callback)`; user: `POST …/ask`; system: trigger forks |
| `to_agent` | string or null | Responder; null for `ask_user` |
| `status` | CallbackStatus | |
| `kind` | CallbackKind | |
| `created_at` | i64 | |
| `expected_wait_secs` | i64 | Delays the first ping |
| `last_pinged_at` | i64 or null | |
| `target_user_id` | string or null | Only this user may answer; null = anyone |
| `skill_name` | string | Absent unless a skill fork |
| `question` | string or null | null for spawn and batched asks |
| `options` | string[] or null | null = free-form |
| `sub_questions` | `[{question, options}]` or null | Batched `ask_user`; answer format in [http.md](http.md#messages) |
| `purpose`, `purpose_ref` | string or null | `purpose_ref`: integration id or canonical command path |
| `response_payload` | string or null | Answer text |
| `resolved_at` | i64 or null | |
| `fail_reason` | string or null | |
| `target_id` | string or null | Persistent target (`to_agent` or its fork parent); null on `/callbacks/pending`, `/callbacks/asked` |
| `exchange_id` | string | Only on side-Ask rows of `GET /agents/{id}/asked-questions` |

## Integration

| Field | Type | Notes |
|---|---|---|
| `id`, `agent_id`, `name` | string | |
| `kind` | string | `http`, `mcp`, `schedule`, `webhook`, `watcher` |
| `scope` | string | `self_only` (default), `shared`, `pending_review` |
| `created_by` | `{id, display_name}` or null | User creator; exactly one of these two is set |
| `created_by_agent` | string or null | Agent creator |
| `created_at` | i64 | |
| `config` | kind config (below), tagged with `kind` | Envelope only |
| `status` | string | Summary only: HTTP `set`/`missing`/`n_a`; MCP status; schedule `enabled`/`disabled`; webhook `active`/`awaiting_first`; watcher `disabled`/`errors`/`idle`/`enabled`; `unknown` when the config does not parse |
| `enabled`, `next_run_at` | bool, RFC 3339 or null | Summary of schedules only |

- An unparseable stored config renders as an `http` config with `tool_description: "(corrupt config for kind=<kind>)"`. One-shot schedules have no `cron` and render this way.

### HttpIntegrationConfig

| Field | Type | Notes |
|---|---|---|
| `url` | string | May hold `{{placeholders}}` and `{{$credential}}` |
| `method` | string | `GET`, `POST`, `PUT`, `PATCH`, `DELETE` |
| `headers` | map | No `Authorization`, `Cookie`, `Host`, `Proxy-*` |
| `body_schema` | JSON Schema | |
| `auth_kind` | string | `none`; `bearer` → `Bearer <c>`; `bot` → `Bot <c>`; `api_key` → raw `<c>`; `basic` → `Basic base64(user:pass)`; `url_inline` → replaces a required `{{$credential}}` in the URL |
| `credential_status` | string | `set`, `missing`, `n_a` |
| `tool_name`, `tool_description` | string | |
| `response_mode` | string | `inline` (default, 10 KiB preview) or `private_artifact` |
| `max_response_bytes` | u64 | 1–2,097,152 (default 2 MiB) |
| `artifact_owner_id` | string or null | Owner of a private-artifact integration |
| `credential_lookup_name` | string | Absent unless the credential is shared by name; wins over the stored credential id |

- Credentials are substituted by Saturn at request time; agents and responses never see them.

| `private_artifact` | Rule |
|---|---|
| Who | Only the owning persistent agent may run or update it; forks, other agents and `/test` are refused |
| Limits | ≤2 MiB and 30 s; oversize, incomplete, encoded or timed-out responses publish nothing |
| Storage | Atomic write to `.http-private-artifacts/` of the owner's workspace (dir `0700`, files `0600`); isolation and cleanup follow the workspace |
| Tool result | Only a handle, owner and integration ids, HTTP status, byte count, SHA-256, capture time and `transport_complete` |
| `transport_complete` | The response finished, with any status; check status and contents yourself |
| Still apply | Credential, outbound-guard, redirect and header rules |

### McpIntegrationConfig

| Field | Type | Notes |
|---|---|---|
| `server_target` | string | stdio command, or server URL with `{credential:NAME}` placeholders kept |
| `server_kind` | string | `stdio`, `http` (Streamable HTTP), `sse` |
| `available_tools` | string[] | Snapshot from the last handshake; exposed as `mcp_<name>_<tool>` |
| `status` | string | `pending_credentials`, `needs_authorization`, `connecting`, `connected`, `disconnected`, `error` |
| `credential_status` | string | `missing`, `n_a` |
| `last_error` | string or null | |

| Status | Meaning |
|---|---|
| `pending_credentials` | One `mcp_credential` ask per env var (stored as `mcp:{id}:{VAR}`); the last answer spawns the server |
| `needs_authorization` | The remote server answered 401; only a user OAuth grant fixes it |
| `error` | Failed handshake or crash; re-create with fixed inputs |

- `tools/list_changed` is not supported.
- Stored config (shown by `GET /integrations/{id}`) also holds `command`, `args`, `env_var_names`, `auth` (`oauth`/`bearer`). Bearer servers collect one `MCP_BEARER_TOKEN`.

### ScheduleConfig

| Field | Type | Notes |
|---|---|---|
| `cron` | string | UTC, six fields `sec min hour dom month dow` (not POSIX five) |
| `message` | string | Whole prompt per fire |
| `next_fire_at`, `last_fire_at` | i64 or null | |
| `enabled` | bool | Default true |

- Stored config also holds `oneshot`, `fire_at` (UTC epoch; the row is deleted after firing; cancel with `delete_schedule`) and `ephemeral`.
- `ephemeral` (default true): each fire runs a one-turn fork with a system-asker callback; the target's history is untouched. `false`: a `priority` `system` message to the target.

### WebhookConfig

| Field | Type | Notes |
|---|---|---|
| `url` | string | `{path_prefix}/webhooks/<token>`; the token is the secret; rotate by delete + recreate |
| `context_prefix` | string or null | Precedes headers and body |
| `last_received_at` | i64 or null | |

### WatcherConfig

| Field | Type | Notes |
|---|---|---|
| `poll_command` | string | Runs in the agent sandbox; exit 0 + non-empty stdout fires, empty stdout costs nothing |
| `interval_seconds` | u32 | `0` = rerun immediately (long-poll); else seconds between exit and next start |
| `on_fire_message` | string | Prompt template |
| `timeout_seconds` | u32 | Per poll, default 60, max 600 |
| `description` | string or null | |
| `persistent` | bool | Default false: each fire forks the target (`watcher.fire_forked`). True: `system` message to the target's inbox |
| `priority` | bool | Default false; requires `persistent`; delivers with `urgency: "priority"` |
| `enabled` | bool | |
| `last_polled_at` | i64 or null | Any completed poll |
| `consecutive_errors` | u32 | |
| `last_errors` | string[] | Last 5 stderr excerpts (4 KB each); kept after recovery |
| `last_errors_version` | u8 | |
| `credential_refs` | `[{name, source_credential_id, source_credential_name}]` | Env var → credential (`watcher:<id>:<VAR>` or `mcp:<id>:<VAR>`) |
| `last_poll_outcome` | string or null | `fired`, `no_fire`, `error`, `timeout`, `credential_error`, `skipped_no_target`, `skipped_no_workspace` |
| `last_poll_output`, `last_poll_duration_ms` | string, i64 or null | |
| `http_poll` | object or null | In-process credentialed request piped to a non-credentialed `post_process` shell |
| `common_install` | `{slug}` | Absent unless catalog-installed |

- Fire payload: `[trigger:watcher:<id>]\n<on_fire_message>` (the prefix is added by Saturn).

| Placeholder | Value |
|---|---|
| `{stdout}` | Stdout, inline-capped at 4 KB with an overflow hint |
| `{timestamp}` | Fire time, ISO 8601 UTC |
| `{watcher_name}`, `{watcher_id}` | |
| `{overflow_path}` | `<workspace>/.watcher/<id>.last_output` (full stdout, rewritten per fire, removed on delete) |

| Topic | Rule |
|---|---|
| Unknown placeholders | Pass through |
| Backoff on error | `min(max(interval_seconds, 1) × 2^N, 300)` s; any successful poll resets it |
| `interval_seconds = 0` | A poll that took <100 ms waits 100 ms |
| 20 consecutive errors | `enabled = false` and a `system` message: `[watcher-auto-disabled:<id>] Watcher '<name>' was auto-disabled after 20 consecutive failures. Last error: <stderr>. Re-enable with update_watcher(integration_id="<id>", enabled=true) once you've fixed the upstream issue.` |
| Re-enabling | Resets `consecutive_errors` and reseeds the next poll |
| `env_credentials_to_collect` | One `watcher_credential` ask each |
| `env_credentials_to_reuse` | References an attached MCP integration's credentials; rotation propagates |
| Credentials | Polls wait until every credential resolves; values reach only the spawn env (`SATURN_*` scrubbed) |
| `skipped_no_target` (no live attachment), `skipped_no_workspace` | Retry after ≥30 s; never disable a watcher |
| Agent tools | `create_watcher`, `list_watchers`, `update_watcher`, `delete_watcher` (purges queued `[trigger:watcher:<id>]` messages and the overflow file) |

## ModelEntry

| Field | Type | Notes |
|---|---|---|
| `id` | string | Value accepted as `model` everywhere |
| `genai_name` | string | Resolved name; `openai_resp::` calls `responses`, `openai::` calls `chat/completions` (relative to the base URL); a bare OpenAI id calls `responses` with the OpenAI API key |
| `provider` | string | BYOK slot, or `custom` |
| `label`, `group` | string | Display name and picker group; models of a Codex sign-in end in ` (Codex)` |
| `provider_id` | string | Only for `source: "custom"`; group custom rows by it |
| `source` | string | `builtin`, `discovered`, `custom` |
| `tier_hint` | string or null | Picker grouping; preferred by tier self-heal |
| `recommended`, `dispatchable` | bool | `dispatchable`: the backing key is set |
| `supports_images` | bool | Equals `input_modalities.image.enabled` |
| `max_input_tokens`, `max_output_tokens` | u64 | Absent when unknown |
| `reasoning_efforts` | string[] | Ordered subset of `off`…`max`; `[]` = not adjustable; validates tier efforts. A bare OpenAI id lists `off` only where OpenAI accepts effort `none` |
| `input_modalities` | `{image, pdf, audio}` of `{enabled, source}` | `source`: `override` > `discovered` > `builtin`; `unsupported` = the wire cannot carry it |

- Native routing per wire: OpenAI chat and DeepSeek carry image, PDF, audio; Responses and Anthropic carry image, PDF; Gemini carries image (not GIF), PDF, audio.
- `image` = PNG, JPEG, WebP, static GIF; `pdf` = PDF; `audio` = MP3, WAV. A file not sent natively is referenced by its original artifact.
- `supports_images: false` can mean unverified, not incapable.
