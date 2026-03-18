mod config;
pub mod effect_card;
mod header;
mod history;
mod message_input;
mod message_list;

use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::helpers::dom;
use crate::helpers::dom::ListenerHandle;
use crate::models::{GraphState, InboxMessage, InboxStreamState, UiState};
use crate::net::api;
use config::ConfigView;
use header::CardHeader;
use history::HistoryView;
use message_input::MessageInput;
use message_list::MessageList;

const MIN_WIDTH: f64 = 280.0;
const MIN_HEIGHT: f64 = 200.0;
const DEFAULT_WIDTH: f64 = 320.0;
const DEFAULT_HEIGHT: f64 = 400.0;
const CARD_OFFSET_X: f64 = 30.0;
const CARD_OFFSET_Y: f64 = -100.0;

#[derive(Clone, Copy, PartialEq)]
enum Tab { Config, History, Inbox }

/// Agent card overlay, positioned relative to the given agent node.
#[component]
pub fn AgentCard(agent_id: String) -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let graph = use_context::<Signal<GraphState>>();

    // Don't show card for user node
    if agent_id == "user" {
        return rsx! {};
    }

    let node = match graph.read().nodes.get(&agent_id).cloned() {
        Some(n) => n,
        None => return rsx! {},
    };

    let ui_r = ui.read();
    let is_pinned = ui_r.pinned_cards.contains(&agent_id);
    let z_index = ui_r.card_z_indices.get(&agent_id).copied().unwrap_or(0);
    let (sx, sy) = ui_r.camera.world_to_screen(node.x, node.y);
    // Pinned cards use stored screen position; unpinned track their node
    let (card_left, card_top) = if let Some(&(px, py)) = ui_r.card_positions.get(&agent_id) {
        (px, py)
    } else {
        (sx + CARD_OFFSET_X, sy + CARD_OFFSET_Y)
    };
    drop(ui_r);

    // Card dimensions
    let mut card_width = use_signal(|| DEFAULT_WIDTH);
    let mut card_height = use_signal(|| DEFAULT_HEIGHT);
    let mut resizing = use_signal(|| false);

    // Card dragging (pinned cards only)
    let mut dragging_card = use_signal(|| false);
    // (mouse_start_x, mouse_start_y, card_start_x, card_start_y)
    let mut drag_start = use_signal(|| None::<(f64, f64, f64, f64)>);

    let is_local = agent_id.starts_with("local-");
    let default_tab = if is_local { Tab::Config } else { Tab::History };
    let mut active_tab = use_signal(move || default_tab);

    // Track current agent to detect switches (component is reused, not remounted)
    let mut current_agent = use_signal(String::new);
    let mut inbox_messages = use_signal(Vec::<InboxMessage>::new);
    let mut inbox_loaded = use_signal(|| false);
    let mut inbox_stream = use_context::<Signal<InboxStreamState>>();

    if *current_agent.read() != agent_id {
        current_agent.set(agent_id.clone());
        active_tab.set(default_tab);
        inbox_messages.set(Vec::new());
        inbox_loaded.set(false);
    }

    // Initial inbox fetch (once per agent)
    let _inbox_fetch = use_resource(move || {
        let id = current_agent.read().clone();
        async move {
            if id.is_empty() || inbox_loaded() {
                return;
            }
            match api::fetch_inbox(&id).await {
                Ok(mut msgs) => {
                    msgs.reverse(); // newest first
                    inbox_messages.set(msgs);
                    inbox_loaded.set(true);
                }
                Err(e) => {
                    web_sys::console::warn_1(&format!("fetch_inbox failed: {e}").into());
                }
            }
        }
    });

    // Drain SSE inbox buffer: new messages + processed markers
    let aid_inbox = agent_id.clone();
    use_effect(move || {
        let buf_new = inbox_stream.read().new_messages.clone();
        let buf_proc = inbox_stream.read().processed_ids.clone();
        if (buf_new.is_empty() && buf_proc.is_empty()) || !inbox_loaded() {
            return;
        }

        // New messages for this agent
        let current = inbox_messages.read().clone();
        let new_msgs: Vec<InboxMessage> = buf_new
            .iter()
            .filter(|(to, msg)| to == &aid_inbox && !current.iter().any(|m| m.id == msg.id))
            .map(|(_, msg)| msg.clone())
            .collect();

        if buf_new.iter().any(|(to, _)| to == &aid_inbox) {
            inbox_stream.write().new_messages.retain(|(to, _)| to != &aid_inbox);
        }

        if !new_msgs.is_empty() {
            let mut msgs = inbox_messages.write();
            for msg in new_msgs {
                msgs.insert(0, msg); // newest first
            }
        }

        // Processed messages for this agent
        let proc_ids: Vec<String> = buf_proc
            .iter()
            .filter(|(agent, _)| agent == &aid_inbox)
            .map(|(_, id)| id.clone())
            .collect();

        if buf_proc.iter().any(|(agent, _)| agent == &aid_inbox) {
            inbox_stream.write().processed_ids.retain(|(agent, _)| agent != &aid_inbox);
        }

        if !proc_ids.is_empty() {
            let mut msgs = inbox_messages.write();
            for msg in msgs.iter_mut() {
                if proc_ids.contains(&msg.id) {
                    msg.processed = true;
                }
            }
        }
    });

    let messages: Vec<InboxMessage> = inbox_messages.read().clone();

    let status = node.status.clone();

    let current_tab = active_tab();
    let config_active = current_tab == Tab::Config;
    let history_active = current_tab == Tab::History;
    let inbox_active = current_tab == Tab::Inbox;

    let tab_class = |active: bool| -> &'static str {
        if active {
            "flex-1 py-1.5 text-xs font-medium text-center text-white border-b-2 border-blue-500"
        } else {
            "flex-1 py-1.5 text-xs font-medium text-center text-gray-400 hover:text-gray-200 border-b-2 border-transparent cursor-pointer"
        }
    };

    let w = card_width();
    let h = card_height();

    // Unique DOM ID for this card's container (needed for resize)
    let card_container_id = format!("agent-card-{}", agent_id);
    let card_container_id_resize = card_container_id.clone();

    // Window-level mousemove/mouseup for resize + card dragging.
    // ListenerHandle RAII removes listeners on drop.
    let listener_handles: Rc<RefCell<Vec<ListenerHandle>>> =
        use_hook(|| Rc::new(RefCell::new(Vec::new())));
    let handles_effect = listener_handles.clone();
    let handles_drop = listener_handles.clone();

    // This effect runs once (no signal reads in body). Closures capture
    // signal handles which remain valid across renders. Clear + re-add
    // is defensive in case Dioxus ever re-runs the effect.
    use_effect(move || {
        handles_effect.borrow_mut().clear();

        let window: web_sys::EventTarget = web_sys::window().unwrap().into();
        let container_id = card_container_id_resize.clone();

        let mm_handle = dom::add_listener(&window, "mousemove", move |evt: web_sys::Event| {
            let evt: web_sys::MouseEvent = evt.dyn_into().unwrap();
            if resizing() {
                let window = web_sys::window().unwrap();
                let document = window.document().unwrap();
                if let Some(el) = document.get_element_by_id(&container_id) {
                    let rect = el.get_bounding_client_rect();
                    let new_w = (evt.client_x() as f64 - rect.left()).max(MIN_WIDTH);
                    let new_h = (evt.client_y() as f64 - rect.top()).max(MIN_HEIGHT);
                    card_width.set(new_w);
                    card_height.set(new_h);
                }
            } else if dragging_card() {
                if let Some((mx0, my0, cx0, cy0)) = drag_start() {
                    let dx = evt.client_x() as f64 - mx0;
                    let dy = evt.client_y() as f64 - my0;
                    ui.write().card_positions.insert(
                        current_agent.read().clone(),
                        (cx0 + dx, cy0 + dy),
                    );
                }
            }
        });

        let mut resizing_up = resizing;
        let mut dragging_up = dragging_card;
        let mu_handle = dom::add_listener(&window, "mouseup", move |_evt: web_sys::Event| {
            if resizing_up() {
                resizing_up.set(false);
            }
            if dragging_up() {
                dragging_up.set(false);
            }
        });

        handles_effect.borrow_mut().extend([mm_handle, mu_handle]);
    });

    use_drop(move || {
        handles_drop.borrow_mut().clear();
    });

    // Pin toggle handler
    let pin_agent_id = agent_id.clone();
    let on_pin_toggle = move |_| {
        let is_pinned = ui.read().pinned_cards.contains(&pin_agent_id);
        if is_pinned {
            // Unpin → remove stored position, becomes the active unpinned card
            let mut ui_w = ui.write();
            ui_w.pinned_cards.remove(&pin_agent_id);
            ui_w.card_positions.remove(&pin_agent_id);
            ui_w.selected_node = Some(pin_agent_id.clone());
        } else {
            // Pin → capture current screen position, detach from node
            // Read graph before acquiring ui write guard (different signals, but keeps ordering clean)
            let node_pos = graph.read().nodes.get(&pin_agent_id).map(|n| (n.x, n.y));
            let mut ui_w = ui.write();
            if let Some((nx, ny)) = node_pos {
                let (sx, sy) = ui_w.camera.world_to_screen(nx, ny);
                ui_w.card_positions.insert(pin_agent_id.clone(), (sx + CARD_OFFSET_X, sy + CARD_OFFSET_Y));
            }
            ui_w.pinned_cards.insert(pin_agent_id.clone());
            if ui_w.selected_node.as_deref() == Some(pin_agent_id.as_str()) {
                ui_w.selected_node = None;
            }
        }
    };

    // Drag start handler — called from header mousedown
    let drag_agent_id = agent_id.clone();
    let on_drag_start = move |coords: (f64, f64)| {
        let ui_r = ui.read();
        if let Some(&(cx, cy)) = ui_r.card_positions.get(&drag_agent_id) {
            drop(ui_r);
            drag_start.set(Some((coords.0, coords.1, cx, cy)));
            dragging_card.set(true);
        }
    };

    // Disable pointer events on cards while dragging a node or creating from sidebar,
    // so the SVG canvas continues receiving mousemove/mouseup uninterrupted.
    let ui_r = ui.read();
    let pass_through = ui_r.dragging_node.is_some() || ui_r.creating_node.is_some() || ui_r.connecting_from.is_some();
    drop(ui_r);
    let card_pointer = if pass_through { "none" } else { "auto" };

    let focus_agent_id = agent_id.clone();
    rsx! {
        div {
            class: "agent-card",
            style: "left: {card_left}px; top: {card_top}px; z-index: {z_index}; pointer-events: {card_pointer};",
            onmousedown: move |evt| {
                evt.stop_propagation();
                let mut ui_w = ui.write();
                let z = ui_w.next_z_index;
                ui_w.card_z_indices.insert(focus_agent_id.clone(), z);
                ui_w.next_z_index = z + 1;
            },
            div {
                id: "{card_container_id}",
                class: "bg-gray-900 border border-gray-700 rounded-lg shadow-2xl overflow-hidden flex flex-col relative",
                style: "width: {w}px; height: {h}px;",
                CardHeader {
                    title: node.title.clone(),
                    role: node.role.clone().unwrap_or_default(),
                    status: status,
                    workstream: node.workstream.clone(),
                    agent_id: agent_id.clone(),
                    compacting: node.compacting,
                    interrupted: node.interrupted,
                    pinned: is_pinned,
                    on_pin_toggle: on_pin_toggle,
                    on_drag_start: on_drag_start,
                }
                // Tab bar
                div {
                    class: "flex border-b border-gray-700 shrink-0",
                    button {
                        class: tab_class(config_active),
                        onclick: move |_| active_tab.set(Tab::Config),
                        "Config"
                    }
                    button {
                        class: tab_class(history_active),
                        onclick: move |_| active_tab.set(Tab::History),
                        "History"
                    }
                    button {
                        class: tab_class(inbox_active),
                        onclick: move |_| active_tab.set(Tab::Inbox),
                        "Inbox"
                    }
                }
                // Tab content — fills remaining space
                div {
                    class: "flex-1 overflow-hidden",
                    if config_active {
                        ConfigView {
                            agent_id: agent_id.clone(),
                        }
                    }
                    if history_active {
                        HistoryView {
                            agent_id: agent_id.clone(),
                        }
                    }
                    if inbox_active {
                        MessageList {
                            messages: messages,
                            agent_id: agent_id.clone(),
                        }
                    }
                }
                if !config_active {
                    MessageInput {
                        agent_id: agent_id.clone(),
                    }
                }
                // Resize handle
                div {
                    class: "absolute bottom-0 right-0 w-4 h-4 cursor-nwse-resize",
                    onmousedown: move |evt| {
                        evt.stop_propagation();
                        resizing.set(true);
                    },
                    // Visual grip triangle
                    svg {
                        class: "w-4 h-4 text-gray-500",
                        view_box: "0 0 16 16",
                        line { x1: "14", y1: "6", x2: "6", y2: "14", stroke: "currentColor", stroke_width: "1.5" }
                        line { x1: "14", y1: "10", x2: "10", y2: "14", stroke: "currentColor", stroke_width: "1.5" }
                        line { x1: "14", y1: "14", x2: "14", y2: "14", stroke: "currentColor", stroke_width: "1.5" }
                    }
                }
            }
        }
    }
}
