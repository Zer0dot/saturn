# UI foundation

## Isolation and ownership

- Default-off `ui-gallery` selects fixtures before App bootstrap via `?ui-gallery=1` or `data-ui-gallery="1"`. The fixture server marks entry HTML and never proxies runtime traffic.
- General/Instructions fixtures simulate saves, roles and load states; they never authenticate, open API/SSE/collaboration connections, request notification permission or persist settings.
- `UiTheme` loads `assets/ui.css`; semantic tokens and selectors stay scoped to `.saturn-ui`. OS reduced motion removes transitions without retheming the legacy UI.
- Components emit controlled intents. Controllers own drafts, saved baselines/revisions, persistence, permissions and network effects; `readonly` is not authorization.
- Keep labels concise and interactive names distinct from muted headings; retain necessary scope, risk and error information.

## Dialog and staged editing

- `DialogFrame` requires unique IDs and native dialog support. Mount/unmount controls visibility; focus stays contained and returns to a surviving opener.
- Escape, close button and primary backdrop gestures request the same guarded close. Backdrop gestures must start and end outside; interior clicks, drags across the boundary and secondary clicks do not dismiss.
- `ui-settings-dialog` fits the viewport with independently scrolling navigation/content and an available header; other dialogs do not inherit its full-height layout.
- `StagedTextEditor` emits Input/Apply/Reset without hidden commits. Apply is disabled for clean, busy, read-only or conflicting state; saving locks its input.
- The fixture owner clears a close warning and consumes its intent when Reset, manual revert or successful Apply makes that draft clean; it does not auto-close. Failure/conflict retain the draft and guard; discard stays disabled during saving.
