# Saturn dev harness

A scripted stand-in LLM drives a throwaway real Saturn instance: deterministic,
provider-free end-to-end checks in seconds. This third Cargo root depends on
neither the `saturn/` runtime nor the root workspace; it talks only over HTTP.

```sh
cd harness && cargo build
```

## Quick start

Run from anywhere in the repo:

```sh
saturnctl up                       # mockllm + Saturn on free ports
saturnctl spawn Scout --role researcher
saturnctl say Scout "hello there"  # wait until the canvas is quiet
saturnctl history Scout
saturnctl down --purge
```

```
user [harness] hello there
asst [self] Acknowledged.
```

Output strips the runtime's timestamp/From/Type envelope and renders remaining
newlines as `⏎`, one event per line.

State is anchored at `<repo>/.saturn-harness`, independent of the current
directory; override it with `--dir` or `$SATURN_HARNESS_DIR`. It contains
`harness.json` (ports, PIDs, session cookie), generated `saturn.toml`, a default
`script.toml`, `data/saturn.db`, logs, and `requests.jsonl`. `--fresh` wipes it.

## Browser history regression

- Build/serve the WASM client against an isolated `saturnctl` runtime over loopback TLS.
- With Playwright/Chromium installed: `HARNESS_DIR=/scratch VIZ_URL=https://localhost:18131 NODE_PATH=/path/to/node_modules node harness/scripts/history-cache.cjs`.
- Seeds disposable agents; asserts transfer reuse, cursor completeness, live appends, rewrites/reconnects, coalescing, expiry and oversize bypass. JSON timings are descriptive, not a fleet-capacity benchmark.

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

## Commands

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
`--settle` controls the polling interval. It exits non-zero on timeout or an
errored agent; errored agents count as settled because they are not
redispatched. Future schedules do not prevent quiescence.

`watch` prints the visualizer's `GET /events` stream, one event per line:

```
agent.spawned          id=73bb6d4f title=Lead
message.sent           id=18bde86e to=73bb6d4f msg_type=standard urgency=normal from=user:353449c7
agent.status_changed   id=73bb6d4f status=executing
agent.history_updated  agent_id=73bb6d4f
agent.stream_end       agent_id=73bb6d4f
agent.history_updated  agent_id=73bb6d4f
agent.spawned          id=6b3c2e26 title=Helper
message.sent           id=c2bd757f to=6b3c2e26 msg_type=standard urgency=normal from=agent:73bb6d4f
agent.stream_chunk     agent_id=73bb6d4f
message.processed      id=18bde86e agent_id=73bb6d4f
agent.status_changed   id=6b3c2e26 status=executing
agent.history_updated  agent_id=6b3c2e26
agent.stream_end       agent_id=6b3c2e26
message.processed      id=c2bd757f agent_id=6b3c2e26
agent.status_changed   id=6b3c2e26 status=idle
```

`--filter` narrows output. `--until quiet` waits for at least one event before settling; `--timeout` (default 30s) is always the backstop. Exit status preserves assertion
safety:

| Stop condition | Exit |
|---|---|
| Quiet with `--until quiet`, or `-n` reached | 0 |
| Deadline without either goal | 0 (the requested watch duration) |
| Deadline with unmet goal | non-zero |
| Runtime closes lagged stream | non-zero |
| Quiescence poll or event serialization fails | non-zero |

## How it works

`up` writes `saturn.toml` beside a scratch DB and starts Saturn there because
runtime config is CWD-relative. All three tiers, including tier healing, target mockllm:

```toml
[models.mock]
adapter = "openai"
model_name = "mock"
endpoint = "http://127.0.0.1:<mock-port>/v1/"
api_key_env = "MOCK_API_KEY"
```

The generated config shortens `poll_interval_ms` to 50 and lengthens
`idle_timeout_secs`. Ports are free unless pinned; a fixed session secret keeps
the cookie valid across restarts. Child processes lose inherited `SATURN_*`
variables so stray environment config cannot target the real dev DB. The
harness never touches `:3000`, `:3100`, `:8080`, or `:9000`.
