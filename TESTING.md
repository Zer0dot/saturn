# Testing standards

Rules for every Rust test in this repo. Reviewers block on violations.

## Assertions
- Assert behaviour through public or crate APIs: outputs, DB rows, events,
  HTTP responses. Never assert on source or prompt text (`include_str!` of a
  `.rs` file, substring checks on code). Ordering/atomicity invariants get a
  witness test instead (inject a failure, observe what survived).
- Name tests by domain behaviour (`priority_signal_fires_before_publication`),
  and put them in the matching `saturn/tests/<domain>/` directory.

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
Every new migration joins the migration ladder test (build DB at N with
fixture rows, migrate to head, check data + schema). Multi-statement
migrations are atomic (`BEGIN;`…`COMMIT;`) and get a crash witness.

## Nightly and weekly (non-gating)
`.github/workflows/nightly.yml` runs cargo-fuzz targets and browser smokes;
it skips when `main` is unchanged since the last green run.
`.github/workflows/mutants.yml` runs weekly: cargo-mutants on scoped modules,
only code changed since its last green run, capped at 2 hours.
Surviving mutants and fuzz crashes become issues, not PR gates.

## Flakes
Fix in the same PR, or `#[ignore = "flaky: #<issue>"]` with an issue filed.
No CI retries. Every `#[ignore]` carries a reason.
