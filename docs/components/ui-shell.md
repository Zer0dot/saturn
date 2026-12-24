# Controlled Shell

- `ShellFrame` receives navigation, capabilities and one composer/conversation/Loadout slot; callers own state and effects. It never creates another App or composer.
- Start, transition and chat keep the composer at one tree location. Opening New chat emits an intent without creating an agent; C/+ is a distinct placement intent.
- Needs You inputs are prefiltered for the viewer. Counts represent requests, not agents; activation includes the oldest request identity.
- Status and staleness are supplied facts. Unsupported actions stay hidden; presentation never grants authority or infers a durable pause.
- Sidebar state belongs to the caller: initial width 280px, expanded range 260–480px, collapsed rail 58px; resize retains pointer capture across collapse/reopen.
- Conversation and composer share one column ([chat width](#chat-width-production-only)). At wide sizes Loadout is a 410px aside; at narrow sizes it is a bounded modal drawer with inert background, trapped focus and controlled focus return.
- Loadout remains mounted when hidden. Closing it preserves caller-owned drafts rather than applying or discarding them.
- Start art is viewport-anchored. Reduced motion uses the static source and removes motion without removing content.

### Ctrl+E: create on no match (production only)

- A nonblank search with no name/ID match selects **Create “name”** in the existing palette. Enter or clicking it creates one agent with normal server defaults and opens its empty chat with the composer focused; it never sends the search text or starts the agent.
- Blank and matching searches are unchanged; classic launchers offer no creation.
- Pending creation blocks resubmission; failure keeps the query and offers retry. Configuration navigation guards run before any create request. Late responses cannot navigate over a newer selection or another signed-in user's session.
- Controlled-transport regression (not real-runtime evidence): run `scripts/serve-ui-production-test.py` against the release production App, then `UI_PRODUCTION_URL=http://127.0.0.1:8140/ node scripts/ui-shell-smoke.cjs`.

### Chat width (production only)

Settings → General → Chat width (560–1400px, default 700px) previews immediately and follows the browser's UI preferences on reload. Transcript, queue and composer share it; the viewport and open panels still constrain it on small screens.
