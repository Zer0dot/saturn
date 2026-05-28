//! Floating glass panel listing every live (non-fork) agent. Replaces the
//! legacy left sidebar. Click a row to select; click the already-selected row
//! to pan the camera to it. Toggled by `N`. Uses the existing
//! `UiState.sidebar_open` field as its visibility flag (semantically reused).
//!
//! Status dot color comes from `helpers::color::node_fill` so it matches the
//! canvas node. Status pill is mono-caps, Saturn-tinted.

use dioxus::prelude::*;

use crate::helpers::camera_anim::animate_camera_to;
use crate::helpers::color::node_fill;
use crate::models::{AgentNode, AgentStatus, Camera, GraphState, NodePositions, UiState};

pub const PANEL_WIDTH_PX: i32 = 240;

#[component]
pub fn NodesPanel() -> Element {
    let ui = use_context::<Signal<UiState>>();
    let graph = use_context::<Signal<GraphState>>();

    let ui_r = ui.read();
    let open = ui_r.sidebar_open;
    let selected_id = ui_r.selected_node.clone();
    drop(ui_r);

    if !open {
        return rsx! {};
    }

    let g = graph.read();
    let mut agents: Vec<AgentNode> = g
        .nodes
        .values()
        .filter(|n| !n.is_ephemeral())
        .cloned()
        .collect();
    drop(g);
    agents.sort_by(|a, b| {
        let at = if a.title.is_empty() { &a.id } else { &a.title };
        let bt = if b.title.is_empty() { &b.id } else { &b.title };
        at.to_lowercase().cmp(&bt.to_lowercase())
    });
    let count = agents.len();

    rsx! {
        div {
            class: "absolute pointer-events-auto flex flex-col",
            style: "top: 16px; left: 16px; width: {PANEL_WIDTH_PX}px; max-height: 60vh; \
                    background-color: rgba(20,26,36,0.72); backdrop-filter: blur(8px); \
                    border: 1px solid var(--border); border-radius: 2px;",
            span { class: "brk tl" }
            span { class: "brk tr" }
            span { class: "brk bl" }
            span { class: "brk br" }

            // Header — mono caps with gold tick, Saturn voice.
            div {
                class: "flex items-center gap-2 px-3 py-2 flex-shrink-0",
                style: "letter-spacing: 0.22em; border-bottom: 1px solid var(--border);",
                span {
                    class: "w-1.5 h-1.5 bg-gold",
                    style: "border-radius: 1px;",
                }
                span {
                    class: "font-mono text-[10px] text-mute",
                    "NODES"
                }
                span {
                    class: "font-mono text-[10px] text-cream ml-auto",
                    "{count}"
                }
            }

            // Row list. `min-h-0` lets the flex child shrink below content size
            // so the inner scroll container actually scrolls instead of pushing
            // the panel past max-height.
            div {
                class: "flex-1 min-h-0 overflow-y-auto",
                if count == 0 {
                    div {
                        class: "px-3 py-6 text-center text-mute text-[11px]",
                        "No agents yet"
                    }
                }
                for agent in agents {
                    NodeRow {
                        key: "{agent.id}",
                        agent: agent.clone(),
                        selected: selected_id.as_deref() == Some(agent.id.as_str()),
                    }
                }
            }
        }
    }
}

#[component]
fn NodeRow(agent: AgentNode, selected: bool) -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let positions = use_context::<Signal<NodePositions>>();

    let dot = node_fill(&agent.status);
    let title = if agent.title.is_empty() {
        agent.id[..8.min(agent.id.len())].to_string()
    } else {
        agent.title.clone()
    };

    // `<button>` gives us native Enter/Space activation + focus ring for free;
    // the reset classes strip the default UA appearance so it reads as a row.
    // Always provide explicit values for `border-left-color` + `background-
    // color` so Dioxus diffs the style attribute cleanly when the selected
    // flag flips — otherwise an empty style string fails to override the
    // previously-set inline values (Tailwind utility specificity loses to
    // any inline style, so `border-transparent` couldn't clear the gold).
    let base = "flex items-center gap-2 px-3 py-2 cursor-pointer border-l-2 transition-colors w-full text-left appearance-none";
    let row_class = if selected {
        base.to_string()
    } else {
        format!("{base} saturn-row-hover")
    };
    let row_style = if selected {
        "border-left-color: var(--gold); background-color: rgba(212,168,87,0.08);"
    } else {
        "border-left-color: transparent; background-color: transparent;"
    };

    let pill_text = match agent.status {
        AgentStatus::Idle => "IDLE",
        AgentStatus::Executing => "RUN",
        AgentStatus::Errored => "ERR",
        AgentStatus::Terminated => "DEAD",
    };
    let pill_style = match agent.status {
        AgentStatus::Idle => "color: var(--mute); border-color: var(--border);",
        AgentStatus::Executing => "color: var(--amber); border-color: rgba(232,154,60,0.4);",
        AgentStatus::Errored => "color: var(--hot); border-color: rgba(255,154,60,0.5);",
        AgentStatus::Terminated => "color: var(--mute); border-color: var(--border); opacity: 0.6;",
    };

    let id = agent.id.clone();
    let aria = format!("Select agent {title}");
    rsx! {
        button {
            r#type: "button",
            class: "{row_class}",
            style: "{row_style}",
            aria_label: "{aria}",
            onclick: move |_| {
                let ui_r = ui.read();
                let same = ui_r.selected_node.as_deref() == Some(id.as_str());
                let panel_open = ui_r.agent_panel_open;
                drop(ui_r);
                // Re-clicking the same row while the panel is already open
                // pans the camera to the agent; otherwise (different row, or
                // same row with panel closed) we just select + open the panel.
                if same && panel_open {
                    pan_to_agent(&mut ui, &positions, &id);
                } else {
                    let mut ui_w = ui.write();
                    ui_w.selected_node = Some(id.clone());
                    ui_w.agent_panel_open = true;
                }
            },
            span {
                class: "w-2 h-2 rounded-full flex-shrink-0",
                style: "background-color: {dot};",
            }
            span {
                class: "text-[12px] text-cream truncate flex-1 min-w-0",
                "{title}"
            }
            span {
                class: "font-mono text-[9px] px-1.5 py-px border rounded-sm flex-shrink-0",
                style: "{pill_style} letter-spacing: 0.12em;",
                "{pill_text}"
            }
        }
    }
}

fn pan_to_agent(ui: &mut Signal<UiState>, positions: &Signal<NodePositions>, id: &str) {
    let Some((nx, ny)) = positions.read().xy(id) else {
        return;
    };
    let (canvas_w, canvas_h) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id("canvas"))
        .map(|el| {
            let rect = el.get_bounding_client_rect();
            (rect.width(), rect.height())
        })
        .unwrap_or((1000.0, 700.0));
    let zoom = ui.read().camera.zoom;
    let target = Camera {
        x: canvas_w / 2.0 - nx * zoom,
        y: canvas_h / 2.0 - ny * zoom,
        zoom,
    };
    animate_camera_to(*ui, target, 350.0);
}
