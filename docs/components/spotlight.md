# Spotlight

`components/shell/spotlight.rs` is the standard glass overlay for feature introductions, action gates, tours and element callouts; the onboarding tutorial mounts one per step. Use it before hand-rolling a modal: it supplies Saturn chrome, dimming, Esc dismissal and live target tracking.

- **Not for `ask_user`:** `QuestionsPanel` stacks asks and supports masked credentials; Spotlight would steal focus and stack poorly.
- A **pure leaf**: props and `web_sys` only, no context or state. Mount it as a top-level overlay child; the render tree is the stack. Persist "seen" via `helpers/storage`.

## API

`Spotlight { kind, backdrop, dismiss, on_dismiss: Option<Callback<()>>, actions: Vec<SpotlightAction>, children }` (`on_dismiss` fires on Esc; `actions` is the bottom-right button row).

| Type | Variants | Notes |
|---|---|---|
| `SpotlightKind` | `Modal` / `Corner` / `Anchored { target_dom_id, pad }` | Modal: centered. Corner: floating bottom-right card, no target. Anchored: right of a DOM element, tops aligned, with a click-through hole (`pad` px around it) |
| `Backdrop` | `Dim { intensity }` / `None` | `Dim` darkens all but the hole (alpha clamped to 0.0–1.0); `None` floats over the live UI, clicks pass through |
| `DismissMode` | `EscOnly` / `Required` | `Required`: no dismiss; an action must be taken |
| `SpotlightAction` | `{ label, style, on_click }` | `label: &'static str`; `style`: `ActionStyle::Primary` / `Secondary` / `Ghost` |

## Recipe: anchored callout

```rust
use crate::components::shell::spotlight::{
    ActionStyle, Backdrop, DismissMode, Spotlight, SpotlightAction, SpotlightKind,
};

// The target needs a stable DOM id.
button { id: "create-agent-btn", /* … */ }

Spotlight {
    kind: SpotlightKind::Anchored {
        target_dom_id: "create-agent-btn",
        pad: 6.0,
    },
    backdrop: Backdrop::Dim { intensity: 0.6 },
    dismiss: DismissMode::EscOnly,
    on_dismiss: dismiss,
    actions: vec![SpotlightAction { label: "Next →", style: ActionStyle::Primary, on_click: advance }],
    p { "Click here to spawn your first agent." }
}
```

For a centered announcement use `kind: SpotlightKind::Modal` and gate rendering on a signal. rAF tracking follows camera pans, force-sim movement, resize and scroll. The hole stays interactive; the dimmed area swallows clicks.

## Boundaries

- **No stack arbitration:** concurrent instances each render dimming, an Esc handler and an rAF loop. Sequential use is safe (tutorial steps replace each other; the key gate precedes the tutorial).
- **Single hole** per instance.
- **No edge collision:** an anchored card may overflow the viewport; pick targets with room to their right.
- No focus trap/`aria-modal` (matching `ModalBackdrop`) and no enter/exit transition.
