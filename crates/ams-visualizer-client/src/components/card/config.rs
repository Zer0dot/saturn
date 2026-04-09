use std::cell::Cell;
use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::models::{AgentStatus, GraphState, UiState};
use crate::net::api;

const DEBOUNCE_MS: u32 = 1000;

/// Available model presets shown in the config dropdown. Empty string = use AMS
/// tier default (sent as JSON null). Swap for a `GET /models` fetch when AMS
/// exposes that endpoint.
const MODEL_OPTIONS: &[(&str, &str)] = &[
    ("", "Default (tier)"),
    ("claude-opus-4-6", "Claude Opus 4.6"),
    ("claude-sonnet-4-6", "Claude Sonnet 4.6"),
    ("claude-haiku-4-5-20251001", "Claude Haiku 4.5"),
];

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
    let mut focus_requested = use_signal(|| false);

    // Mounted flag: checked after every `.await` before touching any
    // component-local signal. `perform_save` calls `replace_node_id` for
    // freshly-saved local drafts, which swaps the card's key (local-N → UUID)
    // and unmounts this ConfigView. Without this guard, any in-flight
    // debounce timer that wakes after the remount panics with a
    // `ValueDroppedError` on the next `save_version.read()`.
    let mounted: Rc<Cell<bool>> = use_hook(|| Rc::new(Cell::new(true)));
    {
        let mounted = mounted.clone();
        use_drop(move || mounted.set(false));
    }

    let is_local = agent_id.starts_with("local-");

    // Reset state on agent switch (component reuse)
    if *current_config_agent.read() != agent_id {
        current_config_agent.set(agent_id.clone());
        prompt_loaded.set(false);
        save_version.set(0);
        save_status.set("");
        error_msg.set(None);
        confirming_delete.set(false);
        // Request focus on the name input for freshly-dropped local agents
        // (they start with an empty title).
        focus_requested.set(is_local);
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
                        node.model = resp.model;
                    }
                    prompt_loaded.set(true);
                }
                Err(e) => {
                    web_sys::console::warn_1(&format!("[fetch_agent] {e}").into());
                }
            }
        });
    });

    let mut save_now_counter = use_signal(|| 0u32);

    // Auto-focus the name input when a freshly-dropped local agent is opened.
    // Uses a rAF to defer until after layout so the element is in the DOM.
    let focus_id = agent_id.clone();
    use_effect(move || {
        if !focus_requested() {
            return;
        }
        focus_requested.set(false);
        let input_id = format!("config-name-{focus_id}");
        let cb = wasm_bindgen::closure::Closure::once(move || {
            let window = web_sys::window().unwrap();
            let document = window.document().unwrap();
            if let Some(el) = document.get_element_by_id(&input_id) {
                if let Ok(input) = el.dyn_into::<web_sys::HtmlInputElement>() {
                    let _ = input.focus();
                }
            }
        });
        let window = web_sys::window().unwrap();
        let _ = window.request_animation_frame(cb.as_ref().unchecked_ref());
        cb.forget();
    });

    // Debounced auto-save (triggered by typing in any field)
    {
        let mounted = mounted.clone();
        use_effect(move || {
            let version = save_version();
            if version == 0 {
                return;
            }
            let mounted = mounted.clone();
            wasm_bindgen_futures::spawn_local(async move {
                gloo_timers::future::TimeoutFuture::new(DEBOUNCE_MS).await;
                if !mounted.get() {
                    return; // component unmounted while debounce was pending
                }
                if save_version() != version {
                    return; // superseded by newer edit
                }
                perform_save(
                    graph, ui, save_status, error_msg, current_config_agent, mounted,
                )
                .await;
            });
        });
    }

    // Immediate save (triggered by Enter key in the name input)
    {
        let mounted = mounted.clone();
        use_effect(move || {
            let counter = save_now_counter();
            if counter == 0 {
                return;
            }
            let mounted = mounted.clone();
            wasm_bindgen_futures::spawn_local(async move {
                perform_save(
                    graph, ui, save_status, error_msg, current_config_agent, mounted,
                )
                .await;
            });
        });
    }

    let graph_r = graph.read();
    let node = graph_r.nodes.get(&agent_id);
    let (title, addendum, model, is_terminated) = match node {
        Some(n) => (
            n.title.clone(),
            n.prompt_addendum.clone().unwrap_or_default(),
            n.model.clone().unwrap_or_default(),
            matches!(n.status, AgentStatus::Terminated),
        ),
        None => return rsx! {},
    };
    drop(graph_r);

    let agent_for_title = agent_id.clone();
    let agent_for_addendum = agent_id.clone();
    let agent_for_model = agent_id.clone();
    let agent_for_delete = agent_id.clone();

    let status = save_status();

    rsx! {
        div {
            class: "h-full overflow-y-auto p-4 flex flex-col gap-4",

            // Warning: editing established agents breaks prompt caching
            if !is_local {
                div {
                    class: "flex gap-2 px-3 py-2 bg-amber-900/20 border border-amber-700/40 rounded-md",
                    span { class: "text-amber-400 text-xs", "⚠" }
                    p {
                        class: "text-xs text-amber-200/80 leading-relaxed",
                        "Modifying an agent after creation breaks prompt caching and may increase cost depending on context size."
                    }
                }
            }

            // Name
            div {
                class: "flex flex-col gap-1.5",
                label {
                    class: "text-xs font-medium text-gray-400 uppercase tracking-wider",
                    "Name"
                }
                input {
                    id: "config-name-{agent_id}",
                    class: "w-full px-3 py-2 bg-gray-800 border border-gray-600 rounded-md \
                            text-sm text-gray-200 placeholder-gray-500 \
                            focus:outline-none focus:border-blue-500 focus:ring-1 focus:ring-blue-500",
                    r#type: "text",
                    value: "{title}",
                    placeholder: "Agent name",
                    oninput: move |evt| {
                        if let Some(node) = graph.write().nodes.get_mut(&agent_for_title) {
                            node.title = evt.value();
                        }
                        save_version += 1;
                        save_status.set("");
                    },
                    onkeydown: move |evt| {
                        if evt.key() == Key::Enter {
                            evt.prevent_default();
                            save_now_counter += 1;
                        }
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

            // Model selector
            div {
                class: "flex flex-col gap-1.5",
                label {
                    class: "text-xs font-medium text-gray-400 uppercase tracking-wider",
                    "Model"
                }
                p {
                    class: "text-xs text-gray-500",
                    "Override the tier default for this agent"
                }
                select {
                    class: "w-full px-3 py-2 bg-gray-800 border border-gray-600 rounded-md \
                            text-sm text-gray-200 \
                            focus:outline-none focus:border-blue-500 focus:ring-1 focus:ring-blue-500",
                    value: "{model}",
                    onchange: move |evt| {
                        if let Some(node) = graph.write().nodes.get_mut(&agent_for_model) {
                            let val = evt.value();
                            node.model = if val.is_empty() { None } else { Some(val) };
                        }
                        save_version += 1;
                        save_status.set("");
                    },
                    for (value, label) in MODEL_OPTIONS.iter() {
                        option {
                            value: "{value}",
                            selected: *value == model.as_str(),
                            "{label}"
                        }
                    }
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

/// Save the current agent config. Creates the agent if it's a local draft,
/// otherwise updates the server-backed agent. Skips the call entirely when the
/// title is empty (agents must have a name). Called from both the debounced
/// auto-save effect and the immediate-save effect (Enter key handler).
async fn perform_save(
    mut graph: Signal<GraphState>,
    mut ui: Signal<UiState>,
    mut save_status: Signal<&'static str>,
    mut error_msg: Signal<Option<String>>,
    current_config_agent: Signal<String>,
    mounted: Rc<Cell<bool>>,
) {
    let id = current_config_agent.read().clone();
    let (title, addendum, model) = {
        let g = graph.read();
        match g.nodes.get(&id) {
            Some(n) => (n.title.clone(), n.prompt_addendum.clone(), n.model.clone()),
            None => return,
        }
    };

    // Skip save when the title is empty — AMS requires a name, and for local
    // drafts this is the "unsaved" state waiting for the user to type.
    if title.trim().is_empty() {
        return;
    }

    let is_local = id.starts_with("local-");
    save_status.set("Saving...");
    error_msg.set(None);

    let result = if is_local {
        api::create_agent(&title, addendum.as_deref(), model.as_deref()).await
    } else {
        api::update_agent(&id, Some(&title), addendum.as_deref(), model.as_deref()).await
    };

    // Every branch below touches component-local signals (save_status,
    // error_msg). If the ConfigView unmounted while the request was in
    // flight — which happens routinely when a local draft is saved and the
    // parent card is re-keyed from local-N to the server UUID — those
    // signals are dropped and any read/write panics.
    if !mounted.get() {
        return;
    }

    match result {
        Ok(resp) => {
            // Write status BEFORE replace_node_id, since the replace unmounts
            // this ConfigView and drops `save_status`.
            save_status.set("Saved");
            if is_local {
                replace_node_id(&mut graph, &mut ui, &id, &resp.id);
            }
        }
        Err(e) => {
            error_msg.set(Some(e));
            save_status.set("");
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
    // Migrate any stored layout entry to the new UUID
    crate::helpers::storage::migrate_node_id(old_id, new_id);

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
