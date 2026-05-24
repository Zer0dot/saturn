//! Floating + button that initiates agent placement. Sets
//! `UiState.creating_node = Some("agent")`, switching the canvas into
//! ghost-preview mode — the next mousedown on the SVG places the agent at
//! that world coordinate (see `canvas.rs::onmouseup`).
//!
//! Layout: anchored top-left. When the NodesPanel is open, slides right past
//! it (panel width + 8px gap) so the two never overlap.

use dioxus::prelude::*;

use crate::models::UiState;
use super::nodes_panel::PANEL_WIDTH_PX;

const BTN_SIZE_PX: i32 = 32;
const GAP_PX: i32 = 8;

#[component]
pub fn CreateButton() -> Element {
    let mut ui = use_context::<Signal<UiState>>();

    let ui_r = ui.read();
    let panel_open = ui_r.sidebar_open;
    let placing = ui_r.creating_node.is_some();
    drop(ui_r);

    let left_px = if panel_open {
        16 + PANEL_WIDTH_PX + GAP_PX
    } else {
        16
    };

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
            r#type: "button",
            class: "absolute pointer-events-auto flex items-center justify-center transition-all",
            style: "top: 16px; left: {left_px}px; width: {BTN_SIZE_PX}px; height: {BTN_SIZE_PX}px; \
                    background-color: rgba(20,26,36,0.72); backdrop-filter: blur(8px); \
                    border: 1px solid {border_color}; border-radius: 2px; \
                    color: {text_color}; transition-property: left, color, border-color; \
                    transition-duration: 180ms; transition-timing-function: cubic-bezier(0.4, 0, 0.2, 1);",
            title: "{tooltip}",
            aria_label: "{label}",
            onclick: move |_| {
                let mut ui_w = ui.write();
                if ui_w.creating_node.is_some() {
                    ui_w.creating_node = None;
                } else {
                    ui_w.creating_node = Some("agent");
                }
            },
            // Inline plus glyph — keeps a single tight visual unit, no SVG icon weight.
            span {
                class: "text-[18px] leading-none",
                style: "font-weight: 300;",
                "+"
            }
        }
    }
}
