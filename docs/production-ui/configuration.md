# Configuration adapter

## Scope

`production/configuration` shares the App session, SSE connection and `UiState.selected_node`. One state owner holds Settings, per-agent drafts and the shared skill editor; handlers bind the rendered target ID.

| Surface | Covers |
|---|---|
| Settings | `Category::ALL` in `surfaces/settings/model.rs` |
| Loadout | Agent name, model, effort, instructions; Scout model and effort; skill membership; integration attach, remove, edit |
| Skill inventory | Attached agents and their usage, from `GET /skills` |
| Skill editor | Saves only the shared body and keeps supporting files; no agent-local variant or multi-file save |
| Integration inventory | HTTP definition edits, tokenless creation, supported schedule and watcher actions |

- HTTP edits keep tool identity and auth kind. The editor never accepts credential values or fetches them for display.
- Unmapped controls stay hidden; no role or permission is inferred from a display name or build mode.
- The full base system prompt is unavailable and is not shown as an empty prompt.

## Save flow

1. Hydrate the target before editing overrides. Configuration and instructions have separate Apply/Reset and keep each other's unapplied changes.
2. GET preflight compares canonical state with the baseline and draft; a conflict keeps the draft. This is not server CAS: a later remote write can still race the PUT.
3. PUT only changed fields: omitted = unchanged, null = inherit, value = override. Rename never sends untouched model or Scout fields.
4. GET canonical state before showing Saved; the canonical title is required, not an echo of the requested name. Failed writes or refetches keep the draft.
5. After an unknown PUT outcome, an explicit retry may accept a canonical value that already equals the draft.
6. Skill attach/remove checks the canonical membership list. If that refresh fails, it must succeed before another membership action.

## Guards and lifetime

| Event | Rule |
|---|---|
| Any save pending | Discard is blocked across all targets |
| Reset or discard | Affects only its guarded target; closing editor then parent rechecks each remaining dirty target |
| Save or manual revert | Clears a guard once its target is clean, has no failure, conflict or membership error, and all writes settled. Consumes the deferred destination without closing or navigating |
| Navigation | Other agents' drafts stay |
| Identity change | Invalidates state and tickets; scope, session, target and capability checks and completion generations reject stale work |
