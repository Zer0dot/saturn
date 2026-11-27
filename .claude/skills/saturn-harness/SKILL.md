---
name: saturn-harness
description: Build and test Saturn’s deterministic mock-provider and HTTP/SSE client helpers without provider spend. saturnctl up does not opt into the runtime’s native mode, so it cannot boot Saturn; use ./dev.sh (native) or ./dev.sh --vm for agent-capable end-to-end verification.
argument-hint: "[what you want to verify]"
---

# Saturn dev harness

`harness/` provides `mockllm`, a TOML-scripted OpenAI-compatible provider, and
`saturnctl`, an HTTP/SSE client with a native startup helper. That helper does
not opt into native mode (operator token + `selfhost.native`), so runtime
startup fails closed. Do not bypass the guard or treat harness unit tests as
full runtime proof. Use `dev.sh` (native) or `dev.sh --vm` for agent-capable
verification;
see `selfhost/README.md` and `selfhost/ISOLATION.md`.

## Supported local checks

```sh
cargo build --manifest-path harness/Cargo.toml
cargo test --manifest-path harness/Cargo.toml
```

Full CLI reference: `harness/README.md`. State defaults to
`<repo>/.saturn-harness`. `SATURN_BIN` and `SATURN_HARNESS_DIR` override the
binary and state directory; `--no-build` skips compilation, not isolation.
The command reference below does not make native `up` a supported launcher.

## Commands

| Command | Effect |
|---|---|
| `up [--fresh] [--script p] [--port n] [--mock-port n] [--no-build]` | Native startup helper; currently unsupported by the runtime isolation contract |
| `down [--purge]` · `status` | Stop / inspect |
| `spawn <title> [--role r] [--model m] [--prompt p]` | Create agent |
| `say <agent> <text> [--priority] [--no-wait] [--timeout s] [--settle n]` | Post, await quiet |
| `watch [--until quiet] [--timeout s] [-n k] [--filter re] [--width c]` | Tail SSE |
| `state` · `history <agent> [-n k] [--width c]` · `logs [-n k]` | Inspect canvas |
| `requests [-n k] [--full]` | Inspect LLM requests |
| `api <METHOD> <path> [json]` | Authenticated escape hatch |

Agent selectors accept an exact title, full ID, or unambiguous ID prefix. Read
commands are pipe-safe. `say`/goal-directed `watch` exit non-zero when their
goal fails (errored agent, timeout, unmet `-n`, closed stream, failed quiet
poll); never hide that with `|| true`.

## Scripting agent behavior

The first unconsumed matching turn wins; exhaustion falls through to default:

```toml
[[turn]]
match_user = "research"
[[turn.tool_calls]]
name = "spawn_agent"
arguments = '''{"title":"Helper","role":"researcher","message":"Find it."}'''

[[turn]]
match_system = "^Your role: researcher$"
repeat = true
text = "The answer is 42."

[[turn]]
status = 429                  # 4xx/5xx provider failure

[default]
text = "Done."
```

Worked scripts live in `harness/scripts/`. Saturn retries `408`, `429`, and
`5xx`; other statuses fail immediately.

Remember:

1. Guards are multiline regexes over the whole timestamp/From/Type/body
   envelope. `^body$` matches a body line; use `(?s)` to cross newlines.
2. `last_user` stays constant through a tool loop; distinguish follow-ups with
   the system prompt (`Your role: <role>`).
3. One turn pool serves the canvas. Use `match_system` + `repeat` for
   deterministic concurrent-agent behavior.
4. Repeating tool calls guarded only by `match_user` loop to the iteration cap.

## Reading the prompt Saturn actually built

`saturnctl requests --full` prints verbatim request bodies, including system
prompt, tool schemas, history, `reasoning_effort`, and `extra_body`; use it to
verify prompt assembly rather than infer it. Without `--full`, output is one
summary line per call.

## What it cannot do (don't waste time trying)

- No UI rendering/assertions (`watch` shows only its SSE input).
- No mid-stream failures or interrupts (mock bodies arrive atomically).
- No saved scenario runner; harness CI tests the harness itself.

State an unsupported proof instead of approximating it.

## Changing the harness

From `harness/`, run
`cargo fmt && cargo clippy --all-targets -- -D warnings && cargo test`.
Preserve two invariants:

- `tests/genai_contract.rs` uses a real `genai::Client` and structural matching
  to pin the actual wire format.
- The harness depends on Saturn only through HTTP, never the `saturn` crate.
