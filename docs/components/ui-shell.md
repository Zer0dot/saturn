# Controlled Shell

- `ShellFrame` receives navigation, capabilities and one composer/conversation/Loadout slot; callers own state and effects. It never creates another App or composer.
- Start, transition and chat keep the composer at one tree location. Opening New chat emits an intent without creating an agent; C/+ is a distinct placement intent.
- Needs You inputs are prefiltered for the viewer. Counts represent requests, not agents; activation includes the oldest request identity.
- Status and staleness are supplied facts. Unsupported actions stay hidden; presentation never grants authority or infers a durable pause.
- Sidebar state belongs to the caller: initial width280, expanded range260–480, collapsed rail58; resize retains pointer capture across collapse/reopen.
- Conversation and composer share a max700 column. At wide sizes Loadout is a410px aside; at narrow sizes it is a bounded modal drawer with inert background, trapped focus and controlled focus return.
- Loadout remains mounted when hidden. Closing it preserves caller-owned drafts rather than applying or discarding them.
- Start art is viewport-anchored. Reduced motion uses the static source and removes motion without removing content.

### Ctrl+E: create on no match (production only)

A nonblank search with no name/ID matches selects **Create “name”** in the
existing palette. Enter or clicking that row creates one agent using normal
server defaults and opens its empty chat, focusing the composer. It never sends
the search text or starts the agent. Blank and matching searches are unchanged;
classic/gallery launchers do not offer creation. Pending creation prevents
repeat submission; failure retains the query and offers retry. Existing
configuration navigation guards run before any create request. Late responses
cannot navigate over a newer selection or another signed-in user's session.

Compiled controlled-transport regression (not real-runtime evidence): run
`scripts/serve-ui-production-test.py` against the release production App, then
`UI_LAUNCHER_CREATE=1 UI_PRODUCTION_URL=http://127.0.0.1:8140/ node scripts/ui-shell-smoke.cjs`.

Production Settings → General includes Chat width (560–1400px; default 700px).
It previews immediately and follows the browser's UI preferences on reload.
Transcript, queue and composer share the width; the viewport and open panels
still constrain it on smaller screens. Classic UI is unaffected.
