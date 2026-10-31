# Configuration adapter

## Scope and capabilities

- `production/configuration` shares the existing App/session/SSE and `UiState.selected_node`. One state owner holds Settings, per-agent drafts and the shared skill editor; handlers bind the rendered target ID.
- Settings exposes canvas instructions, shared Skills, Models, Connections, Integrations, Files, Agents and personal preferences. Loadout supports agent name/model/effort, Scout model/effort, separate agent instructions, skill membership and integration attach/remove/edit. Unmapped controls stay hidden; no role or permission is inferred from display name/build mode.
- Integration inventory supports HTTP definition editing and tokenless creation, plus supported schedule/watcher actions. HTTP edits preserve tool identity and immutable auth kind; credential values are never accepted in that editor or fetched for display. Shared skill editing saves only the body, preserving supporting files; no agent-local variant or multi-file save is offered.
- Skill catalog attachment associations and the full base system prompt are unavailable; absent data is not presented as Unattached or an empty real prompt.

## Save flow

1. Hydrate the target before editing overrides. Agent configuration and instructions have separate Apply/Reset operations and retain each other's unapplied changes.
2. GET preflight compares canonical state with the baseline and draft. A conflict keeps the draft; this is not server CAS and a later remote write can still race the PUT.
3. PUT only changed fields: omitted means unchanged, null means inherit, and an explicit value sets an override. Rename never serializes untouched model/Scout fields; canonical title is required, not a requested-name echo. Agent/Scout effort accepts `off`, `low`, `medium`, `high`, `xhigh`, `max`.
4. GET canonical state before Saved. Failed writes/refetches retain the draft. An explicit retry may accept a canonical value already equal to the draft after an unknown prior PUT outcome.
5. Skill attach/remove verifies the canonical membership list before success. A failed membership refresh requires canonical refresh before another membership action.

## Guards and lifetime

- Any pending save blocks Discard across all targets. Explicit reset/discard affects only its guarded target; nested editor→parent closing rechecks each remaining dirty target.
- Successful save or manual revert clears a guard only when its target is clean, has no failure/conflict/membership error, and all pending writes have settled. It consumes the deferred destination without automatically closing or navigating.
- Navigation retains other agents' drafts. Identity changes invalidate state/tickets; pre-dispatch scope/session/target/capability checks and completion generations reject stale work. No render-triggered fetch or second bootstrap/SSE is added.
