# Saturn dev harness

The harness tests the scripted provider and HTTP/SSE clients without a real
provider or a running Saturn instance. It is an independent Cargo root.

```sh
cd harness
cargo test
cargo run --bin mockllm -- --script scripts/echo.toml
```

`mockllm` prints its loopback address and serves until stopped. Omit `--script`
for a fixed reply. `--record <path>` records requests and replies as JSONL,
truncating the file at startup.

**`saturnctl up` cannot start the current runtime.** It launches a bare binary
without the required launcher context. Use [the launcher](../README.md#run-locally)
for a real stack; it does not generate harness state. The `saturnctl` reference
below describes the CLI used by fixtures, not a launcher quick start.

## Scripts

A TOML script matches turns in order. The first unconsumed passing turn wins;
an exhausted script uses `[default]`.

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

One turn pool serves the whole canvas; concurrent agents consume it in arrival
order. For deterministic agent-specific behavior, use `match_system` plus
`repeat`. Anchor the full `Your role: <role>` line: a bare role can also match a
delegator whose role includes that word.

Within a tool loop, `last_user` does not change. A repeating `match_user` turn
that emits tool calls therefore loops to the iteration cap; distinguish steps
with `match_system` instead.

Guards are unanchored, multiline regex searches over the complete delivery
envelope (timestamp, From, Type, body). `^please deploy$` matches a body line;
`.` does not cross newlines without `(?s)`. Load rejects unknown keys, invalid
regexes, non-JSON tool arguments, and empty replies in both turns and defaults.

### Failing like a provider

Use `status` to exercise retry, backoff, `reconnecting`, and `errored`:

```toml
[[turn]]
status = 429                 # 4xx or 5xx
[[turn]]
status = 429
[default]
text = "Recovered after retries."
```

Optional `body` controls the recorded response; otherwise it is
`{"error":{…}}`. Saturn classifies the status, not the body. Only 4xx/5xx are valid: 2xx would be an empty success that bypasses reply-shape validation, while 1xx is rewritten to 500 on the wire. `status` cannot coexist with `text`/`tool_calls`. A failing default drives
all agents to `errored`, which `say` reports before exiting non-zero.

Saturn retries `408`, `429`, and `5xx`; other failures (such as `401`) are fatal
immediately. The mock returns a response body atomically, so it cannot simulate
a stream that opens and then fails.

## Inspecting what the runtime actually asked

`mockllm` records every request. `saturnctl requests` summarizes them:

```
  1  msgs=2   tools=45   ask=please research the answer  say=→spawn_agent
  2  msgs=4   tools=45   ask=please research the answer  say=Helper reported back: 42.
```

`--full` prints verbatim bodies: system prompt, tool schemas, history,
`reasoning_effort`, and `extra_body`. Durable `requests.jsonl` survives crashes;
the in-memory list keeps the newest 200, up to 32 MiB.

## CLI reference

State defaults to `<repo>/.saturn-harness`. Override it with `--dir` or
`SATURN_HARNESS_DIR`. Use a disposable directory: `--fresh` wipes it and
`harness.json` contains a session cookie.

| Command | Effect |
|---|---|
| `up [--fresh] [--script p] [--port n] [--mock-port n] [--no-build]` | Boot both, log in, save state |
| `down [--purge]` | Stop both; optionally delete state |
| `status` | Show ports, PIDs, liveness |
| `spawn <title> [--role r] [--model m] [--prompt p]` | Create an agent |
| `say <agent> <text> [--priority] [--no-wait] [--timeout s] [--settle n]` | Post, then wait for quiet |
| `watch [--until quiet] [--timeout s] [-n k] [--filter re] [--width c]` | Tail SSE |
| `state` | Show agents, callbacks, integrations |
| `history <agent> [-n k] [--width c]` | Compact transcript |
| `logs [-n k]` | Tail `saturn.log` |
| `requests [-n k] [--full]` | Show mock requests |
| `api <METHOD> <path> [json]` | Raw authenticated request |

A bare `api` path is relative to `/api/v1/`; a leading `/` addresses the server
root (for example `/health`). `<agent>` accepts a full ID, unambiguous ID prefix,
or exact title. Read commands are safe to pipe into `head` or `grep -q`.

`say` settles when no agent executes and no inbox contains unprocessed work.
`--settle` sets the number of consecutive quiet polls required. `say` exits
non-zero on timeout, an unreadable agent list or an
errored agent; errored agents count as settled because they are not
redispatched. Future schedules do not prevent quiescence.

`watch` prints one event per line from `/api/v1/events`. `--filter` selects
names to print; even a filtered event arms `--until quiet`. The default
timeout is 30 seconds.

| Stop condition | Exit |
|---|---|
| Quiet with `--until quiet`, or `-n` reached | 0 |
| Deadline without either goal | 0 (the requested watch duration) |
| Deadline with unmet goal | non-zero |
| Runtime closes lagged stream | non-zero |
| Quiescence poll or event serialization fails | non-zero |

## Browser history regression

Requires disposable harness state, an isolated runtime, the WASM client served
over loopback TLS and Playwright/Chromium. The script seeds agents. It checks
cache reuse, pagination, live appends, reconnects, rewrites, coalescing, expiry
and oversize bypass. Timings describe this run only.

```sh
# From the repository root
HARNESS_DIR=/scratch VIZ_URL=https://localhost:18131 NODE_PATH=/path/to/node_modules \
  node harness/scripts/history-cache.cjs
```
