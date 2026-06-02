//! Reusable attention-directing overlay. One `Spotlight` renders a single
//! glass card over the whole UI, optionally dimming everything else and/or
//! cutting a hole around a DOM element to keep it visible + interactive.
//!
//! Two consumers in mind: the onboarding tutorial (one Spotlight per step) and
//! future blocking gates / feature callouts. The render tree is the stack —
//! mount one directly as a top-level overlay child; no central registry.
//!
//! - `SpotlightKind::Modal` — centered card, no target.
//! - `SpotlightKind::Anchored` — card pinned beside a `target_dom_id`, with a
//!   click-through hole cut out of the dim layer around it. Target geometry is
//!   polled via rAF so the hole tracks camera pans, force-sim node movement,
//!   resize, and scroll without any signal-subscription bookkeeping.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;

use crate::helpers::dom::{add_listener, ListenerHandle};

/// Where the card sits relative to its (optional) target.
#[derive(Clone, PartialEq)]
pub enum SpotlightKind {
    /// Centered in the viewport, no DOM target.
    Modal,
    /// Floating in a viewport corner, no DOM target — for non-blocking "watch"
    /// steps where the card must stay clear of the action it's narrating.
    Corner { corner: Corner },
    /// Pinned beside a DOM element, which is cut out of the dim layer.
    Anchored {
        target_dom_id: String,
        anchor: Anchor,
        /// px of breathing room around the target when cutting the hole.
        pad: f64,
    },
}

/// Side of the target the card floats on.
#[derive(Clone, Copy, PartialEq)]
pub enum Anchor {
    Above,
    Below,
    Left,
    Right,
    /// Card on the target's right, but **top-aligned** to it (hangs downward)
    /// rather than vertically centered like `Right`. The target lands at the
    /// card's top-left corner. Use for targets near the top edge, where the
    /// centered `Right` would push the card off the top of the viewport.
    RightTop,
}

/// Viewport corner for a `Corner` spotlight.
#[derive(Clone, Copy, PartialEq)]
pub enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// How the rest of the UI is treated behind the card.
#[derive(Clone, Copy, PartialEq)]
pub enum Backdrop {
    /// Black overlay at `intensity` alpha (0.0–1.0) over everything but the hole.
    Dim { intensity: f32 },
    /// No backdrop — the card floats, the UI underneath stays fully visible.
    None,
}

/// What dismisses the spotlight.
#[derive(Clone, Copy, PartialEq)]
pub enum DismissMode {
    /// Top-right ✕ only.
    XButton,
    /// Esc key only.
    EscOnly,
    /// Neither — an action button must be taken to move on.
    Required,
    /// ✕ and Esc both dismiss.
    Both,
}

impl DismissMode {
    fn has_x(self) -> bool {
        matches!(self, DismissMode::XButton | DismissMode::Both)
    }
    fn has_esc(self) -> bool {
        matches!(self, DismissMode::EscOnly | DismissMode::Both)
    }
}

/// Visual weight of an action button.
#[derive(Clone, Copy, PartialEq)]
pub enum ActionStyle {
    Primary,
    Secondary,
    Ghost,
}

/// A button rendered in the card's bottom-right action row.
#[derive(Clone, PartialEq)]
pub struct SpotlightAction {
    pub label: &'static str,
    pub style: ActionStyle,
    /// Greyed + non-interactive when true (e.g. a Save gated on a filled field).
    pub disabled: bool,
    pub on_click: Callback<()>,
}

