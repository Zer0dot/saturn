//! Create button: arms agent placement for the next canvas click and slides
//! with the NodesPanel via `left`.

use dioxus::prelude::*;

use super::nodes_panel::{slide_left_px, PANEL_INSET_PX, PANEL_WIDTH_PX};
use crate::models::{
    can_spawn_agents, resolve_create_agent, CreateAgentOutcome, ModelsState, ProviderKeysState,
    ToastKind, ToastState, UiState,
};

const BTN_SIZE_PX: i32 = 32;
const GAP_PX: i32 = 16;

#[component]
pub fn CreateButton() -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let provider_keys = use_context::<Signal<ProviderKeysState>>();
    let models = use_context::<Signal<ModelsState>>();
    let mut toasts = use_context::<Signal<ToastState>>();

    let ui_r = ui.read();
    let panel_open = ui_r.sidebar_open;
    let placing = ui_r.creating_node.is_some();
    drop(ui_r);

    let left_px = slide_left_px(PANEL_INSET_PX + PANEL_WIDTH_PX + GAP_PX, panel_open);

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
            // Tutorial anchor.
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
                // Fails open while the bootstrap fetches are still in flight.
                let has_keys = can_spawn_agents(&provider_keys.read(), &models.read());
                let ui_r = ui.read();
                let modal_already_open = ui_r.settings_modal_open;
                let placing = ui_r.creating_node.is_some();
                drop(ui_r);
                match resolve_create_agent(has_keys, modal_already_open, placing) {
                    CreateAgentOutcome::OpenByokGate { toast } => {
                        let mut ui_w = ui.write();
                        // No ghost-preview placement behind the BYOK modal.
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
            span {
                class: "text-[18px] leading-none",
                style: "font-weight: 300;",
                "+"
            }
            span {
                class: "font-mono text-[12px] font-bold leading-none",
                style: "letter-spacing: 0.18em;",
                "CREATE"
            }
        }
    }
}
