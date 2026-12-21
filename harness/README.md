# Saturn dev harness

Tests the scripted provider and HTTP/SSE clients without a real provider or a running Saturn. Independent Cargo root.

```sh
cd harness
cargo test
cargo run --bin mockllm -- --script scripts/echo.toml
```

- `mockllm` prints its loopback address and serves until stopped. Omit `--script` for a fixed reply; `--record <path>` writes requests and replies as JSONL (truncated at startup).
- **`saturnctl up` cannot start the current runtime.** It launches a bare binary without the required launcher context. Use [the launcher](../README.md#run-locally) for a real stack; it does not generate harness state. The `saturnctl` reference below describes the CLI used by fixtures, not a launcher quick start.

## Scripts

Turns match in order: the first unconsumed passing turn wins; an exhausted script uses `[default]`.

```toml
[[turn]]
match_user = "research"                   # regex over last user message
[[turn.tool_calls]]
name = "spawn_agent"
arguments = '''{"title":"Helper","role":"researcher","message":"Find the answer."}'''

[[turn]]
match_system = "^Your role: researcher$"  # regex over system prompt
repeat = true                             # never consumed
text = "The answer is 42."

[default]
text = "Helper reported back: 42."
```

- One turn pool serves the whole canvas; concurrent agents consume it in arrival order. For deterministic per-agent behavior use `match_system` + `repeat`, anchoring the full `Your role: <role>` line (a bare role can match a delegator whose role contains it).
- `last_user` does not change within a tool loop, so a repeating `match_user` turn that emits tool calls loops to the iteration cap; distinguish steps with `match_system`.
- Guards are unanchored multiline regex searches over the full delivery envelope (timestamp, From, Type, body): `^please deploy$` matches a body line; `.` crosses newlines only with `(?s)`.
- Load rejects unknown keys, invalid regexes, non-JSON tool arguments and empty replies (turns and default).

### Failing like a provider

`status` exercises retry, backoff, `reconnecting` and `errored`:

```toml
[[turn]]
status = 429                 # 4xx or 5xx
[[turn]]
status = 429
[default]
text = "Recovered after retries."
```

- Only 4xx/5xx are valid (2xx would bypass reply-shape validation; 1xx is rewritten to 500 on the wire). `status` cannot coexist with `text`/`tool_calls`.
- Optional `body` sets the recorded response (default `{"error":{…}}`); Saturn classifies the status, not the body.
- Saturn retries `408`, `429` and `5xx`; other failures (e.g. `401`) are fatal immediately.
- A failing default drives all agents to `errored`, which `say` reports before exiting non-zero.
- Responses are atomic: the mock cannot open a stream and then fail it.

## Inspecting requests

`mockllm` records every request; `saturnctl requests` summarizes them:

```
  1  msgs=2   tools=45   ask=please research the answer  say=→spawn_agent
  2  msgs=4   tools=45   ask=please research the answer  say=Helper reported back: 42.
```

`--full` prints verbatim bodies (system prompt, tool schemas, history, `reasoning_effort`, `extra_body`). Durable `requests.jsonl` survives crashes; the in-memory list keeps the newest 200, up to 32 MiB.

## CLI reference

State defaults to `<repo>/.saturn-harness` (override with `--dir` or `SATURN_HARNESS_DIR`). Use a disposable directory: `--fresh` wipes it and `harness.json` holds a session cookie. `SATURN_BIN` names the runtime binary instead of building it; `--no-build` skips compilation, not isolation.

| Command | Effect |
|---|---|
| `up [--fresh] [--script p] [--port n] [--mock-port n] [--no-build]` | Boot both, log in, save state (cannot boot the current runtime; see above) |
| `down [--purge]` | Stop both; optionally delete state |
| `status` | Ports, PIDs, liveness |
| `spawn <title> [--role r] [--model m] [--prompt p]` | Create an agent |
| `say <agent> <text> [--priority] [--no-wait] [--timeout s] [--settle n]` | Post, then wait for quiet |
| `watch [--until quiet] [--timeout s] [-n k] [--filter re] [--width c]` | Tail SSE |
| `state` | Agents, callbacks, integrations |
| `history <agent> [-n k] [--width c]` | Compact transcript |
| `logs [-n k]` | Tail `saturn.log` |
| `requests [-n k] [--full]` | Mock requests |
| `api <METHOD> <path> [json]` | Raw authenticated request |

- A bare `api` path is relative to `/api/v1/`; a leading `/` addresses the server root (e.g. `/health`).
- `<agent>` accepts a full ID, unambiguous ID prefix or exact title. Read commands are safe to pipe into `head` or `grep -q`.
- `say` settles when no agent executes and no inbox holds unprocessed work; `--settle` sets the consecutive quiet polls required. It exits non-zero on timeout, an unreadable agent list or an errored agent; errored agents count as settled (never redispatched). Future schedules do not block quiescence.
- `watch` prints one `/api/v1/events` event per line. `--filter` selects names to print; a filtered event still arms `--until quiet`. Default timeout 30 s.

| `watch` stop condition | Exit |
|---|---|
| Quiet with `--until quiet`, or `-n` reached | 0 |
| Deadline without either goal | 0 (the requested watch duration) |
| Deadline with unmet goal | non-zero |
| Runtime closes lagged stream | non-zero |
| Quiescence poll or event serialization fails | non-zero |

## Browser history regression

Needs disposable harness state, an isolated runtime, the WASM client over loopback TLS and Playwright/Chromium. The script seeds agents and checks cache reuse, pagination, live appends, reconnects, rewrites, coalescing, expiry and oversize bypass. Timings describe that run only.

```sh
# From the repository root
HARNESS_DIR=/scratch VIZ_URL=https://localhost:18131 NODE_PATH=/path/to/node_modules \
  node harness/scripts/history-cache.cjs
```
