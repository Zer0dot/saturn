# Compaction consistency boundaries

## Authoritative state

SQLite `agent_history` is the history source of truth. A compaction snapshot is one
read transaction containing:

- every own row in `rowid` order, including row UUID, JSON, message linkage,
  sender label, and timestamp;
- inherited parent rows covered by an ephemeral fork's snapshot bound;
- the fork parent/bound and the agent status.

The provider-safe history assembled by the executor is a projection, not a database
revision. Tool-round repair may move, synthesize, or deduplicate messages, so its
message count cannot be compared with the number of stored rows. Compaction selects
and summarizes from the authoritative snapshot instead.

The summarizer call is speculative. Its output becomes durable only inside a
`BEGIN IMMEDIATE` transaction that reloads the complete revision before rewriting. The
writer lock makes validation and delete/insert one atomic boundary, including
fork-snapshot remapping. When captured rows and agent/fork metadata are byte-for-byte
unchanged and the current own rows only add a suffix, that suffix is reinserted after
the completed summary and retained tail with its UUID, JSON, message linkage, label,
timestamp, and order intact. This avoids another provider call for passive rename,
system-prompt, skill, and Scout notices. Same-row-count edits, changes or deletes to
captured rows, reorders, fork-bound changes, and termination remain incompatible and
never commit a stale summary. After commit, the caller reloads the actual resulting
history before any normal provider request.

## Provider-token calibration

Windows, thresholds and tails are provider tokens; Saturn counts `cl100k_base`
(no Claude tokenizer is public). Each streamed response captures usage on adapters
whose usage covers the whole prompt (Anthropic, Gemini, OpenAI Responses, the
OpenAI chat protocol incl. OpenRouter and custom `openai::` providers, Cohere; not
Bedrock or Ollama, whose counts can omit cached tokens), and `prompt_tokens`
(cached tokens included; for Anthropic input + cache creation + cache read) ÷
Saturn's count of that same request becomes the agent's ratio for that model
(`context::calibration::calibrates_from_usage` lists each adapter's field):
readings below 0.5 are ignored, readings above 3.0 are capped. The compaction
trigger, input budget, final ingress check, retained tail, summarizer budget and
retry truncation divide by it, so `ratio × counted` = last real count + the scaled
cl100k estimate of what was added since. Before a reading (new agent, new model,
restart), Claude models (`claude-*` in any adapter/vendor spelling) assume 2.0;
other models keep 1.0 (plain cl100k).

## Recent-history budget

- Reduce historical tools to bounded identity/inputs and outcome metadata; omit output bodies. Unconfirmed execution stays unknown, never replayed automatically.
- Retain recent projected rows in `cl100k_base` tokens (the tail ÷ the calibration ratio): override `retain_percent` × effective threshold, or global `compact_tail_tokens`. Existing summaries count; the new summary/prompt/schemas are separate overhead.
- A crossing row becomes a counted UTF-8 boundary excerpt; summarize its full projected content with the older prefix. If even its marker cannot fit, summarize that row without an excerpt.
- Projection fitting the budget retains every row with a non-answer marker, without a provider summary. Zero budget or inherited fork history uses whole replacement.
- Refuse summarizer dispatch above the model window minus explicit output reservation, with token-only diagnostics and history unchanged.
- Commit transformed JSON one-to-one with source UUID/linkage/labels/timestamps. Compaction runs outside tool execution; tool-history text is not an assistant answer.

## Recovery

An incompatible revision conflict discards the summary, loads a new snapshot and
revision, and runs a new summarizer call in the same executor turn. Three consecutive
incompatible conflicts stop the attempt with a secret-free diagnostic containing only
attempt and row counts. Append-only suffixes do not consume that retry budget. The
agent halts rather than issuing a normal request from stale context or retrying forever.
After every successful mid-turn compaction, the executor measures the authoritative
reloaded prompt (not the reconciliation count); if it remains above threshold, it
re-enters the existing two-compaction guard before any normal provider call and then
aborts on nonprogress. This also covers rows appended after commit but before reload.
Pre-turn results reach that full-prompt guard, while post-turn compaction has no
following request.

Stop, termination, and model-change interrupts race the summarizer and share the
finalization boundary with its last interrupt check and commit. Model changes interrupt
an executing turn only while this compaction marker is active; ordinary active streams
keep their established finish-on-current-model behavior. When message-edit Stop wins,
compaction cancels before sequence numbers move. When an already-committing compaction
wins, revert revalidates the row UUID under that same boundary before causing Stop
side effects. A preserved row is later resolved to its new sequence; a summarized-away
or already-stale anchor is rejected without stopping, clearing inbox, or deleting
history. Priority delivery remains non-canceling and preserves its existing silent-merge
behavior.

## Mutation and caller inventory

History writers are:

- executor delivery, assistant, tool-result, attachment-placeholder, interrupt, and
  provider-error appends;
- callback/fork/skill markers and passive rename, system-prompt, and skill notices;
- the message-edit revert delete;
- compaction and operator-only force-truncation rewrites;
- duplicate/fork history copies and backup restore/import paths.

Normal runtime compaction has three callers: pre-turn threshold handling, the in-turn
tool-loop guard, and post-turn cleanup. All three use the same snapshot/revision,
bounded recovery, provider options, interrupt handling, and event pairing. Revert is
the only product edit path: it signals Stop, waits for execution to settle, clears the
inbox, then deletes from its sequence anchor.

Force truncation remains a separate, explicit lossy recovery for an already halted
agent. Backup import and agent duplication operate on inactive/new identities. A
future broader history architecture can centralize every mutation behind a per-agent
revision service; this fix deliberately adds no schema and does not redesign those
separate workflows.
