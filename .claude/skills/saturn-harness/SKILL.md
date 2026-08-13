---
name: saturn-harness
description: Run a real Saturn instance end-to-end for free to verify a change actually works — boots the runtime against a scripted fake LLM, so agent turns are deterministic, instant, and cost no provider tokens. Use when you need to see a runtime feature work live (tools, integrations, schedules, callbacks, prompt assembly) rather than only in cargo tests, or to reproduce a bug against a running canvas.
argument-hint: "[what you want to verify]"
---

# Saturn dev harness

`harness/` is a third cargo root holding two binaries:

- **`mockllm`** — an OpenAI-compatible provider that answers from a TOML script
- **`saturnctl`** — boots the real Saturn runtime against it and drives the canvas

This exists because `cargo test` can't reach `main.rs` startup, the dispatcher
loop, real HTTP/SSE, the MCP supervisor, or scheduler ticks. The harness can.

Running it is explicitly allowed. Prefer it over the user's dev stack
(`:3000`/`:3100`/`:8080`/`:9000`) — the harness uses random ports and a temp DB
and never collides with it.

## Quick start

```sh
cargo build --manifest-path harness/Cargo.toml   # once
H=./harness/target/debug/saturnctl

$H up --fresh                 # builds saturn if needed, boots both, logs in
$H spawn Scout --role researcher
$H say Scout "hello"          # posts, then blocks until the canvas is quiet
$H history Scout
$H down --purge
```

`up` takes ~30s cold (it builds the runtime), then each scenario is ~1s.
State lives in `<repo-root>/.saturn-harness`; every verb finds it from any
subdirectory. `--no-build` skips the cargo build when the binary is current.

## Commands

| | |
|---|---|
| `up [--fresh] [--script p] [--port n] [--mock-port n] [--no-build]` | boot both, log in |
| `down [--purge]` · `status` | stop / inspect |
| `spawn <title> [--role r] [--model m] [--prompt p]` | create an agent |
| `say <agent> <text> [--priority] [--no-wait] [--timeout s] [--settle n]` | post, wait for quiet |
| `state` · `history <agent> [-n k] [--width c]` · `logs [-n k]` | read the canvas |
| `requests [-n k] [--full]` | what the mock LLM was asked |
| `api <METHOD> <path> [json]` | raw authenticated call — the escape hatch |

`<agent>` takes a full id, an exact title, or an unambiguous id prefix.
`SATURN_BIN` skips the build/repo lookup; `SATURN_HARNESS_DIR` moves the state dir.
Every read verb is safe to pipe into `head`/`grep -q`.

## Scripting agent behavior

Turns match in file order; the first unconsumed turn whose guards pass wins,
and an exhausted script falls through to `[default]`.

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

[default]
text = "Done."
```

Scripting tool calls is the point: you don't need an LLM to *choose* the path
you changed. Any tool, integration, schedule, or callback path can be driven
directly. See `harness/scripts/` for worked examples.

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
prompt, tool schemas, full history, `reasoning_effort`, `extra_body`. This is
the fastest way to work on compaction, system-prompt addenda, tier/model
resolution, per-model context overrides, or thinking params: the question stops
being an inference about the code and becomes a grep.

`requests` without `--full` is a one-line-per-call summary.

## What it cannot do (don't waste time trying)

- **No UI verification.** Nothing renders or asserts the visualizer.
- **No SSE assertions.** There is no `watch` verb; `api GET /events` would hang.
- **No provider failures.** The mock always succeeds, so retry/backoff/
  `reconnecting`/`errored` paths are undrivable.
- **No mid-stream interrupts.** The SSE body is returned whole.
- **No saved scenarios.** Every run is manual; nothing is regression-locked in
  CI. The `harness` CI job runs the harness's *own* tests, not your scenario.

If a task needs one of these, say so rather than approximating it.

## Changing the harness

Its own gate, from `harness/`:
`cargo fmt && cargo clippy --all-targets -- -D warnings && cargo test`.
CI runs this as a third job alongside `workspace` and `runtime`.

`harness/tests/genai_contract.rs` pins the wire format with a **real
`genai::Client`**. Never replace it with assertions about the bytes the mock
emits — that is exactly what let a bundled tool-call delta look correct while
genai silently kept only the first call. If you touch `openai.rs`, verify the
test still fails when the fix is reverted.

The harness must never depend on the `saturn` crate — it talks HTTP only, so it
stays droppable from either open-source split.
