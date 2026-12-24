# Saturn dev harness

Tests the scripted provider and HTTP/SSE clients without a real provider or a running Saturn. Independent Cargo root.

```sh
cd harness
cargo test
cargo run --bin mockllm -- --script scripts/echo.toml
```

- `mockllm` prints its loopback address and serves until stopped. Omit `--script` for a fixed reply; `--record <path>` writes requests and replies as JSONL (truncated at startup); `--no-bodies` keeps summaries only.
- `--pace <tokens/s>` streams reply text over time in deltas of `--delta-tokens` (default 1); `--ttfb-ms` delays the first byte. Unpaced replies arrive at once.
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
- `last_user` does not change within a tool loop, so a repeating `match_user` turn that emits tool calls loops to the iteration cap; distinguish steps with `match_system`, or cap the loop with `tool_rounds`.
- Guards are unanchored multiline regex searches over the full delivery envelope (timestamp, From, Type, body): `^please deploy$` matches a body line; `.` crosses newlines only with `(?s)`.
- Load rejects unknown keys, invalid regexes, non-JSON tool arguments and empty replies (turns and default).

### Synthetic load

```toml
tool_rounds = 6         # top level: a conversation's 7th request gets no tool calls

[default]
reply_tokens = 200      # synthetic text of 200 cl100k tokens, in place of `text`
output_bytes = 2000     # adds a `bash` echo that prints 2000 bytes
```

- `tool_rounds` counts assistant turns after the last user message of each request, so concurrent agents do not share it. A capped reply without text says `Done.`.
- The echo passes the default approval rules without a judge call. Each round grows history by about twice `output_bytes` (arguments and output).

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
- The mock cannot open a stream and then fail it.

## Inspecting requests

`mockllm` records every request; `saturnctl requests` summarizes them:

```
  1  msgs=2   tools=45   ask=please research the answer  say=→spawn_agent
  2  msgs=4   tools=45   ask=please research the answer  say=Helper reported back: 42.
```

`--full` prints verbatim bodies (system prompt, tool schemas, history, `reasoning_effort`, `extra_body`). Durable `requests.jsonl` survives crashes; the in-memory list keeps the newest 200, up to 32 MiB.

- `GET /__stats` returns `{"<agent title>": [{"arrived_us", "ended_us"}]}` for every request since start or `POST /__reset` (microseconds since the epoch). `ended_us` is when the last response frame went out; `null` if the client hung up first. Requests without a Saturn agent prompt are listed under `""`.

## CLI reference

State defaults to `<repo>/.saturn-harness` (override with `--dir` or `SATURN_HARNESS_DIR`). Use a disposable directory: `--fresh` wipes it and `harness.json` holds a session cookie. `SATURN_BIN` names the runtime binary instead of building it; `--no-build` skips compilation, not isolation.

