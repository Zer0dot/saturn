# Bash output and RTK

Linux tenant/dev images include checksum-pinned RTK 0.51.0 (amd64, arm64). Selfhost uses these **Linux guest** binaries, including on macOS hosts. Native macOS without the microVM is not supported yet; a missing adapter/binary falls back to normal Bash output. No download happens during a tool call.

## Behavior

- Bash runs the original command once, unchanged (same working directory, environment, target identity, sandbox). A second bounded process runs `rtk pipe` on captured stdout; RTK never proxies, rewrites or re-executes the command.
- Stderr and the exit status are unchanged. Filtering takes at most 2 s within the command deadline; a timeout never changes a completed command's status.
- Raw output is returned for: failed/signalled commands, unsupported syntax or output, invalid UTF-8, unavailable/version-mismatched RTK, filter errors, exhausted deadlines.
- `bypass_rtk: true` returns uncompressed stdout for one call. There is no `raw` argument.
- Both streams keep the 50,000-character preview cap and generic truncation flags. Tool results carry **no RTK accounting, warnings, notices, paths or identifiers**; the tool definition alone explains that compressed stdout is lossy and how to find originals.
- Watchers keep raw `oneshot` output.

## Supported commands

| Command | Condition |
|---|---|
| `find <plain paths> -type f` | ordinary path-listing output |
| `cargo test` | known successful native test-harness output; ordinary package/test-selection flags |
| `git status --porcelain=v1 -b`, `git status --short --branch` | — |
| `git diff` | ordinary patches, optionally `--cached`/`--staged` and plain paths |

Quotes, expansions, pipes, redirection, assignments, compound commands, custom machine formats and unfamiliar output stay raw. Commands are never changed to fit a filter. This is a subset of RTK's CLI coverage.

## Original recovery

- When output is reduced, the complete original streams go to the agent's private `$WS/.saturn-rtk/output/` (unique names, owner-only modes). An adjacent `*.json` index records command, working directory, completion time and both stream filenames.
- To recover: pick the latest matching command/directory index and `read_file` (offset/limit) or search its streams. Older matching indexes differ by completion time. Never rerun a side-effectful command to recover output.
- Indexes are private recovery artifacts, not central telemetry; they can include command arguments. Workspace files follow the existing agent workspace access contract.

| Limit | Value |
|---|---|
| Each original stream | 10 MiB, else the call stays raw |
| Storage per workspace (incl. indexes) | 64 MiB, oldest evicted |
| Retention | 7 days, cleaned on the next successful filtered call; workspace deletion removes all |

References can disappear through eviction or deletion.

## Canvas-wide estimate

- Settings shows an inline RTK estimate row across all agents in the current canvas (no toolbar chip or popover). Loading and unavailable states are not zero. While Settings is open, the client refreshes after SSE reconnect, periodically and on Retry, using authoritative aggregates rather than event deltas.
- `GET /api/v1/canvas/rtk-savings` (authenticated) returns `canvas_id`, `observations`, `input_bytes`, `output_bytes`, `estimated_saved_tokens` for this canvas's runtime DB only; there is no cross-canvas selector. Migration starts at zero (no backfill). Totals survive agent termination, workspace cleanup and canvas export/import.
- Observation rows keep only a runtime-generated execution ID, safe filter category, byte counts and time; never arguments, output or artifact paths.
- Tokens = sum over observations of `ceil(input_stdout_bytes/4) - ceil(output_stdout_bytes/4)`; a useful byte reduction can save zero tokens. These are **best-effort potential stdout reductions**, not model delivery, provider billing or money saved. History cloning/forking creates no observations.
- Accounting runs only after the parent validates a useful filter result, waiting at most 100 ms within the remaining deadline. Failure never reruns or fails the command or adds diagnostics to its result (an operator warning is emitted). A submitted SQLite write can commit after timeout or cancellation, and a committed observation stays counted even if Stop, history publication or a provider request later fails. Unvalidated, unsupported, failed and bypassed filters do not count.
- Not lossless or tamper-resistant: the helper runs in the agent environment (including its writable guest filesystem). Informational only; not an authorization or billing boundary, and it adds no sandbox or privilege.
- `rtk gain --format json` still reports workspace-local estimates from `.saturn-rtk/history.db` (kept 90 days); central accounting never reads those agent-writable rows and is cumulative. Saturn disables RTK network telemetry; RTK quota/dollar reports are not provider-savings evidence.

## Configuration

`[tools.bash.rtk]` (operator): `enabled` (default `true`), `executable` (default `/usr/local/bin/rtk`), `helper` (default `/usr/local/libexec/saturn-rtk-filter`). Both paths must be absolute.
