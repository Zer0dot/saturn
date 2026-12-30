# Saturn: agent guide

Monorepo: orchestration runtime (`saturn/`) plus Dioxus visualizer (root). They ship in one artifact/PR and share one API contract (`saturn/docs/api/`).

## Reporting

- Reply tersely: lead with the result, one claim per bullet, cite `path:line` instead of pasting code.
- Report completed changes and verification (tests and output), not intended steps.
- Recommend one option rather than surveying them all.

## Orientation

- **Runtime (`saturn/`):** separate Cargo root (agents, tools, integrations, messages, SQLite). Read `saturn/AGENTS.md`; run commands there (config/data are CWD-relative).
- **Visualizer (root):** Dioxus 0.7 WASM. The client has no JS files beyond the sandboxed scene engine (`src/scenes/engine/`); inline JS is the boot script in `index.html` and a few `js_sys::eval` snippets. Tailwind builds from `tailwind.css`. Uses Saturn REST plus `GET /api/v1/events` (SSE).
- **Crates:** `saturn-app-client` (WASM UI), `saturn-app-server` (Axum presence/positions/cursors + SQLite), `saturn-selfhost` (launcher), `saturn-supervisor` (process manager + `/c/{id}/*` router for non-default canvases).
- **Client** (`crates/saturn-app-client/src/`; `ls` when uncertain):

| Path | What |
|---|---|
| `main.rs`, `bootstrap.rs` | Context signals, initial loads |
| `components/`, `sim/` | Legacy canvas UI (cards, graph, overlays, integrations, shell, tutorial) and its force engine |
| `production/`, `surfaces/`, `ui/` | `ui-production` UI: adapters, controlled views, primitives. Desktop default; browsers opt in with `?ui-production=1` |
| `models/` | State, including termination-removal deadlines |
| `net/api/`, `net/sse/`, `net/ws.rs` | Transport |
| `helpers/removal.rs`, `helpers/warm_chats.rs` | Shared REST/SSE removal path; which chats stay subscribed |
| `dom.rs` | Shared browser helpers: listeners, storage, element lookup |
| `scenes/` | Live-scene player (`docs/live-scenes.md`) |

- **Self-host:** packaging in `selfhost/package/`; Nix dev flake in `selfhost/`. `selfhost/package/install.sh` is the one `curl … | bash` installer for Linux x86_64 and macOS on Apple silicon.
- **Agent skills:** `.agents/skills/` (`saturn-harness`, `review-docs`). A tool that reads skills from another directory needs a local symlink; for Claude Code: `mkdir -p .claude && ln -s ../.agents/skills .claude/skills`, with `.claude/` in `.git/info/exclude`.
- **Docs:** `CONTRIBUTING.md`, `DIOXUS.md` (0.7 API + traps), `TESTING.md`, `selfhost/README.md`, `selfhost/ISOLATION.md`, `docs/`.

## Product direction

- Headline: **Agent / Integration / Skill**, plus time triggers via agent self-tool `create_schedule` (`fire_at` supports one-shots). Inbound webhooks exist but are not a focus.
- North star: an intelligent, interconnected agent web; agents configure integrations/schedules conversationally, not through a panel.
- **Multiplayer plumbing is frozen:** cursors, presence, positions, identity cookie, MessageSender, ask-user targeting, GitHub OAuth. It works; neither extend nor remove it.
- New features are single-player-first; pay multiplayer tax (per-user attribution, remote echo, races) only when trivially free.
- Work is tracked in GitHub issues.

## Commands

```sh
cd crates/saturn-app-client && dx serve --platform web
cargo build -p saturn-app-client --target wasm32-unknown-unknown
cargo clippy -p saturn-app-client --target wasm32-unknown-unknown
cargo clippy -p saturn-app-client --target wasm32-unknown-unknown --no-default-features --features web,ui-production   # shipped client
cargo run -p saturn-app-server                 # :3100 or VIZ_SERVER_BIND; asks VIZ_RUNTIME_API (default http://127.0.0.1:3000/api/v1)
cargo fmt && cargo test                        # root workspace
cd saturn && cargo build --bin saturn          # compile only; run through ./dev.sh
python3 scripts/check.py quick --base origin/main   # warm local preflight (--base HEAD for uncommitted edits)
python3 scripts/check.py plan --base origin/main    # what CI selects
```