| Command | Effect |
|---|---|
| `up [--fresh] [--script p] [--port n] [--mock-port n] [--no-build]` | Boot both, log in, save state (cannot boot the current runtime; see above) |
| `down [--purge]` | Stop both; optionally delete state |
| `status` | Ports, PIDs, liveness |
| `spawn <title> [--role r] [--model m] [--prompt p]` | Create an agent |
| `say <agent> <text> [--priority] [--no-wait] [--timeout s] [--settle n]` | Post, then wait for quiet |
| `watch [--agent a[,b…]] [--until quiet] [--timeout s] [-n k] [--filter re] [--width c]` | Tail SSE |
| `state` | Agents, callbacks, integrations |
| `history <agent> [-n k] [--width c]` | Compact transcript |
| `logs [-n k]` | Tail `saturn.log` |
| `requests [-n k] [--full]` | Mock requests |
| `api <METHOD> <path> [json]` | Raw authenticated request |
| `load --api u --secrets p --mock u [options]` | Load a runtime you started; see [Load benchmark](#load-benchmark) |

- A bare `api` path is relative to `/api/v1/`; a leading `/` addresses the server root (e.g. `/health`).
- `<agent>` accepts a full ID, unambiguous ID prefix or exact title. Read commands are safe to pipe into `head` or `grep -q`.
- `say` settles when no agent executes and no inbox holds unprocessed work; `--settle` sets the consecutive quiet polls required. It exits non-zero on timeout, an unreadable agent list or an errored agent; errored agents count as settled (never redispatched). Future schedules do not block quiescence.
- `watch` prints one `/api/v1/events` event per line: global events only, unless `--agent` subscribes to the stream chunks and history rows of up to 16 agents. `--filter` selects names to print; a filtered event still arms `--until quiet`. Default timeout 30 s.

| `watch` stop condition | Exit |
|---|---|
| Quiet with `--until quiet`, or `-n` reached | 0 |
| Deadline without either goal | 0 (the requested watch duration) |
| Deadline with unmet goal | non-zero |
| Runtime closes the stream or resets it for lagging | non-zero |
| Subscription or quiescence poll fails, or an event is not JSON | non-zero |

## Load benchmark

`saturnctl load` measures a runtime you start separately; it needs no harness state. Use a disposable `SATURN_HOME`: the run terminates the agents it created, also when it fails, but interrupting it leaves them.

1. Stop any other Saturn: the launcher finds a running native stack through `XDG_RUNTIME_DIR`, whatever `SATURN_HOME` says, and starts nothing. `pgrep` below must print one pid.

2. Append the mock to `saturn/saturn.native.toml` (do not commit it):

   ```toml
   [models.mock]
   adapter = "openai"
   model_name = "mock"
   endpoint = "http://127.0.0.1:4010/v1/"
   api_key_env = "MOCK_API_KEY"
   ```

3. Start the mock, then the runtime, from the repository root in separate shells:

   ```sh
   cargo run --release --manifest-path harness/Cargo.toml --bin mockllm -- \
     --port 4010 --script harness/scripts/load.toml --no-bodies --pace 60 --ttfb-ms 300

   MOCK_API_KEY=unused SATURN_HOME=/tmp/saturn-load XDG_CONFIG_HOME=/tmp/saturn-load/config \
     ./dev.sh --release --no-open --cap 0 --max-concurrent 300
   ```

4. Run the load:

   ```sh
   cargo run --release --manifest-path harness/Cargo.toml --bin saturnctl -- load \
     --api http://127.0.0.1:3000 --mock http://127.0.0.1:4010 \
     --secrets /tmp/saturn-load/config/saturn-selfhost/secrets.env \
     --agents 300 --clients 10 --history-tokens 80000 --pid "$(pgrep -x saturn)"
   ```

Caps to raise, or the run measures the queue instead of the runtime:

- `--cap 0` (`limits.max_persistent_agents`, default 50): agent creation answers 429 above it.
- `--max-concurrent` at least `--agents` (`dispatcher.max_concurrent`, default 50). A cap saved in app settings wins over the flag.
- `[context] compact_threshold` (default 136000): prompt, tool schemas, `--history-tokens` and the run's own growth must stay below it, or turns compact.
- `[database] max_connections` (10 in `saturn.native.toml`): leave it to measure the shipped pool; note any change with the result.

| Option | Default | Meaning |
|---|---|---|
| `--agents`, `--clients` | 50, 10 | Agents messaged at once; SSE clients held open, each subscribed to the next 16 agents |
| `--history-tokens` | 0 | Preloaded per agent as user messages, before timing starts |
| `--tool-ms` | 0 | Scripted tool time to subtract from each round |
| `--model` | `mock` | `[models.*]` alias the agents use |
| `--timeout` | 300 | Seconds allowed for each of setup (preload included), run and cleanup |
| `--pid` | none | The one runtime process to read CPU and memory from (Linux) |

It prints one JSON line; the `*_ms` fields are `{n, p50, p99, max}`. `ttft_ms`, `chunk_gap_ms` and `stream_lag_ms` cover the 16 agents client 1 subscribes to; the runtime sends it no other agent's chunks.

| Field | From → to |
|---|---|
| `dispatch_ms` | `message.sent` → `agent.status_changed{executing}`, both on SSE client 1 |
| `ttft_ms` | Messages posted → an agent's first text chunk at client 1; includes `--ttfb-ms` |
| `chunk_gap_ms` | Between consecutive text chunks of one response at client 1; compare with the mock's pace × the runtime's 4-delta batches |
| `stream_lag_ms` | Mock response end → `agent.stream_end` at client 1; the delay of a response's last chunk |
| `round_overhead_ms` | Mock response end → the same agent's next request, less `--tool-ms`; includes running the scripted `echo` |
| `health_ms`, `health_failed` | `/health` every 50 ms, started on schedule even when earlier probes hang |
| `graph_ms`, `graph_failed` | `/graph?nodes_only=true` twice a second |
| `sse_disconnects` | Streams the runtime ended, over all clients; each reconnects. Client 1 misses the events in between |
| `sse_lags` | Streams the runtime reset for reading too slowly, over all clients; each subscribes again. Client 1 misses the dropped events |
| `compactions` | Compactions started; above 0, `round_overhead_ms` includes them |
| `cpu_cores`, `peak_rss_mib` | Mean cores over the run; peak RSS since the process started, preload included; `null` without `--pid` |
| `unfinished`, `errored`, `post_failed` | Agents still running or never started at the timeout; in `errored`; whose message was refused |

- Exits non-zero, after printing, when any of the last three counts is above 0. A failed setup (an agent refused, or errored while preloading) or an unreachable mock prints no line.
- Initial gates, at 300 agents, 10 clients and 80000 history tokens:

  | Field | Gate |
  |---|---|
  | `sse_disconnects`, `sse_lags` | 0 |
  | `health_ms` | p99 < 50 |
  | `dispatch_ms` | p99 < 1000 |
  | `round_overhead_ms` | p50 < 20 |
  | `peak_rss_mib` | < 1024 |

- Compare runs only on the same host, build profile, script, pace and options. The mock and the driver share the host's CPUs with the runtime.
- In-process micro-benchmarks need no launcher: from `saturn/`, `SATURN_SCALE_BENCH=1 cargo test --release --test platform scale_bench -- --nocapture --test-threads 1` prints one JSON line each.

## Browser history regression

Needs disposable harness state, an isolated runtime, the WASM client over loopback TLS and Playwright/Chromium. The script seeds agents and checks cache reuse, pagination, live appends, reconnects, rewrites, coalescing, expiry and oversize bypass. Timings describe that run only.

```sh
# From the repository root
HARNESS_DIR=/scratch VIZ_URL=https://localhost:18131 NODE_PATH=/path/to/node_modules \
  node harness/scripts/history-cache.cjs
```
