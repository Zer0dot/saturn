# Navigation adapter

- `production/navigation` projects existing App graph/user/connection contexts into controlled Shell views; it owns no bootstrap, SSE connection, drafts, or callback store.
- `UiState.selected_node` is the shared selection. Conversation handles selection, New chat and Ask; Configuration handles Settings and Loadout. Needs You rows come from Conversation.
- Hierarchy follows spawn/fork lineage with stable title/ID ordering; orphans and cycles remain visible once. Disconnected rows are stale, not new runtime states.
- Sidebar width, disclosures and Favorites are local presentation state. Favorites clear on identity change; they do not sync between clients. Avatars use the initial/status fallback.

## Lifecycle actions

- **Stop:** ends the current turn, not a persistent pause; queued work may continue and callbacks may fail. The confirmation states this distinction.
- **Retry:** retries the failed queued message of an errored persistent agent; it does not roll back tool effects.
- **Duplicate:** sends one server request, waits for the new node through existing SSE, and leaves the current selection unchanged.
- Pause/Resume, Delete/Restore, branch focus and mute are hidden. Local, ephemeral and terminated nodes do not acquire persistent lifecycle controls.

## Request safety

- Confirmation and the first task poll recheck live scope, authenticated session, exact ticket, selection revision, current capability and connection before dispatch. Completions recheck scope/session/ticket before feedback.
- Per-agent pending locks prevent duplicate actions; SSE remains authoritative for status and new nodes. Failures stay visible without optimistic success.
- Already accepted requests cannot be undone by closing a dialog or unmounting. Lost responses are ambiguous; there is no automatic replay or exactly-once guarantee.
