use std::cell::Cell;
use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::models::{GraphState, ModelsState, TierModelsState, ToastState, UiState};
use crate::net::api;

const DEBOUNCE_MS: u32 = 1000;

#[derive(Clone, Copy, PartialEq)]
enum SaveMode {
    Debounced,
    Immediate,
}

#[component]
pub fn ConfigView(agent_id: String) -> Element {
    let mut graph = use_context::<Signal<GraphState>>();
    let ui = use_context::<Signal<UiState>>();
    let models_registry = use_context::<Signal<ModelsState>>();
    let tier_models = use_context::<Signal<TierModelsState>>();

    // Monotonic ticket bumped on every keystroke (Debounced) and every Enter /
    // Save click (Immediate). The single save effect reads `(mode, ticket)`,
    // sleeps in Debounced mode, then re-checks the ticket to see if a newer
    // edit superseded it.
    let mut save_request = use_signal(|| (SaveMode::Debounced, 0u32));
    let mut save_status = use_signal(|| "");
    let mut error_msg = use_signal(|| None::<String>);
    let mut prompt_loaded = use_signal(|| false);
    let mut current_config_agent = use_signal(String::new);
    let mut confirming_delete = use_signal(|| false);
    let mut focus_requested = use_signal(|| false);
    let mut toasts = use_context::<Signal<ToastState>>();

    // Mounted flag: checked after every `.await` before touching any
    // component-local signal. `perform_save` calls `replace_node_id` for
    // freshly-saved local drafts, which swaps the card's key (local-N → UUID)
    // and unmounts this ConfigView. Without this guard, any in-flight
    // debounce timer that wakes after the remount panics with a
    // `ValueDroppedError` on the next signal read.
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
        save_request.set((SaveMode::Debounced, 0));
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
                    crate::helpers::errors::report_api_error(&mut toasts, "Load agent config", e);
                }
            }
        });
    });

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

    // Unified save effect. Debounced waits DEBOUNCE_MS then checks for
    // supersession (newer ticket). Immediate skips the wait. Local-* agents
    // skip Debounced (they save only on Enter / Create click) but honour
    // Immediate so the create-button still works.
    {
        let mounted = mounted.clone();
        let aid = agent_id.clone();
        use_effect(move || {
            let (mode, ticket) = save_request();
            if ticket == 0 {
                return;
            }
            if mode == SaveMode::Debounced && aid.starts_with("local-") {
                return;
            }
            let mounted = mounted.clone();
            wasm_bindgen_futures::spawn_local(async move {
                if mode == SaveMode::Debounced {
                    gloo_timers::future::TimeoutFuture::new(DEBOUNCE_MS).await;
                    if !mounted.get() {
                        return;
                    }
                    if save_request().1 != ticket {
                        return;
                    }
                }
                perform_save(
                    graph,
                    ui,
                    save_status,
                    error_msg,
                    current_config_agent,
                    mounted,
                )
                .await;
            });
        });
    }

    let graph_r = graph.read();
    let node = graph_r.nodes.get(&agent_id);
    let (title, addendum, model) = match node {
        Some(n) => (
            n.title.clone(),
            n.prompt_addendum.clone().unwrap_or_default(),
            n.model.clone().unwrap_or_default(),
        ),
        None => return rsx! {},
    };
    drop(graph_r);

    // Model picker entries come from Saturn's `/models` registry. The option
    // `value` is the registry entry's alias `id` (e.g. `kimi`). Saturn resolves
    // the alias to a fully-namespaced genai string at dispatch time. Labels
    // are enriched with the tier context that maps to each alias so the user
    // sees "Cheap (haiku)" rather than the bare "haiku" — the tier name is
    // the meaningful axis once they've set up the tier picker in Settings.
    let registry = models_registry.read();
    let tier_state = tier_models.read();
    // alias → tier names lookup. When multiple tiers map to the same alias
    // (e.g. Normal=Powerful=sonnet, common when the user only has Anthropic
    // keys), surface all of them joined with `/` so every tier is visible
    // — otherwise tiers further down the list silently disappear when they
    // overlap with earlier ones.
    let tiers_for_alias = |alias: &str| -> Vec<&'static str> {
        let mut tiers = Vec::new();
        if !alias.is_empty() {
            if tier_state.tiers.cheap == alias {
                tiers.push("Cheap");
            }
            if tier_state.tiers.normal == alias {
                tiers.push("Normal");
            }
            if tier_state.tiers.powerful == alias {
                tiers.push("Powerful");
            }
        }
        tiers
    };
    let stored_in_registry = model.is_empty() || registry.models.iter().any(|m| m.id == model);
    let registry_entries: Vec<(String, String, bool)> = registry
        .models
        .iter()
        .map(|m| {
            let tiers = tiers_for_alias(&m.id);
            let base = if tiers.is_empty() {
                m.label.clone()
            } else {
                format!("{} ({})", tiers.join("/"), m.label)
            };
            let label = if m.dispatchable {
                base
            } else {
                format!("{base} — no key")
            };
            (m.id.clone(), label, !m.dispatchable)
        })
        .collect();

    // What the agent's null-model path resolves to: the alias the user's
    // currently-selected default tier maps to. "Default (haiku)" is more
    // informative than the literal "Default (tier)" — the user sees what
    // their agent will dispatch with, not just an opaque "tier" word.
    let default_alias = match tier_state.default_tier {
        crate::models::TierName::Cheap => tier_state.tiers.cheap.clone(),
        crate::models::TierName::Normal => tier_state.tiers.normal.clone(),
        crate::models::TierName::Powerful => tier_state.tiers.powerful.clone(),
    };
    let default_label = if tier_state.loaded && !default_alias.is_empty() {
        format!("Default ({default_alias})")
    } else {
        // Tier-models hasn't loaded yet (initial fetch in flight) — keep the
        // generic copy. Re-renders once `loaded` flips true.
        "Default (tier)".to_string()
    };
    drop(tier_state);
    drop(registry);

    let agent_for_title = agent_id.clone();
    let agent_for_addendum = agent_id.clone();
    let agent_for_model = agent_id.clone();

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
                        let next = save_request().1 + 1;
                        save_request.set((SaveMode::Debounced, next));
                        save_status.set("");
                    },
                    onkeydown: move |evt| {
                        if evt.key() == Key::Enter {
                            evt.prevent_default();
                            let next = save_request().1 + 1;
                            save_request.set((SaveMode::Immediate, next));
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
                    "Appended to the base Saturn system prompt"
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
                        let next = save_request().1 + 1;
                        save_request.set((SaveMode::Debounced, next));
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
                        let next = save_request().1 + 1;
                        save_request.set((SaveMode::Debounced, next));
                        save_status.set("");
                    },
                    // "Default" sentinel — empty string serializes to JSON null
                    // in the agent body, which Saturn interprets as "use the
                    // configured default tier." Label resolves the alias the
                    // default tier currently points at so the user sees what
                    // the agent will actually dispatch with.
                    option {
                        value: "",
                        selected: model.is_empty(),
                        "{default_label}"
                    }
                    // Surface a stored value that the registry doesn't know
                    // about so the dropdown reflects reality (e.g. legacy
                    // raw genai names like `claude-opus-4-6` from before the
                    // alias refactor). Disabled so the user must replace it
                    // with a known entry to "fix" the agent.
                    if !stored_in_registry {
                        option {
                            value: "{model}",
                            selected: true,
                            disabled: true,
                            "{model} (unknown)"
                        }
                    }
                    for (value, label, is_disabled) in registry_entries.iter() {
                        option {
                            value: "{value}",
                            selected: value == &model,
                            disabled: *is_disabled,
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
                class: "flex items-center justify-end pt-2",

                {
                    // Saturn voice: primary action gold, saved feedback uses
                    // the --good semantic token with dark-bg text.
                    let (label, btn_class) = if status == "Saving..." {
                        ("Saving...", "text-xs px-3 py-1 bg-gray-700 text-mute rounded cursor-wait")
                    } else if status == "Saved" {
                        ("Saved!", "text-xs px-3 py-1 bg-good text-bg font-semibold rounded")
                    } else {
                        ("Save", "text-xs px-3 py-1 bg-gold hover:bg-amber text-bg font-semibold rounded transition-colors cursor-pointer")
                    };
                    let is_saving = status == "Saving...";
                    rsx! {
                        button {
                            class: "{btn_class}",
                            disabled: is_saving,
                            onclick: move |_| {
                                if !is_saving {
                                    let next = save_request().1 + 1;
                                    save_request.set((SaveMode::Immediate, next));
                                }
                            },
                            "{label}"
                        }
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

    // Skip save when the title is empty — Saturn requires a name, and for local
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
            // Saturn 409s a duplicate name (on both create and rename) with
            // `code: name_collision`. Surface a human line instead of the raw
            // wire error; everything else falls through verbatim.
            let msg = if e.contains("name_collision") {
                "This name already exists — rename that agent or pick a different name.".to_string()
            } else {
                e
            };
            error_msg.set(Some(msg));
            save_status.set("");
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
    let mut g = graph.write();
    if let Some(mut node) = g.nodes.remove(old_id) {
        node.id = new_id.to_string();
        g.nodes.insert(new_id.to_string(), node);
    }
    drop(g);

    let mut ui_w = ui.write();
    if ui_w.selected_node.as_deref() == Some(old_id) {
        ui_w.selected_node = Some(new_id.to_string());
    }
    if let Some(card) = ui_w.cards.remove(old_id) {
        ui_w.cards.insert(new_id.to_string(), card);
    }
}
