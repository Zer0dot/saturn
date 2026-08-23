# Saturn dev harness

A throwaway Saturn instance driven by a scripted stand-in LLM. Boots in
seconds, answers deterministically, and spends nothing with any provider.

This is a **third cargo root**, deliberately outside both the `saturn/`
runtime and the root `crates/` workspace, and it depends on neither — it talks
to the runtime over HTTP like any other client.

```sh
cd harness && cargo build
```

## Quick start

Run from anywhere inside the repo:

```sh
saturnctl up                       # boots mockllm + saturn on free ports
saturnctl spawn Scout --role researcher
saturnctl say Scout "hello there"  # posts, then blocks until the canvas is quiet
saturnctl history Scout
saturnctl down --purge
```

```
user [harness] hello there
asst [self] Acknowledged.
```

The runtime's `[timestamp] / From: / Type:` delivery envelope is stripped, so
what you see is the message. Remaining newlines render as `⏎` to keep one
event on one line.

State lives in `<repo>/.saturn-harness` — anchored to the repo root, not the
cwd, so every verb finds the same instance from any subdirectory (override
with `--dir` or `$SATURN_HARNESS_DIR`): `harness.json` (ports, pids, session cookie), the
generated `saturn.toml`, `script.toml` when none was supplied, `data/saturn.db`,
`saturn.log`, `mockllm.log`, and `requests.jsonl`. `--fresh` wipes it first.

## Scripts

A script is TOML. Turns are matched in file order; the first unconsumed turn
whose guards pass wins, and an exhausted script falls through to `[default]`.

```toml
[[turn]]
match_user = "research"                   # regex over the last user message
[[turn.tool_calls]]
name = "spawn_agent"
arguments = '''{"title":"Helper","role":"researcher","message":"Find the answer."}'''

[[turn]]
match_system = "^Your role: researcher$"  # regex over the system prompt
repeat = true                             # never consumed — answers every time
text = "The answer is 42."

[default]
text = "Helper reported back: 42."
```

**One turn pool serves the whole canvas.** Consumption is shared, not
per-agent, so two agents running concurrently take turns in arrival order.
Guard anything agent-specific with `match_system` (plus `repeat`) and the
result stays deterministic no matter who asks first.

`match_system` is how one script serves several agents: the runtime writes
`Your role: <role>` into the system prompt, so each agent picks up its own
line. Anchor on that whole line — a bare `"researcher"` also matches a
delegator whose own role contains the word.

It is also the only way to tell turns apart inside a tool loop: `last_user`
doesn't change while an agent works through tool results, so a `repeat`ing
`match_user` turn that answers with `tool_calls` will loop until the runtime's
iteration cap and `say` will look hung.

Guards are unanchored substring searches over the **whole delivery envelope**
(`[timestamp]`, `From:`, `Type:`, then the body), run in multi-line mode:
`^`/`$` bind to a line, so `match_user = "^please deploy$"` matches the body
line on its own. `.` stops at a newline — prefix with `(?s)` to cross one.

Unknown keys, bad regexes, non-JSON tool `arguments`, and replies with no
content are rejected at load — for `[[turn]]` and `[default]` alike — so a
typo is a startup error, never a silently wrong run.

### Failing like a provider

A turn can fail instead of answering, which is the only way to reach the
runtime's retry, backoff, `reconnecting`, and `errored` paths:

```toml
[[turn]]
status = 429                 # 4xx or 5xx
[[turn]]
status = 429
[default]
text = "Recovered after retries."
```

```
$ saturnctl say Flaky "survive this"
badab007  idle          Flaky
$ saturnctl requests
  1  msgs=2   tools=45   ask=survive this                                        say=!429
  2  msgs=2   tools=45   ask=survive this                                        say=!429
  3  msgs=2   tools=45   ask=survive this                                        say=Recovered after retries.
```

`body` sets the response body; omitted, it's `{"error":{…}}` for whoever reads
the record — Saturn classifies on the status alone, so the body doesn't change
behaviour. Only 4xx/5xx are accepted: a 2xx would be an empty *success* that
skips the reply-shape check, and 1xx gets rewritten to 500 on the wire.
`status` can't be combined with `text`/`tool_calls`. `[default] status = …`
fails everything, driving an agent all the way to `errored` — `say` then
reports it and exits non-zero.

Which statuses *retry* is the runtime's call, not the mock's: `408`, `429` and
`5xx` back off and retry, everything else is fatal on the first hit. Script a
`401` and you get `errored` immediately, with no `reconnecting` in between.

Not reachable this way: a stream that opens and *then* fails mid-body. The
mock returns each response whole, so every scripted failure happens before the
stream starts.

## Inspecting what the runtime actually asked

`mockllm` records every request. `saturnctl requests` summarises them:

```
  1  msgs=2   tools=45   ask=please research the answer                          say=→spawn_agent
  2  msgs=4   tools=45   ask=please research the answer                          say=Helper reported back: 42.
  3  msgs=2   tools=45   ask=Find the answer.                                    say=The answer is 42.
```

