# Controlled Shell

- `ShellFrame` receives navigation, capabilities and one composer/conversation/Loadout slot; callers own state and effects. It never creates another App or composer.
- Start, transition and chat keep the composer at one tree location. Opening New chat emits an intent without creating an agent; C/+ is a distinct placement intent.
- Needs You inputs are prefiltered for the viewer. Counts represent requests, not agents; activation includes the oldest request identity.
- Status and staleness are supplied facts. Unsupported actions stay hidden; presentation never grants authority or infers a durable pause.
- Sidebar state belongs to the caller: initial width280, expanded range260–480, collapsed rail58; resize retains pointer capture across collapse/reopen.
- Conversation and composer share a max700 column. At wide sizes Loadout is a410px aside; at narrow sizes it is a bounded modal drawer with inert background, trapped focus and controlled focus return.
- Loadout remains mounted when hidden. Closing it preserves caller-owned drafts rather than applying or discarding them.
- Start art is viewport-anchored. Reduced motion uses the static source and removes motion without removing content.
