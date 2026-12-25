# Compaction consistency

## Authoritative state

- SQLite `agent_history` is the source of truth.
- A compaction snapshot is one read transaction holding:
  - every own row in `rowid` order (UUID, JSON, message linkage, sender label, timestamp);
  - inherited parent rows within a fork's snapshot bound;
  - the fork parent and bound, and the agent status.
- The provider-safe history the executor sends is a projection (tool-round repair moves, synthesizes or dedups messages): never compare its count with stored rows. Compaction selects from the snapshot.

## Commit

- The summarizer call is speculative. Its output lands only inside `BEGIN IMMEDIATE`, which reloads the full revision first; validation and delete/insert (incl. fork-snapshot remapping) are one atomic step.
- Compatible change: captured rows and agent/fork metadata byte-identical, new own rows only appended. The suffix is reinserted after the summary and retained tail with UUID, JSON, linkage, label, timestamp and order intact (no new provider call for rename, system-prompt, skill or Scout notices).
- Incompatible (never commits a stale summary): same-count edits, changed or deleted captured rows, reorders, fork-bound changes, termination.
- After commit the caller reloads the real history before any normal provider request.
- Every summarizer attempt resolves endpoint, key and account again. If they changed owner, nothing is sent: prompt and options are built again for the new destination, outside the retry budget. The prompt quotes no reasoning marked as another destination's.

## Provider-token calibration

- Windows, thresholds and tails are provider tokens; Saturn counts `cl100k_base`.
- Each streamed response whose usage covers the whole prompt sets the agent's per-model ratio = `prompt_tokens` (cached included; Anthropic: input + cache creation + cache read) ÷ Saturn's count of the same request.
  - Adapters: Anthropic, Gemini, OpenAI Responses, OpenAI chat (incl. OpenRouter and custom `openai::`), Cohere. Not Bedrock or Ollama. Fields per adapter: `context::calibration::calibrates_from_usage`.
  - Readings < 0.5 are ignored; > 3.0 are capped.
- Trigger, input budget, final ingress check, retained tail, summarizer budget and retry truncation all divide by the ratio.
- Before a reading (new agent, new model, restart): `claude-*` models assume 2.0, others 1.0.

## Recent-history budget

- Historical tool rows shrink to bounded identity, inputs and outcome metadata; output bodies are omitted. Unconfirmed execution stays unknown and is never replayed.
- Tail kept (cl100k tokens = tail ÷ ratio): override `retain_percent` × effective threshold, else `compact_tail_tokens`. Existing summaries count; the new summary, prompt and schemas are separate overhead.
- A row crossing the boundary becomes a counted UTF-8 excerpt without its reasoning; its full content is summarized with the older prefix. If even its marker cannot fit, it is summarized without an excerpt.
- A projection that fits keeps every row with a non-answer marker and makes no provider call. Zero budget or inherited fork history → whole replacement.
- Summarizer dispatch above window − output reservation is refused with a token-only diagnostic; history unchanged.
- Transformed JSON commits one-to-one with source UUID, linkage, labels and timestamps. Compaction never runs inside tool execution.

## Recovery

- Incompatible conflict → discard the summary, take a new snapshot, summarize again in the same turn, with backoff, within the automatic retry budget. Exhaustion stops with a secret-free diagnostic (attempt and row counts only) and the agent halts. Append-only suffixes do not use the budget.
- After every mid-turn compaction the reloaded prompt is measured; still above threshold → the two-compaction guard runs before any provider call, then aborts on no progress (covers rows appended between commit and reload).
- Stop, terminate and model-change interrupts share the finalization lock with the last interrupt check and commit.
  - Model change interrupts an executing turn only while compaction is active; ordinary streams finish on the current model.
  - Edit-Stop wins → compaction cancels before sequence numbers move.
  - Committing compaction wins → revert revalidates the anchor UUID under the same lock first; a preserved row maps to its new `seq`; a summarized-away or stale anchor is rejected with no stop, inbox clear or deletion.
  - Priority delivery never cancels compaction.

## History writers

- Executor: delivery, assistant, tool results, attachment placeholders, interrupts, provider errors.
- Markers and notices: callback, fork, skill, rename, system prompt.
- Message-edit revert (the only product edit path: stop → settle → clear inbox → delete from anchor).
- Compaction and operator-only force truncation (lossy recovery for a halted agent).
- Duplicate/fork copies, backup restore and import (inactive or new identities).
- Runtime compaction callers: pre-turn threshold, in-turn tool-loop guard, post-turn cleanup; all share snapshot, recovery, provider options, interrupt handling and event pairing.
