use dioxus::prelude::*;

use crate::models::{GraphState, UiState};
use crate::net::api;

#[component]
pub fn ConfigView(agent_id: String) -> Element {
    let mut graph = use_context::<Signal<GraphState>>();
    let mut ui = use_context::<Signal<UiState>>();

    let mut saving = use_signal(|| false);
    let mut saved = use_signal(|| false);
    let mut error_msg = use_signal(|| None::<String>);
    let mut prompt_loaded = use_signal(|| false);
    let mut current_config_agent = use_signal(String::new);

    // Reset state on agent switch (component reuse)
    if *current_config_agent.read() != agent_id {
        current_config_agent.set(agent_id.clone());
        prompt_loaded.set(false);
        saved.set(false);
        error_msg.set(None);
    }

    // Lazy-fetch system_prompt for server-backed agents
    let is_local = agent_id.starts_with("local-");
    let fetch_id = agent_id.clone();
    use_effect(move || {
        if fetch_id.starts_with("local-") || prompt_loaded() {
            return;
        }
        let id = fetch_id.clone();
        wasm_bindgen_futures::spawn_local(async move {
            match api::fetch_agent(&id).await {
                Ok(resp) => {
                    if let Some(node) = graph.write().nodes.get_mut(&id) {
                        node.prompt_addendum = resp.system_prompt;
                    }
                    prompt_loaded.set(true);
                }
                Err(e) => {
                    web_sys::console::warn_1(&format!("[fetch_agent] {e}").into());
                }
            }
        });
    });

    let graph_r = graph.read();
    let node = graph_r.nodes.get(&agent_id);
    let (title, addendum) = match node {
        Some(n) => (n.title.clone(), n.prompt_addendum.clone().unwrap_or_default()),
        None => return rsx! {},
    };
    drop(graph_r);
    let save_text = if saving() {
        "Saving..."
    } else if saved() {
        "Saved"
    } else if is_local {
        "Create Agent"
    } else {
        "Save"
    };

    let agent_for_title = agent_id.clone();
    let agent_for_addendum = agent_id.clone();
    let agent_for_save = agent_id.clone();

    rsx! {
        div {
            class: "h-full overflow-y-auto p-4 flex flex-col gap-4",

            // Name
            div {
                class: "flex flex-col gap-1.5",
                label {
                    class: "text-xs font-medium text-gray-400 uppercase tracking-wider",
                    "Name"
                }
                input {
                    class: "w-full px-3 py-2 bg-gray-800 border border-gray-600 rounded-md \
                            text-sm text-gray-200 placeholder-gray-500 \
                            focus:outline-none focus:border-blue-500 focus:ring-1 focus:ring-blue-500",
                    r#type: "text",
                    value: "{title}",
                    oninput: move |evt| {
                        if let Some(node) = graph.write().nodes.get_mut(&agent_for_title) {
                            node.title = evt.value();
                        }
                        saved.set(false);
                    },
                }
            }

            // Prompt addendum
            div {
                class: "flex flex-col gap-1.5 flex-1",
                label {
                    class: "text-xs font-medium text-gray-400 uppercase tracking-wider",
                    "Prompt addendum"
                }
                p {
                    class: "text-xs text-gray-500",
                    "Appended to the base AMS system prompt"
                }
                textarea {
                    class: "w-full flex-1 min-h-[100px] px-3 py-2 bg-gray-800 border border-gray-600 \
                            rounded-md text-sm text-gray-200 placeholder-gray-500 resize-none \
                            focus:outline-none focus:border-blue-500 focus:ring-1 focus:ring-blue-500",
                    placeholder: "Personality, role, constraints...",
                    value: "{addendum}",
                    oninput: move |evt| {
                        if let Some(node) = graph.write().nodes.get_mut(&agent_for_addendum) {
                            let val = evt.value();
                            node.prompt_addendum = if val.is_empty() { None } else { Some(val) };
                        }
                        saved.set(false);
                    },
                }
            }

            // Error message
            if let Some(ref err) = error_msg() {
                p {
                    class: "text-xs text-red-400",
                    "{err}"
                }
            }

            // Actions
            div {
                class: "flex justify-end pt-2",
                button {
                    class: "px-4 py-1.5 bg-blue-600 hover:bg-blue-500 text-white text-sm \
                            font-medium rounded-md transition-colors disabled:opacity-50 \
                            disabled:cursor-not-allowed",
                    disabled: saving() || saved(),
                    onclick: move |_| {
                        let g = graph.read();
                        let (title, addendum) = match g.nodes.get(&agent_for_save) {
                            Some(n) => (n.title.clone(), n.prompt_addendum.clone()),
                            None => return,
                        };
                        drop(g);

                        let old_id = agent_for_save.clone();
                        let is_local = old_id.starts_with("local-");
                        saving.set(true);
                        error_msg.set(None);

                        wasm_bindgen_futures::spawn_local(async move {
                            let result = if is_local {
                                api::create_agent(&title, addendum.as_deref()).await
                            } else {
                                api::update_agent(&old_id, Some(&title), addendum.as_deref()).await
                            };

                            match result {
                                Ok(resp) => {
                                    if is_local {
                                        replace_node_id(&mut graph, &mut ui, &old_id, &resp.id);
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

/// Replace a local node ID with a server-assigned UUID across all state.
fn replace_node_id(
    graph: &mut Signal<GraphState>,
    ui: &mut Signal<UiState>,
    old_id: &str,
    new_id: &str,
) {
    // GraphState: re-key node
    let mut g = graph.write();
    if let Some(mut node) = g.nodes.remove(old_id) {
        node.id = new_id.to_string();
        g.nodes.insert(new_id.to_string(), node);
    }
    // GraphState: update connections
    for conn in &mut g.connections {
        if conn.from_node == old_id {
            conn.from_node = new_id.to_string();
        }
        if conn.to_node == old_id {
            conn.to_node = new_id.to_string();
        }
    }
    drop(g);

    // UiState: update all references
    let mut ui_w = ui.write();
    if ui_w.selected_node.as_deref() == Some(old_id) {
        ui_w.selected_node = Some(new_id.to_string());
    }
    if ui_w.pinned_cards.remove(old_id) {
        ui_w.pinned_cards.insert(new_id.to_string());
    }
    if let Some(pos) = ui_w.card_positions.remove(old_id) {
        ui_w.card_positions.insert(new_id.to_string(), pos);
    }
    if let Some(z) = ui_w.card_z_indices.remove(old_id) {
        ui_w.card_z_indices.insert(new_id.to_string(), z);
    }
}
