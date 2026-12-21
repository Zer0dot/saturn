---
name: saturn-harness
description: Build and test Saturn’s deterministic mock-provider and HTTP/SSE client helpers without provider spend. saturnctl up does not opt into the runtime’s native mode, so it cannot boot Saturn; use ./dev.sh (native) or ./dev.sh --vm for agent-capable end-to-end verification.
argument-hint: "[what you want to verify]"
---

# Saturn dev harness

`harness/` holds `mockllm` (TOML-scripted OpenAI-compatible provider) and `saturnctl` (HTTP/SSE client). Reference: `harness/README.md`; worked scripts: `harness/scripts/`.

- **`saturnctl up` cannot boot the runtime:** it does not opt into native mode (operator token + `selfhost.native`), so startup fails closed. Do not bypass the guard or treat harness tests as runtime proof. Use `./dev.sh` (native) or `./dev.sh --vm` for agent-capable verification (`selfhost/README.md`, `selfhost/ISOLATION.md`).
- Supported checks: `cargo build --manifest-path harness/Cargo.toml`, `cargo test --manifest-path harness/Cargo.toml`.
- Script guards are multiline regexes over the whole timestamp/From/Type/body envelope; `^body$` matches a body line, `(?s)` crosses newlines.
- `last_user` is constant through a tool loop: a repeating tool-calling turn guarded only by `match_user` loops to the iteration cap. Distinguish steps with `match_system` (`Your role: <role>`).
- One turn pool serves the canvas; use `match_system` + `repeat` for deterministic concurrent agents.
- Saturn retries `408`, `429` and `5xx` (script `status`); other statuses fail immediately.
- `saturnctl requests --full` prints verbatim request bodies (system prompt, tool schemas, history, `reasoning_effort`, `extra_body`); verify prompt assembly there instead of inferring it.
- `say` and goal-directed `watch` exit non-zero when their goal fails (errored agent, timeout, unmet `-n`, closed stream, failed quiet poll); never hide that with `|| true`.
- Cannot do: UI rendering, mid-stream failures or interrupts (mock bodies are atomic), saved scenario runs. State an unsupported proof instead of approximating it.

## Changing the harness

From `harness/`: `cargo fmt && cargo clippy --all-targets -- -D warnings && cargo test`. Preserve:

- `tests/genai_contract.rs` pins the wire format with a real `genai::Client` and structural matching.
- The harness talks to Saturn only over HTTP, never the `saturn` crate.
