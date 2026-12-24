# Conversation adapter

`production/conversation` shares the App session, history/inbox/Ask stores, SSE connection and `UiState.selected_node`. One persistent composer keeps per-agent drafts.

## Sending

| Action | Behavior |
|---|---|
| New chat (C or +) | Opens a local draft with optional title, instructions, model and effort |
| First Send, or Create agent without message | Same creator: creates the agent, moves draft and files to its ID, then sends if there is a message |
| First send fails | Keeps that ID and draft; explicit retry sends only, never creates another agent |
| Send to a working agent | Enters the normal inbox; other sends keep the draft's priority preference |
| Confirmed success | The only thing that clears the captured draft |

## History

- Loads and repairs only through `POST …/history/sync`; pages merge with sequence-keyed SSE rows under session, selection and history-epoch guards.
- Queue processed/removal tombstones stop stale events or snapshots from resurrecting messages.
- History and canonical Ask question/terminal events merge by time; the untimestamped live stream stays the tail.
- Adjacent activities group only after merging and keep the oldest block identity; normal entries split groups.

## Attachments and message actions

| Action | Behavior |
|---|---|
| Upload | ≤10 MB. Draft identity and upload serials reject removed or replaced jobs |
| Cancel an upload-waiting send | Does not cancel the upload; removing a draft file sends no delete request |
| Queue Remove | Needs an unprocessed message whose canonical sender is the authenticated user |
| Clear queue (confirmed) | Removes pending messages, other senders' included; processing ones are unchanged; pending callbacks may fail |
| Rewind/edit, Fork, Continue an Ask | Guarded confirmation, canonical runtime endpoints |
| Fork from a human message | Copies the preceding history and prefills that message |
| Fork from an assistant message | Includes the selected reply |
| Regenerate | Not available |

## Asks and answers

- Needs You lists canonical eligible callbacks. Ordinary answers use the priority route with `callback_id`; submit claims and canonical refresh keep the first answer winning.
- **Protected answers** use a keyed password overlay, never ordinary drafts, transcript, clipboard or logs. Values clear on accepted local submission and retry needs re-entry. Purpose, eligibility and session are rechecked before dispatch.
- Agent Ask uses the read-only-context Ask endpoint and canonical Asked state; it is not a turn in the target's conversation.

## Failure boundaries

- Every mutation checks current scope/session/ticket and operation-specific capability immediately before dispatch; create→send has a separate check. Stale completions cannot settle a newer draft or request.
- Matched to a server result on retry: Ask follow-ups and [scene results](../../saturn/docs/api/http.md#scenes) (`request_id`).
- Priority sends: history or inbox rows carrying the reserved message id confirm a lost response. A retry reserves a new id and can deliver twice, so inspect canonical state first.
- Any other POST can succeed and lose its response. In-flight dedup stops repeated clicks and nothing replays automatically: inspect canonical state before retrying.
- Tool projection excludes arbitrary argument/result bodies that may contain credentials. Copy reports success only after the browser clipboard promise; preview/download use served file URLs.
