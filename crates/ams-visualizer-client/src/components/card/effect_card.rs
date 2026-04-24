use dioxus::prelude::*;

use crate::models::{GraphState, NodePositions, UiState};
use crate::net::api;
use super::card_shell::CardShell;

#[component]
pub fn EffectCard(effect_id: String) -> Element {
    let mut graph = use_context::<Signal<GraphState>>();
    let positions = use_context::<Signal<NodePositions>>();
    let mut ui = use_context::<Signal<UiState>>();

    let effect = match graph.read().effects.get(&effect_id).cloned() {
        Some(e) => e,
        None => return rsx! {},
    };

    let is_local = effect_id.starts_with("local-");
    let mut save_version = use_signal(move || if is_local { 1u32 } else { 0u32 });
    let mut save_status = use_signal(|| "");
    let mut error_msg = use_signal(|| None::<String>);
    let mut confirming_delete = use_signal(|| false);
    let mut current_effect_id = use_signal(|| effect_id.clone());

    // Reset on effect switch
    if *current_effect_id.read() != effect_id {
        current_effect_id.set(effect_id.clone());
        save_version.set(if is_local { 1 } else { 0 });
        save_status.set("");
        error_msg.set(None);
        confirming_delete.set(false);
    }

    // Debounced auto-save
    use_effect(move || {
        let version = save_version();
        if version == 0 {
            return;
        }
        wasm_bindgen_futures::spawn_local(async move {
            gloo_timers::future::TimeoutFuture::new(1000).await;
            if save_version() != version {
                return;
            }

            let id = current_effect_id.read().clone();
            let effect = {
                let g = graph.read();
                match g.effects.get(&id) {
                    Some(e) => e.clone(),
                    None => return,
                }
            };

            let is_local = id.starts_with("local-");
            save_status.set("Saving...");
            error_msg.set(None);

            let config = serde_json::json!({
                "tool_name": effect.config.tool_name,
                "tool_description": effect.config.tool_description,
                "url": effect.config.url,
                "method": effect.config.method,
                "headers": serde_json::from_str::<serde_json::Value>(&effect.config.headers).unwrap_or(serde_json::json!({})),
                "payload_template": effect.config.payload_template,
            });

            let result = if is_local {
                api::create_effect(&effect.title, &effect.node_type, &config, effect.discoverable).await
            } else {
                api::update_effect(&id, Some(&effect.title), Some(&config), Some(effect.discoverable)).await
            };

            match result {
                Ok(resp) => {
                    if is_local {
                        replace_effect_id(&mut graph, &mut ui, &id, &resp.id);
                    }
                    save_status.set("Saved");
                }
                Err(e) => {
                    error_msg.set(Some(e));
                    save_status.set("");
                }
            }
        });
    });

    let eid_title = effect_id.clone();
    let eid_tool_name = effect_id.clone();
    let eid_tool_desc = effect_id.clone();
    let eid_url = effect_id.clone();
    let eid_method = effect_id.clone();
    let eid_headers = effect_id.clone();
    let eid_payload = effect_id.clone();
    let eid_discoverable = effect_id.clone();
    let eid_delete = effect_id.clone();
    let headers_placeholder = "{}";
    let payload_placeholder = "Use curly-brace key placeholders for tool parameters";

    let (node_x, node_y) = positions.read().xy(&effect_id).unwrap_or((0.0, 0.0));

    rsx! {
        CardShell {
            card_id: effect_id.clone(),
            node_x: node_x,
            node_y: node_y,
            default_width: 600.0,
            default_height: 740.0,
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

                // Discoverable toggle
                div {
                    class: "flex items-center justify-between",
                    div {
                        label { class: "text-xs font-medium text-gray-400 uppercase tracking-wider", "Discoverable" }
                        p { class: "text-xs text-gray-600", "Agents can find and connect to this effect" }
                    }
                    button {
                        class: if effect.discoverable {
                            "w-10 h-5 rounded-full bg-purple-600 relative transition-colors"
                        } else {
                            "w-10 h-5 rounded-full bg-gray-600 relative transition-colors"
                        },
                        onclick: move |_| {
                            if let Some(e) = graph.write().effects.get_mut(&eid_discoverable) {
                                e.discoverable = !e.discoverable;
                            }
                            save_version += 1;
                            save_status.set("");
                        },
                        div {
                            class: if effect.discoverable {
                                "w-4 h-4 rounded-full bg-white absolute top-0.5 right-0.5 transition-all"
                            } else {
                                "w-4 h-4 rounded-full bg-white absolute top-0.5 left-0.5 transition-all"
                            },
                        }
                    }
                }

                div {
                    class: "flex flex-col gap-1",
                    label { class: "text-xs font-medium text-gray-400 uppercase tracking-wider", "Title" }
                    input {
                        class: "w-full px-3 py-2 bg-gray-800 border border-gray-600 rounded-md text-sm text-gray-200 focus:outline-none focus:border-purple-500",
                        r#type: "text",
                        value: "{effect.title}",
                        oninput: move |evt| {
                            if let Some(e) = graph.write().effects.get_mut(&eid_title) { e.title = evt.value(); }
                            save_version += 1;
                        save_status.set("");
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
                            save_version += 1;
                        save_status.set("");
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
                            save_version += 1;
                        save_status.set("");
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
                            save_version += 1;
                        save_status.set("");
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
                            save_version += 1;
                        save_status.set("");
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
                            save_version += 1;
                        save_status.set("");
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
                            save_version += 1;
                        save_status.set("");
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

                    // Save status indicator
                    {
                        let status = save_status();
                        if !status.is_empty() {
                            rsx! {
                                span {
                                    class: if status == "Saving..." {
                                        "text-xs text-gray-400"
                                    } else {
                                        "text-xs text-green-400"
                                    },
                                    "{status}"
                                }
                            }
                        } else {
                            rsx! {}
                        }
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
