//! Dev-only gallery for the `Spotlight` primitive. Mounted by `main.rs` when
//! the URL carries `?spotlight_demo=1`. Renders a fixed control strip plus the
//! currently-selected spotlight variant over the live UI, so variations can be
//! eyeballed against real chrome (toolbar, canvas, panels) with no Saturn data.

use dioxus::prelude::*;

use super::spotlight::{
    Anchor, Backdrop, Corner, DismissMode, Spotlight, SpotlightAction, SpotlightKind,
};

/// True when `?spotlight_demo=1` is present in the URL.
pub fn demo_enabled() -> bool {
    web_sys::window()
        .and_then(|w| w.location().search().ok())
        .and_then(|s| web_sys::UrlSearchParams::new_with_str(&s).ok())
        .and_then(|p| p.get("spotlight_demo"))
        .as_deref()
        == Some("1")
}

#[derive(Clone, Copy, PartialEq)]
enum Variant {
    None,
    ModalDim,
    ModalRequired,
    ModalXOnly,
    ModalNoBackdrop,
    AnchorBelow,
    AnchorAbove,
    AnchorLeft,
    AnchorRight,
    AnchorRightTop,
    CornerTL,
    CornerTR,
    CornerBL,
    CornerBR,
}

#[component]
pub fn SpotlightDemo() -> Element {
    let mut variant = use_signal(|| Variant::None);
    let close = use_callback(move |_| variant.set(Variant::None));

    rsx! {
        // Control strip — always on top of everything (z above the spotlight).
        div {
            class: "fixed bottom-4 left-1/2 -translate-x-1/2 z-[70] flex flex-wrap items-center gap-2 \
                    px-3 py-2 shadow-2xl",
            style: "background-color: rgba(20,26,36,0.95); backdrop-filter: blur(8px); \
                    border: 1px solid rgba(212,168,87,0.55); border-radius: 2px; max-width: 92vw;",
            span {
                class: "font-mono text-[10px] text-gold mr-1",
                style: "letter-spacing: 0.18em;",
                "SPOTLIGHT DEMO"
            }
            DemoButton { label: "Modal · dim", on_click: move |_| variant.set(Variant::ModalDim) }
            DemoButton { label: "Modal · required", on_click: move |_| variant.set(Variant::ModalRequired) }
            DemoButton { label: "Modal · ✕ only", on_click: move |_| variant.set(Variant::ModalXOnly) }
            DemoButton { label: "Modal · no backdrop", on_click: move |_| variant.set(Variant::ModalNoBackdrop) }
            DemoButton { label: "Anchor · below", on_click: move |_| variant.set(Variant::AnchorBelow) }
            DemoButton { label: "Anchor · above", on_click: move |_| variant.set(Variant::AnchorAbove) }
            DemoButton { label: "Anchor · left", on_click: move |_| variant.set(Variant::AnchorLeft) }
            DemoButton { label: "Anchor · right", on_click: move |_| variant.set(Variant::AnchorRight) }
            DemoButton { label: "Anchor · right-top", on_click: move |_| variant.set(Variant::AnchorRightTop) }
            DemoButton { label: "Corner · TL", on_click: move |_| variant.set(Variant::CornerTL) }
            DemoButton { label: "Corner · TR", on_click: move |_| variant.set(Variant::CornerTR) }
            DemoButton { label: "Corner · BL", on_click: move |_| variant.set(Variant::CornerBL) }
            DemoButton { label: "Corner · BR", on_click: move |_| variant.set(Variant::CornerBR) }
            DemoButton { label: "Clear", on_click: move |_| variant.set(Variant::None) }
        }

        match variant() {
            Variant::None => rsx! {},
            Variant::ModalDim => rsx! {
                Spotlight {
                    kind: SpotlightKind::Modal,
                    backdrop: Backdrop::Dim { intensity: 0.7 },
                    dismiss: DismissMode::Both,
                    on_dismiss: close,
                    actions: vec![
                        SpotlightAction::ghost("Skip", close),
                        SpotlightAction::primary("Show me \u{2192}", close),
                    ],
                    DemoBody {
                        title: "Modal · dim backdrop",
                        body: "Centered card over a 70% dim. Esc or ✕ dismisses; primary + ghost actions.",
                    }
                }
            },
            Variant::ModalRequired => rsx! {
                Spotlight {
                    kind: SpotlightKind::Modal,
                    backdrop: Backdrop::Dim { intensity: 0.85 },
                    dismiss: DismissMode::Required,
                    on_dismiss: close,
                    actions: vec![
                        SpotlightAction::secondary("Save", close).disabled(true),
                        SpotlightAction::primary("Continue", close),
                    ],
                    DemoBody {
                        title: "Modal · required action",
                        body: "No ✕, Esc does nothing — the only way out is an action. Note the disabled Save (the input-gated shape).",
                    }
                }
            },
            Variant::ModalXOnly => rsx! {
                Spotlight {
                    kind: SpotlightKind::Modal,
                    backdrop: Backdrop::Dim { intensity: 0.7 },
                    dismiss: DismissMode::XButton,
                    on_dismiss: close,
                    actions: vec![],
                    DemoBody {
                        title: "Modal · ✕ only",
                        body: "Dismissible only via the top-right ✕ — Esc is inert. No action buttons.",
                    }
                }
            },
            Variant::ModalNoBackdrop => rsx! {
                Spotlight {
                    kind: SpotlightKind::Modal,
                    backdrop: Backdrop::None,
                    dismiss: DismissMode::EscOnly,
                    on_dismiss: close,
                    actions: vec![SpotlightAction::secondary("Got it", close)],
                    DemoBody {
                        title: "Modal · no backdrop, Esc-only",
                        body: "Floats over the live UI with nothing dimmed; Esc or the button dismisses, no ✕. The welcome + outro shape.",
                    }
                }
            },
            Variant::AnchorBelow => rsx! { AnchorDemo { anchor: Anchor::Below, on_dismiss: close } },
            Variant::AnchorAbove => rsx! { AnchorDemo { anchor: Anchor::Above, on_dismiss: close } },
            Variant::AnchorLeft => rsx! { AnchorDemo { anchor: Anchor::Left, on_dismiss: close } },
            Variant::AnchorRight => rsx! { AnchorDemo { anchor: Anchor::Right, on_dismiss: close } },
            Variant::AnchorRightTop => rsx! { AnchorDemo { anchor: Anchor::RightTop, on_dismiss: close } },
            Variant::CornerTL => rsx! { CornerDemo { corner: Corner::TopLeft, on_dismiss: close } },
            Variant::CornerTR => rsx! { CornerDemo { corner: Corner::TopRight, on_dismiss: close } },
            Variant::CornerBL => rsx! { CornerDemo { corner: Corner::BottomLeft, on_dismiss: close } },
            Variant::CornerBR => rsx! { CornerDemo { corner: Corner::BottomRight, on_dismiss: close } },
        }

        // A visible marker the anchored variants target. Sits mid-screen so it
        // is always present regardless of toolbar/panel state.
        div {
            id: "spotlight-demo-anchor",
            class: "fixed top-1/2 left-1/2 -translate-x-1/2 -translate-y-1/2 z-[55] \
                    flex items-center justify-center font-mono text-[10px] text-gold pointer-events-none",
            style: "width: 120px; height: 48px; border: 1px dashed rgba(212,168,87,0.7); border-radius: 2px;",
            "ANCHOR TARGET"
        }
    }
}

