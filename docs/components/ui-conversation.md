# Controlled Conversation

- `Conversation`, `Composer`, request/activity views and attachment previews receive display data and typed intents under `UiTheme`; adapters own transport, persistence, identities and mutation authority.
- Shell hosts exactly one persistent composer. Enter sends, Shift+Enter adds a newline, composition Enter does not submit, and Escape dismisses without Stop or Clear.
- Adapters supply sender/capability and queue-claim facts. Another sender's or claimed queue entry exposes no mutation controls; an available intent is not proof a production adapter supports it.
- Unchanged inline edits cancel without mutation. Changed edits distinguish queued replacement from same-agent rewind/rerun; unrelated queue content remains, and partial failure is explicit.
- Upload-wait Send holds the complete message until all files are ready. Cancel ends only that wait; Retry and Remove are per-file actions. No partial-send or synchronization-triggered send is implied.
- Failed ordinary sends expose Dismiss, not automatic retry, replay, restored drafts, an offline outbox or an exactly-once guarantee.
- Protected requests contain a label, never a credential value. Their intent opens a separate protected collection flow; ordinary accepted answers appear only after canonical acceptance.
- Agent Asks remain separate from human requests and Needs You counts. Trace visibility must not fabricate a target-agent model-context message.
- Activity labels preserve first-arrival identity and truncate on grapheme boundaries; expansion retains the complete inspectable list.
- Keep the view mounted across agent selection. Its in-memory scroll cache is conversation-keyed; retained anchors survive history prepend/append, while Jump to latest resumes following. This is not cross-device scroll sync.
- `composer_focus_id` is the complete textarea DOM ID. Recovery acts only on genuine BODY focus loss for the current visit/identity, trying queued successor, previous control, then composer without stealing an existing focus target.
