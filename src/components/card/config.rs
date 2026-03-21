use dioxus::prelude::*;

use crate::models::{AgentStatus, GraphState, UiState};
use crate::net::api;

const DEBOUNCE_MS: u32 = 1000;

#[component]
pub fn ConfigView(agent_id: String) -> Element {
    let mut graph = use_context::<Signal<GraphState>>();
    let mut ui = use_context::<Signal<UiState>>();

    let mut save_version = use_signal(|| 0u32);
    let mut save_status = use_signal(|| "");
    let mut error_msg = use_signal(|| None::<String>);
    let mut prompt_loaded = use_signal(|| false);
    let mut current_config_agent = use_signal(String::new);
    let mut confirming_delete = use_signal(|| false);

    let is_local = agent_id.starts_with("local-");

    // Reset state on agent switch (component reuse)
    if *current_config_agent.read() != agent_id {
        current_config_agent.set(agent_id.clone());
        prompt_loaded.set(false);
        save_version.set(if is_local { 1 } else { 0 }); // trigger auto-create for local nodes
        save_status.set("");
        error_msg.set(None);
        confirming_delete.set(false);
    }

    // Lazy-fetch system_prompt for server-backed agents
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

    // Debounced auto-save
    use_effect(move || {
        let version = save_version();
        if version == 0 {
            return;
        }
        wasm_bindgen_futures::spawn_local(async move {
            gloo_timers::future::TimeoutFuture::new(DEBOUNCE_MS).await;
            if save_version() != version {
                return; // superseded by newer edit
            }

            let id = current_config_agent.read().clone();
            let (title, addendum) = {
                let g = graph.read();
                match g.nodes.get(&id) {
                    Some(n) => (n.title.clone(), n.prompt_addendum.clone()),
                    None => return,
                }
            };

            let is_local = id.starts_with("local-");
            save_status.set("Saving...");
            error_msg.set(None);

            let result = if is_local {
                api::create_agent(&title, addendum.as_deref()).await
            } else {
                api::update_agent(&id, Some(&title), addendum.as_deref()).await
            };

            match result {
                Ok(resp) => {
                    if is_local {
                        replace_node_id(&mut graph, &mut ui, &id, &resp.id);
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

    let graph_r = graph.read();
    let node = graph_r.nodes.get(&agent_id);
    let (title, addendum, is_terminated) = match node {
        Some(n) => (
            n.title.clone(),
            n.prompt_addendum.clone().unwrap_or_default(),
            matches!(n.status, AgentStatus::Terminated),
        ),
        None => return rsx! {},
    };
    drop(graph_r);

    let agent_for_title = agent_id.clone();
    let agent_for_addendum = agent_id.clone();
    let agent_for_delete = agent_id.clone();

    let status = save_status();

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
                        save_version += 1;
                        save_status.set("");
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
                        save_version += 1;
                        save_status.set("");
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

            // Actions row
            div {
                class: "flex items-center justify-between pt-2",

                // Delete button with inline confirm
                if !is_terminated {
                    if confirming_delete() {
                        div {
                            class: "flex items-center gap-1",
                            span { class: "text-xs text-red-400", "Delete?" }
                            button {
                                class: "text-xs px-2 py-1 bg-red-600 hover:bg-red-500 text-white rounded transition-colors",
                                onclick: move |_| {
                                    let id = agent_for_delete.clone();
                                    let is_local = id.starts_with("local-");
                                    if is_local {
                                        remove_node(&mut graph, &mut ui, &id);
                                    } else {
                                        wasm_bindgen_futures::spawn_local(async move {
                                            match api::terminate_agent(&id).await {
                                                Ok(()) => {
                                                    remove_node(&mut graph, &mut ui, &id);
                                                }
                                                Err(e) => {
                                                    web_sys::console::warn_1(
                                                        &format!("[terminate_agent] {e}").into(),
                                                    );
                                                }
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
                            class: "text-xs px-2 py-1 bg-gray-700 hover:bg-red-700 text-gray-400 \
                                    hover:text-white rounded transition-colors",
                            onclick: move |_| confirming_delete.set(true),
                            "Delete"
                        }
                    }
                }

                // Save status indicator
                if !status.is_empty() {
                    span {
                        class: if status == "Saving..." {
                            "text-xs text-gray-400"
                        } else {
                            "text-xs text-green-400"
                        },
                        "{status}"
                    }
                }
            }
        }
    }
}

/// Remove a node from the graph and clean up all references.
fn remove_node(
    graph: &mut Signal<GraphState>,
    ui: &mut Signal<UiState>,
    node_id: &str,
) {
    let mut g = graph.write();
    g.nodes.remove(node_id);
    g.connections.retain(|c| c.from_node != node_id && c.to_node != node_id);
    drop(g);

    let mut ui_w = ui.write();
    ui_w.pinned_cards.remove(node_id);
    ui_w.card_positions.remove(node_id);
    ui_w.card_sizes.remove(node_id);
    ui_w.card_tabs.remove(node_id);
    ui_w.card_z_indices.remove(node_id);
    if ui_w.selected_node.as_deref() == Some(node_id) {
        ui_w.selected_node = None;
    }
}

/// Replace a local node ID with a server-assigned UUID across all state.
fn replace_node_id(
    graph: &mut Signal<GraphState>,
    ui: &mut Signal<UiState>,
    old_id: &str,
    new_id: &str,
) {
    let mut g = graph.write();
    if let Some(mut node) = g.nodes.remove(old_id) {
        node.id = new_id.to_string();
        g.nodes.insert(new_id.to_string(), node);
    }
    for conn in &mut g.connections {
        if conn.from_node == old_id {
            conn.from_node = new_id.to_string();
        }
        if conn.to_node == old_id {
            conn.to_node = new_id.to_string();
        }
    }
    drop(g);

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
    if let Some(size) = ui_w.card_sizes.remove(old_id) {
        ui_w.card_sizes.insert(new_id.to_string(), size);
    }
    if let Some(z) = ui_w.card_z_indices.remove(old_id) {
        ui_w.card_z_indices.insert(new_id.to_string(), z);
    }
    if let Some(tab) = ui_w.card_tabs.remove(old_id) {
        ui_w.card_tabs.insert(new_id.to_string(), tab);
    }
}
