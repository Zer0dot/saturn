---
name: saturn-harness
description: Build and test Saturn’s deterministic mock-provider and HTTP/SSE client helpers without provider spend, and load-test a runtime you started. saturnctl up does not opt into the runtime’s native mode, so it cannot boot Saturn; use ./dev.sh (native) or ./dev.sh --vm for agent-capable end-to-end verification.
argument-hint: "[what you want to verify]"
---

# Saturn dev harness

`harness/` holds `mockllm` (TOML-scripted OpenAI-compatible provider) and `saturnctl` (HTTP/SSE client, load driver). Reference: `harness/README.md`; worked scripts: `harness/scripts/`.

| Goal | How |
|---|---|
| Build, test | `cargo build --manifest-path harness/Cargo.toml`, `cargo test --manifest-path harness/Cargo.toml` |
| Agent-capable verification | `./dev.sh` (native) or `./dev.sh --vm` (`selfhost/README.md`, `selfhost/ISOLATION.md`) |
| Load or latency numbers | `saturnctl load` against a runtime you started ([setup and gates](../../../harness/README.md#load-benchmark)) |
| Realistic streaming | `mockllm --pace <tokens/s> --ttfb-ms <n>` |
| Exact prompt sent | Point a `./dev.sh` runtime at a mock ([load setup](../../../harness/README.md#load-benchmark), without `--no-bodies`), then read `mockllm --record <path>` or `GET /__requests?full=1` on the mock; verify there instead of inferring |
| Live text or history rows on the wire | `saturnctl watch --agent <a>[,<b>…]` (≤16; global events only without it). Needs harness state, see below |

- **`saturnctl up` cannot boot the runtime:** it does not opt into native mode (operator token + `selfhost.native`), so startup fails closed. Do not bypass the guard or treat harness tests as runtime proof.
- **Harness state:** only `up` writes `harness.json`, and every verb except `up`, `down`, `status` and `load` needs it. So `watch`, `say` and `requests` do not work against a `./dev.sh` runtime.
- Before writing a script, read its [traps](../../../harness/README.md#scripts): envelope-wide guards, repeating tool loops, one shared turn pool, retried statuses.
- `say`, `load` and goal-directed `watch` exit non-zero when their goal fails (errored agent, timeout, unmet `-n`, closed or lagging stream, failed quiet poll); never hide that with `|| true`.
- Cannot do: UI rendering, failing a stream after it opened, saved scenario runs. State an unsupported proof instead of approximating it.

## Changing the harness

From `harness/`: `cargo fmt && cargo clippy --all-targets -- -D warnings && cargo test`. Preserve:

- `tests/genai_contract.rs` pins the wire format with a real `genai::Client` and structural matching.
- The harness talks to Saturn only over HTTP, never the `saturn` crate.