impl SpotlightAction {
    pub fn primary(label: &'static str, on_click: Callback<()>) -> Self {
        Self {
            label,
            style: ActionStyle::Primary,
            disabled: false,
            on_click,
        }
    }
    pub fn secondary(label: &'static str, on_click: Callback<()>) -> Self {
        Self {
            label,
            style: ActionStyle::Secondary,
            disabled: false,
            on_click,
        }
    }
    pub fn ghost(label: &'static str, on_click: Callback<()>) -> Self {
        Self {
            label,
            style: ActionStyle::Ghost,
            disabled: false,
            on_click,
        }
    }
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

/// Viewport-space geometry of an anchored target + the viewport itself.
/// PartialEq-gated so the rAF poll only writes (→ re-renders) when something
/// actually moved.
#[derive(Clone, Copy, PartialEq)]
struct Geom {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    vw: f64,
    vh: f64,
}

type RafCallback = Rc<RefCell<Option<Closure<dyn FnMut()>>>>;

#[component]
pub fn Spotlight(
    kind: SpotlightKind,
    backdrop: Backdrop,
    dismiss: DismissMode,
    #[props(default)] on_dismiss: Option<Callback<()>>,
    #[props(default)] actions: Vec<SpotlightAction>,
    children: Element,
) -> Element {
    // Esc-to-dismiss, RAII'd through ListenerHandle (see ModalBackdrop).
    let listeners: Rc<RefCell<Vec<ListenerHandle>>> =
        use_hook(|| Rc::new(RefCell::new(Vec::new())));
    {
        let listeners_for_effect = listeners.clone();
        use_effect(move || {
            // Drop any previously-registered listener first, so this effect is
            // idempotent across reruns AND a dismiss-mode change that removes
            // Esc also removes its handler (not just stops adding new ones).
            listeners_for_effect.borrow_mut().clear();
            if !dismiss.has_esc() {
                return;
            }
            let Some(window) = web_sys::window() else {
                return;
            };
            let target: web_sys::EventTarget = window.into();
            let handle = add_listener(&target, "keydown", move |evt| {
                if let Ok(kev) = evt.dyn_into::<web_sys::KeyboardEvent>() {
                    if kev.key() == "Escape" {
                        if let Some(cb) = on_dismiss {
                            cb.call(());
                        }
                    }
                }
            });
            // Vec was cleared at the top of the effect, so this stays length 1.
            listeners_for_effect.borrow_mut().push(handle);
        });
    }
    use_drop({
        let listeners = listeners.clone();
        move || listeners.borrow_mut().clear()
    });

    match &kind {
        SpotlightKind::Modal => rsx! {
            // Wrapper is click-through; only the dim layer (if any) and the card
            // opt back in. Without this, an empty-area click anywhere in the
            // viewport is swallowed even with `Backdrop::None` — contradicting
            // the "floats over the live UI" contract.
            div {
                class: "fixed inset-0 z-[60] flex items-center justify-center",
                style: "pointer-events: none;",
                if let Backdrop::Dim { intensity } = backdrop {
                    // Dim swallows clicks behind it — a dimmed modal is meant to
                    // block the UI underneath. intensity clamped so a stray
                    // negative never yields an invalid color (→ rule dropped →
                    // no dim at all, e.g. an undismissable `Required` trap).
                    div {
                        class: "absolute inset-0",
                        style: "background-color: rgba(0,0,0,{intensity.clamp(0.0, 1.0)}); pointer-events: auto;",
                    }
                }
                SpotlightCard { dismiss, on_dismiss, actions, {children} }
            }
        },
        SpotlightKind::Corner { corner } => {
            // Same click-through + dim semantics as Modal; only the flex
            // alignment changes so the card hugs a corner with a margin.
            let align = match corner {
                Corner::TopLeft => "items-start justify-start",
                Corner::TopRight => "items-start justify-end",
                Corner::BottomLeft => "items-end justify-start",
                Corner::BottomRight => "items-end justify-end",
            };
            rsx! {
                div {
                    class: "fixed inset-0 z-[60] flex {align} p-6",
                    style: "pointer-events: none;",
                    if let Backdrop::Dim { intensity } = backdrop {
                        div {
                            class: "absolute inset-0",
                            style: "background-color: rgba(0,0,0,{intensity.clamp(0.0, 1.0)}); pointer-events: auto;",
                        }
                    }
                    SpotlightCard { dismiss, on_dismiss, actions, {children} }
                }
            }
        }
        SpotlightKind::Anchored {
            target_dom_id,
            anchor,
            pad,
        } => rsx! {
            AnchoredSpotlight {
                target_dom_id: target_dom_id.clone(),
                anchor: *anchor,
                pad: *pad,
                backdrop,
                dismiss,
                on_dismiss,
                actions,
                {children}
            }
        },
    }
}

/// Anchored variant: tracks the target's viewport rect every frame, renders the
/// four-rect cutout dim around it, and pins the card to the chosen side.
#[component]
fn AnchoredSpotlight(
    target_dom_id: String,
    anchor: Anchor,
    pad: f64,
    backdrop: Backdrop,
    dismiss: DismissMode,
    on_dismiss: Option<Callback<()>>,
    actions: Vec<SpotlightAction>,
    children: Element,
) -> Element {
    let mut geom = use_signal(|| None::<Geom>);

    // Poll the target rect via rAF. Covers camera pan, force-sim movement,
    // resize, and scroll in one stroke — no per-source subscription. Writes
    // only on change (Geom: PartialEq), so a static target costs zero
    // re-renders after the first frame.
    let cb: RafCallback = use_hook(|| Rc::new(RefCell::new(None)));
    let raf_id = use_hook(|| Rc::new(Cell::new(0i32)));
    use_drop({
        let cb = cb.clone();
        let raf_id = raf_id.clone();
        move || {
            if let Some(window) = web_sys::window() {
                let _ = window.cancel_animation_frame(raf_id.get());
            }
            *cb.borrow_mut() = None;
        }
    });
    use_effect({
        let cb = cb.clone();
        let raf_id = raf_id.clone();
        let target_dom_id = target_dom_id.clone();
        move || {
            let cb_clone = cb.clone();
            let raf_id_clone = raf_id.clone();
            let target_dom_id = target_dom_id.clone();
            *cb.borrow_mut() = Some(Closure::new(move || {
                if let Some(window) = web_sys::window() {
                    let next = window
                        .document()
                        .and_then(|d| d.get_element_by_id(&target_dom_id))
                        .map(|el| {
                            let r = el.get_bounding_client_rect();
                            let vw = window
                                .inner_width()
                                .ok()
                                .and_then(|v| v.as_f64())
                                .unwrap_or(0.0);
                            let vh = window
                                .inner_height()
                                .ok()
                                .and_then(|v| v.as_f64())
                                .unwrap_or(0.0);
                            Geom {
                                x: r.x(),
                                y: r.y(),
                                w: r.width(),
                                h: r.height(),
                                vw,
                                vh,
                            }
                        });
                    if let Ok(mut g) = geom.try_write() {
                        if *g != next {
                            *g = next;
                        }
                    }
                }
                schedule_next_frame(&cb_clone, &raf_id_clone);
            }));
            schedule_next_frame(&cb, &raf_id);
        }
    });

    let g = geom();
    // Card position derives from the live rect; recomputed each render.
    let card_style = g.map(|g| card_position_style(&g, anchor, pad));

    rsx! {
        div {
            class: "fixed inset-0 z-[60]",
            // pointer-events on the wrapper itself off, so the hole is
            // click-through. The dim rects below opt back in to swallow clicks.
            style: "pointer-events: none;",
            if let (Backdrop::Dim { intensity }, Some(g)) = (backdrop, g) {
                {dim_rects(&g, pad, intensity)}
            }
            if let Some(g) = g {
                // Gold attention ring on the padded hole. Sibling AFTER the dim
                // rects so it paints on top of them. pointer-events:none is
                // load-bearing: the tutorial's GraduateOnCreate needs the click
                // to reach the real element through the hole — the ring must
                // not intercept it. Off-screen targets collapse hole_bounds to
                // zero area, so the ring renders nothing.
                {ring(&g, pad)}
            }
            if let Some(style) = card_style {
                div {
                    class: "absolute",
                    style: "{style} pointer-events: auto;",
                    SpotlightCard { dismiss, on_dismiss, actions, {children} }
                }
            }
        }
    }
}

/// The glass card chrome shared by both kinds. Corner brackets + gold border,
/// optional ✕, body, and a bottom-right action row.
#[component]
fn SpotlightCard(
    dismiss: DismissMode,
    on_dismiss: Option<Callback<()>>,
    actions: Vec<SpotlightAction>,
    children: Element,
) -> Element {
    rsx! {
        div {
            // max-h + scrolling body so a tall body can't push the action row
            // off-screen. pointer-events:auto re-enables the card over the
            // click-through Modal/Anchored wrapper.
            class: "relative shadow-2xl max-w-[440px] max-h-[85vh] flex flex-col",
            style: "background-color: rgba(20,26,36,0.92); backdrop-filter: blur(10px); \
                    border: 1px solid rgba(212,168,87,0.55); border-radius: 2px; pointer-events: auto;",
            span { class: "brk tl" }
            span { class: "brk tr" }
            span { class: "brk bl" }
            span { class: "brk br" }
            if dismiss.has_x() {
                button {
                    class: "absolute top-2 right-2 text-mute hover:text-cream text-lg leading-none z-10",
                    onclick: move |_| {
                        if let Some(cb) = on_dismiss {
                            cb.call(());
                        }
                    },
                    "\u{00d7}"
                }
            }
            div {
                // overflow-x-hidden is deliberate: `overflow-y-auto` alone forces
                // the x-axis from `visible` to `auto` (CSS spec), so any slightly-
                // too-wide child spawns a horizontal scrollbar. Clip x instead.
                class: "p-5 text-sm text-cream/90 leading-relaxed overflow-y-auto overflow-x-hidden min-h-0",
                {children}
            }
            if !actions.is_empty() {
                div {
                    class: "flex items-center justify-end gap-2 px-5 pb-4",
                    for action in actions.iter() {
                        SpotlightActionButton { action: action.clone() }
                    }
                }
            }
        }
    }
}

#[component]
fn SpotlightActionButton(action: SpotlightAction) -> Element {
    let base = "px-3 py-1.5 rounded-sm text-xs font-mono transition-colors";
    let variant = match action.style {
        ActionStyle::Primary => "bg-gold text-bg hover:bg-amber font-medium",
        ActionStyle::Secondary => {
            "border border-[var(--border)] text-cream hover:border-[var(--border-hot)]"
        }
        ActionStyle::Ghost => "text-mute hover:text-cream",
    };
    let disabled_cls = if action.disabled {
        "opacity-40 cursor-not-allowed pointer-events-none"
    } else {
        ""
    };
    let cb = action.on_click;
    rsx! {
        button {
            r#type: "button",
            class: "{base} {variant} {disabled_cls}",
            disabled: action.disabled,
            onclick: move |_| cb.call(()),
            "{action.label}"
        }
    }
}

/// Viewport-clamped edges of the padded hole. Invariant:
/// `0 ≤ left ≤ right ≤ vw` and `0 ≤ top ≤ bottom ≤ vh`, so every dim rect
/// derived from it has a non-negative offset and dimension regardless of where
/// (or whether) the target sits on screen. A fully off-screen target collapses
/// the hole to zero area → full dim coverage.
#[derive(Clone, Copy, PartialEq, Debug)]
struct HoleBounds {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

fn hole_bounds(g: &Geom) -> HoleBounds {
    let left = (g.x).clamp(0.0, g.vw);
    let top = (g.y).clamp(0.0, g.vh);
    HoleBounds {
        left,
        top,
        // `.clamp(left, vw)` (not `.min(vw)`) so a target off-screen to the left
        // yields right == left == 0 rather than a negative right edge.
        right: (g.x + g.w).clamp(left, g.vw),
        bottom: (g.y + g.h).clamp(top, g.vh),
    }
}

/// Grow a `Geom` by `pad` px on every side (viewport dims unchanged). Shared by
/// `dim_rects` and the attention ring so both derive byte-identical padded-
/// clamped bounds via `hole_bounds` — no pixel drift between the cutout and the
/// outline drawn over it.
fn padded_geom(g: &Geom, pad: f64) -> Geom {
    Geom {
        x: g.x - pad,
        y: g.y - pad,
        w: g.w + 2.0 * pad,
        h: g.h + 2.0 * pad,
        vw: g.vw,
        vh: g.vh,
    }
}

/// Four absolutely-positioned dim rects forming the inverse-hole around the
/// padded target. No CSS `clip-path` — the four-rect approach has zero browser
/// quirks across the WASM target. Each rect swallows clicks; the hole doesn't.
fn dim_rects(g: &Geom, pad: f64, intensity: f32) -> Element {
    // Apply pad into the Geom before clamping so the hole keeps its breathing
    // room but the result still respects the viewport invariant.
    let HoleBounds {
        left,
        top,
        right,
        bottom,
    } = hole_bounds(&padded_geom(g, pad));
    let alpha = intensity.clamp(0.0, 1.0);
    let fill = format!("background-color: rgba(0,0,0,{alpha}); pointer-events: auto;");
    rsx! {
        // top
        div { class: "absolute", style: "left:0; top:0; width:{g.vw}px; height:{top}px; {fill}" }
        // bottom
        div { class: "absolute", style: "left:0; top:{bottom}px; width:{g.vw}px; height:{g.vh - bottom}px; {fill}" }
        // left
        div { class: "absolute", style: "left:0; top:{top}px; width:{left}px; height:{bottom - top}px; {fill}" }
        // right
        div { class: "absolute", style: "left:{right}px; top:{top}px; width:{g.vw - right}px; height:{bottom - top}px; {fill}" }
    }
}

/// A single bordered rect tracing the padded hole — a positive gold outline so
/// the anchored target pops against the dark UI instead of being signalled only
/// by absence of dim. Derives its rect from the SAME `padded_geom`/`hole_bounds`
/// path as `dim_rects`, so the outline sits flush on the cutout edge.
/// `pointer-events: none` so clicks pass through to the real element below.
fn ring(g: &Geom, pad: f64) -> Element {
    let HoleBounds {
        left,
        top,
        right,
        bottom,
    } = hole_bounds(&padded_geom(g, pad));
    let w = right - left;
    let h = bottom - top;
    rsx! {
        div {
            class: "absolute",
            // Gold attention token (`--gold` #d4a857); soft glow for visibility.
            style: "left:{left}px; top:{top}px; width:{w}px; height:{h}px; \
                    border: 2px solid rgba(212,168,87,0.9); border-radius: 2px; \
                    box-shadow: 0 0 8px rgba(212,168,87,0.45); \
                    box-sizing: border-box; pointer-events: none;",
        }
    }
}

/// Inline `left/top/transform` to pin the card beside the target with an 12px gap.
fn card_position_style(g: &Geom, anchor: Anchor, pad: f64) -> String {
    let gap = 12.0 + pad;
    let cx = g.x + g.w / 2.0;
    let cy = g.y + g.h / 2.0;
    match anchor {
        Anchor::Below => {
            format!(
                "left:{cx}px; top:{}px; transform: translate(-50%, 0);",
                g.y + g.h + gap
            )
        }
        Anchor::Above => {
            format!(
                "left:{cx}px; top:{}px; transform: translate(-50%, -100%);",
                g.y - gap
            )
        }
        Anchor::Right => {
            format!(
                "left:{}px; top:{cy}px; transform: translate(0, -50%);",
                g.x + g.w + gap
            )
        }
        Anchor::Left => {
            format!(
                "left:{}px; top:{cy}px; transform: translate(-100%, -50%);",
                g.x - gap
            )
        }
        // Top-aligned right: card's top edge level with the target's top, so a
        // top-edge target (e.g. the canvas + button) doesn't push the card off
        // the top of the viewport. No vertical translate.
        Anchor::RightTop => format!("left:{}px; top:{}px;", g.x + g.w + gap, g.y),
    }
}

fn schedule_next_frame(cb: &RafCallback, raf_id: &Rc<Cell<i32>>) {
    if let Some(window) = web_sys::window() {
        let cb_ref = cb.borrow();
        if let Some(ref closure) = *cb_ref {
            if let Ok(id) = window.request_animation_frame(closure.as_ref().unchecked_ref()) {
                raf_id.set(id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geom(x: f64, y: f64, w: f64, h: f64) -> Geom {
        Geom {
            x,
            y,
            w,
            h,
            vw: 1000.0,
            vh: 800.0,
        }
    }

    /// The invariant every dim-rect derivation relies on.
    fn assert_invariant(b: HoleBounds, vw: f64, vh: f64) {
        assert!(b.left >= 0.0, "left {} < 0", b.left);
        assert!(b.top >= 0.0, "top {} < 0", b.top);
        assert!(b.right >= b.left, "right {} < left {}", b.right, b.left);
        assert!(b.bottom >= b.top, "bottom {} < top {}", b.bottom, b.top);
        assert!(b.right <= vw, "right {} > vw {}", b.right, vw);
        assert!(b.bottom <= vh, "bottom {} > vh {}", b.bottom, vh);
    }

    #[test]
    fn on_screen_target_hole_matches() {
        let b = hole_bounds(&geom(100.0, 200.0, 50.0, 40.0));
        assert_eq!(
            b,
            HoleBounds {
                left: 100.0,
                top: 200.0,
                right: 150.0,
                bottom: 240.0
            }
        );
        assert_invariant(b, 1000.0, 800.0);
    }

    #[test]
    fn target_off_screen_left_collapses_without_negatives() {
        // Entirely left of the viewport: hole collapses to x=0, no negative edges.
        let b = hole_bounds(&geom(-300.0, 200.0, 50.0, 40.0));
        assert_eq!(b.left, 0.0);
        assert_eq!(b.right, 0.0); // collapsed, not negative
        assert_invariant(b, 1000.0, 800.0);
    }

    #[test]
    fn target_off_screen_right_collapses_to_edge() {
        let b = hole_bounds(&geom(1200.0, 200.0, 50.0, 40.0));
        assert_eq!(b.left, 1000.0);
        assert_eq!(b.right, 1000.0);
        assert_invariant(b, 1000.0, 800.0);
    }

    #[test]
    fn target_off_screen_above_collapses_to_top() {
        let b = hole_bounds(&geom(100.0, -300.0, 50.0, 40.0));
        assert_eq!(b.top, 0.0);
        assert_eq!(b.bottom, 0.0);
        assert_invariant(b, 1000.0, 800.0);
    }

    #[test]
    fn target_larger_than_viewport_clamps() {
        let b = hole_bounds(&geom(-50.0, -50.0, 2000.0, 2000.0));
        assert_eq!(
            b,
            HoleBounds {
                left: 0.0,
                top: 0.0,
                right: 1000.0,
                bottom: 800.0
            }
        );
        assert_invariant(b, 1000.0, 800.0);
    }

    #[test]
    fn zero_size_target_is_valid() {
        let b = hole_bounds(&geom(500.0, 400.0, 0.0, 0.0));
        assert_eq!(
            b,
            HoleBounds {
                left: 500.0,
                top: 400.0,
                right: 500.0,
                bottom: 400.0
            }
        );
        assert_invariant(b, 1000.0, 800.0);
    }

    /// The ring's positioned rect: pad applied via `padded_geom` BEFORE
    /// `hole_bounds`, mirroring the real `ring`/`dim_rects` geometry path.
    fn ring_bounds(g: &Geom, pad: f64) -> HoleBounds {
        hole_bounds(&padded_geom(g, pad))
    }

    #[test]
    fn ring_on_screen_target_matches_padded_bounds() {
        // pad=8 grows the 50x40 target on every side; the ring rect must equal
        // the padded-clamped hole, identical to what dim_rects derives.
        let g = geom(100.0, 200.0, 50.0, 40.0);
        let b = ring_bounds(&g, 8.0);
        assert_eq!(
            b,
            HoleBounds {
                left: 92.0,    // 100 - 8
                top: 192.0,    // 200 - 8
                right: 158.0,  // 150 + 8
                bottom: 248.0, // 240 + 8
            }
        );
        // width/height the rsx feeds to the div are non-negative and exact.
        assert_eq!(b.right - b.left, 66.0);
        assert_eq!(b.bottom - b.top, 56.0);
        assert_invariant(b, 1000.0, 800.0);
    }

    #[test]
    fn ring_off_screen_target_collapses_to_zero_area() {
        // Entirely left of the viewport: even with pad the ring collapses to
        // zero width → a zero-area div renders nothing, which is correct.
        let b = ring_bounds(&geom(-300.0, 200.0, 50.0, 40.0), 8.0);
        assert_eq!(b.left, 0.0);
        assert_eq!(b.right, 0.0);
        assert_eq!(b.right - b.left, 0.0); // zero area, no stray outline
        assert_invariant(b, 1000.0, 800.0);

        // Entirely above the viewport: zero height.
        let b = ring_bounds(&geom(100.0, -300.0, 50.0, 40.0), 8.0);
        assert_eq!(b.top, 0.0);
        assert_eq!(b.bottom, 0.0);
        assert_eq!(b.bottom - b.top, 0.0);
        assert_invariant(b, 1000.0, 800.0);
    }
}
