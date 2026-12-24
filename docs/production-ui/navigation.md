# Navigation adapter

- `production/navigation` projects the App's graph, user and connection contexts into controlled Shell views; it owns no bootstrap, SSE connection, drafts or callback store.
- `UiState.selected_node` is the shared selection. Conversation handles selection, New chat, Ask and the Needs You rows; Configuration handles Settings and Loadout.
- Hierarchy follows spawn lineage with stable title/ID ordering; orphans and cycles show once each. Disconnected rows are stale, not new runtime states.
- Sidebar and disclosures are local presentation state. Favorites live in this browser's localStorage per user; they do not sync between clients.

## Lifecycle actions

| Action | Effect |
|---|---|
| Stop | Ends the current turn, not a pause: queued work may continue and callbacks may fail. The confirmation says so |
| Retry | Reruns the failed queued message of an errored persistent agent; tool effects are not rolled back |
| Duplicate | One server request; the new node arrives over SSE; the selection stays |
| Terminate | Agent menu only, with a delayed confirmation; run by `production/management`. History is kept, the workspace is removed |

- The sidebar offers no Pause or Restore. Restore, retry failed, stop all, clear pending and bulk terminate live in Settings → Manage agents (`production/management`).
- Local, ephemeral and terminated nodes get no lifecycle controls.

## Request safety

- Confirmation and the first task poll recheck scope, session, ticket, selection revision, capability and connection before dispatch; completions recheck scope, session and ticket before feedback.
- Per-agent pending locks prevent duplicate actions. SSE stays authoritative for status and new nodes; failures stay visible, never optimistic.
- Closing a dialog does not undo an accepted request. A lost response is ambiguous: no automatic replay.
