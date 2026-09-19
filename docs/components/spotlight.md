# Spotlight — attention-directing overlay

`components/shell/spotlight.rs` provides the standard glass overlay for first-look
feature introductions, action gates, and element callouts. The onboarding tutorial
mounts one per step.

> **Agentic note:** for tasks that introduce/explain a feature or require an action,
> use `Spotlight` before hand-rolling a modal. It supplies Saturn chrome, dimming,
> Esc/✕ dismissal, and live target tracking.

## Try it

Run `dx serve`, then open `http://localhost:8080/?spotlight_demo=1`; the control strip launches
every variant. Source: `components/shell/spotlight_demo.rs`.

## When to use / when not

**Use for:** announcements, `Required` blocking gates such as a key gate, guided tours, and
new-element callouts.

**Do not use for:** `ask_user`; `QuestionsPanel` stacks asks and supports masked credentials, while
Spotlight would steal focus and stack poorly.

## API

```rust
Spotlight {
    kind: SpotlightKind,        // Modal | Anchored { target_dom_id, anchor, pad }
    backdrop: Backdrop,         // Dim { intensity: 0.0..=1.0 } | None
    dismiss: DismissMode,       // XButton | EscOnly | Required | Both
    on_dismiss: Option<Callback<()>>,   // fired by Esc and ✕
    actions: Vec<SpotlightAction>,       // bottom-right button row
    // children: the card body (any RSX)
}
```

| Type | Variants | Notes |
|---|---|---|
| `SpotlightKind` | `Modal` / `Anchored { target_dom_id, anchor, pad }` | Modal = centered. Anchored = pinned beside a DOM element, with a click-through hole cut around it. |
| `Anchor` | `Above` / `Below` / `Left` / `Right` / `RightTop` | Side of the target the card floats on. `Left`/`Right` center the card on the target's vertical middle; `RightTop` floats right but top-aligns (card hangs downward, target lands at its top-left) — use for top-edge targets where a centered card would clip off the top of the viewport. |
| `Backdrop` | `Dim { intensity }` / `None` | `Dim` darkens everything except the hole; `intensity` is the black alpha, expected 0.0–1.0 and clamped to that range at render. `None` floats over the live UI (clicks pass through to it). |
| `DismissMode` | `XButton` / `EscOnly` / `Required` / `Both` | `Required` = no dismiss; an action must be taken. |
| `SpotlightAction` | — | Build with `::primary(label, cb)`, `::secondary(...)`, `::ghost(...)`; chain `.disabled(bool)`. `label: &'static str`. |

The component is a **pure leaf** with only props and `web_sys`, no context/state or Saturn coupling.
Mount it as a top-level overlay child; the render tree is the stack, with no registry.

## Recipe: introduce a feature (centered announcement)

```rust
use crate::components::shell::spotlight::{
    Spotlight, SpotlightKind, Backdrop, DismissMode, SpotlightAction,
};

#[component]
fn IntegrationsAnnouncement() -> Element {
    let mut shown = use_signal(|| should_announce()); // your gate (localStorage, etc.)
    let dismiss = use_callback(move |_| shown.set(false));

    if !shown() {
        return rsx! {};
    }
    rsx! {
        Spotlight {
            kind: SpotlightKind::Modal,
            backdrop: Backdrop::Dim { intensity: 0.7 },
            dismiss: DismissMode::Both,
            on_dismiss: dismiss,
            actions: vec![SpotlightAction::primary("Got it", dismiss)],
            h3 { class: "font-mono text-[11px] text-gold font-bold mb-2", "INTEGRATIONS" }
            p { "Your agents can now wire up their own HTTP + MCP integrations…" }
        }
    }
}
```

Persist "seen" through `helpers/storage`; Spotlight is stateless across reloads.

## Recipe: point at an element (anchored callout)

The target needs a stable DOM `id`:

```rust
use crate::components::shell::spotlight::{
    Spotlight, SpotlightKind, Anchor, Backdrop, DismissMode, SpotlightAction,
};

// at the target:
button { id: "create-agent-btn", /* … */ }

// the callout:
Spotlight {
    kind: SpotlightKind::Anchored {
        target_dom_id: "create-agent-btn".to_string(),
        anchor: Anchor::Below,
        pad: 6.0,                       // breathing room around the hole
    },
    backdrop: Backdrop::Dim { intensity: 0.6 },
    dismiss: DismissMode::Both,
    on_dismiss: dismiss,
    actions: vec![SpotlightAction::primary("Next →", advance)],
    p { "Click here to spawn your first agent." }
}
```

rAF tracking follows camera pans, force-sim movement, resize, and scroll without extra wiring. The
hole remains interactive; the dimmed area swallows clicks.

## Known boundaries (intentional, not debt)

Extend these localized boundaries only when a consumer requires it:

1. **No stack arbitration.** Concurrent instances each render dimming, an Esc handler, and an rAF
   loop. Sequential consumers are safe (tutorial steps replace each other; the key gate precedes the
   tutorial). For true overlap, add `SpotlightStack` context so only the top instance owns backdrop
   and Esc.
2. **Single hole.** Multiple targets require `target_dom_id: String` → `Vec<String>` and
   complement-of-N-rects logic in `dim_rects`.
3. **No card edge collision.** Anchors are literal and may overflow. Choose per target; add
   flip/shift in `card_position_style` only when required.

There is also no focus trap/`aria-modal` (matching `ModalBackdrop`) or enter/exit transition; both
are cross-cutting polish.
