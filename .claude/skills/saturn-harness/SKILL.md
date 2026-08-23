---
name: saturn-harness
description: Run a real Saturn instance end-to-end for free to verify a change actually works — boots the runtime against a scripted fake LLM, so agent turns are deterministic, instant, and cost no provider tokens. Use when you need to see a runtime feature work live (tools, integrations, schedules, callbacks, prompt assembly) rather than only in cargo tests, or to reproduce a bug against a running canvas.
argument-hint: "[what you want to verify]"
---

# Saturn dev harness

`harness/` holds `mockllm` (an OpenAI-compatible provider that answers from a
TOML script) and `saturnctl` (boots the real runtime against it). It reaches
what `cargo test` can't: `main.rs` startup, the dispatcher loop, real HTTP/SSE,
the MCP supervisor, scheduler ticks.

Running it is allowed. Prefer it over the user's dev stack
(`:3000`/`:3100`/`:8080`/`:9000`) — random ports, temp DB, no collision.

Full reference: `harness/README.md`.

## Quick start

```sh
cargo build --manifest-path harness/Cargo.toml   # once
H=./harness/target/debug/saturnctl

$H up --fresh                 # builds saturn if stale, boots both, logs in
$H spawn Scout --role researcher
$H say Scout "hello"          # posts, then blocks until the canvas is quiet
$H history Scout
$H down --purge
```

State lives in `<repo-root>/.saturn-harness`, found from any subdirectory.
`--no-build` skips the runtime build; `SATURN_BIN` / `SATURN_HARNESS_DIR`
override the binary and state dir.

## Commands

| | |
|---|---|
| `up [--fresh] [--script p] [--port n] [--mock-port n] [--no-build]` | boot both, log in |
| `down [--purge]` · `status` | stop / inspect |
| `spawn <title> [--role r] [--model m] [--prompt p]` | create an agent |
| `say <agent> <text> [--priority] [--no-wait] [--timeout s] [--settle n]` | post, wait for quiet |
| `watch [--until quiet] [--timeout s] [-n k] [--filter re] [--width c]` | tail the SSE stream |
| `state` · `history <agent> [-n k] [--width c]` · `logs [-n k]` | read the canvas |
| `requests [-n k] [--full]` | what the mock LLM was asked |
| `api <METHOD> <path> [json]` | raw authenticated call — the escape hatch |

`<agent>` takes a full id, an exact title, or an unambiguous id prefix. Read
verbs are safe to pipe into `head`/`grep -q`.

**`say` and `watch` exit non-zero when they didn't reach their goal** — an
errored agent, an unmet `-n`, a `--until quiet` timeout, a stream the runtime
closed, a failed quiescence poll. Junk flags are rejected, not ignored. So
`saturnctl watch … && assert` is safe; don't paper over it with `|| true`.

## Scripting agent behavior

First unconsumed turn whose guards pass wins; an exhausted script falls
through to `[default]`.

```toml
[[turn]]
match_user = "research"                   # regex over the last user message
[[turn.tool_calls]]
name = "spawn_agent"
arguments = '''{"title":"Helper","role":"researcher","message":"Find it."}'''

[[turn]]
match_system = "^Your role: researcher$"  # regex over the system prompt
repeat = true                             # never consumed
text = "The answer is 42."

[[turn]]
status = 429                              # 4xx/5xx only; fails like a provider

[default]
text = "Done."
```

Scripting tool calls is the point — you don't need an LLM to *choose* the path
you changed. Worked examples in `harness/scripts/`.

`status` is the only way to reach retry/backoff/`reconnecting`/`errored`. The
runtime retries `408`/`429`/`5xx`; anything else is fatal on the first hit.

**Four things that will bite you:**

1. Guards see the **whole delivery envelope** (`[timestamp]`, `From:`, `Type:`,
   then the body), matched multi-line. `^please deploy$` matches the body line;
   `.` stops at a newline unless you prefix `(?s)`.
2. `last_user` **does not change across a tool loop**, so `match_user` can't
   tell an agent's follow-up turn from its first. Guard on the system prompt —
   the runtime writes `Your role: <role>` there.
3. One turn pool serves the **whole canvas**. Concurrent agents consume turns
   in arrival order; use `match_system` + `repeat` for per-agent lines.
4. A `repeat` turn that answers with `tool_calls` and only a `match_user` guard
   loops until the runtime's iteration cap, and `say` looks hung.

## Reading the prompt Saturn actually built

`saturnctl requests --full` prints each request's **verbatim body** — system
prompt, tool schemas, full history, `reasoning_effort`, `extra_body`. For
compaction, system-prompt addenda, tier/model resolution, per-model context
overrides or thinking params, this turns an inference about the code into a
grep. Without `--full` it's a one-line-per-call summary.

## What it cannot do (don't waste time trying)

- **No UI verification.** `watch` shows the events the visualizer consumes,
  but nothing renders or asserts the UI itself.
- **No mid-stream interrupts.** The SSE body is returned whole, so a failure
  is always *before* the stream opens, never partway through one.
- **No saved scenarios.** Every run is manual; the `harness` CI job runs the
  harness's *own* tests, not your scenario.

If a task needs one of these, say so rather than approximating it.

## Changing the harness

Gate from `harness/`:
`cargo fmt && cargo clippy --all-targets -- -D warnings && cargo test`.

Two invariants worth keeping:

- `tests/genai_contract.rs` pins the wire format with a **real `genai::Client`**,
  matched structurally. Assertions about the mock's own bytes are what let a
  bundled tool-call delta look correct while genai kept only the first call.
- The harness must never depend on the `saturn` crate — HTTP only, so it stays
  droppable from either open-source split.
