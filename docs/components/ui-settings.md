# Controlled Settings

- `SettingsView` receives `SettingsData` and emits `SettingsIntent` or a shared `EditorRequest`; callers own state, effects and authorization. Read-only UI is not a security boundary.
- Each staged `FormDraft` has its own baseline and save state. Apply/Reset targets only the addressed form; immediate preferences are separate intents.
- Capabilities restrict categories, forms and search results together. The control catalogue never searches inventory contents, credential values or instruction text.
- Inventories represent canonical definitions and known associations, not attachment actors or invocation authority. Missing associations must be unavailable, not invented as unattached.
- Settings and Loadout route to the same shared editor; no duplicate integration form or webhook editor is implied.
- `UiTheme` provides tokens; `DialogFrame` owns native modal behavior, focus containment and restoration. Close, Escape and outside dismissal share one controlled guard over actual dirty values across categories.
- Pending staged saves block guard-wide discard; form-specific Reset/edit routes cannot mutate a pending form. Unrelated drafts remain independent.
- A successful save that leaves the guarded target clean consumes stale close intent without unexpected navigation. Failure/conflict retains drafts and guards; clean values never retain an unsaved warning.
- On narrow screens the category selector replaces side navigation and only the bounded dialog content scrolls.
