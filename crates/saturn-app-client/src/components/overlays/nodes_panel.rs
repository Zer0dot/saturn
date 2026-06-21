//! Floating glass panel listing every live (non-fork) agent. Replaces the
//! legacy left sidebar. Click a row to select; click the already-selected row
//! to pan the camera to it. Toggled by `N`. Uses the existing
//! `UiState.sidebar_open` field as its visibility flag (semantically reused).
//!
//! A footer toggle reveals terminated agents (fetched on demand via
//! `GET /agents?status=terminated`). Each terminated row offers a "Restore"
//! action that arms restore-placement: the canvas's next click drops the
//! revived agent at that coordinate (see `canvas.rs::onmouseup`).
//!
//! Status dot color comes from `helpers::color::node_fill` so it matches the
//! canvas node. Status pill is mono-caps, Saturn-tinted.

use dioxus::prelude::*;

use crate::helpers::camera_anim::animate_camera_to;
use crate::helpers::color::node_fill;
use crate::models::{
    AgentNode, AgentStatus, Camera, GraphState, NodePositions, RestoreDraft, ToastKind, ToastState,
    UiState,
};
use crate::net::api::{fetch_terminated_agents, TerminatedAgent};

pub const PANEL_WIDTH_PX: i32 = 240;
/// Top-left inset shared by the panel and the CreateButton.
pub const PANEL_INSET_PX: i32 = 16;

/// `left` px for the left-anchored slide unit (NodesPanel + CreateButton):
/// the element's open position, shifted one inset+width left when closed (which
/// parks the panel fully off the left edge and the button back at the inset).
/// Both animate `left` over this shared distance so they move as one unit — and
/// on the same layout pipeline, so they can't desync. (`left`, not `transform`:
/// a composited transform on a `backdrop-filter` element renders a bright edge
/// fringe — visible on the small button and at the panel's leading edge.)
pub fn slide_left_px(open_left_px: i32, open: bool) -> i32 {
    if open {
        open_left_px
    } else {
        open_left_px - (PANEL_INSET_PX + PANEL_WIDTH_PX)
    }
}

/// Filter + sort the API's terminated-agent list down to the rows the panel
/// offers a Restore action for: persistent agents (ephemeral forks are not
/// revivable) that aren't already live in the graph (drops a just-restored
/// agent without a refetch). Sorted case-insensitively by title to match the
/// live list's ordering.
fn restorable_terminated(
    fetched: Vec<TerminatedAgent>,
    live_ids: &std::collections::HashSet<String>,
) -> Vec<TerminatedAgent> {
    let mut v: Vec<TerminatedAgent> = fetched
        .into_iter()
        .filter(|t| t.ephemeral_parent_id.is_none() && !live_ids.contains(&t.id))
        .collect();
    v.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
    v
}

