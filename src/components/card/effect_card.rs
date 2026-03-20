use dioxus::prelude::*;

use crate::models::{GraphState, UiState};
use crate::net::api;
use super::card_shell::CardShell;

#[component]
pub fn EffectCard(effect_id: String) -> Element {
    let mut graph = use_context::<Signal<GraphState>>();
    let mut ui = use_context::<Signal<UiState>>();

    let effect = match graph.read().effects.get(&effect_id).cloned() {
        Some(e) => e,
        None => return rsx! {},
    };

    let mut saving = use_signal(|| false);
    let mut saved = use_signal(|| false);
    let mut error_msg = use_signal(|| None::<String>);
    let mut confirming_delete = use_signal(|| false);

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

    let eid_title = effect_id.clone();
    let eid_tool_name = effect_id.clone();
    let eid_tool_desc = effect_id.clone();
    let eid_url = effect_id.clone();
    let eid_method = effect_id.clone();
    let eid_headers = effect_id.clone();
    let eid_payload = effect_id.clone();
    let eid_save = effect_id.clone();
    let eid_delete = effect_id.clone();
    let headers_placeholder = "{}";
    let payload_placeholder = "Use curly-brace key placeholders for tool parameters";

    let node_x = effect.x;
    let node_y = effect.y;

    rsx! {
        CardShell {
            card_id: effect_id.clone(),
            node_x: node_x,
            node_y: node_y,
            default_width: 360.0,
            default_height: 540.0,
            border_class: "border-purple-700/50".to_string(),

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

                div {
                    class: "flex flex-col gap-1",
                    label { class: "text-xs font-medium text-gray-400 uppercase tracking-wider", "Tool name" }
                    input {
                        class: "w-full px-3 py-2 bg-gray-800 border border-gray-600 rounded-md text-sm text-gray-200 focus:outline-none focus:border-purple-500",
                        r#type: "text",
                        maxlength: "64",
                        value: "{effect.config.tool_name}",
                        oninput: move |evt| {
                            // Only allow alphanumeric, hyphens, underscores (max 64 chars)
                            let sanitized: String = evt.value()
                                .chars()
                                .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                                .take(64)
                                .collect();
                            if let Some(e) = graph.write().effects.get_mut(&eid_tool_name) { e.config.tool_name = sanitized; }
                            saved.set(false);
                        },
                    }
                    p { class: "text-xs text-gray-600", "a-z, 0-9, hyphens, underscores only" }
                }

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

                if let Some(ref err) = error_msg() {
                    p { class: "text-xs text-red-400", "{err}" }
                }

                // Actions
                div {
                    class: "flex items-center justify-between pt-2",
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
    ui_w.card_sizes.remove(id);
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
    if let Some(size) = ui_w.card_sizes.remove(old_id) { ui_w.card_sizes.insert(new_id.to_string(), size); }
    if let Some(z) = ui_w.card_z_indices.remove(old_id) { ui_w.card_z_indices.insert(new_id.to_string(), z); }
}
