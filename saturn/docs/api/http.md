# Saturn HTTP API

- Types and enums: [models.md](models.md). Events: [sse.md](sse.md).
- Base: `{path_prefix}/api/v1` (`path_prefix` is empty by default; a child canvas is `/c/<id>/api/v1`).
- Bodies are JSON unless a row says otherwise. Body cap: 1 MiB on `/api/v1`; scene actions 16 KiB, scene resources 2 KiB, `/settings/authorization` 64 KiB; uploads and imports per row.
- Rows omit errors every route can return: `401 unauthorized`, the gate `403`s below, generic `500`s (`db_error`, `internal_error`).
- Malformed JSON, query or path values are rejected by the extractor before the handler: plain-text `400`/`415`/`422`, no `code`.

## Errors

- Body: `{"error": "<human message>", "code": "<snake_case code>"}`; `Content-Type: application/json`.
- `{resource}_not_found` codes (`agent_not_found`, `target_not_found`, …) name the missing path resource.

## Auth

| Topic | Rule |
|---|---|
| Identity cookie | `saturn_user` = `<user_id>`, unsigned: an identity tag, not a credential (gate 4 is the authority) |
| Attributes | `HttpOnly; SameSite=Lax; Path=/; Max-Age=34560000`, no `Secure` |
| Lifetime | No server-side session, so no revocation; a request with two `saturn_user` cookies gets 401 |
| Reserved identity | `system` (any case) → `403 forbidden`; login refuses it |
| `SATURN_SESSION__SECRET` | Required (≥32 bytes); signs the operator, canvas-grant, GitHub OAuth state and app-preview cookies |
| Browsers | `fetch(..., {credentials: 'include'})`, `new EventSource(url, {withCredentials: true})` |
| CORS | No headers are sent: serve the client from the Saturn origin |

## Gates

Authenticated routes pass these in order:

| # | Check | Failure |
|---|---|---|
| 1 | Identity cookie | `401 unauthorized` |
| 2 | Canvas membership (only when a user store is attached) | `403 not_canvas_member` |
| 3 | Same origin: `Sec-Fetch-Site` is `same-origin`/`none`; `Origin`, required except on GET/HEAD, is the Saturn origin | `403 management_origin_required` |
| 4 | Human authority: `saturn_operator` cookie, managed-VM tailnet proof, or a child-canvas `saturn_canvas_operator` grant | `403 human_authority_required` |

| Route | Gates |
|---|---|
| `POST /login` | 3 only when `Origin`/`Sec-Fetch-Site` is present |
| `POST /operator/session` | 3 |
| `GET /auth/github/callback`, `GET /auth/github/app/callback` | 3 (also accepts a cross-site top-level navigation) + launcher or tailnet authority; the handler resolves the session |
| `GET /mcp/oauth/callback`, `GET`/`POST /mcp/oauth/launch` | Own checks (see Remote MCP OAuth) |
| `GET /canvas/access` | 1, 2, and 3 when an origin header is present |
| `POST /canvas/invites/accept` | 1, 3, 4 |
| `GET /ws` (WebSocket: presence and node positions) | 1–4; served by `saturn-app-server`, which asks the runtime. Refusals carry the status only, no body; `503` when the runtime does not answer |
| `GET /health`, `POST /webhooks/{token}` | Outside `/api/v1`: none |
| Everything else | 1–4 |

## Pagination

- `limit` + `offset` query: `offset ≥ 0`, `1 ≤ limit ≤ 500`, else `400 invalid_query_param`. Defaults are per row.

## Health and webhooks

| Endpoint | Request | OK | Errors | Notes |
|---|---|---|---|---|
| `GET /health` | — | 200 `ok` (text) | — | Also served at `{path_prefix}/health` |
| `POST /webhooks/{token}` | Any body ≤ 64 KB | 202 `{"ok":true}` | 413 (body cap, plain); 5xx on internal failure | Always 202 for unknown tokens, bad kinds or dead targets (no token oracle) |

| Topic | Rule |
|---|---|
| Webhook mount | `{path_prefix}/webhooks/{token}` |
| Webhook auth | Only the token (32 random bytes); no signature header is honoured |
| Webhook delivery | One `system` message (below) per attached live agent. Forwarded headers exclude `Authorization`, `Cookie`, `X-Saturn-Webhook-*` |
| Webhook retries | At-least-once: all inserts share one transaction; a failed commit returns 5xx so the sender retries |
| Webhook events | `message.sent` per recipient and one `trigger.fired` (`kind: "webhook"`); stamps `config.last_received_at` |
| `create_inbound_webhook` tool | Needs `[api] external_base_url` when the API binds a non-loopback host |

```
[trigger:webhook:<integration_id>]
<context_prefix, if set>
Headers:
  <name>: <value>
Body:
<UTF-8 lossy body, or "(empty)">
```

## Users