#[component]
pub fn NodesPanel() -> Element {
    let ui = use_context::<Signal<UiState>>();
    let graph = use_context::<Signal<GraphState>>();

    // Hooks first — they must run unconditionally, before the closed-panel
    // early return.
    let mut show_terminated = use_signal(|| false);
    let terminated_res = use_resource(move || async move {
        if show_terminated() {
            fetch_terminated_agents().await.unwrap_or_default()
        } else {
            Vec::new()
        }
    });

    let ui_r = ui.read();
    let open = ui_r.sidebar_open;
    let selected_id = ui_r.selected_node.clone();
    drop(ui_r);

    let g = graph.read();
    // Live section: persistent, non-terminated agents only. Terminated agents
    // live in the collapsible section below (sourced from the API list so
    // agents that died before this session show up too).
    let mut agents: Vec<AgentNode> = g
        .nodes
        .values()
        .filter(|n| !n.is_ephemeral() && n.status != AgentStatus::Terminated)
        .cloned()
        .collect();
    // Ids that are currently live in the graph — used to drop just-restored
    // agents from the terminated list without a refetch.
    let live_ids: std::collections::HashSet<String> = g
        .nodes
        .values()
        .filter(|n| n.status != AgentStatus::Terminated)
        .map(|n| n.id.clone())
        .collect();
    drop(g);
    agents.sort_by(|a, b| {
        let at = if a.title.is_empty() { &a.id } else { &a.title };
        let bt = if b.title.is_empty() { &b.id } else { &b.title };
        at.to_lowercase().cmp(&bt.to_lowercase())
    });
    let count = agents.len();

    // Restorable terminated agents: persistent (non-fork) and not already
    // brought back live this session.
    let terminated =
        restorable_terminated(terminated_res.read().clone().unwrap_or_default(), &live_ids);
    let terminated_count = terminated.len();
    let show_term = show_terminated();

    // Slide in from the left, parked off-screen when closed. Always-mounted so
    // the `left` transition fires both ways (a class/keyframe toggle would only
    // animate on fresh insertion). Same distance + 200ms timing as CreateButton
    // and on the same layout pipeline, so the two move as a single unit. `left`
    // (not `transform`) because a composited transform on this `backdrop-filter`
    // panel renders a bright fringe at its leading edge.
    let left_px = slide_left_px(PANEL_INSET_PX, open);
    let pointer_events = if open { "auto" } else { "none" };

    rsx! {
        div {
            class: "absolute flex flex-col",
            style: "top: 16px; left: {left_px}px; width: {PANEL_WIDTH_PX}px; max-height: 60vh; \
                    transition: left 200ms cubic-bezier(0.4, 0, 0.2, 1); \
                    pointer-events: {pointer_events}; \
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
                    "AGENTS"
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

                if show_term {
                    // Terminated subsection header.
                    div {
                        class: "flex items-center gap-2 px-3 py-1.5 mt-1",
                        style: "letter-spacing: 0.22em; border-top: 1px solid var(--border); \
                                border-bottom: 1px solid var(--border);",
                        span {
                            class: "font-mono text-[9px] text-mute",
                            "TERMINATED"
                        }
                        span {
                            class: "font-mono text-[9px] text-mute ml-auto",
                            "{terminated_count}"
                        }
                    }
                    if terminated_count == 0 {
                        div {
                            class: "px-3 py-4 text-center text-mute text-[11px]",
                            "No terminated agents"
                        }
                    }
                    for agent in terminated {
                        TerminatedRow { key: "{agent.id}", agent: agent.clone() }
                    }
                }
            }

            // Footer toggle — reveal/hide the terminated section. Fetches lazily
            // (the use_resource only hits the API while `show_terminated` is on).
            button {
                r#type: "button",
                class: "flex items-center gap-2 px-3 py-2 flex-shrink-0 cursor-pointer w-full text-left appearance-none saturn-row-hover",
                style: "letter-spacing: 0.16em; border-top: 1px solid var(--border);",
                aria_label: if show_term { "Hide terminated agents" } else { "Show terminated agents" },
                onclick: move |_| {
                    let v = show_terminated();
                    show_terminated.set(!v);
                },
                span {
                    class: "font-mono text-[10px] text-mute",
                    if show_term { "− terminated" } else { "+ terminated" }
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

/// A terminated agent row. Clicking it reveals an inline "Restore" button;
/// clicking Restore arms restore-placement (the canvas's next click drops the
/// revived agent) and dismisses the panel-side menu.
#[component]
fn TerminatedRow(agent: TerminatedAgent) -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut menu_open = use_signal(|| false);

    let title = if agent.title.is_empty() {
        agent.id[..8.min(agent.id.len())].to_string()
    } else {
        agent.title.clone()
    };

    let draft = RestoreDraft {
        id: agent.id.clone(),
        title: agent.title.clone(),
        role: agent.role.clone(),
    };
    let place_title = title.clone();
    let aria = format!("Terminated agent {title}");

    rsx! {
        div {
            class: "flex items-center gap-2 pr-3 w-full",
            style: "opacity: 0.7;",
            // Whole-row toggle: dot + title fill the row, so clicking anywhere
            // (not just the label) reveals the inline Restore action.
            button {
                r#type: "button",
                class: "flex items-center gap-2 flex-1 min-w-0 px-3 py-2 text-left appearance-none cursor-pointer bg-transparent saturn-row-hover",
                aria_label: "{aria}",
                onclick: move |_| {
                    let v = menu_open();
                    menu_open.set(!v);
                },
                span {
                    class: "w-2 h-2 rounded-full flex-shrink-0",
                    style: "background-color: var(--mute);",
                }
                span {
                    class: "text-[12px] text-cream truncate flex-1 min-w-0",
                    "{title}"
                }
            }
            if menu_open() {
                button {
                    r#type: "button",
                    class: "font-mono text-[9px] px-1.5 py-px border rounded-sm flex-shrink-0 cursor-pointer appearance-none saturn-row-hover",
                    style: "color: var(--gold); border-color: var(--border-hot); letter-spacing: 0.12em;",
                    aria_label: "Restore agent {title}",
                    onclick: move |_| {
                        menu_open.set(false);
                        let mut ui_w = ui.write();
                        // Restore + create placement are mutually exclusive —
                        // arming one cancels the other.
                        ui_w.creating_node = None;
                        ui_w.restoring_agent = Some(draft.clone());
                        drop(ui_w);
                        toasts.write().push(
                            ToastKind::Info,
                            format!("Click on the canvas to place {place_title}"),
                        );
                    },
                    "↺ RESTORE"
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn term(id: &str, title: &str, ephemeral_parent: Option<&str>) -> TerminatedAgent {
        TerminatedAgent {
            id: id.to_string(),
            title: title.to_string(),
            role: None,
            ephemeral_parent_id: ephemeral_parent.map(str::to_string),
        }
    }

    #[test]
    fn slide_travels_one_inset_plus_width_for_any_base() {
        let dist = PANEL_INSET_PX + PANEL_WIDTH_PX;
        // Open = base; closed = base - dist. Constant travel for any base is
        // what keeps the panel and button in lockstep (one unit).
        for base in [PANEL_INSET_PX, PANEL_INSET_PX + PANEL_WIDTH_PX + 16, 999] {
            assert_eq!(slide_left_px(base, true), base);
            assert_eq!(slide_left_px(base, false), base - dist);
        }
        // Panel (base = inset) parks fully off-screen: right edge ≤ 0 when closed.
        assert!(slide_left_px(PANEL_INSET_PX, false) + PANEL_WIDTH_PX <= 0);
    }

    #[test]
    fn drops_ephemeral_forks() {
        let fetched = vec![term("a", "Alice", None), term("f", "fork", Some("a"))];
        let out = restorable_terminated(fetched, &HashSet::new());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, "a");
    }

    #[test]
    fn drops_already_live_agents() {
        // A just-restored agent is live in the graph again — it must fall out of
        // the terminated list without a refetch.
        let fetched = vec![term("a", "Alice", None), term("b", "Bob", None)];
        let live: HashSet<String> = ["a".to_string()].into_iter().collect();
        let out = restorable_terminated(fetched, &live);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, "b");
    }

    #[test]
    fn sorts_case_insensitively_by_title() {
        let fetched = vec![term("1", "zebra", None), term("2", "Apple", None)];
        let out = restorable_terminated(fetched, &HashSet::new());
        assert_eq!(out[0].title, "Apple");
        assert_eq!(out[1].title, "zebra");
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
