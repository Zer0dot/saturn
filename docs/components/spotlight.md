# Spotlight — attention-directing overlay

`components/shell/spotlight.rs`. A reusable glass card that floats over the whole
UI to direct user attention: announce a feature, gate an action, or point at a
specific element. Used by the onboarding tutorial (one per step) and intended as
the standard mechanism for **any first-look feature introduction**.

> **Agentic note:** when a task is "introduce / announce / explain a new feature
> to the user" or "make them do X before they can continue," reach for
> `Spotlight` before hand-rolling a modal. It already owns the chrome, the dim,
> Esc/✕ dismissal, and (for anchored callouts) live element tracking. Hand-rolled
> modals drift from the Saturn visual system and re-solve problems this solved.

## Try it

`dx serve`, then open `http://localhost:8080/?spotlight_demo=1` — a control strip
launches every variant over the live UI. Source: `components/shell/spotlight_demo.rs`.

## When to use / when not

**Use it for:** feature announcements, blocking gates (e.g. a key gate — the
`Required` shape), guided-tour steps, "here's the new button" callouts.

**Do NOT use it for:** the `ask_user` question flow — those belong in
`QuestionsPanel`, which stacks multiple asks and has masked-credential support.
Routing them through Spotlight would steal focus and force-stack badly.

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

The component is a **pure leaf**: zero context/state coupling, no Saturn
knowledge. Its whole surface is props + `web_sys`. Mount it directly as a
top-level overlay child — the render tree is the stack, there's no registry.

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

Persist "seen" yourself (localStorage via `helpers/storage`) — Spotlight is
stateless and won't remember dismissal across reloads.

## Recipe: point at an element (anchored callout)

The target must have a stable DOM `id`. Add one to the element you're pointing at:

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

The hole + card track the target via rAF, so they follow camera pans, force-sim
node movement, window resize, and scroll automatically — no extra wiring. The
hole stays interactive; the dimmed area swallows clicks.

## Known boundaries (intentional, not debt)

Each is a localized, additive change when a real consumer needs it — none make
the current design painful to extend.

1. **No stack arbitration.** Two `Spotlight`s mounted at once = two dim layers
   (double-dark), two Esc handlers, two rAF loops. Fine for sequential consumers
   (the tutorial replaces steps one at a time; the key gate fires before the
   tutorial). If you need a callout that can fire *while another spotlight is
   open*, add a small `SpotlightStack` context that lets only the top one render
   its backdrop + own Esc. Don't build it speculatively.
2. **Single hole.** Anchored cuts one hole around one target. Highlighting two
   elements at once needs `target_dom_id: String` → `Vec<String>` and the
   complement-of-N-rects generalization in `dim_rects`.
3. **No card edge-collision.** `Anchor` is literal — `Below` always places below,
   even if the target is near the viewport bottom (card can overflow). Pick the
   right anchor per target; add flip/shift to `card_position_style` only if a
   target near an edge forces it.

Also note: no focus trap / `aria-modal` (consistent with `ModalBackdrop`), and no
enter/exit transition. Both are cross-cutting polish, not Spotlight-specific.
