use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::helpers::dom;
use crate::helpers::dom::ListenerHandle;
use crate::models::{GraphState, UiState};
use crate::net::api;

const MIN_WIDTH: f64 = 300.0;
const MIN_HEIGHT: f64 = 300.0;
const DEFAULT_WIDTH: f64 = 360.0;
const DEFAULT_HEIGHT: f64 = 540.0;
const CARD_OFFSET_X: f64 = 30.0;
const CARD_OFFSET_Y: f64 = -100.0;

#[component]
pub fn EffectCard(effect_id: String) -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let mut graph = use_context::<Signal<GraphState>>();

    let effect = match graph.read().effects.get(&effect_id).cloned() {
        Some(e) => e,
        None => return rsx! {},
    };

    let ui_r = ui.read();
    let _is_pinned = ui_r.pinned_cards.contains(&effect_id);
    let z_index = ui_r.card_z_indices.get(&effect_id).copied().unwrap_or(0);
    let (card_left, card_top) = if let Some(&(px, py)) = ui_r.card_positions.get(&effect_id) {
        (px, py)
    } else {
        let camera = &ui_r.camera;
        let sx = effect.x * camera.zoom + camera.x;
        let sy = effect.y * camera.zoom + camera.y;
        (sx + CARD_OFFSET_X, sy + CARD_OFFSET_Y)
    };
    drop(ui_r);

    let mut card_width = use_signal(|| DEFAULT_WIDTH);
    let mut card_height = use_signal(|| DEFAULT_HEIGHT);
    let mut resizing = use_signal(|| false);

    let mut saving = use_signal(|| false);
    let mut saved = use_signal(|| false);
    let mut error_msg = use_signal(|| None::<String>);
    let mut confirming_delete = use_signal(|| false);

    let w = card_width();
    let h = card_height();

    let is_local = effect_id.starts_with("local-");
    let save_text = if saving() {
        "Saving..."
    } else if saved() {
        "Saved"
    } else if is_local {
        "Create Effect"
    } else {
        "Save"
    };

    // Disable pointer events during canvas drags
    let ui_r2 = ui.read();
    let pass_through = ui_r2.dragging_node.is_some() || ui_r2.creating_node.is_some() || ui_r2.connecting_from.is_some();
    drop(ui_r2);
    let card_pointer = if pass_through { "none" } else { "auto" };

    let eid_title = effect_id.clone();
    let eid_tool_name = effect_id.clone();
    let eid_tool_desc = effect_id.clone();
    let eid_url = effect_id.clone();
    let eid_method = effect_id.clone();
    let eid_headers = effect_id.clone();
    let eid_payload = effect_id.clone();
    let eid_save = effect_id.clone();
    let eid_delete = effect_id.clone();
    let focus_eid = effect_id.clone();
    let headers_placeholder = "{}";
    let payload_placeholder = "Use curly-brace key placeholders for tool parameters";

    let card_container_id = format!("effect-card-{}", effect_id);
    let card_container_id_resize = card_container_id.clone();

    // Window-level mousemove/mouseup for resize
    let listener_handles: Rc<RefCell<Vec<ListenerHandle>>> =
        use_hook(|| Rc::new(RefCell::new(Vec::new())));
    let handles_effect = listener_handles.clone();
    let handles_drop = listener_handles.clone();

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
            }
        });

        let mut resizing_up = resizing;
        let mu_handle = dom::add_listener(&window, "mouseup", move |_evt: web_sys::Event| {
            if resizing_up() {
                resizing_up.set(false);
            }
        });

        handles_effect.borrow_mut().extend([mm_handle, mu_handle]);
    });

    use_drop(move || {
        handles_drop.borrow_mut().clear();
    });

    rsx! {
        div {
            class: "agent-card",
            style: "left: {card_left}px; top: {card_top}px; z-index: {z_index}; pointer-events: {card_pointer};",
            onmousedown: move |evt| {
                evt.stop_propagation();
                let mut ui_w = ui.write();
                let z = ui_w.next_z_index;
                ui_w.card_z_indices.insert(focus_eid.clone(), z);
                ui_w.next_z_index = z + 1;
            },
            div {
                id: "{card_container_id}",
                class: "bg-gray-900 border border-purple-700/50 rounded-lg shadow-2xl overflow-hidden flex flex-col relative",
                style: "width: {w}px; height: {h}px;",

                // Header
                div {
                    class: "p-3 border-b border-gray-700 flex items-center justify-between",
                    div {
                        class: "flex items-center gap-2",
                        div { class: "w-3 h-3 rounded bg-purple-500/40 border border-purple-400" }
                        h3 {
                            class: "text-sm font-bold text-white",
                            "{effect.title}"
                        }
                    }
                    span {
                        class: "text-xs px-1.5 py-0.5 rounded bg-purple-900/50 text-purple-300",
                        "http"
                    }
                }

                // Config form
                div {
                    class: "flex-1 overflow-y-auto p-4 flex flex-col gap-3",

                    // Title
                    div {
                        class: "flex flex-col gap-1",
                        label { class: "text-xs font-medium text-gray-400 uppercase tracking-wider", "Title" }
                        input {
                            class: "w-full px-3 py-2 bg-gray-800 border border-gray-600 rounded-md text-sm text-gray-200 focus:outline-none focus:border-purple-500",
                            r#type: "text",
                            value: "{effect.title}",
                            oninput: move |evt| {
                                if let Some(e) = graph.write().effects.get_mut(&eid_title) { e.title = evt.value(); }
                                saved.set(false);
                            },
                        }
                    }

                    // Tool name
                    div {
                        class: "flex flex-col gap-1",
                        label { class: "text-xs font-medium text-gray-400 uppercase tracking-wider", "Tool name" }
                        input {
                            class: "w-full px-3 py-2 bg-gray-800 border border-gray-600 rounded-md text-sm text-gray-200 focus:outline-none focus:border-purple-500",
                            r#type: "text",
                            value: "{effect.config.tool_name}",
                            oninput: move |evt| {
                                if let Some(e) = graph.write().effects.get_mut(&eid_tool_name) { e.config.tool_name = evt.value(); }
                                saved.set(false);
                            },
                        }
                    }

                    // Tool description
                    div {
                        class: "flex flex-col gap-1",
                        label { class: "text-xs font-medium text-gray-400 uppercase tracking-wider", "Tool description" }
                        textarea {
                            class: "w-full min-h-[60px] px-3 py-2 bg-gray-800 border border-gray-600 rounded-md text-sm text-gray-200 placeholder-gray-500 resize-none focus:outline-none focus:border-purple-500",
                            placeholder: "What this tool does...",
                            value: "{effect.config.tool_description}",
                            oninput: move |evt| {
                                if let Some(e) = graph.write().effects.get_mut(&eid_tool_desc) { e.config.tool_description = evt.value(); }
                                saved.set(false);
                            },
                        }
                    }

                    // URL
                    div {
                        class: "flex flex-col gap-1",
                        label { class: "text-xs font-medium text-gray-400 uppercase tracking-wider", "URL" }
                        input {
                            class: "w-full px-3 py-2 bg-gray-800 border border-gray-600 rounded-md text-sm text-gray-200 focus:outline-none focus:border-purple-500",
                            r#type: "text",
                            value: "{effect.config.url}",
                            oninput: move |evt| {
                                if let Some(e) = graph.write().effects.get_mut(&eid_url) { e.config.url = evt.value(); }
                                saved.set(false);
                            },
                        }
                    }

                    // Method
                    div {
                        class: "flex flex-col gap-1",
                        label { class: "text-xs font-medium text-gray-400 uppercase tracking-wider", "Method" }
                        select {
                            class: "w-full px-3 py-2 bg-gray-800 border border-gray-600 rounded-md text-sm text-gray-200 focus:outline-none focus:border-purple-500",
                            value: "{effect.config.method}",
                            onchange: move |evt| {
                                if let Some(e) = graph.write().effects.get_mut(&eid_method) { e.config.method = evt.value(); }
                                saved.set(false);
                            },
                            option { value: "GET", "GET" }
                            option { value: "POST", "POST" }
                            option { value: "PUT", "PUT" }
                            option { value: "DELETE", "DELETE" }
                            option { value: "PATCH", "PATCH" }
                        }
                    }

                    // Headers (JSON)
                    div {
                        class: "flex flex-col gap-1",
                        label { class: "text-xs font-medium text-gray-400 uppercase tracking-wider", "Headers (JSON)" }
                        textarea {
                            class: "w-full min-h-[60px] px-3 py-2 bg-gray-800 border border-gray-600 rounded-md text-sm text-gray-200 placeholder-gray-500 resize-none focus:outline-none focus:border-purple-500",
                            placeholder: "{headers_placeholder}",
                            value: "{effect.config.headers}",
                            oninput: move |evt| {
                                if let Some(e) = graph.write().effects.get_mut(&eid_headers) { e.config.headers = evt.value(); }
                                saved.set(false);
                            },
                        }
                    }

                    // Payload template
                    div {
                        class: "flex flex-col gap-1",
                        label { class: "text-xs font-medium text-gray-400 uppercase tracking-wider", "Payload template" }
                        textarea {
                            class: "w-full min-h-[60px] px-3 py-2 bg-gray-800 border border-gray-600 rounded-md text-sm text-gray-200 placeholder-gray-500 resize-none focus:outline-none focus:border-purple-500",
                            placeholder: "{payload_placeholder}",
                            value: "{effect.config.payload_template}",
                            oninput: move |evt| {
                                if let Some(e) = graph.write().effects.get_mut(&eid_payload) { e.config.payload_template = evt.value(); }
                                saved.set(false);
                            },
                        }
                    }

                    // Error
                    if let Some(ref err) = error_msg() {
                        p { class: "text-xs text-red-400", "{err}" }
                    }

                    // Actions
                    div {
                        class: "flex items-center justify-between pt-2",

                        // Delete
                        if confirming_delete() {
                            div {
                                class: "flex items-center gap-1",
                                span { class: "text-xs text-red-400", "Delete?" }
                                button {
                                    class: "text-xs px-2 py-1 bg-red-600 hover:bg-red-500 text-white rounded transition-colors",
                                    onclick: move |_| {
                                        let id = eid_delete.clone();
                                        let is_local = id.starts_with("local-");
                                        if is_local {
                                            remove_effect(&mut graph, &mut ui, &id);
                                        } else {
                                            wasm_bindgen_futures::spawn_local(async move {
                                                match api::delete_effect(&id).await {
                                                    Ok(()) => remove_effect(&mut graph, &mut ui, &id),
                                                    Err(e) => web_sys::console::warn_1(&format!("[delete_effect] {e}").into()),
                                                }
                                            });
                                        }
                                        confirming_delete.set(false);
                                    },
                                    "Confirm"
                                }
                                button {
                                    class: "text-xs px-2 py-1 bg-gray-600 hover:bg-gray-500 text-white rounded transition-colors",
                                    onclick: move |_| confirming_delete.set(false),
                                    "Cancel"
                                }
                            }
                        } else {
                            button {
                                class: "text-xs px-2 py-1 bg-gray-700 hover:bg-red-700 text-gray-400 hover:text-white rounded transition-colors",
                                onclick: move |_| confirming_delete.set(true),
                                "Delete"
                            }
                        }

                        // Save
                        button {
                            class: "px-4 py-1.5 bg-purple-600 hover:bg-purple-500 text-white text-sm \
                                    font-medium rounded-md transition-colors disabled:opacity-50 disabled:cursor-not-allowed",
                            disabled: saving() || saved(),
                            onclick: move |_| {
                                let g = graph.read();
                                let effect = match g.effects.get(&eid_save) {
                                    Some(e) => e.clone(),
                                    None => return,
                                };
                                drop(g);

                                let old_id = eid_save.clone();
                                let is_local = old_id.starts_with("local-");
                                saving.set(true);
                                error_msg.set(None);

                                let config = serde_json::json!({
                                    "tool_name": effect.config.tool_name,
                                    "tool_description": effect.config.tool_description,
                                    "url": effect.config.url,
                                    "method": effect.config.method,
                                    "headers": serde_json::from_str::<serde_json::Value>(&effect.config.headers).unwrap_or(serde_json::json!({})),
                                    "payload_template": effect.config.payload_template,
                                });

                                wasm_bindgen_futures::spawn_local(async move {
                                    let result = if is_local {
                                        api::create_effect(&effect.title, &effect.node_type, &config).await
                                    } else {
                                        api::update_effect(&old_id, Some(&effect.title), Some(&config)).await
                                    };

                                    match result {
                                        Ok(resp) => {
                                            if is_local {
                                                replace_effect_id(&mut graph, &mut ui, &old_id, &resp.id);
                                            }
                                            saving.set(false);
                                            saved.set(true);
                                        }
                                        Err(e) => {
                                            error_msg.set(Some(e));
                                            saving.set(false);
                                        }
                                    }
                                });
                            },
                            "{save_text}"
                        }
                    }
                }

                // Resize handle
                div {
                    class: "absolute bottom-0 right-0 w-4 h-4 cursor-nwse-resize",
                    onmousedown: move |evt| {
                        evt.stop_propagation();
                        resizing.set(true);
                    },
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

fn remove_effect(graph: &mut Signal<GraphState>, ui: &mut Signal<UiState>, id: &str) {
    let mut g = graph.write();
    g.effects.remove(id);
    g.connections.retain(|c| c.from_node != id && c.to_node != id);
    drop(g);

    let mut ui_w = ui.write();
    ui_w.pinned_cards.remove(id);
    ui_w.card_positions.remove(id);
    ui_w.card_z_indices.remove(id);
    if ui_w.selected_node.as_deref() == Some(id) {
        ui_w.selected_node = None;
    }
}

fn replace_effect_id(graph: &mut Signal<GraphState>, ui: &mut Signal<UiState>, old_id: &str, new_id: &str) {
    let mut g = graph.write();
    if let Some(mut effect) = g.effects.remove(old_id) {
        effect.id = new_id.to_string();
        g.effects.insert(new_id.to_string(), effect);
    }
    for conn in &mut g.connections {
        if conn.from_node == old_id { conn.from_node = new_id.to_string(); }
        if conn.to_node == old_id { conn.to_node = new_id.to_string(); }
    }
    drop(g);

    let mut ui_w = ui.write();
    if ui_w.selected_node.as_deref() == Some(old_id) {
        ui_w.selected_node = Some(new_id.to_string());
    }
    if ui_w.pinned_cards.remove(old_id) { ui_w.pinned_cards.insert(new_id.to_string()); }
    if let Some(pos) = ui_w.card_positions.remove(old_id) { ui_w.card_positions.insert(new_id.to_string(), pos); }
    if let Some(z) = ui_w.card_z_indices.remove(old_id) { ui_w.card_z_indices.insert(new_id.to_string(), z); }
}