`check.py quick` runs native checks with debug info disabled. It skips `ui-production` and runs only library tests in `saturn/` and `harness/`, so it does not replace the done-gate.

### CI

- `.github/workflows/ci.yml` selects affected Cargo roots and reverse path-dependencies from the literal base/head diff.
- Paths outside the Cargo roots select only the jobs that read or execute them (`CONSUMERS` in `scripts/check.py`); add every new cross-root read there.
- A native job is also selected by any workspace package it builds (`cargo -p`/`--package`/member `--manifest-path` in its ci.yml steps or the scripts they run), that package's path dependencies, or a file in another Cargo root it builds (with that root's path dependencies). Exception: PRs select the macOS cleanup job only for `MACOS_INPUTS` or platform-cfg runtime sources; every main push runs it.
- Unknown/shared inputs select all roots. Fmt, strict clippy, tests, isolation boundaries and WASM checks stay required for what is selected; the `default` and `production` client configurations run in parallel.
- **`NativeScan` is deny-by-default:** every line of a native-gated job (job-level `if: needs.plan.outputs.NAME`) and of each repo script it runs must match the allow-list grammar at the top of that section of `scripts/check.py`. Anything else is reported as `file:line: reason`, fails the plan test and selects everything. A new CI construct needs a grammar entry (and a fixture) first.
- Denied examples: heredocs, `eval`/`source`/`builtin`, functions and loops, other wrappers or interpreters, env-file or `PATH` writes, a job that `needs` a gated job, YAML the reader does not parse.
- The scan guards against accidental coverage loss from honest CI edits, not an adversarial CI author (a change to `ci.yml` or `scripts/check.py` selects everything on its own PR).
- Not caught (adversarial-only): an allow-listed program's behaviour beyond its documentation (e.g. a binary replaced outside the repo, a runner image change).
- When a run fails, rerun only its failed jobs (`gh run rerun <run-id> --failed`); never rerun a whole run or a green run.
- Runtime PRs publish dependency caches; main refreshes them without rerunning the already-verified runtime tests.
- Browser diagnostics (`ui-runtime-browser.yml`, `demo-browser.yml`) are manual-only; they are not PR/push CI.

### Local runtime verification

Match CI's debug-info settings. Run from the repo root in one shell (exports do not cross tool calls):

```sh
(
  cd saturn || exit
  export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
  cargo fmt --check &&
  cargo clippy --all-targets -- -D warnings &&
  cargo test
)
```

- Focused: `cargo test --lib tools::agent_fs::tests`, `cargo test --test codex_callback` (from `saturn/`, same env). A name filter alone still builds all test targets; an integration binary still compiles dependencies. Focused tests are not the done-gate.
- Check `df -h .` before large builds; run the Cargo roots in sequence when disk is tight. Delete only build artifacts you created.
- Claim measured speed/disk gains only from same-revision, same-environment comparisons.

### Local orchestration

