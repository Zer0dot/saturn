//! Reusable attention-directing overlay: a `Spotlight` renders a glass card,
//! optionally dimming the UI and/or cutting a click-through hole around a DOM
//! target. Mount directly as an overlay child — no central registry.
//!
//! `Modal`/`Corner` float with no target; `Anchored` pins beside
//! `target_dom_id` with a rAF-polled hole tracking pan/resize/scroll.

#![cfg_attr(not(feature = "ui-gallery"), allow(dead_code))]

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
    /// Floating corner card, no target — for non-blocking "watch" steps.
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
    /// Right of target but top-aligned (not vertically centered); target's
    /// top lands at the card's top-left. Use near the viewport top edge.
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

/// Viewport-space geometry of an anchored target + viewport. PartialEq so
/// the rAF poll only writes (re-renders) when something moved.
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
            // Clear the old listener first so reruns stay idempotent and a
            // dismiss-mode change that drops Esc also removes its handler.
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
            // Wrapper is click-through; only the dim layer and card opt back in.
            // Otherwise `Backdrop::None` would still swallow empty-area clicks.
            div {
                class: "fixed inset-0 z-[60] flex items-center justify-center",
                style: "pointer-events: none;",
                if let Backdrop::Dim { intensity } = backdrop {
                    // Dim swallows clicks. intensity clamped: an invalid rgba
                    // drops the whole rule → no dim (a `Required` trap).
                    div {
                        class: "absolute inset-0",
                        style: "background-color: rgba(0,0,0,{intensity.clamp(0.0, 1.0)}); pointer-events: auto;",
                    }
                }
                SpotlightCard { dismiss, on_dismiss, actions, {children} }
            }
        },
        SpotlightKind::Corner { corner } => {
            // Same click-through + dim semantics as Modal; only alignment differs.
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

/// Anchored variant: tracks the target rect per frame, renders the four-rect
/// cutout dim around it, and pins the card to the chosen side.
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

    // rAF-poll the target rect (covers pan/sim/resize/scroll, no subscriptions).
    // Writes only on change (Geom: PartialEq), so a static target is free.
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
    let card_style = g.map(|g| card_position_style(&g, anchor, pad));

    rsx! {
        div {
            class: "fixed inset-0 z-[60]",
            // Wrapper is click-through so the hole works; dim rects opt back in.
            style: "pointer-events: none;",
            if let (Backdrop::Dim { intensity }, Some(g)) = (backdrop, g) {
                {dim_rects(&g, pad, intensity)}
            }
            if let Some(g) = g {
                // Gold ring on the padded hole, AFTER the dim rects so it paints
                // on top. pointer-events:none is load-bearing — clicks must reach
                // the real element through the hole. Off-screen → zero area.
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

/// Shared glass card chrome: corner brackets, optional ✕, body, action row.
#[component]
fn SpotlightCard(
    dismiss: DismissMode,
    on_dismiss: Option<Callback<()>>,
    actions: Vec<SpotlightAction>,
    children: Element,
) -> Element {
    rsx! {
        div {
            // max-h + scrolling body keeps the action row on-screen;
            // pointer-events:auto re-enables the card over click-through wrappers.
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
                // overflow-y-auto alone forces x from `visible` to `auto` (CSS
                // spec) → stray horizontal scrollbars; clip x instead.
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

/// Viewport-clamped hole edges. Invariant: `0 ≤ left ≤ right ≤ vw`,
/// `0 ≤ top ≤ bottom ≤ vh` — every derived dim rect is non-negative;
/// a fully off-screen target collapses to zero area (full dim).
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
        // `.clamp(left, vw)` (not `.min`) so an off-screen-left target gives
        // right == left == 0, never a negative right edge.
        right: (g.x + g.w).clamp(left, g.vw),
        bottom: (g.y + g.h).clamp(top, g.vh),
    }
}

/// Grow a `Geom` by `pad` px per side (viewport unchanged). Shared by
/// `dim_rects` and `ring` so cutout and outline derive identical bounds.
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

/// Four dim rects forming the inverse-hole around the padded target (no CSS
/// `clip-path` — four rects avoid browser quirks). Rects swallow clicks; the
/// hole doesn't.
fn dim_rects(g: &Geom, pad: f64, intensity: f32) -> Element {
    // Pad before clamping so the hole keeps its breathing room within bounds.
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

/// Gold outline tracing the padded hole. Uses the SAME `padded_geom`/
/// `hole_bounds` path as `dim_rects` so it sits flush on the cutout edge;
/// `pointer-events: none` so clicks pass through to the element below.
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

/// Inline `left/top/transform` pinning the card beside the target, 12px gap.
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
        // Top-aligned (no vertical translate) so top-edge targets don't push
        // the card off the top of the viewport.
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

    /// Ring rect: pad via `padded_geom` BEFORE `hole_bounds`, as in `ring`.
    fn ring_bounds(g: &Geom, pad: f64) -> HoleBounds {
        hole_bounds(&padded_geom(g, pad))
    }

    #[test]
    fn ring_on_screen_target_matches_padded_bounds() {
        // Ring rect must equal the padded-clamped hole dim_rects derives.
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
        // width/height fed to the div are non-negative and exact.
        assert_eq!(b.right - b.left, 66.0);
        assert_eq!(b.bottom - b.top, 56.0);
        assert_invariant(b, 1000.0, 800.0);
    }

    #[test]
    fn ring_off_screen_target_collapses_to_zero_area() {
        // Off-screen left: even with pad, zero width → the div renders nothing.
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
