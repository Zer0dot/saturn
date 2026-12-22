# Controlled Settings

- `SettingsView` receives `SettingsData` and emits `SettingsIntent`; `InventoryView` also emits a shared `EditorRequest`. Callers own state, effects and authorization (see `ui-foundation.md`).
- The staged Canvas instructions `FormDraft` keeps its own baseline and save state; immediate preferences are separate intents.
- The offered categories restrict the rail and search results together. The control catalogue never searches inventory contents, credential values or instruction text.
- Inventories represent canonical definitions and known associations, not attachment actors or invocation authority.
- Settings and Loadout route to the same shared editor; no duplicate integration form or webhook editor is implied.
- Close, Escape and outside dismissal share one `DialogFrame` guard over actual dirty values across categories.
- Pending staged saves block guard-wide discard; Reset and edits cannot mutate a pending form. Unrelated drafts remain independent.
- A successful save that leaves the guarded target clean consumes stale close intent without unexpected navigation. Failure/conflict retains drafts and guards; clean values never retain an unsaved warning.
- On narrow screens the category selector replaces side navigation and only the bounded dialog content scrolls.
