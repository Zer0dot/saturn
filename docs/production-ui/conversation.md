# Conversation adapter

## State and delivery

- `production/conversation` uses the existing App session, history/inbox/Ask stores and SSE connection. `UiState.selected_node` remains the common selection; one persistent composer retains per-agent drafts.
- New chat opens a local draft. Submit creates an agent, migrates draft/files to its returned ID, then sends. A first-send failure retains that ID and draft; explicit retry sends only, without creating another agent.
- Working-agent messages enter the normal inbox; other sends preserve the draft's priority preference. Only confirmed success clears the captured draft.
- History REST ranges merge with sequence-keyed SSE updates under session, selection and history-epoch guards. Queue processed/removal tombstones prevent stale events or snapshots from resurrecting messages.
- History and canonical Ask question/terminal events merge chronologically; the untimestamped live stream remains the tail. Adjacent activities group only after merging, preserving the oldest block identity; normal conversation entries split groups.

## Attachments and requests

- Uploads retain the existing 10 MB limit. Draft identity and upload serials reject removed/replaced jobs. Cancelling an upload-waiting send does not cancel the upload; removing a draft file sends no delete request.
- Queue Remove requires an unprocessed message with canonical user sender matching the authenticated user. Queue Edit/Send now, sent-message editing, Fork and Regenerate are not exposed.
- Needs You comes from canonical eligible callbacks. Ordinary answers use the priority route with `callback_id`; submit claims and canonical refresh preserve first-answer-wins behavior.
- Protected answers use a keyed password overlay, never ordinary drafts, transcript, clipboard or logs. Values clear on accepted local submission; retry requires re-entry. Purpose, eligibility and session are rechecked before transport dispatch.
- Agent Ask uses the existing read-only-context Ask endpoint and canonical Asked state; it is not a fabricated target-agent conversation turn.
- C/+ agent placement is deferred: it preserves selection/drafts and does not alias New chat or create an agent.

## Failure boundaries

- Every mutation checks current scope/session/ticket and operation-specific capability immediately before dispatch; create→send has a separate check. Stale completions cannot settle a newer draft or request.
- POSTs have no idempotency key. In-flight dedup prevents repeated clicks, but a lost response can follow server success. There is no automatic replay or exactly-once guarantee; inspect canonical state before retrying.
- Tool projection excludes arbitrary argument/result bodies that may contain credentials. Copy reports success only after the browser clipboard promise; preview/download use actual served file URLs.
