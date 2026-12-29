# Testing standards

Rules for every Rust test in this repo. Reviewers block on violations.

## Assertions
- Assert behaviour through public or crate APIs: outputs, DB rows, events,
  HTTP responses. Never assert on source or prompt text (`include_str!` of a
  `.rs` file, substring checks on code). Ordering/atomicity invariants get a
  witness test instead (inject a failure, observe what survived).
- Name tests by domain behaviour (`priority_signal_fires_before_message_publication`),
  and put them in the matching `saturn/tests/<domain>/` directory.

## Shared kit
Use it before writing your own fixture.

| Need | Integration (`saturn/tests/common/`) | Inline (`src/`) |
|---|---|---|
| Database, agent | `test_pool`, `create_test_agent`, `fork`, `say`, `exec`, `scalar` | `test_support::{pool, agent}` |
| HTTP | `Api` (`login`, `authed`, `get`, …) → `Reply` (`ok`, `is`, `code`) | — |
| Run a tool | `ToolRig`, `exec_tool` | `tools::test_rig::Rig` |
| Run a turn | `test_executor` + `run_turn` against `mock_llm` | — |
| Events | `SseClient` (over HTTP), `Tap` (on the bus) | `test_support::{tap, queued, payload}` |

`EventBus::subscribe` yields global events only; detail events need a tap or an
`SseClient` subscribed to the agent.

## Time
- No wall-clock sleeps to "let something happen". Use
  `#[tokio::test(start_paused = true)]` + `common::advance_clock`, an injected
  clock/timestamp, or `common::wait_until(what, WAIT_DEADLINE, cond)` /
  `common::wait_for` on an observable condition (row written, task finished,
  `common::connections_in_use` reached).
- Deadlines are generous (only failing tests wait them out).

## Property tests (`proptest`, dev-dependency)
Required for pure invariants; commit `proptest-regressions/` files. Where:
- `tools/ssrf_guard.rs` host/IP classification and redirect policy
- path normalisation and protected paths
- `env_scrub`
- cron / `fire_at_local` DST conversion
- credential redaction
- wire serde round-trips (API, MCP, webhook payloads)

## Protocol and state machines
Parser, protocol or dispatcher/callback changes extend the model test
(`tests/messages_callbacks/model.rs`) or the relevant property test.

## Migrations
- Every new migration joins the ladder test (`src/db/migration_ladder.rs`: build
  a DB at N with fixture rows, migrate to head, check data + schema) through a
  `tests/fixtures/migrations/NNN.sql`.
- Multi-statement migrations are atomic (`BEGIN;`…`COMMIT;`) and get a crash
  witness.

## Nightly and weekly (non-gating)
- `.github/workflows/nightly.yml`: cargo-fuzz targets and browser smokes;
  skipped when `main` is unchanged since the last green run.
- `.github/workflows/mutants.yml`: weekly cargo-mutants on scoped modules, only
  code changed since its last green run, capped at 2 hours.
- Surviving mutants and fuzz crashes become issues, not PR gates.

## Tests that need a tool
- Print `skipping: <reason>` and return, so a contributor without the tool still
  gets a green run. List the tool in [CONTRIBUTING.md](CONTRIBUTING.md#test-prerequisites).
- CI must not skip: fail there instead, by `CI` or a `SATURN_REQUIRE_*` variable
  the job sets (`pinned_caddy` in `saturn/tests/operator_caddy.rs`).
- Wait for a released file lock instead of asserting it is free at once. A child
  that a parallel test forks holds a copy until its exec.

## Flakes and ignored tests
- Fix in the same PR, or `#[ignore = "flaky: #<issue>"]` with an issue filed.
  No CI retries. Every `#[ignore]` carries a reason.
- **Never `#[ignore]` in the `platform` test binary:** its CI shards fail unless
  every listed test runs. Gate an opt-in test on an env var and return early,
  and run the same body at a tiny size in an ungated test
  (`every_benchmark_runs_at_a_tiny_size` in `tests/platform/scale_bench.rs`).
