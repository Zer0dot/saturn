# Controlled Loadout and shared editors

- `LoadoutView` and `SharedEditor` receive models and typed intents. Adapters own drafts, validation, transport, credentials and effects; Shell owns panel/drawer placement.
- One Loadout scroll container combines model controls, instructions and attachments. Drafts remain agent-keyed when selection changes or the panel closes.
- Model choices and effective/inherited values are caller-supplied. Canvas default, tier and direct configuration are distinct; inherited effort differs from explicit off.
- Editing ordinary controls emits intents; instruction Apply/Reset targets only the agent addendum, never Canvas/base instructions.
- `EditorRequest` identifies kind, item and optional agent context. Settings and Loadout share the same editor; opening it does not confer mutation authority.
- Attachment Remove means detachment, not shared deletion or invocation denial. A pin denotes human attachment, not immutable content.
- Editors retain a coherent baseline/draft, unique instance ID, scope and save state. Apply commits coherently; a no-op does not mutate. Failure retains drafts; conflict blocks Apply until explicit canonical reload/reset.
- Close button, Escape and outside dismissal use the same dirty guard. Clean edits close without warning; pending saves keep the dialog open. Explicit discard never applies changes.
- Independent variants, when supported, replace only the selected agent's attachment without altering other agents or duplicating automation.
- Credentials are a protected-flow handoff. Models contain sanitized non-secret configuration and credential names/status only; HTTP auth kind is fixed during Edit.
- Capability gates hide unsupported supporting-file, association, integration and variant controls. A display model or gallery form does not imply backend support.

Run the production Loadout save smoke with `UI_PRODUCTION_URL=http://127.0.0.1:8140/ node scripts/ui-loadout-smoke.cjs` against `scripts/serve-ui-production-test.py` serving a `web,ui-production` client build. It checks drawer geometry on animation frames through a held save and verifies failure and retry. Set `UI_SCREENSHOTS` to capture the states and frame samples.