- `./dev.sh`: native by default. Builds (debug; `--release` for release) the runtime, `saturn-app-server` and the `dx` web client into `target/native-bundle` (needs `dx` and `caddy` on PATH), then runs the launcher natively with `SATURN_NATIVE_BUNDLE` (`SATURN_LAUNCHER` override, else a launcher built from this checkout). Desktop runs build a matching window helper unless overridden, headless, or `--browser`/`--no-open`. Agents run as your user; state lives in `~/.saturn/native`; an install holding VM data needs `./dev.sh --native`.
- `./dev.sh --vm`: managed VM through the packaged launcher (`SATURN_VM_LAUNCHER`, default `saturn-selfhost`). Forwarded options such as Linux `--mount` follow the launcher contract in `selfhost/README.md`.
- `./dev.sh --rebuild`: moves the VM to a published image ([contract](README.md#run-locally)); it builds no local source.
- `./run.sh` delegates to `dev.sh`. Bare runtime startup fails closed: it needs the managed VM or the launcher-set `selfhost.native` plus operator token; do not bypass that guard.
- Local runtime image: `saturn/scripts/docker-rebuild.sh` builds root-context `saturn/Dockerfile` (sharing `docker/entrypoint.sh`, `ROLE=runtime`) and starts nothing. A plain container cannot run it: agent isolation needs a TUN device and namespace privileges, and startup needs the launcher. Run local changes with `./dev.sh`.
- Published image (`ghcr.io/zer0dot/saturn-tenant`, `tenant-image.yml`): root `Dockerfile` (`COPY saturn/ …`, not build-context flags) plus `docker/{entrypoint.sh,agent-ns.py,Caddyfile}`.
- `docker/entrypoint.sh` dispatches `$ROLE=tenant|runtime`; `docker/agent-ns.py` anchors agent user namespaces.
- `harness/`: third Cargo root: mock provider (`mockllm`), HTTP/SSE client and load driver (`saturnctl`), deterministic tests. It cannot boot the runtime. See `harness/README.md` and the `saturn-harness` skill.

## Key Design Decisions

### Dioxus 0.7

- Read `DIOXUS.md` (API + traps) before client edits. **Never keep signal guards across `.await`** (`crates/saturn-app-client/clippy.toml`).
- Prefer `for` loops to `.map()` in RSX; use `rsx!` for all UI.

### State management

- The `App` body in `main.rs` is authoritative: 48 context providers, consumed through `use_context`.
- Key ones: `GraphState` (topology) + `NodePositions` (drag performance), `PresenceState`, `DispatcherState` (in-memory, refetched after SSE reconnect), `HistoryStreamState` (per-agent SSE buffers), and BYOK `ProviderKeysState` / `TierModelsState` / `ModelsState`.
- SSE handlers in `net/sse/` mutate state; topology changes wake the force simulation, which sleeps when stable.
- `WarmChats` picks the agents whose chunks and rows the window receives: open chat, last 5 opened, asks, Recent, drafts.
- `net/sse/resync.rs` answers every `stream.reset` by subscribing again and refetching.

### Saturn API contract

- Reference: `saturn/docs/api/` ([HTTP](saturn/docs/api/http.md), [SSE](saturn/docs/api/sse.md), [models](saturn/docs/api/models.md)). Base `http://localhost:3000/api/v1/`; SSE uses browser `EventSource`, not WS.
- Stream chunks and history rows arrive only for agents set by `PUT /events/subscriptions` (≤16); every `stream.reset` empties that set and means resync.
- IDs are UUIDs; display `title`. Graph excludes terminated agents; learn termination through `agent.terminated`.
- Sender identity is `{kind:"user"|"agent"|"system", id?}` in `message.sent`. Only history uses flat `from`: `system`, `self`, `self:delivered`, `user:<id>:<name>` or `<agent_id>:<title>`.
- `msg_type`: `standard`, callback request/response/failed, workstream invite, or `system`. Orthogonal urgency is `normal|priority`; priority may come from users, agent `send_message`, or schedules, jumps the queue, bypasses the workstream filter, and interrupts. User priority also bypasses dispatcher concurrency. An agent has zero or one workstream.
- `agent.status_changed` states: executing, idle, reconnecting, errored, terminated. Terminated always precedes `agent.terminated`; reconnecting is mid-turn retry and exits through another listed state.
- Identity is the plain unsigned `saturn_user` cookie: a name tag, not a credential; operator middleware separately proves human authority ([gates](saturn/docs/api/http.md#gates)). `POST /login` returns `409 name_exists` unless `existing:true`.

### Graph rendering (legacy canvas UI)

- Canvas = SVG graph/animations plus DOM card overlays positioned by SVG coordinates. Infinite pan/zoom, auto-fits once on first non-empty positions, bottoms at 0.5×, overdamped no-bounce forces, respects user placement.
- Styling: glass/gold/amber/cream on near-black; tokens in `tailwind.css @theme` (most palettes remap to Saturn surfaces; red/rose 500–900 keep danger defaults); backdrop in `graph/backdrop.rs`.
- Overlays are a sibling of `Canvas`, with a `pointer-events:none` root and opt-in children. `UiState.sidebar_open` means nodes-panel (persisted-schema compatibility).

### Reusable primitives & onboarding

- Use `components/shell/spotlight.rs` for announcements, gates, tours and callouts before writing a modal (`docs/components/spotlight.md`).
- `components/tutorial/` (legacy UI) runs a Spotlight “watch the swarm” demo → hands-on **+** graduation (`script.rs` copy/steps, `mod.rs` engine), persisted in `models/tutorial.rs::completed`; spawn is BYOK-gated when no LLM key exists.

## Code Comments

Default **no comment**. Write one only when the code can't express a non-obvious invariant, constraint or failure mode.

- **One line, ≤80 chars.** 2–3 lines only for a genuinely irreducible invariant (rare). Module `//!` docs may run to ~6 lines.
- **Never write:** restatement of the code, history ("was X", dates), design-doc, issue, PR or project-phase references, war stories, process narration, section banners, test step-narration or arrange/act/assert markers. Describe the current behaviour itself; rationale lives in git history and PRs.
- **Worth a comment:** safety/security/concurrency invariants, ordering constraints, wire-format/API-contract notes, non-obvious failure modes, Dioxus/WASM gotchas, the regression a test pins.
- **Doc comments (`///`/`//!`):** same bar, slight leniency; state what the item *is/does*; no rationale prose or parameter narration.
- **TODO/FIXME:** keep the marker, compress the wording.
- **rustdoc trap:** never let a doc line *start* with `>`, `+`, `-` or `*` mid-sentence; rustdoc parses it as blockquote/list and CI (`-D warnings`) fails.

## Rules

1. **Ceremony scales with blast radius** (reversibility + product impact, not size):
   - *Trivial/reversible* (typos, one-liners, mechanical cleanups): just do it and report.
   - *Medium* (contained features, well-understood refactors): state the approach briefly, then build.
   - *Large/irreversible/product-shaping* (schema, architecture, deletions, public API): agree on the approach in a GitHub issue before building.
2. **Never guess a product decision.** Raise ambiguity that changes what gets built with whoever asked for the change, or in the issue; do not ask about settled work. A bug fix that forces a fallback (how an attachment serializes for a model that can't accept it, what an error surfaces, drop vs reference vs convert) **is a product decision**: state it and get it confirmed.
3. **Be honest, not a yes-man.** Push back on weak reasoning, challenge assumptions, and report failures and unverified claims as such.
4. **Work on a branch; pull requests target `main` and maintainers merge.** One topic per PR. Never use `--no-verify`, never commit secrets, and don't stage unrelated changes you didn't make.
5. **Commit messages are terse.** One-line conventional-commit subject (`type: summary`), no body.
6. **Always ship test coverage.** Every behaviour change gets a Rust test in the same diff; prefer behavioural over property assertions; follow `TESTING.md`. A fix ships a regression test that fails before and passes after.
7. **Done-gate:** before reporting done, run the checks for every Cargo root you touched and report the result. CI runs these plus platform and isolation jobs.
   - Root: `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace`.
   - Client changes, also: `cargo clippy -p saturn-app-client --target wasm32-unknown-unknown -- -D warnings`, and `python3 scripts/check.py workspace production --packages '["saturn-app-client"]'` (clippy, tests and WASM clippy of the shipped client).
   - `saturn/` or `harness/`, from that directory: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`.
8. **Run the app through the launcher to verify.** Use `dev.sh` (native) or `dev.sh --vm` (managed isolation); `saturnctl up` cannot boot the runtime. Harness mock/provider/client tests are not end-to-end proof of the managed runtime. Do not bypass production guards, and avoid ports the user already has in use.
9. **Never invent package names.** Verify existence first (`curl -s https://registry.npmjs.org/<name>` or crates.io/PyPI); verified names carry a one-line source comment.
10. **Never link design docs or external references from code:** they rot and couple code to an external store. Describe current behaviour in the comment.
11. **Keep UI copy concise.** Omit subtext by default; add it only for critical information the primary label does not make clear.
12. **Keep docs true.** Update the docs a change makes wrong in the same PR (`saturn/docs/api/` for API changes, this file and `saturn/AGENTS.md` for structure).
