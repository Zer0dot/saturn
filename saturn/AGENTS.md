# Saturn runtime: agent guide

Reference for the runtime half. **Rules, workflow and verification live in the root [`AGENTS.md`](../AGENTS.md).** This is a self-contained Cargo root: run everything from `saturn/` (config and data paths are CWD-relative).

## Stack

Rust 2021 multi-agent runtime: SQLite (WAL, sqlx), genai (git fork pinned by rev in `Cargo.toml`; its Anthropic adapter merges `extra_body`/`extra_headers`, which the fallback opt-in depends on), axum 0.8 (HTTP + SSE), tiktoken-rs, tokio (multi-thread), rmcp 1.6 (stdio MCP plus Streamable HTTP over Saturn's own capped transport), chacha20poly1305, cron, chrono-tz, landlock.

## Map

Read a module's `//!` doc before editing it; `ls` for files.

| Path | What |
|---|---|
| `src/main.rs` | CLI, startup, MCP supervisor + dispatcher launch, HTTP server |
| `src/config/` | Layered config (defaults < `saturn.toml` < `SATURN_*` env < CLI), model registry (`models.rs` `BUILTIN_MODELS`: concrete ids only, no floating aliases; row order = `GET /models` order = tier-heal preference; add a model as a new row, newest mainline first within its family), tiers, per-model context overrides |
| `src/dispatcher/mod.rs`, `wakeup.rs` | Dispatch (fire-and-forget, panic-guarded) runs when a bus event may add work. Emit after the commit; a missed wake-up waits for the fallback scan (10 × `poll_interval_ms`) |
| `src/dispatcher/maintenance.rs` | Every `poll_interval_ms`, sooner when a trigger is due: schedules and watchers → auto-terminate → process sweep (30 s) → media sweep (daily) → dissolve workstreams → deliver queued notices → ping callbacks |
| `src/executor/` | One agent turn: setup → prompt → streaming + tool loop → cleanup; interrupt checks pre-loop, at stream connect and per chunk; mid-turn compaction guard |
| `src/prefix/` | The request prefix a conversation keeps: `store.rs` (epochs: system prompt + tool set), `tools.rs`, `notice.rs` (queued notices), `media.rs` (blobs by SHA-256; an attached file goes out as it was first sent until compaction), `project.rs` (stored rows → provider messages, pure) |
| `src/context.rs`, `src/context/` | Compaction ([contract](docs/compaction-consistency.md)) and token counts, memoized by content digest; a turn's history count runs off the async workers and, above 16 KiB of new text, takes a slot (one per two cores) for up to 500 ms |
| `src/tools/` | One module per tool, one row per tool in `registry.rs` (definition, handler, approval tier, fork gating); `dispatch.rs` (router, name validation, per-path locks), `args.rs` (`Args` accessors), `ssrf_guard.rs`, `sandbox.rs`, `protected.rs` |
| `src/api/` | Router (built once, in `serve`) + `AppState`; one `routes()` per module; handlers return `Result<_, ApiError>` and use `?`; `auth/` (`mod.rs` identity cookie, `member.rs` canvas membership); `demos/` app previews |
| `src/events.rs`, `src/events/bus.rs` | `SystemEvent`; `EventBus`: broadcast of global events for in-process consumers plus one bounded queue per SSE connection, detail events only to subscribers |
| `src/db/` | `connect_options` for every connection, `checkpoint.rs` background WAL checkpoints, migration runner, `models.rs` row types, `ops/` CRUD per entity (re-exported flat as `db::fn_name`) |
| `src/mcp/`, `src/watcher/` | MCP supervisor (one child/session per integration, canvas-wide); watcher polls (in-memory in-flight set, overlap-skip) |
| `src/approval/`, `src/authorization/` | Auto-mode tool approval (rules, then cheap-tier classifier); grants |
| `src/skills/`, `src/tool_catalog/`, `src/backup/` | Skills store, immutable tool packages, canvas export/import |
| `src/lifecycle.rs`, `src/callback_answer.rs`, `src/interrupt.rs` | Single termination path; single ask-resolution path; single interrupt chokepoint |
| `src/scheduler.rs`, `src/trigger_fork.rs` | Cron/`fire_at` schedules; one-turn trigger forks shared with watchers |
| `src/env_scrub.rs` | Linux: zeroes `SATURN_*` in `/proc/self/environ` once startup has read them, before any task can read the environment |
| `migrations/` | Numbered SQL applied by `db::run_migrations`; additive and atomic (see `../TESTING.md`) |
| `tests/<domain>/` | Integration tests by domain. Shared kit: `tests/common/` (integration), `src/test_support.rs` + `src/tools/test_rig.rs` (inline); see `../TESTING.md` |
| `docs/api/` | HTTP, SSE and model reference (the API contract) |

## Key abstractions

- **User** — persistent human identity (id, display_name, optional timezone); agent-visible as message sender.
- **MessageSender** — `Agent(id)` | `User(id)` | `System`; on every message and SSE event.
- **Agent** — persistent LLM instance with inbox, status (idle/executing/reconnecting/errored/terminated), optional workstream, optional per-agent prompt addendum + model, `auto_terminate_after_callback` for ephemeral agents pinned to one `spawn_callback_id`.
- **Message** — types Standard, CallbackRequest/Response/Failed, WorkstreamInvite, System; orthogonal `urgency: Normal | Priority`; carries `sender` and `attachments`.
  - Urgency is source-agnostic: `POST /agents/{id}/priority`, `send_message` with `priority: true` (combinable with `request_callback`), and persistent schedule fires all signal the recipient's `InterruptMap`.
  - Urgent sorts first at dequeue (class rank tiebreaks) and bypasses workstream filtering. User-sent urgent dispatches an idle recipient past `max_concurrent`; machine-sent urgent waits first in line.
  - `CallbackResponse`/`CallbackFailed` to an agent asker keep normal urgency but always signal the asker's `InterruptMap`.
- **Callback** — request/response obligation. **Sacred invariant: agents with pending obligations cannot be terminated.**
  - Asker `asker: MessageSender`, stored as `(sender_kind, sender_id)`; DB CHECK enforces `(system, NULL)` XOR `(agent|user, non-NULL)`. `spawn_agent`/`ask_user`/`ask_agent` → `Agent`; `POST /agents/{id}/ask` → `User`; ephemeral-schedule fork → `System`.
  - Responder `to_agent` nullable (NULL = the user, paired with `target_user_id`). Carries `question`/`options`, `purpose`/`purpose_ref` for credential collection, and `response_payload` for a fork's answer to a user/system asker (no inbox; SSE + this column deliver).
- **Ephemeral fork** — one-turn agent from `ask_agent` or `POST /agents/{id}/ask`.
  - `ephemeral_parent_id` = target whose history it inherits, bounded by `ephemeral_history_snapshot_rowid`. Auto-terminates when its spawn callback resolves (fulfilled or failed).
  - Excluded from `search_agents` and `get_agent_by_title`; rejects inbound `ask_agent`; not revivable.
  - Any terminating agent fails its outgoing asks (`asker_terminated`); the cascade walks chained ephemeral subtrees via `fail_outgoing_asks` + `maybe_auto_terminate_after_callback`.
  - Sends its target's stored system prompt and tool list; fork guidance is a `from_label='system'` history row.
- **ToolResult** — `Success(Value)` | `SuccessWithBinary(Value, Vec<ContentPart>)` | `Error(String)`. A tool's `exec` returns `ToolOut` (`Result<Value, ToolError>`) or `ToolResult`; dispatch converts.
- **InterruptMap** — per-agent watch channels for urgent interruption mid-turn.
- **Integration** — one `integrations` row over `kind IN ('http','mcp','schedule','webhook','watcher')`; agents attach via `agent_integrations`; credentials via `credential_id` (encrypted at rest).
- **CredentialKey** — ChaCha20-Poly1305 key derived (SHA-256) from `SATURN_CREDENTIALS__KEY`; encrypts the `credentials` table.
- **ResolvedTiers** — concrete models for `cheap`/`normal`/`powerful` (`[tiers]`); `default_model` must be a tier name (`build_resolved_tiers` rejects anything else).

## Security invariants

- **SSRF (`tools/ssrf_guard.rs`):** agent-controlled URLs are http/https only; every resolved IP must be public or an approved per-agent `(host, ip)` grant (`request_private_host`).
  - Hard-denied, never grantable: loopback, link-local `169.254/16` and `fe80::/10`, metadata `100.100.100.200`, `192.0.0.192`, `168.63.129.16` and `fd00:ec2::254`, multicast, broadcast, `0/8`, `::`. Grantable: RFC 1918, CGNAT, ULA ([outbound policy](docs/api/http.md#outbound-policy)). One exception: a remote MCP server configured on loopback may reach loopback.
  - Hard-deny runs **before** the public check: `is_public_ip` defaults unknown addresses to public, so the order is load-bearing.
  - Both classifiers decode embedded-IPv4 IPv6 forms (`::ffff:`, `::`, `64:ff9b::`, `2002::`, `2001::`) via `embedded_ipv4s`.
  - Requests use `validate_url_resolving` + `pin_resolution` (bind the connection to the checked addresses; closes DNS rebinding) with `redirect::Policy::none()`.
- `/api/v1/*` routes pass, in order: identity cookie (`auth::require_auth`), canvas membership, same origin, human authority. Exceptions: [gates](docs/api/http.md#gates).
  - The identity cookie is plain unsigned `saturn_user`: a name tag, not a credential. A duplicated one is unauthenticated.
- `/webhooks/{token}` is mounted outside `/api/v1` and authenticates by URL token alone.
- `mcp_` is reserved for MCP tool dispatch (`mcp_<integration>_<tool>`); `validate_tool_name` rejects it for HTTP-integration tools.
- `ProtectedPaths` deny-list applies to file tools independently of the in-process sandbox; it auto-derives the SQLite DB + WAL/SHM/journal paths.
- There is no CORS layer; management routes reject foreign browser origins (`management_origin_required`).

## Startup

- Required env (startup exits fatally without them): `SATURN_SESSION__SECRET` (≥32 bytes, `openssl rand -hex 32`; signs the operator, canvas-grant, GitHub OAuth state and app-preview cookies) and `SATURN_CREDENTIALS__KEY` (≥32 bytes, at-rest key).
- Agent-capable startup goes through the launcher (`../dev.sh` native with `selfhost.native` + operator token and `saturn.native.toml`; `../dev.sh --vm` managed VM). A bare `cargo run` and server-only mode fail the startup guard. See `../selfhost/ISOLATION.md`.

## Conventions

- SQLite is the single source of truth; all state changes go through `db::ops`.
- **Never rebuild the system prompt:** within a conversation, each provider request extends the previous one byte for byte (system prompt, tool definitions, earlier messages). Only compaction or an instruction edit starts a new prefix; say any other change in an appended message. `tests/platform/prefix/` enforces it; its `KNOWN_VIOLATIONS` may only shrink. A turn that breaks it logs an error and goes on; tests panic.
- Durability: WAL + `synchronous=NORMAL`. A process crash loses no commit. An OS crash or power loss can drop the newest commits (those since the last checkpoint: about 4 MiB of log, plus one checkpoint interval under load) but never corrupts the database.
- Checkpoints: every 250 ms, a `PASSIVE` pass over each log above 4 MiB (`journal_size_limit`); commits checkpoint only from `wal_autocheckpoint = 16384` pages (64 MiB).
- Agents never talk directly: messages queue in SQLite and the dispatcher mediates.
- One dispatch class per turn: the turn takes the next eligible message and batches other pending same-class messages as distinct user turns (`get_next_message_batch`). User standard batches any-user per urgency tier; urgent agent standard batches same-sender only; callback/system classes and normal agent traffic stay solo. The tool loop runs until no more tool calls.
- Wide DB constructors take a struct: `create_agent(pool, NewAgent)`, `create_message(executor, NewMessage)`, `create_callback(executor, NewCallback)`. Start from `::new(…)`, set only what differs.
- `NewCallback.to_agent: None` means the user; `target_user` restricts who may answer.
- Config uses `#[serde(default = "fn_name")]` with matching `Default` impls.
- Routes: `module::routes() -> Router<AppState>`, merged in `api/mod.rs`. Public routes escape auth via `route_layer` scoping, which applies only to routes registered before the call.
- SQLite cannot alter the `integrations.kind` CHECK: a new kind needs a migration that rebuilds the table. Editing `001_initial.sql` reaches only fresh databases.
- `integrations.next_fire_at` is shared by `schedule` and `watcher` kinds, with one partial index covering both.