#[component]
fn AnchorDemo(anchor: Anchor, on_dismiss: Callback<()>) -> Element {
    let side = match anchor {
        Anchor::Above => "above",
        Anchor::Below => "below",
        Anchor::Left => "left",
        Anchor::Right => "right",
        Anchor::RightTop => "right-top",
    };
    rsx! {
        Spotlight {
            kind: SpotlightKind::Anchored {
                target_dom_id: "spotlight-demo-anchor".to_string(),
                anchor,
                pad: 6.0,
            },
            backdrop: Backdrop::Dim { intensity: 0.6 },
            dismiss: DismissMode::Both,
            on_dismiss,
            actions: vec![SpotlightAction::primary("Next \u{2192}", on_dismiss)],
            DemoBody {
                title: "Anchored · card pinned to a side",
                body: "Hole cut around the marked target; card floats to the chosen side. The hole stays interactive — pan/zoom and it tracks.",
            }
            // Side echoed so the four anchor variants are distinguishable at a glance.
            p { class: "mt-2 font-mono text-[10px] text-gold", "anchor: {side}" }
        }
    }
}

#[component]
fn CornerDemo(corner: Corner, on_dismiss: Callback<()>) -> Element {
    let where_ = match corner {
        Corner::TopLeft => "top-left",
        Corner::TopRight => "top-right",
        Corner::BottomLeft => "bottom-left",
        Corner::BottomRight => "bottom-right",
    };
    rsx! {
        Spotlight {
            kind: SpotlightKind::Corner { corner },
            backdrop: Backdrop::None,
            dismiss: DismissMode::Both,
            on_dismiss,
            actions: vec![SpotlightAction::primary("Next \u{2192}", on_dismiss)],
            DemoBody {
                title: "Corner · floating, no backdrop",
                body: "Card hugs a viewport corner with nothing dimmed — for 'watch' steps that must stay clear of the action.",
            }
            p { class: "mt-2 font-mono text-[10px] text-gold", "corner: {where_}" }
        }
    }
}

#[component]
fn DemoButton(label: &'static str, on_click: EventHandler<()>) -> Element {
    rsx! {
        button {
            r#type: "button",
            class: "px-2 py-1 rounded-sm font-mono text-[10px] text-cream \
                    border border-[var(--border)] hover:border-[var(--border-hot)] transition-colors",
            onclick: move |_| on_click.call(()),
            "{label}"
        }
    }
}

#[component]
fn DemoBody(title: &'static str, body: &'static str) -> Element {
    rsx! {
        div {
            h3 {
                class: "font-mono text-[11px] text-gold font-bold mb-2",
                style: "letter-spacing: 0.18em;",
                "{title}"
            }
            p { class: "text-cream/80", "{body}" }
        }
    }
}
