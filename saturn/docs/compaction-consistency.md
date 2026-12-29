# Compaction consistency

## Authoritative state

- SQLite `agent_history` is the source of truth.
- A compaction snapshot is one read transaction holding:
  - every own row in `rowid` order (UUID, JSON, message linkage, sender label, timestamp);
  - inherited parent rows within a fork's snapshot bound;
  - the fork parent and bound, and the agent status.
- The provider-safe history the executor sends is a projection (tool-round repair moves, synthesizes or dedups messages): never compare its count with stored rows. Compaction selects from the snapshot.
- Every row after the system prompt is sent as one message of its own, the same way in every request. `system` rows go out in place as user messages that start with `[runtime] `, a tag their stored text does not have; provider-error rows are not sent.
  - In a user message only Saturn's own notices have that tag at the start of a line. Any other line that starts with it, whatever follows and in any letter case or spacing, is sent with a backslash before it, in a message or within a notice: also a `[runtime]` table of a pasted config file. The system prompt says so. Tool results are sent as they are.
  - A request that changes what the last one to the same destination sent is logged as an error and sent all the same. In unit tests and on the integration test rig (`context::panic_on_unsound_requests`) it panics.
  - Models not known to accept consecutive user messages get each run of them merged into one, so a message that follows an unanswered one changes the last message sent.
- Private reasoning is sent only to the endpoint, key and account that issued it. A move to another one starts one new prefix without it; a move back restores it. Its rows keep it, are cut alike and count the same wherever a request goes.
  - Reasoning in rows from versions that did not record its issuer goes to the first destination that speaks the wire it came over. Once that one answers, the rows name it as the issuer, those of the parent too when a fork was first. Compactions, instruction edits and copies keep that; a copy made before any answer has a first destination of its own.
  - Claude answers 400 because thinking is bound to another conversation → one resend with `drop_block`. What the answer reports as dropped is never sent again. If the report does not say which blocks, that conversation keeps `drop_block` until its prompt is next rendered.
  - OpenAI answers 400 or 404 because of encrypted reasoning or an item id → one resend without what may have caused it, which is never sent again: all earlier reasoning with the ids of the items after it or, if the named item has no reasoning before it, the ids of all such items. A removal that OpenAI only reports in its answer is only logged and changes no request.
- An OpenAI Responses answer goes back as the items it came as: same order, text, call arguments, phase and refusals. An item's id goes back only with the reasoning before it.
- Attached and tool-read media stays in every request, byte for byte, until a compaction drops it.
  - HTTP 400 or 413 on a request with media that no answered request carried → one retry with text (name, type, path) in its place; answered → the rows keep that text; refused again → the rows keep the media and the turn fails.

## System prompt and tools