`--full` swaps the summary for each request's **verbatim body** — system
prompt, tool schemas, full history, `reasoning_effort`, `extra_body` — which
is the point: prompt-assembly bugs become a grep rather than an inference.
`requests.jsonl` in the state dir holds every record, so a crashed run is
still inspectable; the in-memory listing keeps the most recent 200, and at
most 32 MiB of them.

## Commands

| | |
|---|---|
| `up [--fresh] [--script p] [--port n] [--mock-port n] [--no-build]` | Boot both, log in, save state |
| `down [--purge]` | Stop both; `--purge` deletes the state dir |
| `status` | Ports, pids, liveness |
| `spawn <title> [--role r] [--model m] [--prompt p]` | Create an agent |
| `say <agent> <text> [--priority] [--no-wait] [--timeout s] [--settle n]` | Post, then wait for quiet |
| `watch [--until quiet] [--timeout s] [-n k] [--filter re] [--width c]` | Tail the SSE stream |
| `state` | Agents, pending callbacks, integrations |
| `history <agent> [-n k] [--width c]` | Compact transcript |
| `logs [-n k]` | Tail `saturn.log` |
| `requests [-n k] [--full]` | What the mock LLM was asked |
| `api <METHOD> <path> [json]` | Raw authenticated call — the escape hatch |

A bare `api` path is taken as relative to `/api/v1/`; pass a leading `/` to
address the server root (`/health`).

`<agent>` takes a full id, an unambiguous id prefix, or an exact title. Every
read verb is safe to pipe into `head` or `grep -q`.

`say` settles when nothing is executing and no inbox holds an unprocessed
message, `--settle` polls running. Non-zero exit on timeout, and also when an
agent errored — errored agents count as settled (the runtime never
redispatches them, so waiting would hang every later `say`) but they are
reported, not swallowed. Quiescence means *no work in flight now*; a schedule
due later leaves the canvas quiet.

`watch` tails `GET /events` — the visualizer's entire input — one line per
event. Run it in the background, then drive the canvas:

```
agent.spawned                 id=73bb6d4f title=Lead
message.sent                  id=18bde86e to=73bb6d4f msg_type=standard urgency=normal from=user:353449c7
agent.status_changed          id=73bb6d4f status=executing
agent.history_updated         agent_id=73bb6d4f
agent.stream_end              agent_id=73bb6d4f
agent.history_updated         agent_id=73bb6d4f
agent.spawned                 id=6b3c2e26 title=Helper
message.sent                  id=c2bd757f to=6b3c2e26 msg_type=standard urgency=normal from=agent:73bb6d4f
agent.history_updated         agent_id=73bb6d4f
agent.stream_chunk            agent_id=73bb6d4f
agent.stream_end              agent_id=73bb6d4f
agent.history_updated         agent_id=73bb6d4f
message.processed             id=18bde86e agent_id=73bb6d4f
agent.status_changed          id=73bb6d4f status=idle
agent.status_changed          id=6b3c2e26 status=executing
agent.history_updated         agent_id=6b3c2e26
agent.stream_chunk            agent_id=6b3c2e26
agent.stream_end              agent_id=6b3c2e26
agent.history_updated         agent_id=6b3c2e26
message.processed             id=c2bd757f agent_id=6b3c2e26
agent.status_changed          id=6b3c2e26 status=idle
```

That's the whole stream, unfiltered — `--filter` narrows it.

`--until quiet` stops once the canvas settles, but only after at least one
event — an idle canvas is the normal state when the tail starts, so exiting
there would watch nothing. `--timeout` (default 30s) is always the backstop.

A stop that didn't reach its goal is an error, so an assertion over the lines
can't pass on a partial tail:

| stop | exit |
|---|---|
| canvas went quiet (`--until quiet`) | 0 |
| `-n` reached | 0 |
| deadline, with no `--until quiet` and no `-n` | 0 — that's the whole request |
| deadline, with `--until quiet` or an unmet `-n` | non-zero |
| runtime closed the stream (it does this to force a resync when a subscriber lags) | non-zero |
| quiescence polling itself failed | non-zero |
| the runtime sent an event it couldn't serialize | non-zero |

## How it works

`up` writes a `saturn.toml` next to a scratch DB and runs the runtime binary
with that directory as its cwd (the runtime loads config cwd-relative, with no
path override). The generated config points a `[models.mock]` entry at
mockllm's port and aims all three tiers at it, so every dispatch path — tier
heal included — routes to the script:

```toml
[models.mock]
adapter = "openai"
model_name = "mock"
endpoint = "http://127.0.0.1:<mock-port>/v1/"
api_key_env = "MOCK_API_KEY"
```

It also drops `poll_interval_ms` to 50 so scenarios converge in about a
second, and pushes `idle_timeout_secs` far out so the reaper can't collect an
agent mid-scenario.

Ports are picked free unless pinned, and the session secret is fixed, so a
cookie survives a restart. Inherited `SATURN_*` variables are stripped from
the child — the env layer loads after the file, so a stray
`SATURN_DATABASE__PATH` would otherwise point the throwaway run at your real
dev DB. Nothing here touches the dev stack on `:3000`/`:3100`/`:8080`/`:9000`.

Known limitation: the mock returns each SSE response as one complete body, so
Saturn's mid-stream interrupt and reconnect paths aren't exercised.
