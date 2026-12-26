//! Reusable attention-directing overlay: a `Spotlight` renders a glass card,
//! optionally dimming the UI and/or cutting a click-through hole around a DOM
//! target. Mount directly as an overlay child — no central registry.
//!
//! `Modal`/`Corner` float with no target; `Anchored` pins beside
//! `target_dom_id` with a rAF-polled hole tracking pan/resize/scroll.

use dioxus::prelude::*;

use super::corner_brackets;
use crate::helpers::hooks::{use_frame_loop, use_window_listener};
use saturn_app_client::dom::{by_id, viewport};

/// Where the card sits relative to its (optional) target.
#[derive(Clone, PartialEq)]
pub enum SpotlightKind {
    /// Centered in the viewport, no DOM target.
    Modal,
    /// Floating bottom-right card, no target — for non-blocking "watch" steps.
    Corner,
    /// Pinned right of a DOM element, which is cut out of the dim layer. Tops
    /// align, so a target near the viewport top doesn't clip the card.
    Anchored {
        target_dom_id: &'static str,
        /// px of breathing room around the target when cutting the hole.
        pad: f64,
    },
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
    /// Esc key only.
    EscOnly,
    /// Nothing — an action button must be taken to move on.
    Required,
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
    pub on_click: Callback<()>,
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

#[component]
pub fn Spotlight(
    kind: SpotlightKind,
    backdrop: Backdrop,
    dismiss: DismissMode,
    #[props(default)] on_dismiss: Option<Callback<()>>,
    #[props(default)] actions: Vec<SpotlightAction>,
    children: Element,
) -> Element {
    // The handler keeps the `dismiss` of the first render; later props miss it.
    use_window_listener("keydown", move |event: web_sys::KeyboardEvent| {
        if dismiss == DismissMode::EscOnly && event.key() == "Escape" {
            if let Some(cb) = on_dismiss {
                cb.call(());
            }
        }
    });

    let layout = match &kind {
        SpotlightKind::Modal => "items-center justify-center",
        SpotlightKind::Corner => "items-end justify-end p-6",
        SpotlightKind::Anchored { target_dom_id, pad } => {
            return rsx! {
                AnchoredSpotlight {
                    target_dom_id: *target_dom_id,
                    pad: *pad,
                    backdrop,
                    actions,
                    {children}
                }
            };
        }
    };
    rsx! {
        // Wrapper is click-through; only the dim layer and card opt back in.
        // Otherwise `Backdrop::None` would still swallow empty-area clicks.
        div {
            class: "fixed inset-0 z-[60] flex {layout}",
            style: "pointer-events: none;",
            if let Backdrop::Dim { intensity } = backdrop {
                // Dim swallows clicks. intensity clamped: an invalid rgba
                // drops the whole rule → no dim (a `Required` trap).
                div {
                    class: "absolute inset-0",
                    style: "background-color: rgba(0,0,0,{intensity.clamp(0.0, 1.0)}); pointer-events: auto;",
                }
            }
            SpotlightCard { actions, {children} }
        }
    }
}

/// Anchored variant: tracks the target rect per frame, renders the four-rect
/// cutout dim around it, and pins the card beside it.
#[component]
fn AnchoredSpotlight(
    target_dom_id: &'static str,
    pad: f64,
    backdrop: Backdrop,
    actions: Vec<SpotlightAction>,
    children: Element,
) -> Element {
    let mut geom = use_signal(|| None::<Geom>);

    // rAF-poll the target rect (covers pan/sim/resize/scroll, no subscriptions).
    // Writes only on change (Geom: PartialEq), so a static target is free.
    use_frame_loop(move || {
        let next = by_id(target_dom_id).map(|el| {
            let r = el.get_bounding_client_rect();
            let (vw, vh) = viewport(0.0);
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
    });

    let g = geom();
    let card_style = g.map(|g| card_position_style(&g, pad));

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
                    SpotlightCard { actions, {children} }
                }
            }
        }
    }
}

