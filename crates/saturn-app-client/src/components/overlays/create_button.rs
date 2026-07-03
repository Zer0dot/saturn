//! Floating + button that initiates agent placement: sets
//! `UiState.creating_node = Some("agent")`, putting the canvas into
//! ghost-preview mode (next mousedown on the SVG places the agent). Anchored
//! top-left, slides in lockstep with the NodesPanel via `left` — not
//! `transform`, which renders a bright 1px edge fringe on this
//! backdrop-blurred button.

use dioxus::prelude::*;

use super::nodes_panel::{slide_left_px, PANEL_INSET_PX, PANEL_WIDTH_PX};
use crate::models::{
    resolve_create_agent, CreateAgentOutcome, ProviderKeysState, ToastKind, ToastState, UiState,
};

const BTN_SIZE_PX: i32 = 32;
// Gap between panel and button; matches the inset to keep them in lockstep.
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

    // Open: right of the panel; closed: at the inset. Shares the panel's
    // `slide_left_px` so both travel the same distance as one unit.
    let left_px = slide_left_px(PANEL_INSET_PX + PANEL_WIDTH_PX + GAP_PX, panel_open);

    // Gold highlight signals placement mode armed; idle is a muted ghost button.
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
                // `loaded` is set on every bootstrap outcome; `!loaded` only
                // opens the gate during the initial fetch — after that, fail closed.
                let has_keys = !pk.loaded || pk.summary.any_set();
                drop(pk);
                let ui_r = ui.read();
                let modal_already_open = ui_r.settings_modal_open;
                let placing = ui_r.creating_node.is_some();
                drop(ui_r);
                match resolve_create_agent(has_keys, modal_already_open, placing) {
                    CreateAgentOutcome::OpenByokGate { toast } => {
                        let mut ui_w = ui.write();
                        // Cancel armed placement — until BYOK, a lingering
                        // `creating_node = Some` keeps ghost-preview mode behind the modal.
                        ui_w.creating_node = None;
                        ui_w.settings_modal_open = true;
                        drop(ui_w);
                        if toast {
                            toasts.write().push(
                                ToastKind::Info,
                                "Add an LLM API key to spawn agents".to_string(),
                            );
                        }
                    }
                    CreateAgentOutcome::CancelPlacement => ui.write().creating_node = None,
                    CreateAgentOutcome::ArmPlacement => {
                        let mut ui_w = ui.write();
                        ui_w.restoring_agent = None;
                        ui_w.creating_node = Some("agent");
                    }
                }
            },
            // Inline plus glyph — keeps a single tight visual unit, no SVG icon weight.
            span {
                class: "text-[18px] leading-none",
                style: "font-weight: 300;",
                "+"
            }
            // Mono-caps label reads as an action, not a bare icon; inherits the
            // button's color (cream idle, gold armed) — no per-state text swap.
            span {
                class: "font-mono text-[12px] font-bold leading-none",
                style: "letter-spacing: 0.18em;",
                "CREATE"
            }
        }
    }
}
