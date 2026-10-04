# Bash output and RTK

Linux tenant/dev images include checksum-pinned RTK 0.51.0 for amd64 and
arm64. Selfhost uses these **Linux guest** binaries, including on macOS hosts.
Native macOS without the microVM is not supported yet; missing adapter/binary
falls back to normal Bash output. No download occurs during a tool call.

Bash executes the original command once, unchanged, under its usual working
directory, environment, target identity and sandbox. A second bounded process
uses `rtk pipe` on captured stdout. It does not proxy/rewrite/re-execute Bash.
Stderr and the original exit status remain unchanged. Failed/signalled commands,
unsupported syntax/output, invalid UTF-8, unavailable/version-mismatched RTK,
filter errors and exhausted deadlines return raw output instead. Filtering takes
at most two seconds within the requested command deadline; timeout never changes
a completed command's status.

Automatic support is conservative:

- `find <plain paths> -type f`, with ordinary path listing output;
- `cargo test` with known successful native test-harness output and ordinary
  package/test-selection flags;
- `git status --porcelain=v1 -b` or `git status --short --branch`;
- ordinary `git diff` patches, optionally `--cached`/`--staged` and plain paths.

Quotes, expansions, pipes, redirection, assignments, compound commands, custom
machine formats and unfamiliar output stay raw. Commands are never changed to
make output match a filter. This is not all of RTK's CLI coverage.

## Model results and original recovery

Set `bypass_rtk: true` to return uncompressed stdout for one call. Both streams
still have the existing 50,000-character preview cap and generic truncation flags.
Tool results contain **no RTK accounting, warnings, notices, paths or identifiers**.
The tool definition alone explains that compressed stdout is lossy, not complete
proof, and how to find same-execution originals. The unmerged `raw` argument is
not supported.

When output is reduced, complete original streams are saved under the agent's
private `$WS/.saturn-rtk/output/`, with unique filenames and owner-only modes.
The adjacent `*.json` index identifies the command, working directory, completion
time and both stream filenames. Select the latest matching command/directory
index and use `read_file` with offset/limit or search its streams. Older matching
indexes remain distinguishable by completion time. Never rerun a side-effectful
command to recover output. These indexes are private recovery artifacts, not
central telemetry; they can include the original command arguments.

Each original stream must fit 10 MiB or the call stays raw. Storage is bounded
to 64 MiB per workspace including indexes, evicting oldest files. Seven-day cleanup
runs on the next successful filtered call; workspace deletion removes artifacts.
References can disappear through eviction/deletion. Workspace files follow the
existing agent workspace access contract, not a new permission boundary.

The capped-preview/saved-original convention follows
[OpenCode's truncation service at commit
108b988a08227df45417f27905a4d6b27ad49b6d](https://github.com/anomalyco/opencode/blob/108b988a08227df45417f27905a4d6b27ad49b6d/packages/opencode/src/tool/truncate.ts).
That is not a claim that every OpenCode Bash/version has identical capture.

## Canvas-wide estimated reduction

Settings contains an inline RTK estimate row across all agents in the
current canvas; no separate Toolbar chip or RTK popover. Loading and unavailable states are not zero totals. While Settings is open, the client
refreshes after SSE reconnect, periodically, and on Retry; it uses authoritative
aggregates rather than accumulating event deltas.

Authenticated `GET /api/v1/canvas/rtk-savings` returns `canvas_id`, `observations`,
`input_bytes`, `output_bytes` and `estimated_saved_tokens`. The runtime DB is the
existing canvas boundary; the persisted canvas identifier maps this aggregate
to that canvas. No cross-canvas or installation-wide selector is offered.
Migration initializes a new zero total; no workspace-history backfill is done.
Totals survive agent termination/workspace cleanup and canvas export/import.
Observation rows retain only a runtime-generated execution identifier, safe filter
category, byte counts and time—not command arguments, output or artifact paths.

Counts sum **each observation's** `ceil(input_stdout_bytes/4) -
ceil(output_stdout_bytes/4)`. A useful byte reduction can save zero estimated
tokens. These are **best-effort potential stdout reductions from completed,
parent-validated filter observations**, not exact model delivery, provider billing
or money saved. History cloning/forking does not generate new observations.

Accounting is attempted only after the parent validates a useful filter result.
Its wait is bounded to 100 ms within the remaining command deadline. Failure
never reruns or fails the original command or adds accounting diagnostics to its
result; an operator warning is emitted instead. A SQLite operation already
submitted can commit after timeout or cancellation. A committed observation can
remain counted even if Stop, history publication or a provider request subsequently
fails. Unvalidated, unsupported, failed and bypassed filters do not count. This
is not lossless or tamper-resistant telemetry: the helper runs in the existing
agent environment, including its writable guest filesystem. It is informational,
not an authorization/billing boundary; no sandbox or execution privilege is added.

`rtk gain --format json` still exposes independent workspace-local estimates at
`.saturn-rtk/history.db`. Central accounting never reads those agent-writable rows.
Local rows retain 90 days; central totals are cumulative. Saturn disables RTK
network telemetry. RTK quota/dollar reports are not provider-savings evidence.

Operator `[tools.bash.rtk]` settings: `enabled` (default true), `executable`
(default `/usr/local/bin/rtk`) and `helper` (default
`/usr/local/libexec/saturn-rtk-filter`). Both configured paths must be absolute.
Watchers continue using unmodified raw `oneshot` output.