/// Shared glass card chrome: corner brackets, body, action row.
#[component]
fn SpotlightCard(actions: Vec<SpotlightAction>, children: Element) -> Element {
    rsx! {
        div {
            // max-h + scrolling body keeps the action row on-screen;
            // pointer-events:auto re-enables the card over click-through wrappers.
            class: "relative shadow-2xl max-w-[440px] max-h-[85vh] flex flex-col",
            style: "background-color: rgba(20,26,36,0.92); backdrop-filter: blur(10px); \
                    border: 1px solid rgba(212,168,87,0.55); border-radius: 2px; pointer-events: auto;",
            {corner_brackets()}
            div {
                // overflow-y-auto alone forces x from `visible` to `auto` (CSS
                // spec) → stray horizontal scrollbars; clip x instead.
                class: "p-5 text-sm text-cream/90 leading-relaxed overflow-y-auto overflow-x-hidden min-h-0",
                {children}
            }
            if !actions.is_empty() {
                div {
                    class: "flex flex-wrap items-center justify-end gap-2 px-5 pb-4",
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
    let cb = action.on_click;
    rsx! {
        button {
            r#type: "button",
            class: "{base} {variant}",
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

/// Inline `left/top` pinning the card right of the target, 12px gap.
fn card_position_style(g: &Geom, pad: f64) -> String {
    format!("left:{}px; top:{}px;", g.x + g.w + 12.0 + pad, g.y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floating_kinds_lay_out_the_wrapper_and_pad_only_corners() {
        let base = "fixed inset-0 z-[60] flex";
        for (kind, layout) in [
            (SpotlightKind::Modal, "items-center justify-center\""),
            (SpotlightKind::Corner, "items-end justify-end p-6\""),
        ] {
            let props = SpotlightProps {
                kind,
                backdrop: Backdrop::None,
                dismiss: DismissMode::Required,
                on_dismiss: None,
                actions: Vec::new(),
                children: VNode::empty(),
            };
            // Never settle past `rebuild_in_place`: effects touch `web_sys`.
            let mut dom = VirtualDom::new_with_props(Spotlight, props);
            dom.rebuild_in_place();
            let html = dioxus_ssr::render(&dom);
            assert!(html.contains(&format!("class=\"{base} {layout}")), "{html}");
        }
    }

    #[test]
    fn hole_bounds_clamp_to_the_viewport_without_negative_edges() {
        // (x, y, w, h, pad) -> (left, top, right, bottom) in a 1000x800 viewport.
        let cases = [
            (
                (100.0, 200.0, 50.0, 40.0, 0.0),
                (100.0, 200.0, 150.0, 240.0),
            ),
            // Off screen left, right and above: collapses to the edge.
            ((-300.0, 200.0, 50.0, 40.0, 0.0), (0.0, 200.0, 0.0, 240.0)),
            (
                (1200.0, 200.0, 50.0, 40.0, 0.0),
                (1000.0, 200.0, 1000.0, 240.0),
            ),
            ((100.0, -300.0, 50.0, 40.0, 0.0), (100.0, 0.0, 150.0, 0.0)),
            (
                (-50.0, -50.0, 2000.0, 2000.0, 0.0),
                (0.0, 0.0, 1000.0, 800.0),
            ),
            ((500.0, 400.0, 0.0, 0.0, 0.0), (500.0, 400.0, 500.0, 400.0)),
            // Ring and dim rects pad before clamping; off screen stays zero area.
            ((100.0, 200.0, 50.0, 40.0, 8.0), (92.0, 192.0, 158.0, 248.0)),
            ((-300.0, 200.0, 50.0, 40.0, 8.0), (0.0, 192.0, 0.0, 248.0)),
            ((100.0, -300.0, 50.0, 40.0, 8.0), (92.0, 0.0, 158.0, 0.0)),
        ];
        for ((x, y, w, h, pad), (left, top, right, bottom)) in cases {
            let g = Geom {
                x,
                y,
                w,
                h,
                vw: 1000.0,
                vh: 800.0,
            };
            let b = hole_bounds(&padded_geom(&g, pad));
            let want = HoleBounds {
                left,
                top,
                right,
                bottom,
            };
            assert_eq!(b, want, "{x} {y} {w} {h} {pad}");
            assert!(0.0 <= b.left && b.left <= b.right && b.right <= g.vw);
            assert!(0.0 <= b.top && b.top <= b.bottom && b.bottom <= g.vh);
        }
    }
}
