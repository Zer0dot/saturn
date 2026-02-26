mod header;
mod history;
mod message_input;
mod message_list;

use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

use crate::models::{GraphState, InboxMessage, InboxStreamState, UiState};
use crate::net::api;
use header::CardHeader;
use history::HistoryView;
use message_input::MessageInput;
use message_list::MessageList;

const MIN_WIDTH: f64 = 280.0;
const MIN_HEIGHT: f64 = 200.0;
const DEFAULT_WIDTH: f64 = 320.0;
const DEFAULT_HEIGHT: f64 = 400.0;

/// Agent card overlay, positioned relative to the selected node.
#[component]
pub fn AgentCard() -> Element {
    let ui = use_context::<Signal<UiState>>();
    let graph = use_context::<Signal<GraphState>>();

    let selected_id = match ui.read().selected_node.clone() {
        Some(id) => id,
        None => return rsx! {},
    };

    // Don't show card for user node
    if selected_id == "user" {
        return rsx! {};
    }

    let node = match graph.read().nodes.get(&selected_id).cloned() {
        Some(n) => n,
        None => return rsx! {},
    };

    // Convert world coords to screen coords for positioning
    let camera = &ui.read().camera;
    let (sx, sy) = camera.world_to_screen(node.x, node.y);

    // Card dimensions
    let mut card_width = use_signal(|| DEFAULT_WIDTH);
    let mut card_height = use_signal(|| DEFAULT_HEIGHT);
    let mut resizing = use_signal(|| false);

    // Tab state: "history" or "inbox"
    let mut active_tab = use_signal(|| "history");

    // Track current agent to detect switches (component is reused, not remounted)
    let mut current_agent = use_signal(String::new);
    let mut inbox_messages = use_signal(Vec::<InboxMessage>::new);
    let mut inbox_loaded = use_signal(|| false);
    let mut inbox_stream = use_context::<Signal<InboxStreamState>>();

    if *current_agent.read() != selected_id {
        current_agent.set(selected_id.clone());
        active_tab.set("history");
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
    let aid_inbox = selected_id.clone();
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

    let status_str = format!("{:?}", node.status).to_lowercase();

    let history_active = active_tab() == "history";
    let inbox_active = active_tab() == "inbox";

    let history_tab_class = if history_active {
        "flex-1 py-1.5 text-xs font-medium text-center text-white border-b-2 border-blue-500"
    } else {
        "flex-1 py-1.5 text-xs font-medium text-center text-gray-400 hover:text-gray-200 border-b-2 border-transparent cursor-pointer"
    };

    let inbox_tab_class = if inbox_active {
        "flex-1 py-1.5 text-xs font-medium text-center text-white border-b-2 border-blue-500"
    } else {
        "flex-1 py-1.5 text-xs font-medium text-center text-gray-400 hover:text-gray-200 border-b-2 border-transparent cursor-pointer"
    };

    let w = card_width();
    let h = card_height();

    // Window-level mousemove/mouseup for resize dragging
    let mousemove_fn: Rc<RefCell<Option<js_sys::Function>>> = Rc::new(RefCell::new(None));
    let mouseup_fn: Rc<RefCell<Option<js_sys::Function>>> = Rc::new(RefCell::new(None));

    let mm_fn = mousemove_fn.clone();
    let mu_fn = mouseup_fn.clone();

    use_effect(move || {
        let window = web_sys::window().unwrap();

        let on_mousemove = Closure::<dyn FnMut(web_sys::MouseEvent)>::new(move |evt: web_sys::MouseEvent| {
            if !resizing() {
                return;
            }
            let window = web_sys::window().unwrap();
            let document = window.document().unwrap();
            if let Some(el) = document.get_element_by_id("agent-card-container") {
                let rect = el.get_bounding_client_rect();
                let new_w = (evt.client_x() as f64 - rect.left()).max(MIN_WIDTH);
                let new_h = (evt.client_y() as f64 - rect.top()).max(MIN_HEIGHT);
                card_width.set(new_w);
                card_height.set(new_h);
            }
        });

        let mut resizing_up = resizing;
        let on_mouseup = Closure::<dyn FnMut(web_sys::MouseEvent)>::new(move |_: web_sys::MouseEvent| {
            if resizing_up() {
                resizing_up.set(false);
            }
        });

        let mm_js: js_sys::Function = on_mousemove.as_ref().unchecked_ref::<js_sys::Function>().clone();
        let mu_js: js_sys::Function = on_mouseup.as_ref().unchecked_ref::<js_sys::Function>().clone();

        window
            .add_event_listener_with_callback("mousemove", &mm_js)
            .unwrap();
        window
            .add_event_listener_with_callback("mouseup", &mu_js)
            .unwrap();

        *mm_fn.borrow_mut() = Some(mm_js);
        *mu_fn.borrow_mut() = Some(mu_js);

        on_mousemove.forget();
        on_mouseup.forget();
    });

    // Remove listeners on unmount
    use_drop(move || {
        if let Some(window) = web_sys::window() {
            if let Some(f) = mousemove_fn.borrow().as_ref() {
                let _ = window.remove_event_listener_with_callback("mousemove", f);
            }
            if let Some(f) = mouseup_fn.borrow().as_ref() {
                let _ = window.remove_event_listener_with_callback("mouseup", f);
            }
        }
    });

    rsx! {
        div {
            class: "agent-card",
            style: "left: {sx + 30.0}px; top: {sy - 100.0}px;",
            onmousedown: move |evt| evt.stop_propagation(),
            div {
                id: "agent-card-container",
                class: "bg-gray-900 border border-gray-700 rounded-lg shadow-2xl overflow-hidden flex flex-col relative",
                style: "width: {w}px; height: {h}px;",
                CardHeader {
                    title: node.title.clone(),
                    role: node.role.clone().unwrap_or_default(),
                    status: status_str,
                    workstream: node.workstream.clone(),
                    agent_id: selected_id.clone(),
                    compacting: node.compacting,
                }
                // Tab bar
                div {
                    class: "flex border-b border-gray-700 shrink-0",
                    button {
                        class: "{history_tab_class}",
                        onclick: move |_| active_tab.set("history"),
                        "History"
                    }
                    button {
                        class: "{inbox_tab_class}",
                        onclick: move |_| active_tab.set("inbox"),
                        "Inbox"
                    }
                }
                // Tab content — fills remaining space
                div {
                    class: "flex-1 overflow-hidden",
                    if history_active {
                        HistoryView {
                            agent_id: selected_id.clone(),
                        }
                    }
                    if inbox_active {
                        MessageList {
                            messages: messages,
                            agent_id: selected_id.clone(),
                        }
                    }
                }
                MessageInput {
                    agent_id: selected_id.clone(),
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