- An agent's system prompt and native tool list are rendered once, stored (`agent_prefix`) and sent unchanged in every request, across restarts and upgrades.
- They are rendered again only after a compaction, or when the user edits the global or the agent's own instructions. That leaves out all earlier native thinking. An agent without a stored prompt gets one on its first turn.
- What changes in between is told in `system` rows before the next message, after it when a failed message is retried, or after a compaction within a turn: integration tools, GitHub access, the environment (mounts, uploads path, platform) and background processes. GitHub access that cannot be read or minted for a moment is not reported.
- The native tool list never changes in between, whatever happens to the integrations. Tool changes are also told right after a tool of the agent made them.
  - What an integration says of its tools is quoted there as JSON on one line, without control or invisible characters and with any `[runtime]` in it escaped; names, commands and repositories in other rows are quoted likewise. Descriptions and inputs get 8 KiB in one row, names another 8 KiB; tools left out are counted.
  - A tool that came or changed its name later is called through `use_tool` as `tool:<name>` ([rule](catalog-tools.md#own-tools)) and joins the native list the next time it is rendered.
  - A listed name stays with the integration it was listed for: a call follows a rename, and is refused when that integration was detached, also while the call waited for approval, deleted or no longer offers the tool. It never runs a built-in tool of the same name.
  - MCP tools are listed as the server offered them when it last connected. While it is down or needs authorization its tools stay listed and a call says so.
  - A turn that cannot read the integrations is retried when it needs a new list; else only its calls to integration tools fail, and say that they can be repeated.
- Instructions are stored as excerpts when, beside the tools, they would leave less than 8,192 tokens (a quarter of a window under 32,768) for the history. An excerpt has the size limit below, halved until it fits. If only a smaller model makes the stored prompt too long, the history is compacted and the prompt rendered again.
- A fork that continues its target's history sends the target's stored prompt if its own model has room for that, else a prompt rendered for its window. A fork on another model, or one that runs during a turn of its target, never renders its target's prompt. An isolated skill run has its own, without its target's instructions.
  - Every fork, duplicate and promoted fork starts from the stored prompt and the rows it copies, unchanged. Its name, its task and what it does not inherit are `system` rows; so are the target's instructions if the prompt of a promoted isolated run lacks them. A promoted fork that never had a stored prompt loses its one-turn guidance instead.
  - An edit of a fork's own instructions starts a new prompt for that fork only.
  - Before a parent compacts or reverts, its live forks take their own copies of the inherited rows, so their requests do not change; a fork that has not sent any yet leaves out the thinking in them. Forks that ended follow the parent; if one is promoted, it leaves out the thinking that followed the rows cut off.
  - Every fork gets a GitHub token for the canvas pool and its own grants only. The shared prompt names its target's access; a `system` row tells the fork what it has instead.

## Size limits

- A text, reasoning, tool-result or call-argument part above min(64 KiB, a quarter of the window) of JSON becomes an excerpt with a reference to its original as its row is stored, and every request carries that excerpt. The row keeps its whole content beside it: history, live events, copies, exports and imports show that. Not cut: messages with provider-signed parts, `system` rows, and the text of a fork's replies, which is its answer. An Ask cuts the target's reply in flight at 64 KiB without a reference.
  - Tool results are measured against at most 120,000 tokens of window, then cut to 30,000 characters.
  - The window is the model's configured one: neither the output reservation nor the token ratio below moves these limits.
  - Originals: `context-<sha256>.txt` in the agent's workspace, else in uploads. An intact file is reused; a missing or changed one is written again when the same text is cut. Where the file is gone (a restored agent, an imported canvas), `read_file` and `read_upload` answer with the text from the agent's rows.
- Loading and sending never cut. What no longer fits is compacted, and a compaction stores the cuts it makes.
- Rows that older versions stored whole and cut for each request are converted and written back when their agent next runs or compacts: embedded files and, until the agent has a stored prompt, parts above 64 KiB whatever the window. A fork that runs first converts its target's rows as the target would, but only while no turn of the target runs; else it takes its own copies and converts those. An Ask cuts them in its own copies; the target's old replies are cut without a reference.
  - An embedded image, PDF or audio file is stored as a new one for the model of the row's agent: the media, or text with its path if that model cannot take it. If no upload holds it, it is first saved as `context-<sha256>.<extension>` with that agent's other originals. Readers see what they saw: the file as an upload of its own, an embedded text file in its frame.
  - Native thinking from before the upgrade is not sent.

## Commit

- The summarizer call is speculative. Its output lands only inside `BEGIN IMMEDIATE`, which reloads the full revision first; validation and delete/insert (incl. the copies for live forks and fork-snapshot remapping) are one atomic step.
- Compatible change: captured rows and agent/fork metadata byte-identical, new own rows only appended. The suffix is reinserted after the summary and retained tail with UUID, JSON, linkage, label, timestamp and order intact (no new provider call for rename, system-prompt, skill or Scout notices).
- Incompatible (never commits a stale summary): same-count edits, changed or deleted captured rows, reorders, fork-bound changes, termination.
- After commit the caller reloads the real history before any normal provider request.
- Every summarizer attempt resolves endpoint, key and account again. If they changed owner, nothing is sent: prompt and options are built again for the new destination, outside the retry budget. The prompt quotes no reasoning that another destination issued.

## Provider-token calibration

- Windows, thresholds and tails are provider tokens; Saturn counts `cl100k_base`.
- Each streamed response whose usage covers the whole prompt sets the agent's per-model ratio = `prompt_tokens` (cached included; Anthropic: input + cache creation + cache read) ÷ Saturn's count of the same request.
  - Adapters: Anthropic, Gemini, OpenAI Responses, OpenAI chat (incl. OpenRouter and custom `openai::`), Cohere. Not Bedrock or Ollama. Fields per adapter: `context::calibration::calibrates_from_usage`.
  - Readings < 0.5 are ignored; > 3.0 are capped.
- Trigger, input budget, final ingress check, retained tail, summarizer budget and retry truncation all divide by the ratio. A new reading moves later decisions only, never a stored row.
- Media counts at Claude's documented token costs, for the ratio and for the trigger. The final ingress check leaves it out: the provider judges it.
- Before a reading (new agent, new model): `claude-*` models assume 2.0, others 1.0. A restart reloads the stored reading. A duplicated, forked-from-message or continued agent starts from its source's reading for the same model.

## Recent-history budget

- Historical tool rows shrink to bounded identity, inputs and outcome metadata; output bodies are omitted. Unconfirmed execution stays unknown and is never replayed.
- Tail kept (cl100k tokens = tail ÷ ratio): override `retain_percent` × effective threshold, else `compact_tail_tokens`. Existing summaries count; the new summary, prompt and schemas are separate overhead.
- Media of answered rows stays while it takes at most half of the tail budget, 10 files and 12 MB; older files become text with name, type and, if known, path. Media that no reply followed yet stays with its row.
- A row crossing the boundary becomes a counted UTF-8 excerpt without its reasoning; its full content is summarized with the older prefix. If even its marker cannot fit, it is summarized without an excerpt. Readers of the history still see the whole row.
- A projection that fits keeps every row with a non-answer marker and makes no provider call. Zero budget or inherited fork history → whole replacement.
- Summarizer dispatch above window − output reservation is refused with a token-only diagnostic; history unchanged.
- Transformed JSON commits one-to-one with source UUID, linkage, labels and timestamps. Compaction never runs inside tool execution.

## Recovery

- Incompatible conflict → discard the summary, take a new snapshot, summarize again in the same turn, with backoff, within the automatic retry budget. Exhaustion stops with a secret-free diagnostic (attempt and row counts only) and the agent halts. Append-only suffixes do not use the budget.
- The in-turn guard compacts before a request that is above the threshold and holds more than a compaction keeps (prompt, tools, summary, tail), or that carries more than 20 files or 24 MB of media.
- After every mid-turn compaction the reloaded prompt is measured again (covers rows appended between commit and reload). After two in a row, or one whose summary request is too large, the request goes out if its text fits the input budget.
  - Else one bounded record of the whole history (archive reference, newest user message) is committed like a compaction, and later requests extend it.
- A compaction that keeps no tail and summarizes the message being answered adds a `system` row asking the model to continue. After a turn, before its message is added, or once its answer is stored, nothing is owed and no row is added.
  - A batch that runs again although an answer already follows its rows gets the same row.
- Stop, terminate and model-change interrupts share the finalization lock with the last interrupt check and commit.
  - Model change interrupts an executing turn only while compaction is active; ordinary streams finish on the current model.
  - Edit-Stop wins → compaction cancels before sequence numbers move.
  - Committing compaction wins → revert revalidates the anchor UUID under the same lock first; a preserved row maps to its new `seq`; a summarized-away or stale anchor is rejected with no stop, inbox clear or deletion.
  - Priority delivery never cancels compaction.

## History writers

- Executor: delivery, assistant, tool results, attached and tool-read media, interrupts, provider errors.
- Markers: callback, fork.
- Notices: skill, tool pin, scout receipt, name, role (up to 8,000 characters), workstream dissolve, system prompt. While a turn runs they wait in `pending_notices`; only the turn's owner appends them, before its new messages or after a tool round. An idle agent gets scout receipts and a dissolve from housekeeping (every `poll_interval_ms`, not while the dispatcher is paused), the rest at once. Housekeeping leaves the queue of a turn that halted or crashed alone until its messages are processed.
- Message-edit revert (the only product edit path: stop → settle → clear inbox → delete from anchor). It keeps the epoch and every row left; what the deleted rows said of the agent and still holds is queued in the same transaction.
- Conversion of rows from older versions.
- Compaction and operator-only force truncation (lossy recovery for a halted agent).
- Duplicate/fork copies (of new agents, and of live forks before their parent's rows change), backup restore and import (inactive or new identities).
- Runtime compaction callers: pre-turn threshold, in-turn tool-loop guard, post-turn cleanup. All count media toward the threshold; the first and last leave out what no reply followed, which a compaction keeps. All share snapshot, recovery, provider options, interrupt handling and event pairing.