| Endpoint | Request | OK | Errors | Notes |
|---|---|---|---|---|
| `POST /login` | `{display_name, timezone?, existing?}` | 200 `User` + `Set-Cookie` | 400 `invalid_display_name` · `invalid_timezone`; 409 `name_collision` · `name_exists` | Public |
| `POST /logout` | — | 200 `{"ok":true}` + expiring cookie | — | |
| `GET /me` | — | 200 `User` | — | Header `Saturn-History-Sync: 1` advertises `POST …/history/sync` |
| `PUT /me/display-name` | `{display_name}` | 200 `User` | 400 `invalid_display_name`; 404 `user_not_found`; 409 `name_collision` | A new name is a [runtime notice](models.md#runtime-notices) for agents that know the user |
| `PUT /me/timezone` | `{timezone}`; `null` or `""` clears | 204 | 400 `invalid_timezone`; 404 `user_not_found` | |
| `GET /me/recent` | `?limit` (1–100, default 20) | 200 `[{agent_id, last_sent_at}]` | 400 `invalid_query_param` | `last_sent_at` RFC 3339 |
| `GET /users` | — | 200 `User[]` by `created_at` | — | |

| Topic | Rule |
|---|---|
| `display_name` | Trimmed, 1–64 chars, not `system`, unique among users and live agent titles (`name_collision`) |
| `timezone` | IANA name checked against `chrono-tz`; a repeat login with it updates the stored value |
| Login | An existing name without `existing: true` → `409 name_exists` with body `{error, code, name}` and no cookie; re-POST exactly `name` with `existing: true`. A case-only match always gets 409 |
| `/me/recent` | One row per live persistent agent, holding this user's latest `standard` send to it, newest first |

## GitHub

| Topic | Rule |
|---|---|
| App mode | One GitHub App installation serves every canvas; agents get on-demand tokens scoped to the canvas pool plus per-agent grants and act as `{slug}[bot]` |
| App source | Manifest flow (`source: "manifest"`, encrypted key) or operator config `app_id`/`app_slug`/`private_key` (`source: "config"`) |
| PAT mode | An encrypted personal access token; agents act as its owner; pool and grants do not apply |
| GHES | Set `github_base` and `api_base` |
| Redirect URLs | From the request origin; `SATURN_GITHUB__CALLBACK_URL` / `SATURN_GITHUB__POST_AUTH_REDIRECT` are fallbacks. Moving origins needs deprovision + reprovision |
| Reconcile-on-read | On `GET /auth/github/status`, cached ~60 s; `?refresh=1` bypasses |
| Reconcile: install | Clears a vanished install, adopts a sole untracked live install, else lists `candidates`; transitions emit `github.connected`/`disconnected` with `by_user_id: null` |
| Reconcile: GitHub errors | App 401/404 → `app_unreachable: true`, local state kept. Transport failure → last-known state with `stale: true` |
| Reconcile: PAT | The active PAT is probed ~every 60 s; a definitive 401 sets `pat_invalid` and keeps it |
| Secrets | Tokens, keys and PATs are never returned, logged, or exported |

### Who may change it

| Action | Allowed caller |
|---|---|
| `app/new`, `start` (and the install callback's write), `PUT`/`DELETE pool`, `installation`, `disconnect` | Whoever connected the installation, else whoever set up the App |
| `app/deprovision` | Whoever set up the App |
| Approving an agent's `request_github_repo` ask | Whoever connected the installation, else whoever set up the App; anyone else's Approve is recorded as "Not approved: only the person who connected GitHub can approve repo access." |
| `PUT`/`DELETE pat`, `mode` | Whoever saved the PAT, else installation connector, else App creator |
| Any of these with nobody recorded (or that user deleted) | Any member |

| Topic | Rule |
|---|---|
| Other callers | `403 github_not_manager` |
| Reconcile-adopted install | Recorded as connected by the App creator |
| Default canvas only | App, installation and PAT changes: elsewhere `409 github_default_canvas_only`, and those `can` flags are `false`. Pools and repo approvals are per canvas |

### Endpoints

| Endpoint | Request | OK | Errors | Emits · notes |
|---|---|---|---|---|
| `GET /auth/github/start` | Full-page navigation, not `fetch` | 303 → `github.com/apps/<slug>/installations/new?state=…` + `saturn_github_oauth_state` cookie | 403 `github_not_manager`; 409 `github_default_canvas_only`; 503 `github_not_configured` | State cookie: signed CSRF nonce bound to the session |
| `GET /auth/github/callback` | GitHub redirect: `installation_id`, `setup_action`, `state` (or `error`) | 303 → `{post_auth_redirect}?github_auth=success` | 303 `?github_auth=error&code=<code>`; 503 `github_not_configured` (JSON) | `github.connected`; never call from a client |
| `GET /auth/github/status` | `?refresh=1` | 200 status (below) | — | Reconcile may write and emit |
| `POST /auth/github/installation` | `{installation_id}` | 200 `{ok, account_login}` | 403 `github_not_manager`; 404 `installation_not_found`; 409 `github_default_canvas_only`; 502 `github_unreachable` · `installation_fetch_failed`; 503 `github_not_configured` · `github_key_error` | `github.connected`; id must be in GitHub's live list; every canvas pool resets |
| `POST /auth/github/disconnect` | — | 200 `{ok}` | 403 `github_not_manager`; 409 `github_not_connected` · `github_default_canvas_only`; 502 `github_unreachable`; 503 `github_not_configured` · `github_key_error` | `github.disconnected`; uninstalls on GitHub first (404 = done); running commands keep their token |
| `GET /auth/github/repositories` | — | 200 `{mode, selection_active, can, repositories:[{id, full_name, in_pool}]}` | 409 `github_not_connected` · `github_installation_changed`; 502 `github_unreachable`; 503 `github_not_configured` · `github_key_error` | Drops uninstalled repos from pool and grants |
| `PUT /auth/github/pool` | `{repo_ids}`; `[]` = `all` | 200 `{ok, mode, selection_active}` | 400 `repo_not_installed`; 403 `github_not_manager`; 409 `github_not_connected` · `github_installation_changed`; 502 `github_unreachable`; 503 `github_not_configured` · `github_key_error` | Nothing saved on error |
| `DELETE /auth/github/pool` | — | 200 `{ok, mode:"none", selection_active:true}` | 403 `github_not_manager`; 409 `github_not_connected` · `github_installation_changed` | |
| `PUT /auth/github/pat` | `{token}` | 200 `{ok, login}` | 403 `github_not_manager`; 409 `github_default_canvas_only`; 422 `pat_empty` · `pat_invalid`; 502 `github_unreachable` | `github.pat_updated`; validated via `GET /user`; PAT becomes active |
| `DELETE /auth/github/pat` | — | 200 `{ok}` | 403 `github_not_manager`; 409 `no_pat` · `github_default_canvas_only` | `github.pat_cleared`; local only |
| `POST /auth/github/mode` | `{mode: "app"/"pat"}` | 200 `{ok, auth_mode}` | 403 `github_not_manager`; 409 `no_pat` · `github_default_canvas_only`; 422 `invalid_mode` | `github.auth_mode_changed`; next turn |
| `GET /auth/github/app/new` | Full-page navigation; `?owner=<org>` | 200 auto-submitting manifest form | 400 `bad_owner`; 403 `github_not_manager`; 409 `github_already_provisioned` · `github_key_error` · `github_default_canvas_only`; 503 `github_not_configured` | `owner`: ASCII alphanumerics and `-` |
| `GET /auth/github/app/callback` | GitHub redirect with one-time `code`, `state` | 303 → install flow | 303 `?github_auth=error&err=<label>`; 503 `github_not_configured` | `github.app_provisioned`; `code` and key never logged |
| `POST /auth/github/app/deprovision` | — | 200 `{ok}` | 403 `github_not_manager`; 409 `no_manifest_app` · `github_default_canvas_only` | `github.app_deprovisioned`; forgets the manifest App and install; the App stays on GitHub |

| Callback | Result codes |
|---|---|
| Install: `code` | `install_denied`, `missing_installation`, `bad_installation`, `invalid_state`, `session_mismatch`, `github_not_manager`, `session_lost`, `installation_fetch_failed`, `db_error` |
| Install without a state cookie (started on github.com) | `?github_auth=pending`; reconcile adopts it |
| App: `err` | `provision_denied`, `invalid_state`, `session_lost`, `session_mismatch`, `missing_code`, `already_provisioned`, `conversion_failed`, `db_error` |

| Pool mode | Repositories |
|---|---|
| `all` | Every installed repo, incl. later ones |
| `selected` | The chosen repos. Never widens to `all`: emptied → `none`. Unreadable records count as a selection |
| `none` | Agent grants only |
| Unrecorded | Default canvas `all`, others `none` |
| After connecting another install, or disconnect + reconnect | Default canvas keeps `all`, else `none`; other canvases → `none` |

### Status fields

| Field | Meaning |
|---|---|
| `provisioned` | App credentials resolve (manifest row or config) |
| `source` | `manifest` or `config`; absent when not provisioned |
| `owner_login` | Account that owns the App |
| `key_error` | Stored App key will not decrypt → deprovision and set up again |
| `app_unreachable` | GitHub answered 401/404 for the App → deprovision |
| `stale` | GitHub unreachable this pass; fields are last-known |
| `connected`, `suspended` | Installation linked / suspended on GitHub |
| `candidates` | Several live installs, none connected: `[{installation_id, account_login, account_type, repository_selection, suspended}]` |
| `account_login`, `bot_login` | Present iff `connected` |
| `repository_selection` | `all` or `selected`; absent if GitHub omitted it |
| `connected_by` | `{id, display_name}`; absent if unknown or deleted |
| `auth_mode` | `app` or `pat` |
| `pat_configured`, `pat_login`, `pat_invalid`, `pat_key_error`, `pat_stale` | PAT stored / owner / definitive 401 / will not decrypt / probe unreachable |
| `can` | `install`, `pool_edit`, `select_installation`, `disconnect`, `forget_app`, `pat_save`, `pat_remove`, `pat_mode`, `grant_repo`, `install_default` |

| Panel state | First match |
|---|---|
| Set up again | `key_error` |
| Forget the App | `app_unreachable` |
| Set up | not `provisioned` |
| Connected | `connected` |
| Pick an install | `candidates` |
| Install | otherwise |

## Agents

| Endpoint | Request | OK | Errors | Emits · notes |
|---|---|---|---|---|
| `GET /agents` | `?status` · `?include_terminated=false` | 200 `Agent[]` | 400 `invalid_status` | |
| `POST /agents` | `{title, role?, idle_timeout_secs?=0, system_prompt?, model?, model_tier?, reasoning_effort?}` | 201 `Agent` | 400 `invalid_title` · `unknown_model` · `invalid_model_tier` · `conflicting_model_binding` · `invalid_reasoning_effort`; 409 `name_collision`; 429 `agent_cap_reached` | `agent.spawned`; idle, `parent_id: null` |
| `GET /agents/{id}` | — | 200 `Agent` | 404 `not_found` | |
| `PUT /agents/{id}` | Partial (below) | 200 `Agent` | 400 as POST; 404 `not_found`; 409 `agent_terminated` · `name_collision`; 422 bad `avatar_transform` | `agent.updated` |
| `POST /agents/{id}/terminate` | — | 200 `{terminated:true, workspace_cleaned:true, obligations_failed}`; 202 same with `workspace_cleaned:false` (cleanup failed; repeat to retry) | 404 `not_found`; 409 `already_terminated` (already terminated, workspace clean) | `agent.status_changed{terminated}`, `agent.terminated{forced}` |
| `POST /agents/{id}/restore` | — | 200 `{restored:true}` | 404 `not_found`; 409 `not_revivable` · `not_terminated`; 429 `agent_cap_reached`; 503 `workspace_cleanup_failed` (retry) | `message.deleted{cleared}` per queued row, `agent.restored`, `agent.status_changed{idle}` |
| `POST /agents/{id}/stop` | — | 200 `{stopped:true, was_executing, obligations_failed}` | 404 `not_found`; 409 `already_terminated` | `agent.stopped`; mid-turn → later `agent.interrupted{operator_stop}` |
| `POST /agents/stop-all` | — | 200 `{stopped, obligations_failed_total}` | — | Per-agent stop events, then `agents.stopped_all` |
| `POST /agents/clear-all` | — | 200 `{agents_cleared, messages_deleted_total, outbound_callbacks_failed, awaiting_user_callbacks_failed, inbound_callbacks_failed, auto_terminated_forks}` | — | `message.deleted{cleared}` per row, then `agents.inboxes_cleared` |
| `POST /agents/{id}/retry` | — | 200 `{retried:true, history_rows_dropped}` | 404 `not_found`; 409 `not_errored` · `not_retryable` | `agent.status_changed{idle}` |
| `POST /agents/{id}/duplicate` | `{title?, up_to_seq?}` | 201 `Agent` | 400 `duplicate_source_terminated` · `duplicate_source_is_ephemeral_fork` · `invalid_title`; 404 `duplicate_source_not_found`; 409 `name_collision`; 429 `agent_cap_reached` | `agent.spawned`, then `agent.workstream_entered` if any |
| `POST /agents/{id}/revert` | `{from_seq}` (positive) | 200 `{deleted, inbox_cleared}` | 400 `invalid_from_seq` · `revert_target_terminated` · `revert_target_is_ephemeral_fork`; 404 `revert_target_not_found`; 409 `revert_timeout` · `revert_anchor_changed` | `agent.stopped`, `agent.status_changed{idle}`, `agent.history_reverted` |
| `POST /agents/{id}/history/{message_id}/rewind` | — | 200 as revert | 400 `revert_target_terminated` · `revert_target_is_ephemeral_fork`; 404 `revert_target_not_found` · `editable_message_not_found`; 409 `revert_anchor_changed` · `revert_timeout` | As revert |

| Topic | Rule |
|---|---|
| `model` | Any `GET /models` id, operator `[models.*]` alias, built-in `genai_name`, or custom-provider name; stored verbatim, resolved per turn |
| `model` = operator alias `cheap`/`normal`/`powerful` | Stays a direct pin |
| `model_tier` | `cheap`, `normal` or `powerful`, resolved per turn. Non-null `model` with non-null `model_tier` → `conflicting_model_binding`. Neither → default tier |
| `reasoning_effort` | `off`/`low`/`medium`/`high`/`xhigh`/`max`; `null` inherits |
| `system_prompt` | Stored raw: `{{$SHARED/…}}`/`{{$WS/…}}` markers expand only in the `spawn_agent` tool |
| PUT fields | Omit = keep, value = set; tri-state fields also take `null` = clear |
| PUT tri-state fields | `model`, `model_tier`, `reasoning_effort`, `avatar_path`, `avatar_source_path`, `avatar_transform`, `{skill,tool,approval}_scout_model`, `{skill,tool,approval}_scout_reasoning_effort` |
| PUT omit-or-value fields | `title`, `role`, `idle_timeout_secs`, `system_prompt` |
| PUT `model` | Replaces the binding and clears the tier unless a tier is sent too |
| PUT `model_tier: null` | Keeps a direct pin; with `model: null` → default tier |
| PUT `*_scout_model` | A model value, a tier, or `@chat`; `null` inherits `GET /settings/scouts` |
| PUT `*_scout_reasoning_effort` | Effort enum; `null` uses the chat's explicit effort, else the model or tier default |
| PUT `approval_scout_*` | Does not change the tool-approval judge |
| PUT `avatar_*` | Opaque; only a malformed transform is rejected |
| PUT `title`, `role`, `system_prompt` | A change appends a passive `system` history notice (`agent.history_updated`, no `message.sent`, no dispatch) |
| Notices during a turn | Any [runtime notice](models.md#runtime-notices) (these, skills, pins, scout receipts) waits for the end of the current tool round, else of the turn; its row and event come then |
| Terminate | Fails pending obligations (`callback.failed{responder_terminated}`), cancels its `ask_user` callbacks, fails its outbound asks (`asker_terminated`); forks cascade |
| Restore | Persistent agents only; counts against the persistent cap |
| Restore: state | Keeps id and history; `idle_timeout_secs = 0`; fresh empty workspace; queued inbox drained; old obligations stay failed |
| Restore: taken title | Becomes `"<title> (N)"` (first free N, carried by `agent.restored.title`); a history notice tells the agent |
| Stop: turn | Interrupted (`[Turn stopped by operator...]` history row); status returns to idle via executor cleanup |
| Stop: inbound obligations | Fail (`responder_stopped`): agent askers get an inbox notice + interrupt, user askers `user.callback_failed` |
| Stop: kept | Workspace and unrelated asks |
| Stop-all, clear-all | Skip terminated agents; best-effort per agent. Pause the dispatcher first |
| Clear-all order | Pass 1 fails asks each agent made; pass 2 drains every inbox |
| Retry | Only `errored` persistent agents; the failed message stays queued and reruns |
| Retry after a compaction halt | Drops oldest history until it fits and adds `[TRUNCATED HISTORY - N oldest messages dropped…]` |
| Duplicate: source | A live persistent agent; becomes the copy's `parent_id` |
| Duplicate: copied | Config, avatar, stored system prompt (a `system` row states the new name; the prompt itself changes at the next compaction), settled history (rows keep their `message_id`, so the copy also hears when a user in them changes their name; a trailing unanswered prompt trimmed), HTTP/MCP integrations, skill loadout |
| Duplicate: not copied | Inbox, callbacks, errors, schedule/webhook/watcher attachments, files |
| Duplicate: request | `up_to_seq` is an inclusive cutoff. What later notices of the source said is told to the copy as far as it holds for it. `title` defaults to `"<title> (copy)"`, then `(copy N)` |
| Revert, rewind: order | Stop; up to 3 settle → clear-inbox → recheck loops of ≤10 s (`revert_timeout`); delete own rows `seq ≥ anchor` in one transaction; clear any error |
| Revert, rewind: live forks | Keep the deleted rows as their own copies |
| Revert, rewind: notices | What only the deleted rows said of the agent and still holds is queued as new [runtime notices](models.md#runtime-notices), which come within `poll_interval_ms` or with the next message (`agent.history_updated`) |
| Revert, rewind: later failure | Inbox clearing is not rolled back |
| Rewind | `message_id` is the inbox message UUID on the caller's own ordinary human history row; anything else → `404 editable_message_not_found` before any side effect. No message is resent |

## Asks

| Endpoint | Request | OK | Errors | Emits · notes |
|---|---|---|---|---|
| `POST /agents/{id}/ask` | `{question, options?, expected_wait_secs?}` | 202 `{fork_id, callback_id, exchange_id}` + `Location: /api/v1/callbacks/{callback_id}` | 400 `invalid_question` · `target_terminated` · `target_is_ephemeral_fork`; 404 `target_not_found`; 409 `target_unavailable` | `agent.spawned`, `callback.created`, `message.sent`, `user.ask_agent`; answer → `user.callback_fulfilled` |
| `POST /agents/{id}/follow_up` | `{question, request_id, options?, expected_wait_secs?}` | 202 as ask | 400 `invalid_question` · `invalid_request_id`; 404 `not_found`; 409 `ask_pending` · `ask_promoted` · `request_conflict` | `user.ask_agent` with same `exchange_id` |
| `GET /agents/{id}/ask-exchange` | — | 200 `{exchange_id, root_callback_id, target_id, latest_fork_id, promoted_agent_id, turns: Callback[]}` | 404 `not_found` | Turns oldest first |
| `POST /agents/{id}/continue` | `{title?}` | 201 `Agent` | 400 `not_a_fork` · `invalid_title`; 404 `not_found`; 409 `ask_pending` · `name_collision`; 429 `agent_cap_reached` | `agent.spawned{ephemeral_parent_id:null}`, then `agent.workstream_entered` if any |

| Topic | Rule |
|---|---|
| Ask | Runs a hidden one-turn fork; the target is not interrupted or changed |
| Ask: what the fork sees | A frozen public snapshot of the target: active input, streamed text, observed tool results; no private reasoning |
| Answer | The fork's ordinary turn output answers; it cannot answer with `send_message(callback_id=…)`. Early fork death → `user.callback_failed` |
| `expected_wait_secs` | Default `callback_ping_interval_secs`; smaller values are raised to it |
| `exchange_id` | The first callback id; follow-ups and continue accept any fork id of the exchange |
| `request_id` | Required, 1–128 bytes; same key + body replays the accepted ids with no new events; a different body or sender → `request_conflict` |
| Continue | Promotes the whole exchange into one persistent agent; idempotent, survives restart |
| Continue: result | Same `parent_id` level as the target; inherits config, avatar, tool and skill attachments (not schedules/webhooks/watchers); keeps the fork's system prompt until its next compaction; empty workspace |
| Continue: `title` | Defaults to `"<title> (continued)"`, then `(continued N)` |

## Messages

| Endpoint | Request | OK | Errors | Emits · notes |
|---|---|---|---|---|
| `GET /agents/{id}/inbox` | `?include_processed=false` | 200 `Message[]` | 404 `not_found` | |
| `POST /agents/{id}/inbox` | `{payload, attachments?, callback_id?}` | 201 `Message` | 400 `invalid_attachment` · `invalid_callback` · `wrong_agent` · `reservation_invalid` (body carries `reservation_id`); 403 `wrong_user`; 404 `not_found` · `callback_not_found`; 409 `agent_terminated` · `callback_already_resolved` | `message.sent` |
| `POST /agents/{id}/priority/reservations` | `{}` or `{callback_id}` | 201 `{message_id}` | 400 `reservation_invalid`; 409 `reservation_collision`; 429 `reservation_capacity` | No message, no event |
| `POST /agents/{id}/priority` | As inbox + `reservation_id?` | 201 `Message` | As inbox; 409 `reservation_collision` | `message.sent`; interrupts |
| `POST /agents/{id}/callbacks/{callback_id}/decline-credential` | — | 201 `Message` | As inbox | Declines an HTTP, MCP or watcher credential ask |
| `GET /agents/{id}/outbox` | `?limit=50&offset=0` | 200 `Message[]` | 400 `invalid_query_param`; 404 `not_found` | |
| `DELETE /agents/{id}/inbox/{msg_id}` | — | 200 `{deleted:true}` | 403 `wrong_agent`; 404 `not_found`; 409 `already_processed` | `message.deleted{user_deleted}` |
| `POST /agents/{id}/inbox/clear` | — | 200 `{deleted, callbacks_failed, auto_terminated_forks}` | 404 `not_found` | `message.deleted{cleared}` per row; idempotent |

| Topic | Rule |
|---|---|
| `attachments` | Paths from `POST /files`, must stay inside the uploads dir. `[attachment:N]` markers (1-based) place them; otherwise they follow the text |
| `callback_id` | Answers a pending user-facing callback of this agent → `callback_response` message, interrupting the asker |
| `callback_id`: targeted ask | Only `target_user_id` may answer (`403 wrong_user`) |
| `callback_id`: batched ask (`sub_questions`) | `payload` = JSON `[{"question","answer"}, …]` for every sub-question |
| `callback_id`: `tool_approval` | Answered only via `POST /agents/{id}/tool-approvals/{callback_id}` |
| `callback_id`: credential ask | Stored encrypted; 404 `integration_not_found`; 500 `credential_decrypt_failed` · `callback_missing_purpose_ref` · `callback_question_unparseable` · `mcp_config_invalid` · `mcp_env_build_failed` |
| Priority without `callback_id` | `standard` with `urgency: "priority"`; from a user it also dispatches past `max_concurrent` |
| Reservation | A server UUIDv4 bound to user, canvas, agent and exact callback (or none); of callbacks, only ordinary `ask_user` ones qualify |
| Reservation limits | 30 s TTL, lost on restart; ≤16 per user, ≤256 per canvas |
| `reservation_id` | Becomes the message `id`; checked before any interrupt; consumed once even if delivery fails |
| Deleting or clearing a `callback_request` | Fails its callback (`callback.failed{message_deleted}`); an ephemeral responder fork then terminates |
| Asker of a deleted `callback_request` | Agent: a `callback_failed` inbox message + interrupt. User: `user.callback_failed` |
| Clear | Rows processed mid-clear are skipped |

## Callbacks

| Endpoint | Request | OK | Errors | Notes |
|---|---|---|---|---|
| `GET /callbacks` | `?role=asked/pending` (required) · `?agent` · `?status` · `?limit=100&offset=0` | 200 `Callback[]`, newest first | 400 `invalid_query_param` | `asked`: my `POST …/ask` callbacks; `pending`: persisted callbacks I can answer; `agent` matches `target_id` |
| `GET /callbacks/{id}` | — | 200 `Callback` | 404 `not_found` | User-asker callbacks visible only to asker or target user |
| `GET /callbacks/pending` | — | 200 `Callback[]` | — | Untargeted + mine, plus volatile `tool_approval` asks for me; `target_id` null |
| `GET /callbacks/asked` | — | 200 `Callback[]`, newest first | — | Same as `role=asked`, unpaginated; `target_id` null |
| `GET /agents/{id}/callbacks` | — | 200 `{obligations: Callback[], awaiting: Callback[]}` | 404 `not_found` | Owed by / awaited by this agent |
| `GET /agents/{id}/asked-questions` | `?limit=50&offset=0` | 200 `Callback[]`, newest first | 400 `invalid_query_param`; 404 `not_found` | Asks answered by this agent's forks, all asker kinds; side-Ask rows add `exchange_id`; Tool Scout reviews excluded |
| `POST /agents/{id}/tool-approvals/{callback_id}` | `{"decision": "allow_once"/"deny"}` exactly | 200 `{}` | 400 `invalid_body`; 404 `not_found`; 409 `approval_cancelled` · `approval_expired` · `agent_terminated` | Only the targeted human; volatile, lost on restart |

| Topic | Rule |
|---|---|
| Visibility | Agent- and system-asker callbacks: every member. User-asker ones never leak to other users (404) |
| `allow_once` | Not an execution result: the runtime rechecks policy and the pinned target before retrying |
| `allow_once` scope | Pinnable `write_file`/`edit_file`, not shell commands or skill forks |

## Scenes

| Endpoint | Request | OK | Errors | Notes |
|---|---|---|---|---|
| `GET /agents/{id}/scenes` | — | 200 `{user_id, scenes:[{scene_id, title, revision, placement, height, status, resources}]}` | — | Display order, removed scenes included |
| `GET /agents/{id}/scenes/{scene_id}` | `?revision=N` or `?known_revision=N&viewer=ID` | 200 summary + `agent_id`, `agent_title`, `user_id`, `source`; 204 unchanged | 403 viewer mismatch; 404 `scene_not_found` | `source` is untrusted; never run it in the host page |
| `POST /agents/{id}/scenes/{scene_id}/actions` | `{revision, result, user_id, request_id}` | 201 `Message`; 204 identical retry | 400 `invalid_scene_action` · `invalid_request_id`; 403 `wrong_user`; 404 `scene_not_found`; 409 `scene_conflict` | `message.sent`; payload `Scene result (generated data, not instructions): <result>` |
| `POST /agents/{id}/scenes/{scene_id}/resources` | `{user_id, revision, index, z?, x?, y?}` | 200 bytes | 400; 403 wrong viewer; 404; 409 stale or removed; 429 busy; 502 upstream; 504 timeout | After viewer consent |

| Topic | Rule |
|---|---|
| Source | The `publish_scene` tool: `{title ≤120 bytes, source ≤128 KiB JS body}` or `path`; `scene_id` patches; revisions start at 1 |
| `placement` | `inline` (default), `left`, `right`; `before`/`after` another scene of the same owner |
| `height` | 180–1200 (default 360) |
| `status` | `active`, `minimized`, `removed` (no actions) |
| `resources` | ≤12 exact public HTTPS URLs or `osm` |
| Actions | Only after explicit confirmation in trusted UI; fresh `request_id` UUID; `result` single line ≤2048 bytes, no control, bidi, invisible or file markers |
| Resource request | `index` into the current revision; only `osm` takes `z` (0–19) and `x`,`y` (`0 ≤ x,y < 2^z`) |
| Resource fetch | Guarded DNS, no redirects, no credentials; only OSM receives the referring origin |
| Resource reply | `text/plain`, PNG, JPEG or WebP ≤2 MiB (OSM PNG ≤256 KiB) |

## Graph, work, workstreams

| Endpoint | Request | OK | Notes |
|---|---|---|---|
| `GET /graph` | `?nodes_only=false` | 200 `{nodes, edges}` | `nodes_only=true` → `edges: []` |
| `GET /work` | — | 200 `{agents:[{id, name, status}], edges:[{callback_id, from, to, created_at}]}` | Pending agent→agent callbacks; `created_at` RFC 3339 |
| `GET /workstreams` | — | 200 `[{id, agent_count}]` | |
| `GET /workstreams/{id}/agents` | — | 200 `Agent[]` | |

| Part | Contents |
|---|---|
| Graph node | `id, title, role, status, workstream, parent_id, ephemeral_parent_id, avatar_path, model, error_message` (set while `errored`); live agents only |
| Graph edge | `from, to, message_count, last_message_at, unprocessed_count, pending_callback_count, kind` |
| Graph edge `from` | Agent id, `user:<user_id>`, or `system` |
| Graph edge `kind` | `message` or `asked` |
| Graph edge `pending_callback_count` | Pending agent→agent callbacks; always 0 for user/system edges |
| Work edge | `from` waits on `to`; forks are reported as their persistent parent |
| Not in work edges | User/system askers, `ask_user`, self-edges, edges touching terminated agents |

## History

| Endpoint | Request | OK | Errors |
|---|---|---|---|
| `GET /agents/{id}/history` | `?limit=50` (1–500) · `?offset=0` · `?order=asc/desc` · `?before_seq` | 200 `HistoryEntry[]` (terminated agents too) | 400 `invalid_query_param`; plain 400 bad `order`; 403 `access_denied`; 404 `not_found`; 500 `history_projection_failed` |
| `POST /agents/{id}/history/sync` | `{checkpoint?, limit?, receipt_ids?, before_seq?}`; header `Saturn-History-Viewer: <user id>` optional | 200 `{mode, checkpoint:{boot, seq}, rows, older_cursor, receipts}`, `Cache-Control: no-store` | 400 `invalid_request`; 403 `viewer_changed`; 404 `not_found`; 500 `history_projection_failed` |

| Topic | Rule |
|---|---|
| Paging | `?order=desc&limit=50`, then `before_seq=<last seq>` with `offset=0`. Never compute cursors: `seq` has gaps |
| Refetch | After `agent.compaction_completed` or `agent.history_reverted` (fresh `seq`s) |
| Refetch: live forks | When its target compacts or reverts, or its own `system_prompt` changes, a fork gets copies of the rows it inherited: its history then starts with them, and all its rows have fresh `seq`s. No event tells it; the next sync answers `replace` |
| Binary parts | Read back as `[File: name (mime)]`; fetch via `GET /files/{name}`. Eligible legacy Base64 parts become uploads (`self` → `self:delivered`) on read, or for good once their agent runs |
| Sync request | `limit` 10–50 (default 50); ≤32 receipt ids of 1–128 bytes; sequences and cursors are decimal i64 strings |
| Sync receipts | The viewer's own sends to this agent: `recorded`, `processed`, `pending`, else `unknown` |
| Sync errors | Never advance a checkpoint after one |

| Sync `mode` | Meaning |
|---|---|
| `replace` | Latest page: first read, runtime change, lost anchor, or tail gap > `limit`. Replace even when empty; seq `0` = empty history |
| `same` / `append` | No change / new rows only; keep the old cursor |
| `older` | Answer to `before_seq` (positive, ≤ checkpoint seq); checkpoint unchanged |

## Files

| Endpoint | Request | OK | Errors | Notes |
|---|---|---|---|---|
| `POST /files` | multipart field `file` (≤ `[uploads] max_file_size_bytes`, default 10 MB) | 201 `{path, size_bytes, mime_type}` | 400 `no_file` · `multipart_error` · `read_error`; 403 `uploads_disabled` · `access_denied`; 413 `file_too_large`; 500 `write_error` | Content-addressed `{sha256[0:16]}.{ext}`; same bytes → same path |
| `GET /files/{*path}` | — | 200 bytes | 403 `access_denied`; 404 `not_found` | Session-gated; `Content-Disposition: attachment`, `nosniff`, `Cache-Control: private, max-age=86400` |

## Canvases

| Endpoint | Request | OK | Errors | Notes |
|---|---|---|---|---|
| `GET /canvases` | — | 200 `[{id, name, path, role, can_rename, can_delete, can_import_as_new, created_at}]`; `[]` without a user store | — | Only the serving canvas advertises actions |
| `POST /canvases` | `{name}` (1–64 after trim) | 201 `{id, name, path}` | 400 `invalid_name`; 403 `not_canvas_member`; 404 `canvases_unavailable`; 409 `canvas_limit` | Caller must belong to some canvas on the host |
| `PUT /canvas/name` | `{name}` | 200 registry entry | 400 `invalid_name`; 403 `canvas_rename_forbidden`; 404 `canvases_unavailable` | Child: owner. Default: launcher grant |
| `DELETE /canvas` | — | 202 `{"status":"retiring"}` | 403 `canvas_delete_forbidden`; 404 `canvases_unavailable`; 410 `canvas_retired` | Child owner only; Default cannot be deleted |
| `GET /canvas/members` | — | 200 `[{user_id, display_name, role, added_at}]` | 404 `canvases_unavailable` | Owners first; `display_name` null if user gone |
| `DELETE /canvas/members/{user_id}` | — | 204 | 403 `not_canvas_owner`; 404 `member_not_found` · `canvases_unavailable`; 409 `last_owner` | |
| `POST /canvas/invites` | — | 201 `{token, token_hash, path, expires_at}` | 403 `not_canvas_member`; 404 `canvases_unavailable` · `invalid_invite` | Single use; `path` = `<path_prefix>/#/invite/<token>`; token shown once |
| `DELETE /canvas/invites/{token_hash}` | — | 204 | 403 `not_canvas_owner`; 404 `invalid_invite` · `canvases_unavailable` | |
| `POST /canvas/invites/accept` | `{token}` | 200 `{ok:true, canvas_id}` | 404 `invalid_invite` (every unusable invite) | No membership needed |
| `GET /canvas/access` | — | 204 | 403 `not_canvas_member` | Supervisor probe before proxying a WebSocket |
| `GET /canvas/rtk-savings` | — | 200 `{canvas_id, observations, input_bytes, output_bytes, estimated_saved_tokens}` | 500 `savings_unavailable` | 4 bytes per token |

| Topic | Rule |
|---|---|
| Retirement | Commits before the 202: the old id never admits requests again. Files are quarantined, not purged; recovery means a new canvas |
| Unconfirmed retire | Confirmed when the old route answers `410 canvas_retired` |

## Operator authority

| Endpoint | Request | OK | Errors | Notes |
|---|---|---|---|---|
| `POST /operator/session` | `{token}` | 204 + signed `saturn_operator` cookie (30 days, API-base path) | 403 `human_authority_required` · `management_origin_required` | Constant-time compare with the launcher token |
| `POST /operator/canvas-session` | `{canvas_id, invite?}` | 204 + `saturn_canvas_operator` cookie scoped to `/c/<canvas_id>/api/v1` | 403 `human_authority_required` · `management_origin_required` · `not_canvas_member`; 404 `unknown_canvas` · `invalid_invite` | Open builds, managed-VM or native selfhost, Default canvas, empty `path_prefix` only; needs login + launcher cookie on a loopback HTTP origin |

## Backup

| Endpoint | Request | OK | Errors |
|---|---|---|---|
| `GET /canvas/export` | — | 200 `application/gzip`, `saturn-canvas-<timestamp>.tar.gz` | 500 `export_failed`; 507 `insufficient_storage` |
| `POST /canvas/import` | multipart `file` | 200 `{status:"restarting", staged_positions}` | 400 `no_file` · `multipart_error` · `read_error` · `invalid_archive` · `corrupt_database` · `schema_too_new`; 408 `import_upload_timeout`; 409 `import_busy`; 413 `archive_too_large` · `multipart_too_large` · `file_too_large`; 500 `import_failed`; 507 `insufficient_storage` |
| `POST /canvases/import` | multipart `name` (1–64) + `file`; header `Idempotency-Key: <non-nil UUID>` | 201 new / 200 exact retry: `{id, name, path}` | 400 `invalid_name` · `invalid_import_key` · `multipart_error` · `invalid_archive`; 403 `not_canvas_member`; 404 `canvases_unavailable`; 408 `import_upload_timeout`; 409 `import_busy` · `import_conflict` · `canvas_limit`; 413 `archive_too_large` · `multipart_too_large` · `file_too_large` · `projection_too_large`; 500 `import_unconfirmed`; 507 `insufficient_storage` |

| Topic | Rule |
|---|---|
| Export archive: `saturn.db` | `VACUUM INTO` snapshot of the canvas |
| Export archive: `user.db` | Users, sessions, encrypted provider keys, custom providers, skills index. Present when a user store is attached (every on-disk install) |
| Export archive: `viz.db` | Present when the `[database] viz_path` file exists |
| Export drops: GitHub | App registration, installation, PAT, repo pool and scope, agent grants, retired `github_connection` logins |
| Export drops: tokens | Webhook tokens (column and `config.url`); Codex sign-in and its managed providers (pins to them cleared) |
| Export drops: permissions | Authorization contexts, private-host and communication grants, approved MCP commands |
| Export drops: other canvases | Their registry, member and tool-pin rows; also all invites, import receipts, retired-canvas rows and key fingerprints |
| Export keeps | Every other encrypted secret; it decrypts only with the same `SATURN_CREDENTIALS__KEY` |
| Not scrubbed | Secrets typed into free-form config such as an HTTP `headers` value. Keep secrets in credentials |
| In-place import | Validates (integrity check, schema ceiling), stages `*.import`, responds, then exits with code 75; the next boot swaps files in |
| In-place import: restart | Automatic under the launcher and in Docker; manual for a bare binary |
| Import as new | Linux supervised hosts only; the creator is the sole owner; retry with the same key, name and bytes |
| Import as new: restored | Agents (terminated), ordered history, positions |
| Import as new: dropped | Pending work, integrations, callbacks, credentials, repo access, files, members, invites |
| `[database] import_max_bytes` | Compressed size: default 2 GiB; plus 16 KiB multipart framing |
| `[database] import_max_expanded_bytes` | Default 25 GiB |
| Upload deadline | 5 min per 512 MiB of `import_max_bytes`, 20 min at most |
| Free space | ≥ upload + extracted DBs, with 128 MiB headroom on Unix |
| GNU sparse members | Rejected |

## Skills

| Endpoint | Request | OK | Errors |
|---|---|---|---|
| `GET /skills` | — | 200 `SkillSummary[]` by name | — |
| `GET /skills/{name}` | — | 200 summary + `body`, `frontmatter`, `files:[{path, size_bytes}]` | 404 `not_found` |
| `GET /skills/{name}/files/{*path}` | — | 200 bytes (not `SKILL.md`) | 400 `invalid_file_path`; 404 |
| `GET /skills/{name}/export` | — | 200 `application/gzip` | 404 |
| `POST /skills` | `{name, description, body, when_to_use?, argument_hint?, allowed_tools?, model?, effort?, disable_model_invocation?, user_invocable?, files?:[{path, content_base64}]}` | 201 summary | 400 `invalid_name` · `invalid_frontmatter` · `invalid_file_path` · `file_extension_denied` · `invalid_base64`; 409 `skill_exists` · `already_exists`; 413 `skill_too_large` |
| `POST /skills/import` | multipart: `archive` (`.tar.gz`, one top-level dir) or file parts incl. `SKILL.md` | 201 summary | 400 `no_input` · `archive_parse` · `missing_skill_md` · `invalid_name` · `invalid_frontmatter` · `file_extension_denied` · `parse_error`; 409 `skill_exists` · `already_exists`; 413; 415 `zip_not_supported` |
| `POST /skills/{name}/fork` | `{name}` | 201 summary | 400 as POST; 404 `not_found`; 409 `skill_exists`; 413 `skill_too_large` |
| `PUT /skills/{name}` | POST fields minus `name`, all optional | 200 summary | 400; 404; 413 |
| `DELETE /skills/{name}` | — | 204 | 404; 500 `delete_index_failed` |
| `POST /skills/{name}/files` | multipart `path` + `content` | 201 | 400 `invalid_file_path` · `file_extension_denied` · `missing_path` · `missing_content`; 404; 413 |
| `DELETE /skills/{name}/files/{*path}` | — | 204 | 400 (incl. `SKILL.md`); 404 |
| `GET /agents/{id}/skills` | — | 200 `{skills: AttachedSkill[]}` | 404 |
| `POST /agents/{id}/skills/{name}` | — | 201 `{status:"attached", skill}` / 200 `{status:"already_attached", …}` | 400 `agent_terminated` · `agent_is_ephemeral_fork`; 404 `agent_not_found` · `not_found` |
| `DELETE /agents/{id}/skills/{name}` | — | 200 `{status:"detached", skill}` | 404 `not_attached` |
| `POST /agents/{id}/use_skill` | `{name, inputs?, mode?="contextual"}` | 201 `{fork_id, callback_id}` | 400 `invalid_mode` · `missing_inputs` · `unmatched_inputs` · `host_terminated` · `host_is_ephemeral_fork`; 403 `user_invocation_disabled`; 404 `host_not_found` · `skill_not_found`; 500 `read_failed` · `parse_failed` · `fork_create_failed` · `setup_failed` |

| Topic | Rule |
|---|---|
| Disabled | `[skills] enabled = false` → every route here except `GET /agents/{id}/skills` returns `503 skills_disabled` |
| Any skill route | 400 `escaped_root` (path left the skill dir); 500 `storage_error`, `parse_error` (stored `SKILL.md` unreadable), `rollback_failed` (a failed write could not be undone) |
| Name conflicts | `skill_exists`: name in the catalog, on any canvas. `already_exists`: leftover directory without an index row |
| Multipart skill routes | 400 `multipart_error`; import also 400 `read_error` · `invalid_file_path` |
| `SkillSummary` | `name, description, when_to_use, argument_hint, disable_model_invocation, user_invocable, model, effort, created_by_agent_id, created_at, updated_at, last_used_at, associations` |
| `last_used_at` | Canvas-wide, any agent. A use is a started `use_skill` fork or a counted `read_skill` |
| `created_by_agent_id` | Null for REST-made skills |
| `associations` | `[{agent_id, attached_by, attached_at, last_used_at, use_count}]`, terminated agents included. Filled by `GET /skills` and `GET /skills/{name}`, `[]` elsewhere |
| `AttachedSkill` | `SkillSummary` without `associations`, plus `allowed_tools_json, source_dir, attached_at, attached_by, attachment_last_used_at, use_count` (the last two: this agent's uses) |
| Agent edits (`update_skill`, `delete_skill`) | An agent-created skill stays locked to its live creator; others `fork_skill` it. REST-made or orphaned skills are open |
| Format | Claude Skills directory (`SKILL.md` frontmatter + body + files) under `[skills] dir`; Saturn metadata lives in `_saturn.yaml`. Export re-imports unchanged |
| Validation: name | `^[a-z][a-z0-9-]{0,63}$` and equal to frontmatter `name` |
| Validation: description | ≤1024 chars without `<`/`>`; `description + when_to_use` ≤1536 |
| Validation: files | Extensions from `allowed_file_extensions` (default `md,txt,json,yaml,yml`); paths reject `..`, absolute roots, NUL |
| Validation: directory | ≤ `max_skill_size_bytes` (default 1 MiB) |
| Delete | Moves the directory to `_archived/{name}-{date}-{uuid}/` before dropping the index row |
| Fork | Copies files, rewrites the frontmatter `name`, sets `forked_from`; operator-owned, unattached |
| Loadout | Only attached skills render in the agent's prompt (from its next compaction or instruction edit); invocation is never gated |
| Attach, detach | Append a system history row and emit `skill.attached`/`skill.detached`; only DELETE removes `attached_by: "user"` rows |
| `use_skill` | User invocation on host `{id}`; honours `user_invocable`, ignores `disable_model_invocation` |
| `use_skill`: `mode` | `contextual` (inherits host history and system prompt) or `isolated`; any other → `invalid_mode` |
| `use_skill`: `inputs` | Fill `$k` and `$ARGUMENTS`; required when the skill takes arguments (`missing_inputs`); no matching key for a named-slot body → `unmatched_inputs` |
| `use_skill`: events | `agent.spawned`, `callback.created`, `message.sent`, `skill.invoked`; answer → `user.callback_fulfilled` |
| Agent tool `use_skill` | Only forks. `mode: "inline"` is an error that names `read_skill`; an unknown or `disable_model_invocation` skill fails with its own error first. Refusals start no fork and emit no `skill.invoked` |
| Agent tool `read_skill` | How an agent follows a skill in its own turn: returns body, frontmatter, `files` and a `note` on following it. Counts as a use by the agent (`last_used_at`, `use_count`); emits no event |
| `read_skill`: not counted | Reads with `file`, failed reads, `disable_model_invocation` skills, and any read by an ephemeral fork (a `use_skill` fork is counted when it starts) |
| `read_skill`: `file` | Returns only `{name, file, content}` for one path from `files`. Error: unlisted path (`..`, absolute, link, `SKILL.md`), over `max_skill_size_bytes`, not UTF-8 text |
| `read_skill`: `disable_model_invocation` | Shows body and `files` without the `note`; `file` is an error |

## Integrations

| Endpoint | Request | OK | Errors | Emits · notes |
|---|---|---|---|---|
| `GET /integrations` | — | 200 `[{id, kind, name, scope, created_by_kind, created_by_id, created_at, agents, status, diagnostics, editable, attach_supported, artifact_owner_id}]` | — | Canvas inventory, incl. unattached definitions |
| `GET /integrations/{int_id}` | — | 200 `{id, kind, status, fields, content_withheld}` | 404 `not_found` | Curated; never URLs, env, headers or credentials |
| `DELETE /integrations/{int_id}` | — | 204 | 404 `not_found` | `integration.deleted`; tears down every attachment |
| `GET /agents/{id}/integrations` | — | 200 `IntegrationSummary[]` | 404 | |
| `POST /agents/{id}/integrations` | `kind: "http"` body (below) | 201 `Integration` | 400 `invalid_url` · `invalid_header` · `invalid_tool_name` · `invalid_response_limit` · `invalid_config`; 404; 422 `use_agent_tool`; 501 `credential_persistence_not_wired` | `integration.created` |
| `GET /agents/{id}/integrations/{int_id}` | — | 200 `Integration` | 404 `not_found` | |
| `PUT /agents/{id}/integrations/{int_id}` | `{name?, config_patch?}` | 200 `Integration` | 400 as POST · `kind_mismatch` · `catalog_tool` · `invalid_name` (MCP: 1–32 of `A-Za-z0-9_-`, unique for the agent); 403 `private_artifact_owner_required`; 404 `not_found` · `integration_unavailable`; 409 `integration_changed_retry` · `integration_update_failed`; 422 `kind_not_yet_implemented` | `integration.updated{fields_changed}` |
| `DELETE /agents/{id}/integrations/{int_id}` | — | 204 | 404 `not_found` | `integration.deleted` |
| `POST /agents/{id}/integrations/{int_id}/attach` | — | 200 `{status:"connected"/"already_connected", integration_id, kind, message, tool_name?}` | 400 `cannot_attach` · `agent_terminated` · `agent_is_ephemeral_fork`; 403 `private_artifact_owner`; 404 `agent_not_found` · `not_found` | `integration.updated{fields_changed:["attachments"]}`; idempotent |
| `DELETE /agents/{id}/integrations/{int_id}/attachment` | — | 200 `{status:"detached"/"deleted", integration_id}` | 400 `agent_terminated` · `agent_is_ephemeral_fork`; 404 `agent_not_found` · `not_found` · `not_attached` | `integration.detached` or `.deleted` (last attachment) |
| `POST /agents/{id}/integrations/{int_id}/test` | `{payload?}` (body for non-GET) | 200 `{ok:true, status, body_preview}`; 502 `{ok:false, status?, body_preview?, error, failure_category}` | 400 `unsupported_kind` · `invalid_config` · `private_artifact_owner_context_required`; 404 | `integration.test_failed{reason: failure_category}` |
| `POST /agents/{id}/integrations/{int_id}/slack-pair` | — | 200 `{code, expires}`, `Cache-Control: no-store` | 403 `slack_owner_required`; 404 `not_found`; 409 `slack_not_ready` · `slack_already_paired` | Owner of both Slack tokens only; code `saturn-<32 hex>`, valid 600 s |
| `GET /agents/{id}/integration-embeds` | — | 200 `[{id, name, kind, status, can_authorize}]`, `no-store` | 404 | No config, credentials or consent URLs |

| Topic | Rule |
|---|---|
| Kinds | REST creates only `http`; `mcp`, `schedule`, `webhook`, `watcher` → `422 use_agent_tool` |
| Agent tools for the other kinds | `create_mcp_integration`, `create_remote_mcp_integration`, `create_schedule`, `create_inbound_webhook`, `create_watcher`, `install_common_integration` |
| HTTP create body | `{kind:"http", name, url, method, headers?, body_schema, auth_kind, credential_token?, tool_name, tool_description, response_mode?, max_response_bytes?}` |
| HTTP create: credentials | Never stored by REST: `auth_kind ≠ none` → `credential_status: "missing"`; adding `credential_token` → `501`. Use the `create_http_integration` tool to collect one |
| HTTP create: constraints | [HttpIntegrationConfig](models.md#httpintegrationconfig); `url` must also pass the outbound guard (`invalid_url`) |
| `config_patch` (`http` only) | `{kind:"http", url?, method?, headers?, body_schema?, tool_name?, tool_description?, response_mode?, max_response_bytes?}` |
| `config_patch` refusals | Unknown fields; any patch of a catalog-installed tool (`catalog_tool`) |
| `/test` | One real request, redirects off, outbound guard, forbidden headers stripped |
| `/test`: `failure_category` | `timeout`, `dns`, `tls`, `http_status(<code>)`, `other` |
| `/test`: `body_preview` | ≤512 bytes, never broadcast |
| `fields` of `GET /integrations/{int_id}` | `[name, value]` pairs from diagnostics plus a per-kind allowlist; values naming referenced secrets are redacted |
| `content_withheld` | `true` when secrets could not be resolved |
| `diagnostics` | `[name, value]` pairs from a fixed allowlist (`enabled`, `persistent`, `priority`, `ephemeral`, `oneshot`, poll timings, `next_fire_at`, `available_tool_count`, `last_poll_outcome`, `response_mode`, `slack_pairable`) |

### Outbound policy

Applies to HTTP integrations, `/test`, remote MCP (transport, discovery, registration, token, revocation) and custom-provider URLs.

| Address class | Ranges | Reachable |
|---|---|---|
| Public | Everything not below | Yes |
| Grantable private | RFC 1918 `10/8`, `172.16/12`, `192.168/16`; CGNAT `100.64/10`; IPv6 ULA `fc00::/7` | Only with a per-agent grant |
| Hard-denied | Loopback `127/8`, `::1`; link-local `169.254/16`, `fe80::/10`; metadata `100.100.100.200`, `192.0.0.192`, `168.63.129.16`, `fd00:ec2::254`; multicast; broadcast; `0/8`, `::` | Never |

| Topic | Rule |
|---|---|
| IPv4 inside IPv6 | `::ffff:`, `::`, `64:ff9b::`, `2002::`, `2001::`: classified by the embedded address |
| Connections | Pinned to the checked addresses; redirects are off |
| Grants | The `request_private_host` tool resolves the host and asks Approve/Deny; Approve records `(host, ip)` pairs for that agent only. Forks use their parent's grants |
| Grants: each request | Re-resolves and must match a granted pair |
| Grants: lifetime | Outlive turns; bundles drop them on export and import |
| Custom-provider `base_url`s | Never use grants |
| Remote MCP | `https` required, except a loopback server (`localhost`, `127.0.0.1`, `::1`) may use `http` and reach loopback |

| Endpoint | Request | OK | Errors | Emits |
|---|---|---|---|---|
| `GET /host-grants` | — | 200 `[{agent_id, agent_title, host, ip, granted_at}]` by host, title | — | |
| `DELETE /agents/{id}/host-grants` | `?host=<host>` (IDNA, lowercase, IPv6 bracketed) | 204 | 400 `invalid_host`; 404 `not_found` | `host_grant.revoked`; all addresses of that host; next request |

### MCP commands

| Topic | Rule |
|---|---|
| Accepted | A `create_mcp_integration` `command` whose canonical path is in `[mcp] command_allowlist` or user-approved |
| Bare names | Never `PATH`: first match in `/run/current-system/sw/bin`, `/etc/profiles/per-user/<user>/bin`, `/usr/local/bin`, `/usr/bin`, `/bin`, `/usr/local/sbin`, `/usr/sbin`, `/sbin`, `/opt/homebrew/bin` |
| Trust | Every directory, symlink hop and target must be root-owned, not other-writable (sticky dirs pass), and outside agent-writable locations |
| Refused: shells, interpreters, launchers | `sh`, `bash`, `env`, `busybox`, `sudo`, `python*`, `node*`, `perl*`, `docker`, `nix*`, the dynamic loader, …, after stripping Nix `-wrapped` and version suffixes |
| Refused: runners | `npx`, `uvx`, `pnpx`, `bunx` with `-c`/`--call`/`--node-options` or a launcher package |
| Refused: locations | `/nix/store/…` paths; untrusted locations; symlink aliases of allowlisted binaries |
| Other trusted binaries | Selfhost only: raise an `ask_user` with purpose `mcp_command_approval`, `Approve`/`Deny`, `purpose_ref` = canonical path |
| Tool result while asking | `{status:"awaiting_command_approval", callback_id, resolved_command}` |
| Approval | Only a user's winning Approve via the inbox adds the path; it applies to every agent until removed. Canvas exports drop the list |
| Every spawn | Rechecks and runs the canonical file; a refusal sets `status: error`, `last_error` starting `[mcp-command-refused]` |

| Endpoint | Request | OK | Errors |
|---|---|---|---|
| `GET /settings/mcp-commands` | — | 200 `[{path, added_at}]` in approval order | — |
| `DELETE /settings/mcp-commands` | `?path=<path>` | 204; running servers are refused at next spawn | 404 `not_found` |

### Remote MCP OAuth

| Endpoint | Request | OK | Errors |
|---|---|---|---|
| `POST /integrations/{int_id}/mcp/authorize` | `?agent_id` · `?desktop=true`; optional client body (below) | 200 `{authorization_url, expires_in, authorization_server, server}` + `saturn_mcp_oauth_<id>` cookie (`HttpOnly; SameSite=Lax`); or `{setup:{…}}`; desktop: `/mcp/oauth/launch#<ticket>` | 400 `invalid_oauth_client`; 404 `not_found`; 409 `not_oauth` · `not_awaiting_authorization` · `callback_base_unavailable`; 502 `authorization_unavailable` |
| `GET /mcp/oauth/launch` | `#<ticket>` | HTML that POSTs the ticket | — |
| `POST /mcp/oauth/launch` | `{ticket}` | Nonce cookie + redirect to the provider | — |
| `GET /mcp/oauth/callback` | `code`, `state`, `iss?` | Success page | 403 JSON (no authority or attempt); 400 HTML (bad or expired state) |

| Topic | Rule |
|---|---|
| Allowed for | An integration in `needs_authorization`, or connected (re-authorize) |
| `?agent_id` | Must name a live persistent agent it is attached to; checked again at callback |
| Discovery | RFC 9728 protected-resource metadata, RFC 8414/OIDC server metadata, RFC 7591 dynamic registration (reused), PKCE S256, `resource` = server URL |
| Metadata checks | `issuer` must equal the named issuer; `resource` must name this server; `S256` required; reads are size-capped |
| Endpoint origins | Authorization, token and registration share the issuer origin unless `authorization_response_iss_parameter_supported` (then `iss` required, RFC 9207) |
| Metadata changes | Any change to issuer, redirect URI or endpoints discards the stored grant and registration |
| `setup` (no registration endpoint) | `{server, issuer, authorization_endpoint, token_endpoint, redirect_uri, scopes, secret_required, secret_supported, client_saved, guide?}` |
| Client body answering `setup` | Its first five fields echoed, chosen `scopes`, `client_id`, `client_secret?`; omit both client fields to reuse a saved one |
| No advertised scopes | Send `scopes: []` + `accept_default_scopes: true` |
| `oauth_guide` | From the agent: untrusted text plus an optional HTTPS link; it cannot fill fields, choose scopes or submit |
| State | Single-use, 10 min, bound to the browser nonce; a wrong nonce does not consume it |
| Desktop tickets | Single use, 2 min, lost on restart; the browser needs no Saturn session |
| Tokens | Stored encrypted per integration; refreshed before expiry and once on 401, single-flight |
| Refresh failure | `invalid_grant`/`invalid_client`/`unauthorized_client`/`invalid_scope` → `needs_authorization` + `integration.authorization_required`; others retry |
| Deleting the integration | Revokes its tokens (RFC 7009, best effort) |
| Limits | Handshake 30 s; tool call 600 s; idle GET stream reconnect 30 min; OAuth requests 120 s; one JSON-RPC message ≤16 MiB |
| Non-auth connect failures | Retry at 5 s, 30 s, 2 m, 10 m, then every 30 m |
| URL secrets | `{credential:NAME}` in path or query only (rejected elsewhere); one `mcp_credential` ask each, stored as `mcp:{id}:NAME` |
| URL secrets: exposure | Substituted percent-encoded at request time; never shown in `server_target`, responses, events, logs or errors |
| Tool names | `mcp_<name>_<tool>`. A name produced by two attached servers dispatches to neither; attaching a clashing integration is refused |

## Settings

| Endpoint | Request | OK | Errors | Emits |
|---|---|---|---|---|
| `GET /settings/system-prompt` | — | 200 `{value}` | — | |
| `PUT /settings/system-prompt` | `{value}` | 200 `{ok:true}` | — | Changed value: passive `system` notice to every live non-fork agent (`agent.history_updated`) |
| `GET /settings/scouts` | — | 200 `{skill_turns, tool_turns, skill_enabled, skill_scout_model, tool_scout_model, approval_scout_model}` | — | |
| `PUT /settings/scouts/{kind}` | `{turns}` (u32; 0 disables); `kind` = `skill`/`tool` | 204 | — | |
| `PUT /settings/scouts/{kind}/model` | `{model}` (required; tier, model or `null`); `kind` = `skill`/`tool`/`approval` | 204 | 400 `invalid_scout` · `unknown_model` | |
| `GET /settings/dispatcher-cap` | — | 200 `{value, config_default}` | — | |
| `POST /settings/dispatcher-cap` | `{value}` (integer ≥1) | 204 | 400 `invalid_cap` | `settings.dispatcher_cap_updated` |
| `DELETE /settings/dispatcher-cap` | — | 204 | — | `settings.dispatcher_cap_updated` |
| `POST /dispatcher/pause` | — | 200 `{paused:true, paused_since}` | — | `dispatcher.paused` on change only |
| `POST /dispatcher/resume` | — | 200 `{paused:false}` | — | `dispatcher.resumed` on change only |
| `GET /dispatcher/status` | — | 200 `{paused, paused_since}` | — | |

| Topic | Rule |
|---|---|
| Scout models | Skill and Tool default `null` (each chat's own model); Approval defaults `cheap` |
| Scout intervals | Count completed turns with tool activity per persistent agent; defaults from `[skills.scout] interval_turns` and `[tools] scout_interval_turns` |
| Cap at boot | `--max-concurrent` flag (never stored) > stored value > `[dispatcher] max_concurrent` (default 5). Writes apply at once |
| Pause | Stops the whole dispatcher (schedules, watchers, auto-terminate, pings, dispatch); running turns finish. In memory only. Overdue schedules fire once on resume |
| Canvas-wide halt | Pause → `stop-all` → `clear-all` → resume |

### Authorization context

| Endpoint | Request | OK | Errors |
|---|---|---|---|
| `GET /settings/authorization` | `?conversation=<persistent agent id>` | 200 `{owner, revision, global, active, prefilter, history:[{source, text, global, kind}], blocked, pending}`, `no-store` | 404 `not_found`; 500 `authorization_unavailable` |
| `PUT /settings/authorization` | `{owner, revision, conversation?, global?, active?, prefilter?}` | 200 as GET | 400 `invalid_edit`; 404 `not_found`; 409 `stale`; 500 `authorization_unavailable` |

| Topic | Rule |
|---|---|
| `Context` | `{grants: string[], restrictions: string[]}`; each scope ~500 tokens. A supplied context replaces both lists; empty lists reset it |
| `revision` | Send the last-read `revision`; on 409 re-read. While human input is pending, partial edits get 409; replacing both contexts retires it |
| `owner` | The echo detects a session change. The active scope belongs to the selected conversation's current task |
| Grants | Permit only within their terms; never override restrictions, hard blocks or safety judgment. Permanent grants need a direct Settings edit |
| Restrictions | Limits on what agents do. Like grants, context that both judges (Jev and the LLM) weigh, told to deny a call that breaks one. They never send a call to the LLM judge or block it by themselves |
| Calls judged without full authorization context or chat | Calls that static rules allow or block, and offline sandbox builds, are not judged. A Communication send to a consented destination is judged on its body and, if any are stored, the restrictions of both scopes with the service it goes to, without grants or chat; a fixed acknowledgment is not judged. Launch rechecks of changed watchers and MCP servers see neither |
| Transcript the judges read | The acting agent's 12 newest messages (fewer past ~12,000 characters) plus up to 3 older human messages (no scene results; of an answer to an agent's question, only the last answer). Message parts, and older human messages, are redacted and cut to 1,200 characters. Older human messages are left out if only they would exceed a judge's context |
| Secrets | Do not store them: context goes to the configured models |
| Auto mode | The Approval Scout reads batches of human messages, not tool calls, and files grants and restrictions |
| `prefilter` | Optional Jev pass (off by default) that may skip irrelevant input |
| Human input while Auto is off | Not scouted; it clears standing and task grants, keeping restrictions |

### Tool approval

| Endpoint | Request | OK | Errors |
|---|---|---|---|
| `GET /settings/tool-approval` | — | 200 settings (below) | — |
| `PUT /settings/tool-approval` | `{mode?, rules?, second_layer?, jev_allow_below?, jev_block_at?, judge_instructions?, replace_unreadable?}`; `null` = keep; ≥1 non-null | 200 settings | 400 `invalid_body` · `invalid_rules` · `invalid_second_layer` · `invalid_judge_instructions` · `invalid_jev_threshold`; 409 `native_requires_approval` · `unreadable_setting` |
| `GET /tool-approval/decisions` | `?limit=50` (clamped 1–200) | 200 `[{id, agent_id, tool, summary, decision, reason, source, stage, jev_p, created_at}]`, newest first | — |
| `GET /settings/tool-approval/communication-grants/{integration_id}` | — | 200 `{allow_any_destination: bool}` | 404 `communication_connector_not_found` |
| `PUT /settings/tool-approval/communication-grants/{integration_id}` | exactly `{"allow_any_destination": true}` | 204 | 400 `invalid_body`; 404 |
| `DELETE /settings/tool-approval/communication-grants/{integration_id}` | — | 204 (also when absent) | — |

| Settings field | Default · meaning |
|---|---|
| `mode` | `auto` when `[selfhost] native = true`, else `off`. `off` in native mode → `409 native_requires_approval` unless `selfhost.allow_unapproved_native` |
| `rules.allow` | Command prefixes (default `ls`, `pwd`, `cat`, `head`, `tail`, `wc`, `grep`, `echo`) |
| `rules.allow`: rule shorter than the command | Matches only if the extra words are non-option paths inside the allowed dirs, run from inside them, with no chaining, pipes, redirection, expansion, globs or quoting |
| `rules.allow_tools` | Exact MCP tool names that skip judgment (default empty); HTTP-integration calls, `save_tool` and packages run by `use_tool` are always judged. A `use_tool` call of `tool:<name>` counts as a call of `<name>` |
| `rules.deny` | Case-insensitive regexes over the command (or `tool args-json`); a match always blocks |
| `second_layer` | `{enabled: true, model: "cheap"}`; `cheap` follows the cheap tier, else a registered model id (`invalid_second_layer` otherwise) |
| `jev_allow_below` | `0.2`; with the second layer on, Jev `p` below it allows, everything else goes to the LLM |
| `jev_block_at` | `0.5`; second layer off only: `p ≥` it blocks, else allows unless a risk is stated |
| `judge_instructions` | `""`; ≤4,096 bytes after CRLF→LF and trim; no controls but LF/tab; supplements judge instructions, grants nothing |
| Unreadable stored value | Shown as `null` + `rules_error` / `second_layer_error` / `judge_instructions_error`; dependent calls fail closed; overwrite needs `replace_unreadable: true` |
| `second_layer_unroutable` | Added when the second-layer model cannot be routed. A removed provider model that another account serves next reads `removed::<id>` until another is chosen |

| Topic | Rule |
|---|---|
| Decision `source` | `rule`, `classifier`, `fail_closed` |
| Decision `stage` | `rule`, `jev`, `llm` or `null`; `jev_p` when Jev scored |
| Recorded decisions | The newest 5,000; fast-path allows are not recorded. Each block also emits `tool.blocked` |
| Communication grants | Consent for any destination of one integration's trusted communication operation, for agents attached to it; credential rotation or config change revokes it |

| Call class (mode `auto`) | Result |
|---|---|
| Coordination and read-only tools (`read_upload`, `shell_read`, `browse_*`, `list_*`, `search_*`) | Pass |
| `read_file`: protected Saturn state (configured `protected_paths`, the database, `/proc`, `/sys`, `/dev`, `secrets.env`, launcher state) | Block |
| `read_file`: user credential stores (`~/.ssh`, `~/.aws`, browser profiles, CLI token files, …) | Judged |
| `read_file`: anything else | Pass |
| `write_file`/`edit_file`: protected paths, escaping symlinks | Block |
| `write_file`/`edit_file`: exec-bearing paths (`.git/`, CI files, build manifests, `*.sh`, executables) | Judged with content |
| `write_file`/`edit_file`: workspace, shared dir, uploads, `[workspace] mount_dirs` | Pass |
| `write_file`/`edit_file`: elsewhere | Judged |
| Commands: `bash`, `shell_write`, `publish_app`, watcher `poll_command`, MCP command, catalog poll | Rule chain |
| HTTP-integration create/update; integration calls (`use_tool`, `save_tool`, MCP, HTTP) | Rule chain |

| Topic | Rule |
|---|---|
| Rule chain | Built-in secret/state denies → `deny` → recursive `rm` outside the workspace → container mount of `/` → `allow`/`allow_tools` → judged |
| Jev, TypeSafe's hosted risk scorer (needs a `jev` key) | Scores block probability `p`: 5 s + 1 s per 2,000 tokens, ≤30 s; 429/529 retried ×3 |
| Jev, second layer on | `p < jev_allow_below` allows, unless a risk is stated; else, or on Jev failure, the LLM decides |
| Jev, second layer off | `p ≥ jev_block_at`, a stated risk or Jev failure blocks |
| No `jev` key | The LLM judges everything; second layer off → everything blocks |
| Stated risks | Parsed from the command and told to the judges as a fact: `git clean -f`; `git reset --hard`; `git checkout`/`restore` of a whole directory, `git checkout -f`, `git switch --discard-changes`; recursive `chmod` that lets others write; `docker`/`podman` mounts of a home directory, or of a relative path in `shell_write` or after a `cd` that cannot be followed. Whatever `p` is, the LLM decides, or with the second layer off the call blocks. Re-judging a pinned launcher whose files changed states no risks |
| Masking | Known token formats, URL passwords and values under credential names are masked before any judge sees them; a value with `/` only when it is 20+ mixed-case characters with a digit and its name is not just `key` |
| LLM timeout | 20 s + 1 s per 2,000 tokens, ≤90 s; timeout, bad verdict or no usable model blocks |
| Evidence | Scripts (≤8 KB, else head 4 KB + tail 2 KB), packages, recent writes, manifests; 12,000-char evidence budget beside the unclipped call |
| Permission | Comes from the authorization contexts only |
| Size limits | Jev: 32,000 tokens. LLM: prompt + 4,096 tokens within its window |
| Unknown LLM window | 16,000 tokens; Ollama with no override: nothing fits |
| Call too large | `fail_closed`, reason `call is too large to judge (~N tokens; judge limit M tokens); split it into smaller calls` |
| Launcher pinning | Approving a watcher or agent-created MCP server records a SHA-256 manifest of its scope per approving agent |
| Pinned scope | Workspace, named script and load-path dirs, upward tool configs, `node_modules` |
| Pinned scope changed | Re-judged before the next start (tool `watcher_drift`/`mcp_drift`, ≤3 judgments per start) |
| Unpinnable scope | Refused: unreadable, >500,000 entries, >2 GiB or >30 s of new hashing |
| MCP server spawn | From the approved canonical executable |
| Refused watcher launch | Disabled with a `[watcher-auto-disabled:<id>]` notice; re-approve with `update_watcher` + `poll_command` (a changed one when a deny rule blocks it) |
| Refused MCP launch | `status: error`, `last_error` `[mcp-auto-disabled]…`, `integration.updated`; re-create to re-approve, with a changed command when a deny rule blocks it |
| Offline sandbox | Native Auto, trusted local Docker, preloaded toolchain: runs without a model decision; deny rules still apply; never retried on the host |
| Offline sandbox: commands | Direct `bash` of `cargo check --offline`, `cargo test --offline` (optional `--locked`), `python3 -m unittest [discover]`, `python3 test_NAME.py` |
| Offline sandbox: project | Small, source-only, in the private workspace; no network, no credentials, ≤2 min |
| Block | A tool error to the agent; nothing waits on a human. A user's explicit chat approval lets a classifier-judged retry pass; rule blocks change only via this endpoint |

## Models

| Endpoint | Request | OK | Errors | Emits |
|---|---|---|---|---|
| `GET /models` | — | 200 `{models: ModelEntry[]}` | — | |
| `PUT /models/input-modalities` | `{model: <genai_name>, image?, pdf?, audio?}`; `null`/absent = automatic | 200 `{model, supports_images, input_modalities}` | 400 `unsupported_modality`; 404 `unknown_model`; 422 malformed or unknown field | `models.updated` |
| `GET /provider-keys` | — | 200 `{anthropic, openai, groq, gemini, cohere, xai, deepseek, moonshot, jev}` booleans | — | |
| `POST /provider-keys` | `{provider, value}` | 204 | 400 `invalid_provider` · `invalid_value`; 500 `key_mutation_failed` | `provider_key.updated{set}`, `models.updated`, tier self-heal |
| `DELETE /provider-keys/{provider}` | — | 204 | 400 `invalid_provider`; 404 `not_found`; 500 `key_mutation_failed` | `provider_key.updated{removed}`, `models.updated`, tier self-heal |
| `POST /provider-keys/{provider}/discover` | — | 200 `{changed}` (waits for the provider and the self-heal) | 400 `invalid_provider` · `discovery_unsupported`; 404 `not_found` (no key); 502 `discovery_failed` | `models.updated` if changed, tier self-heal |
| `GET /provider-keys/{provider}/models` | — | 200 `{provider, discovery, discovered_at, models:[{id, label, hidden, listed, new, retired}]}` | 400 `invalid_provider` | |
| `PUT /provider-keys/{provider}/models` | `{hide?, show?}` (≤5,000 ids total) | 200 checklist | 400 `invalid_provider` · `unknown_model` · `invalid_body` | `models.updated` |

| Topic | Rule |
|---|---|
| Keys | BYOK only, one per provider per canvas (last write wins), encrypted with `SATURN_CREDENTIALS__KEY`, never echoed |
| Missing key | Errors the agent on its next dispatch |
| `jev` key | Backs tool approval, not models |
| Moonshot | Routes through the OpenAI adapter with the `moonshot` key |
| Order of `GET /models` | Built-in registry (newest mainline first), then discovered-only, then custom. Hidden models are omitted unless a tier names them; they stay dispatchable. Operator `[models.*]` entries are not listed |
| Discovery | In the background, on startup and after a key POST. Every other running canvas also lists again once it reads the new key: on its next request or dispatcher scan |
| Discovery: `anthropic` | Bare ids; records input modalities for the listing's base URL |
| Discovery: `deepseek` | `deepseek::<model>`; records input modalities likewise |
| Discovery: `gemini` | `gemini::<model>`, agent-capable lines, Gemma ≥4 |
| Discovery: `openai` | One row per agent-capable id: bare `<model>` when Responses serves it (GPT-5 and later, `-codex`, `-pro`), else `openai::<model>` |
| Older OpenAI ids | `openai::<model>` and `openai_resp::<model>` keep resolving to their own endpoint, and stay listed while a tier, live agent, scout or approval judge names them. When a custom provider or a Codex sign-in registers `openai_resp::<model>`, pins to it and its input-modality override move to the id in the row above, on the same API key |
| Discovery: new ids | Get `source: "discovered"`; ids matching a built-in (exactly or as `<genai_name>-YYYYMMDD`) only add token limits |
| Discovery: refresh | Success replaces that provider's slice; failure keeps the last set (persisted). A background failure with nothing listed yet is retried once, after 30 s |
| Discovery: owned names | Operator-entry and DB custom-provider names are not advertised as native |
| Checklist | `listed` = in the latest result; `new` = first listed by the latest changing run; `retired` = listed earlier, not now; hidden ids are per canvas and survive catalog churn |
| Modality override | Per canvas, keyed by `genai_name`; beats provider reports and the built-in table; `true` for a modality the wire cannot carry → `unsupported_modality`; an all-automatic body deletes it. Attachments already sent keep their form |

### Tiers

| Endpoint | Request | OK | Errors | Emits |
|---|---|---|---|---|
| `GET /settings/tier-models` | — | 200 `{cheap, normal, powerful, default_tier, efforts:{cheap, normal, powerful}}` | — | |
| `POST /settings/tier-models` | Sparse `{cheap?, normal?, powerful?, default_tier?, efforts?}` | 204 | 400 `unknown_model` · `invalid_tier` · `invalid_reasoning_effort` · `unsupported_effort` · `empty_body` | `settings.tier_models_updated` per tier, `settings.default_tier_updated`, `settings.reasoning_effort_updated` as changed |
| `DELETE /settings/tier-models/{tier}` | — | 204 (idempotent) | 404 `unknown_tier` | `settings.tier_models_updated{model:null}` |
| `GET /settings/models/default` | — | 200 `{tier}` | — | |
| `POST /settings/models/default` | `{tier}` | 204 | 400 `invalid_tier` | `settings.default_tier_updated` |
| `GET /settings/reasoning-effort` | — | 200 `{value}` (`off` when not adjustable) | — | |
| `POST /settings/reasoning-effort` | `{value}` | 204 | 400 `invalid_reasoning_effort` · `unsupported_effort` | `settings.reasoning_effort_updated` |

| Topic | Rule |
|---|---|
| Defaults | `saturn.toml [tiers]`, else `claude-haiku-4-5` / `kimi-k2.6` / `claude-opus-4-8`; default tier `[dispatcher] default_model` (`normal`). No DELETE for the default tier |
| Tier models | Must resolve (built-in id, operator entry, built-in `genai_name`, or `<wire_protocol>::<model_id>` of a custom provider). All fields validate before one transaction writes |
| Efforts | Must be in the tier model's `reasoning_efforts` (`null` iff `[]`), never clamped. A model change without an effort keeps a supported one, else picks `medium`, else the lower-middle non-`off` level |
| Agent effort `null` | No model → default tier's effort; a tier's model → that tier's effort (default tier wins ties); other models → their middle level |
| Self-heal | On startup, after every key, sign-in or custom-provider change, and after every discovery run, the one at startup included. Changes to other saved credentials can trigger it too. Every running canvas heals its own tiers. Moves only tiers without a usable key or whose model was removed, `saturn.toml [tiers]` entries included; never touches other tiers |
| Self-heal: removed model | A tier whose model was deleted or left its provider's listing returns to its config default first, then heals if that cannot dispatch either |
| Self-heal: provider | All broken tiers move to one keyed provider: one that already backs a working tier, else the first of built-in providers (registry order), custom providers (oldest first), discovered-only providers (`openai`). An expired Codex sign-in is skipped |
| Self-heal: model | That provider's first unhidden model with the tier's `tier_hint`, else its first. No candidate → the tier stays and agents error with the missing key or the removed provider |
| Self-heal: discovered models | Used when the provider has no unhidden built-in; size and version are judged by name. Specialised models (such as `-codex` and `-pro`) are never picked |
| Self-heal: event | Tier events carry `set_by_user_id: "system"` and name the provider the tier moved to. A move off the Codex sign-in onto an API key says so: that key is billed instead of the subscription |
| Removed Claude account | Agent pins to it stay unavailable; repoint them. Tiers self-heal |

### Context overrides

| Endpoint | Request | OK | Errors | Emits |
|---|---|---|---|---|
| `GET /settings/model-context` | — | 200 `{overrides, global, discovered}` | — | |
| `POST /settings/model-context` | `{model, max_tokens?, compact_threshold?, retain_percent?, max_output_tokens?}` | 204 | 400 `unknown_model` · `empty_override` · `invalid_max_tokens` · `invalid_compact_threshold` · `invalid_retain_percent` · `invalid_max_output_tokens` · `contradictory_override` | `settings.model_context_updated` |
| `DELETE /settings/model-context/{model}` | Percent-encode `/` | 204 | 404 `no_override` | `settings.model_context_updated{override:null}` |

| Topic | Rule |
|---|---|
| Key | Resolved `genai_name`; bare and namespaced spellings share one key. POST replaces the whole override. A key needs nothing behind it |
| Bounds | `max_tokens`, `compact_threshold` ≥1000; `retain_percent` 1–90; `max_output_tokens` 1–1,000,000 and ≤ the reported limit |
| Bounds: combined | `compact_threshold < max_tokens`; `max_output_tokens ≤ max_tokens − compact_threshold` |
| Corrupt stored map | Reads see no overrides; POST/DELETE return 500 until the `model_context_overrides` setting is fixed |
| Per-field resolution | Override (exact key, then the model's other spelling) > API-key discovery > built-in family window (`claude-opus-*` = 1,000,000) > `[context]` |
| Seeded threshold | 80% of max (above 128K: max − 64K), capped at 400,000 for `claude-*` |
| Invalid mix | Clamps the threshold to that default (≥1000, < max) |
| Seeded tail | `retain_percent`% of the threshold, else `compact_tail_tokens`, always ≤90% of the threshold |
| Output limit | Override (clamped to the reported limit and to window headroom) > reported limit > provider default. Compaction ignores the override and caps at 32K |
| Units | Windows, thresholds and tails are provider tokens; Saturn converts with a per-agent calibration ratio ([calibration](../compaction-consistency.md#provider-token-calibration)) |
| `discovered` | Per model, what a blank field resolves to (`max_tokens`, `compact_threshold`, `compact_tail_tokens`, `max_output_tokens` or `null`); models with nothing seeded are omitted |

### Custom providers

| Endpoint | Request | OK | Errors |
|---|---|---|---|
| `GET /custom-providers` | — | 200 `{providers:[{id, display_name, base_url, wire_protocol, has_key, created_at, managed_by?, discovery?, models:[{id, provider_id, model_id, display_label, tier_hint, created_at}]}]}` | — |
| `POST /custom-providers` | `{display_name, base_url, wire_protocol?="openai", api_key}` | 201 `{id}` | 400 `invalid_display_name` · `invalid_api_key` · `invalid_wire_protocol` · `invalid_base_url` · `ssrf_blocked` |
| `PUT /custom-providers/{id}` | As POST; `api_key` optional | 204 | 400 as POST; 404 `not_found`; 409 `provider_managed` · `genai_name_taken` · `genai_name_reserved` |
| `DELETE /custom-providers/{id}` | — | 204 | 404 `not_found`; 409 `provider_managed` (while its sign-in is enabled) |
| `POST /custom-providers/test` | `{base_url, api_key}` | 200 `{ok, status, models, error}` | 400 `invalid_base_url` · `ssrf_blocked` |
| `POST /custom-providers/{id}/models` | `{model_id, display_label, tier_hint?}` | 201 `{id}` | 400 `invalid_model_id` · `invalid_display_label`; 404 `not_found`; 409 `duplicate_model` · `provider_managed` · `genai_name_taken` · `genai_name_reserved` |
| `POST /custom-providers/{id}/models/batch` | `{add?, remove?}` (≤5,000 ids) | 200 `{added, removed}` | 400 `invalid_model_id` · `invalid_batch`; 404 `not_found`; 409 as single add |
| `POST /custom-providers/{id}/discover` | — | 200 `{changed, discovery}` | 400 `discovery_unsupported` · `ssrf_blocked` · `invalid_base_url`; 404 `not_found`; 409 `provider_managed`; 502 `discovery_failed`; 500 (key will not decrypt) |
| `DELETE /custom-models/{id}` | — | 204 | 404 `not_found`; 409 `provider_managed` |

| Topic | Rule |
|---|---|
| `wire_protocol` | `openai`, `openai_resp`, `anthropic`, `gemini`. `base_url`: `https://`, outbound guard at save and request time |
| `api_key` | Encrypted, never returned (`has_key` only) |
| `model_id`, batch | No `::` in `model_id`. Batch is all-or-nothing; errors start with `"<id>: …"` |
| `managed_by` (e.g. `codex`) | A sign-in owns the row; edits get `409 provider_managed` |
| Every change | Rebuilds model routing, emits `models.updated`, and runs tier self-heal. Removal unpins agents and tiers that named the model and stops turns running on it, on every canvas |
| Removed names | Dispatch refuses them until a provider registers them again; they never fall back to the wire's own API key. Exception: names key discovery lists itself (`gemini::…`, `openai::<OpenAI chat model>`) |
| Test and discover | `GET {base_url}models` (bearer key), OpenAI-shaped `{"data":[{"id"}]}`, ≤8 MB, connection pinned. Discover supports `openai`/`openai_resp` only and registers nothing |
| `discovery` | `{discovered_at, models, new_models, retired}`, per canvas, bound to the `base_url` it was listed from |
| Listed modalities | Apply to that provider's registered models. Read from `architecture.input_modalities`, `input_modalities`, Anthropic `capabilities`, Mistral `capabilities.vision`, Moonshot `supports_image_in` |

### ChatGPT (Codex) sign-in

| Endpoint | Request | OK | Errors |
|---|---|---|---|
| `POST /auth/codex/start` | — | 200 `{authorize_url}` | 409 `callback_port_unavailable` · `callback_unreachable` (non-native API on loopback) · `callback_exposed` (native API off loopback) |
| `POST /auth/codex/complete` | `{redirect_url}` (full URL or `code=…&state=…`) | 200 `{connected:true}` | 400 `invalid_redirect_url` · `sign_in_declined`; 409 `stale_login` · `signed_out` · `catalog_collision`; 502 `exchange_failed` · `no_refresh_token` |
| `GET /auth/codex/status` | — | 200 `{connected, account_id?, plan?, needs_relogin, pending_login, last_sign_in?, models}`; `last_sign_in`: `succeeded` · `declined` · `failed`, how the last started sign-in ended, whatever credential is stored. Absent while one is pending, 10 min after its redirect, after a sign-out or restart, or if it expired unused | — |
| `POST /auth/codex/refresh-models` | — | 200 `{changed, count, added, removed, last_success_at}` | 409 `not_connected` · `relogin_required` · `login_changed` · `catalog_collision`; 429 `refresh_in_progress`; 502 `token_refresh_failed` · `catalog_refresh_failed` |
| `POST /auth/codex/logout` | — | 204 | — |

| Topic | Rule |
|---|---|
| Availability | Routes exist only when the launcher sets `SATURN_SELFHOST__CODEX_OAUTH`; otherwise 404 |
| OpenAI redirect | Lands on `http://localhost:1455/auth/callback`, a temporary listener, not this API |
| `complete` | For browsers not on the Saturn host; one exchange per login. The address of the login that last signed in, through the redirect or here, still answers 200 for 10 minutes, until a new `start`, a logout, another account or a refused refresh. While the redirect's own exchange runs, the reply waits for its outcome |
| Success | Stores the token as a managed custom provider (`managed_by: "codex"`); a background loop refreshes it. Each sign-in replaces `account_id` and `plan` |
| Refused token | When ChatGPT answers a turn, its compaction or its approval judge with 401, Saturn refreshes the token and sends the same request once more. Turns refused together share one refresh |
| Two accounts | The subscription's `openai_resp::<slug>`, labelled `<slug> (Codex)`, and the API key's `<slug>` are separate models. No sign-in, refresh or logout moves a pin or a running turn from one to the other |
| Catalog | A first login without one seeds `gpt-5.5`, `gpt-5.4`, `gpt-5.4-mini`; a failed fetch keeps the stored one. A slug the account loses is a removed name (above) |
| `needs_relogin` | A refresh was rejected (`codex.auth_invalidated`); dispatch fails until sign-in, and a refused turn halts with a request to reconnect Codex |
| Logout | Removes the credential and provider; its models are removed names (above) |

### Web search

| Endpoint | Request | OK | Errors | Emits |
|---|---|---|---|---|
| `GET /web-search` | — | 200 `{providers:{tavily:{set, removable}, exa:{set, removable}}, selected}` | — | |
| `POST /web-search/keys` | `{provider, value}` | 204 | 400 `invalid_provider` · `invalid_value` | `web_search.updated{key_set}` |
| `DELETE /web-search/keys/{provider}` | — | 204 | 400 `invalid_provider`; 404 `not_found` (no DB row) | `web_search.updated{key_removed}` |
| `POST /web-search/provider` | `{provider}` | 204 | 400 `invalid_provider` · `provider_not_configured` | `web_search.updated{provider_selected}` |

| Topic | Rule |
|---|---|
| Providers | `tavily`, `exa` |
| Keys | A DB key beats `[tools.web_search.keys]` / `SATURN_TOOLS__WEB_SEARCH__KEYS__<PROVIDER>`; config keys are `set` but not `removable` |
| `selected` | Stored choice, else config `provider`, else first keyed in `tavily, exa` order; only keyed providers count; `null` when none |
| Events | Best-effort (skipped if the re-read fails) |

## App previews

| Endpoint | Request | OK | Errors |
|---|---|---|---|
| `GET /demos/{id}/view` | — | 200 sandboxed viewer HTML (`no-store`, strict CSP); selfhost loopback: 303 to the private app origin | 404 `demo_unavailable` |
| `POST /demos/{id}/http` | `{method, path, headers?, body_base64?}` | App status + body | 400 `invalid_demo_request`; 404 `demo_unavailable` |
| `GET /demos/{id}/ws` | `?path=<app path>` | WebSocket relay | 400 `invalid_demo_request`; 404 `demo_unavailable` |
| `DELETE /demos/{id}` | — | 204 | 404 `demo_unavailable` |

| Topic | Rule |
|---|---|
| Lifetime | A loopback app an agent registered; gone when its agent terminates or the app stops |
| `/http`: `method` | GET, HEAD, POST, PUT, PATCH, DELETE, OPTIONS |
| `/http`: `path` | Starts with one `/`, no `#`, ≤8192 bytes |
| `/http`: `headers` | ≤32 of ≤8192 bytes. Forwarded: `accept`, `content-type`, `range`, `if-none-match`, `if-modified-since`, `last-event-id`, and `x-*` except `x-saturn-`/`x-forwarded-` |
| `/http`: limits | Body ≤512 KiB; 15 s timeout |
| `/http`: response headers | `content-type`, `content-encoding`, `etag`, `last-modified`, `content-range`, `accept-ranges`, plus `cache-control: no-store` |
| `/ws` | Text and binary frames ≤512 KiB; larger app frames dropped |
| App origins | Native and managed-VM, default canvas, browser on `localhost`/`127.0.0.1`/`[::1]` |
| App origin: `/view` | 303 `http://app-{id}.localhost:{port}/__saturn/enter?ticket=…` (`referrer-policy: no-referrer`); ticket 256 bits, one use, 60 s, ≤256 pending |
| App origin: `/__saturn/enter` | Sets `saturn_app` (`HttpOnly; SameSite=Strict; Path=/`, no `Domain`, 12 h) and refreshes to `/`; bad ticket → 403 |
| App origin: other requests | Need that cookie for that `{id}` (403; 404 once stopped); proxied with SSE and WebSocket. `Service-Worker` requests → 403 |
| App origin: stripped | `saturn_app`, `x-saturn-*`, `Connection`-listed headers, app `Set-Cookie` with `Domain` |
| App origin: CSP | Saturn's own: `default-src 'self'`; `img-src` any HTTPS; `connect-src` own origin; `frame-ancestors` loopback Saturn |
| App origin: CSP scripts, styles, fonts | Also cdnjs, jsdelivr `/npm/`, unpkg, `cdn.tailwindcss.com`, `code.jquery.com`; Google Fonts for styles and fonts only |
| App origin: added headers | `nosniff`, `cross-origin-opener-policy: same-origin`, `referrer-policy: no-referrer` |
| App origin: hosts | `*.localhost` serves no API, webhook or health route; other names → 404. API origin checks refuse app origins |

## Events

| Endpoint | Request | OK | Errors | Notes |
|---|---|---|---|---|
| `GET /events` | — | 200 `text/event-stream` | — | See [sse.md](sse.md) |
| `PUT /events/subscriptions` | `{connection_id, revision, agent_ids}` | 200 `{agent_ids}`, `no-store` | 400 `invalid_request` (unknown or missing field, id outside 1–128 bytes) · `too_many_agents` (>16 distinct); 404 `connection_not_found` (unknown, closed or another user's); 409 `stale_revision` | Replaces the connection's detail agents; any error leaves the set unchanged. `revision`: increasing u64 from 1. See [sse.md](sse.md#subscriptions) |

## Agent runtime behaviour visible on the wire

| Topic | Rule |
|---|---|
| `bash` | Fresh non-PTY shell per call. `[tools.bash] yield_ms` (default 20,000) → a longer command returns a handle plus partial output; `default_timeout_ms` 900,000 (also the max) |
| `shell_read(handle, wait_ms, offset)` | `wait_ms` ≤20,000; ≤50,000 bytes per read |
| Other handle tools | `shell_write(handle, input, eof)` (`input` ≤50,000 bytes), `shell_kill`, `shell_list` |
| Shell completion | Lands once in the owner's inbox as a normal `system` message |
| Shell limits | Output ≤64 MiB per process (exceeded → stopped, reported); ≤64 handles per agent, lost on restart |
| Process ownership | Every `bash` child carries `AGENT_PROCESS_OWNER=<instance>/<agent id>` (Linux) |
| `processes` tool (`list`, `stop`, `keep`, `unkeep`) | Sees only the caller's processes; never touches terminal, GUI or shared-server (tmux, screen, …) ones |
| Termination | SIGTERMs an agent's processes, SIGKILL after 3 s |
| Process sweep | Every 30 s: reaps terminated agents' processes, and unkept ones of idle/errored agents after `[tools.bash] idle_process_reap_secs` (default 1800; 0 disables) unless work is pending |
| Background-process notice | A changed set of live background processes or running shell handles adds a history row when the next turn starts, an interrupted one resumes or a compaction within a turn dropped the last one; it also names, once, handles lost in a restart. The row: `system` role, `from: "system"`, `origin: "runtime"`, no message id, never in the inbox |
