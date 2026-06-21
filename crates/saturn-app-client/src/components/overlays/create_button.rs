//! Floating + button that initiates agent placement. Sets
//! `UiState.creating_node = Some("agent")`, switching the canvas into
//! ghost-preview mode — the next mousedown on the SVG places the agent at
//! that world coordinate (see `canvas.rs::onmouseup`).
//!
//! Layout: anchored top-left. Slides between the inset (closed) and just
//! right of the NodesPanel (open) by animating `left`, over the same distance
//! and timing as the panel's slide, so the two move as a single unit rather
//! than the button sliding while the panel pops. Animated via `left` and not
//! `transform`: a composited transform on this small backdrop-blurred button
//! renders a bright 1px edge fringe.

use dioxus::prelude::*;

use super::nodes_panel::{slide_left_px, PANEL_INSET_PX, PANEL_WIDTH_PX};
use crate::models::{ProviderKeysState, ToastKind, ToastState, UiState};

const BTN_SIZE_PX: i32 = 32;
// Gap between the open panel and the button. Equal to the top-left inset so
// the button's open travel matches the panel's, keeping them in lockstep.
const GAP_PX: i32 = 16;

#[component]
pub fn CreateButton() -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let provider_keys = use_context::<Signal<ProviderKeysState>>();
    let mut toasts = use_context::<Signal<ToastState>>();

    let ui_r = ui.read();
    let panel_open = ui_r.sidebar_open;
    let placing = ui_r.creating_node.is_some();
    drop(ui_r);

    // Open: just right of the panel; closed: back at the inset. Shares the
    // panel's `slide_left_px` so both travel the same distance and slide as one
    // unit (the closed value lands exactly at the inset).
    let left_px = slide_left_px(PANEL_INSET_PX + PANEL_WIDTH_PX + GAP_PX, panel_open);

    // Highlight gold when in placement mode so the user can tell the click
    // armed the canvas; idle is muted ghost button.
    let (border_color, text_color) = if placing {
        ("var(--border-hot)", "var(--gold)")
    } else {
        ("var(--border)", "var(--cream)")
    };

    let label = if placing {
        "Cancel agent placement"
    } else {
        "Create new agent"
    };
    let tooltip = if placing {
        "Click on the canvas to place the agent (Esc to cancel)"
    } else {
        "Create new agent"
    };

    rsx! {
        button {
            // Anchor target for the onboarding tutorial's "this + is yours" step.
            id: "tutorial-create-button",
            r#type: "button",
            class: "absolute pointer-events-auto cursor-pointer flex items-center justify-center gap-1.5 px-2.5 saturn-row-hover",
            style: "top: 16px; left: {left_px}px; height: {BTN_SIZE_PX}px; \
                    background-color: rgba(20,26,36,0.72); backdrop-filter: blur(8px); \
                    border: 1px solid {border_color}; border-radius: 2px; \
                    color: {text_color}; transition-property: left, color, border-color; \
                    transition-duration: 200ms; transition-timing-function: cubic-bezier(0.4, 0, 0.2, 1);",
            title: "{tooltip}",
            aria_label: "{label}",
            onclick: move |_| {
                let pk = provider_keys.read();
                // Gate spawn on BYOK — if no keys are configured the agent
                // would error on first dispatch. Funnel users into the
                // settings modal instead so they BYOK first. The `loaded`
                // flag is set to true on every bootstrap outcome (success
                // OR error), so `!loaded` only blocks the gate during the
                // in-flight initial fetch window — after that we fail
                // closed on missing keys.
                let has_keys = !pk.loaded || pk.summary.any_set();
                drop(pk);
                if !has_keys {
                    let modal_already_open = ui.read().settings_modal_open;
                    let mut ui_w = ui.write();
                    // Cancel an armed placement — the user can't actually
                    // place anything until they BYOK, and leaving
                    // `creating_node = Some` set means the canvas stays in
                    // ghost-preview mode behind the modal.
                    ui_w.creating_node = None;
                    ui_w.settings_modal_open = true;
                    drop(ui_w);
                    if !modal_already_open {
                        toasts.write().push(
                            ToastKind::Info,
                            "Add an LLM API key to spawn agents".to_string(),
                        );
                    }
                    return;
                }
                let mut ui_w = ui.write();
                if ui_w.creating_node.is_some() {
                    ui_w.creating_node = None;
                } else {
                    // Arming a fresh placement cancels any armed restore — the
                    // two share the canvas's next-click and are mutually
                    // exclusive.
                    ui_w.restoring_agent = None;
                    ui_w.creating_node = Some("agent");
                }
            },
            // Inline plus glyph — keeps a single tight visual unit, no SVG icon weight.
            span {
                class: "text-[18px] leading-none",
                style: "font-weight: 300;",
                "+"
            }
            // Mono-caps label in the topbar voice so users read the button as an
            // action, not a bare icon. Inherits the button's color (cream idle,
            // gold armed) — no per-state text swap.
            span {
                class: "font-mono text-[12px] font-bold leading-none",
                style: "letter-spacing: 0.18em;",
                "CREATE"
            }
        }
    }
}
