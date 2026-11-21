use std::cell::Cell;
use std::rc::Rc;

use dioxus::prelude::*;

use crate::helpers::hooks::{use_mounted, Mounted};
use crate::models::{
    DraftsState, GraphState, ModelsState, NodePositions, TierModelsState, ToastState, UiState,
};
use crate::net::{api, ws};

const DEBOUNCE_MS: u32 = 1000;
/// How long the first-save "Saved!" flash stays up before reverting to "Save".
const JUST_SAVED_FLASH_MS: u32 = 2000;

/// One model-picker `<option>`: `(value /* alias id */, display label, disabled)`.
type ModelOption = (String, String, bool);
/// One `<optgroup>`: `(group heading, its options)`.
type ModelGroup = (String, Vec<ModelOption>);

/// Scout overrides are PUT-only server-side — a local draft's POST create
/// would silently drop them, so those selects stay locked until re-keyed.
fn scout_inputs_locked(is_local: bool, base_locked: bool) -> bool {
    is_local || base_locked
}

/// Only deliberate picker intent can write a binding. Rename, unmount and
/// unrelated saves must not echo even a hydrated direct/default snapshot:
/// another tab may have changed it to a tier since that snapshot was fetched.
fn legacy_model_write(loaded: bool, edited: bool, model: Option<&str>) -> Option<Option<&str>> {
    (loaded && edited).then_some(model)
}

/// Disjoint picker values keep arbitrary direct aliases separate from tiers.
fn legacy_model_value(model: Option<&str>, tier: Option<&str>) -> String {
    if let Some(tier) = tier {
        format!("tier:{tier}")
    } else {
        model
            .map(|model| format!("model:{model}"))
            .unwrap_or_default()
    }
}

/// Initial `save_status` for a (re-)seeded ConfigView: `"Saved"` when the
/// agent carries a fresh `just_saved` marker (local-N → UUID re-key), else `""`.
fn initial_save_status(agent_id: &str, just_saved: bool) -> &'static str {
    if just_saved && !agent_id.starts_with("local-") {
        "Saved"
    } else {
        ""
    }
}

#[derive(Clone, Copy, PartialEq)]
enum SaveMode {
    Debounced,
    Immediate,
}

/// Signals [`save_agent`] needs: graph/ui/drafts for the local-N → UUID
/// re-key, positions + ws for persisting the draft's placement.
#[derive(Clone, Copy)]
pub(crate) struct SaveSignals {
    pub graph: Signal<GraphState>,
    pub ui: Signal<UiState>,
    pub positions: Signal<NodePositions>,
    pub ws_socket: Signal<Option<web_sys::WebSocket>>,
    pub drafts: Signal<DraftsState>,
}

#[component]
pub fn ConfigView(agent_id: String) -> Element {
    let mut graph = use_context::<Signal<GraphState>>();
    let mut ui = use_context::<Signal<UiState>>();
    let models_registry = use_context::<Signal<ModelsState>>();
    let tier_models = use_context::<Signal<TierModelsState>>();
    let positions = use_context::<Signal<NodePositions>>();
    let ws_socket = use_context::<Signal<Option<web_sys::WebSocket>>>();
    let drafts = use_context::<Signal<DraftsState>>();
    let save_signals = SaveSignals {
        graph,
        ui,
        positions,
        ws_socket,
        drafts,
    };

    // Ticket bumped per edit (Debounced) or Enter/Save (Immediate); the save
    // effect sleeps if Debounced then rechecks the ticket for supersession.
    let mut save_request = use_signal(|| (SaveMode::Debounced, 0u32));
    // Highest ticket persisted/in-flight; lets flush-on-hide detect a pending
    // edit and lets the debounce timer skip an already-flushed save.
    let mut last_save_ticket = use_signal(|| 0u32);
    let mut save_status = use_signal(|| "");
    let mut error_msg = use_signal(|| None::<String>);
    let mut prompt_loaded = use_signal(|| false);
    let mut current_config_agent = use_signal(String::new);
    let mut confirming_delete = use_signal(|| false);
    // One-shot guard: seed the first-save flash once, not every render.
    let mut did_seed = use_signal(|| false);
    let mut toasts = use_context::<Signal<ToastState>>();

    // Checked after every `.await` — save can re-key local-N→UUID, unmounting
    // this view; without the guard, a stale timer panics (ValueDroppedError).
    let mounted = use_mounted();

    // Set at most once so only one in-flight unmount timer POSTs the pending edit.
    let flushed_on_unmount: Rc<Cell<bool>> = use_hook(|| Rc::new(Cell::new(false)));

    let is_local = agent_id.starts_with("local-");

    // Reset on agent switch (component reuse); a re-keyed local draft routes
    // back here — seed "Saved" if it stashed `just_saved`, flashing like normal.
    if *current_config_agent.read() != agent_id {
        current_config_agent.set(agent_id.clone());
        prompt_loaded.set(false);
        save_request.set((SaveMode::Debounced, 0));
        last_save_ticket.set(0);
        error_msg.set(None);
        confirming_delete.set(false);
        did_seed.set(false);

        let marked = ui.read().cards.get(&agent_id).is_some_and(|c| c.just_saved);
        save_status.set(initial_save_status(&agent_id, marked));
    }

    // Consume just-saved marker once; timer then reverts "Saved!" → "Save".
    if !did_seed() && save_status() == "Saved" {
        did_seed.set(true);
        if let Ok(mut ui_w) = ui.try_write() {
            if let Some(card) = ui_w.cards.get_mut(&agent_id) {
                card.just_saved = false;
            }
        }
        let mounted = mounted.clone();
        let mut save_status = save_status;
        wasm_bindgen_futures::spawn_local(async move {
            gloo_timers::future::TimeoutFuture::new(JUST_SAVED_FLASH_MS).await;
            if !mounted.get() {
                return;
            }
            // Only revert if still "Saved" (don't clobber a fresher status).
            if let Ok(mut s) = save_status.try_write() {
                if *s == "Saved" {
                    *s = "";
                }
            }
        });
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
                        node.model_tier = resp.model_tier;
                        node.model_binding_edited = false;
                        node.reasoning_effort = resp.reasoning_effort;
                        node.skill_scout_model = resp.skill_scout_model;
                        node.skill_scout_reasoning_effort = resp.skill_scout_reasoning_effort;
                        node.config_loaded = true;
                    }
                    // Stale continuation (view switched agents mid-fetch, or
                    // unmounted): the node write above is still valid, but
                    // unlocking would open the pre-hydration window for the
                    // wrong agent. try_peek: the signal may be dropped by now.
                    if !matches!(current_config_agent.try_peek(), Ok(c) if *c == id) {
                        return;
                    }
                    if let Ok(mut p) = prompt_loaded.try_write() {
                        *p = true;
                    }
                }
                Err(e) => {
                    // Suppress the toast for an agent the view already left.
                    if !matches!(current_config_agent.try_peek(), Ok(c) if *c == id) {
                        return;
                    }
                    crate::helpers::errors::report_api_error(&mut toasts, "Load agent config", e);
                }
            }
        });
    });

    // Debounced waits DEBOUNCE_MS then rechecks ticket for supersession (Immediate
    // skips the wait); local-* agents skip Debounced, saving only on Enter/Create.
    {
        let mounted = mounted.clone();
        let aid = agent_id.clone();
        let flushed_on_unmount = flushed_on_unmount.clone();
        use_effect(move || {
            let (mode, ticket) = save_request();
            if ticket == 0 {
                return;
            }
            if mode == SaveMode::Debounced && aid.starts_with("local-") {
                return;
            }
            let mounted = mounted.clone();
            let aid_for_save = aid.clone();
            let flushed_on_unmount = flushed_on_unmount.clone();
            wasm_bindgen_futures::spawn_local(async move {
                if mode == SaveMode::Debounced {
                    gloo_timers::future::TimeoutFuture::new(DEBOUNCE_MS).await;
                    if !mounted.get() {
                        // Unmounted mid-debounce: call save_agent directly
                        // (unmount-safe); claim_unmount_flush dedups timers.
                        if crate::helpers::hooks::claim_unmount_flush(&flushed_on_unmount) {
                            let _ = save_agent(save_signals, aid_for_save).await;
                        }
                        return;
                    }
                    if save_request().1 != ticket {
                        return;
                    }
                    // May already be persisted by flush-on-hide; don't re-POST.
                    if last_save_ticket() == ticket {
                        return;
                    }
                }
                last_save_ticket.set(ticket);
                perform_save(
                    save_signals,
                    save_status,
                    error_msg,
                    current_config_agent,
                    mounted,
                )
                .await;
            });
        });
    }

    // Flush a pending debounced edit on page hide/unload so a fast tab-switch
    // doesn't drop it. Local drafts never debounce, so nothing to flush.
    {
        let mounted = mounted.clone();
        crate::helpers::hooks::use_flush_on_hide(move || {
            let ticket = match save_request.try_read() {
                Ok(r) => r.1,
                Err(_) => return,
            };
            let persisted = match last_save_ticket.try_read() {
                Ok(p) => *p,
                Err(_) => return,
            };
            // Read live from the signal (not a captured bool) — correct even on reuse.
            let is_local_now = match current_config_agent.try_read() {
                Ok(a) => a.starts_with("local-"),
                Err(_) => return,
            };
            if is_local_now || !crate::helpers::hooks::has_pending_save(ticket, persisted) {
                return;
            }
            if let Ok(mut p) = last_save_ticket.try_write() {
                *p = ticket;
            }
            let mounted = mounted.clone();
            wasm_bindgen_futures::spawn_local(async move {
                perform_save(
                    save_signals,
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
    let (addendum, model, model_tier, reasoning_effort, scout_model, scout_effort) = match node {
        Some(n) => (
            n.prompt_addendum.clone().unwrap_or_default(),
            n.model.clone().unwrap_or_default(),
            n.model_tier.clone(),
            n.reasoning_effort.clone().unwrap_or_default(),
            n.skill_scout_model.clone().unwrap_or_default(),
            n.skill_scout_reasoning_effort.clone().unwrap_or_default(),
        ),
        None => return rsx! {},
    };
    drop(graph_r);

    let model_value = legacy_model_value(
        (!model.is_empty()).then_some(model.as_str()),
        model_tier.as_deref(),
    );
    // Model picker sources Saturn's `/models` registry; option `value` is the
    // encoded alias `id` (resolved at dispatch), label tier-enriched.
    let registry = models_registry.read();
    let tier_state = tier_models.read();
    // alias → tier names; when multiple tiers share an alias (e.g.
    // Normal=Powerful=sonnet), join with `/` so none disappears behind another.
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
    // Bucket by `group` into one `<optgroup>` per provider; first-seen order
    // keeps built-ins (returned first by `/models`) above custom groups.
    let mut grouped_entries: Vec<ModelGroup> = Vec::new();
    for m in registry.models.iter() {
        let tiers = tiers_for_alias(&m.id);
        let base = if tiers.is_empty() {
            m.picker_label()
        } else {
            format!("{} ({})", tiers.join("/"), m.picker_label())
        };
        let label = if m.dispatchable {
            base
        } else {
            format!("{base} — no key")
        };
        let entry = (m.id.clone(), label, !m.dispatchable);
        let group_label = if m.group.is_empty() {
            "Models".to_string()
        } else {
            m.group.clone()
        };
        match grouped_entries.iter_mut().find(|(g, _)| g == &group_label) {
            Some((_, v)) => v.push(entry),
            None => grouped_entries.push((group_label, vec![entry])),
        }
    }

    // Default tier's alias, for a "Default (haiku)" label instead of raw "tier".
    let default_alias = tier_state.effective_model(None);
    let default_label = if tier_state.loaded && !default_alias.is_empty() {
        format!("Default ({default_alias})")
    } else {
        // Tier-models still loading — generic copy; re-renders once loaded.
        "Default (tier)".to_string()
    };
    drop(tier_state);
    drop(registry);

    // Scout picker accepts tier keywords (resolved at fork time) or any
    // registry id; a stored unknown value surfaces disabled, like the model picker.
    let scout_stored_known = scout_model.is_empty()
        || matches!(scout_model.as_str(), "cheap" | "normal" | "powerful")
        || grouped_entries
            .iter()
            .any(|(_, v)| v.iter().any(|(id, _, _)| id == &scout_model));

    let agent_for_addendum = agent_id.clone();
    let agent_for_model = agent_id.clone();
    let agent_for_effort = agent_id.clone();
    let agent_for_scout = agent_id.clone();
    let agent_for_scout_effort = agent_id.clone();

    let status = save_status();

    // Lock inputs until the config fetch lands: pre-hydration edits would be
    // clobbered by the fetch, and their saves omit the un-hydrated fields.
    let inputs_locked = !is_local && !prompt_loaded();
    let scout_locked = scout_inputs_locked(is_local, inputs_locked);

    rsx! {
        div {
            class: "h-full overflow-y-auto p-4 flex flex-col gap-4",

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
                            focus:outline-none focus:border-blue-500 focus:ring-1 focus:ring-blue-500 \
                            disabled:opacity-50",
                    placeholder: "Personality, role, constraints...",
                    disabled: inputs_locked,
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

            div {
                class: "grid grid-cols-2 gap-3",
                div {
                    class: "flex flex-col gap-1.5",
                    label {
                        class: "text-xs font-medium text-gray-400 uppercase tracking-wider",
                        "Model"
                    }
                    p {
                        class: "text-xs text-gray-500 flex-1",
                        "Override the tier default"
                    }
                    select {
                        class: "w-full px-3 py-2 bg-gray-800 border border-gray-600 rounded-md \
                                text-sm text-gray-200 disabled:opacity-50 \
                                focus:outline-none focus:border-blue-500 focus:ring-1 focus:ring-blue-500",
                        disabled: inputs_locked,
                        value: "{model_value}",
                        onchange: move |evt| {
                            let value = evt.value();
                            let model = if value.is_empty() {
                                None
                            } else if let Some(model) = value.strip_prefix("model:") {
                                Some(model.to_owned())
                            } else {
                                return;
                            };
                            if let Some(node) = graph.write().nodes.get_mut(&agent_for_model) {
                                node.model = model;
                                node.model_tier = None;
                                node.model_binding_edited = true;
                            }
                            let next = save_request().1 + 1;
                            save_request.set((SaveMode::Debounced, next));
                            save_status.set("");
                        },
                        // "Default" sentinel: empty string → JSON null → Saturn
                        // uses the configured default tier; label shows the alias.
                        option {
                            value: "",
                            selected: model.is_empty() && model_tier.is_none(),
                            "{default_label}"
                        }
                        // Surface a stored value unknown to the registry (e.g. legacy
                        // raw genai names); disabled to force replacing it.
                        if model_tier.is_some() || !stored_in_registry {
                            option {
                                value: "{model_value}",
                                selected: true,
                                disabled: true,
                                if let Some(tier) = model_tier.as_deref() {
                                    "Tier · {tier}"
                                } else {
                                    "{model} (unknown)"
                                }
                            }
                        }
                        for (group_label, entries) in grouped_entries.iter() {
                            optgroup {
                                label: "{group_label}",
                                for (value, label, is_disabled) in entries.iter() {
                                    option {
                                        value: "model:{value}",
                                        selected: model_tier.is_none() && value == &model,
                                        disabled: *is_disabled,
                                        "{label}"
                                    }
                                }
                            }
                        }
                    }
                }

                // Model-agnostic: forwarded to genai as-is (no-op for
                // non-reasoning models). Empty = inherit global default.
                div {
                    class: "flex flex-col gap-1.5",
                    label {
                        class: "text-xs font-medium text-gray-400 uppercase tracking-wider",
                        "Reasoning effort"
                    }
                    p {
                        class: "text-xs text-gray-500 flex-1",
                        "Override the global default"
                    }
                    select {
                        class: "w-full px-3 py-2 bg-gray-800 border border-gray-600 rounded-md \
                                text-sm text-gray-200 disabled:opacity-50 \
                                focus:outline-none focus:border-blue-500 focus:ring-1 focus:ring-blue-500",
                        disabled: inputs_locked,
                        value: "{reasoning_effort}",
                        onchange: move |evt| {
                            if let Some(node) = graph.write().nodes.get_mut(&agent_for_effort) {
                                let val = evt.value();
                                node.reasoning_effort = if val.is_empty() { None } else { Some(val) };
                            }
                            let next = save_request().1 + 1;
                            save_request.set((SaveMode::Debounced, next));
                            save_status.set("");
                        },
                        option { value: "", selected: reasoning_effort.is_empty(), "Default" }
                        option { value: "off", selected: reasoning_effort == "off", "Off" }
                        option { value: "low", selected: reasoning_effort == "low", "Low" }
                        option { value: "medium", selected: reasoning_effort == "medium", "Medium" }
                        option { value: "high", selected: reasoning_effort == "high", "High" }
                        // Anthropic-only tiers; runtime clamps to high elsewhere.
                        option { value: "xhigh", selected: reasoning_effort == "xhigh", "XHigh" }
                        option { value: "max", selected: reasoning_effort == "max", "Max" }
                    }
                }
            }

            div {
                class: "grid grid-cols-2 gap-3",
                // Tier keywords are valid values here (unlike the agent model):
                // the scout resolver maps them to concrete models at fork time.
                div {
                    class: "flex flex-col gap-1.5",
                    label {
                        class: "text-xs font-medium text-gray-400 uppercase tracking-wider",
                        "Skill scout model"
                    }
                    p {
                        class: "text-xs text-gray-500 flex-1",
                        if is_local {
                            "Available once the agent is created"
                        } else {
                            "Model for skill-scout reviews"
                        }
                    }
                    select {
                        class: "w-full px-3 py-2 bg-gray-800 border border-gray-600 rounded-md \
                                text-sm text-gray-200 disabled:opacity-50 \
                                focus:outline-none focus:border-blue-500 focus:ring-1 focus:ring-blue-500",
                        disabled: scout_locked,
                        value: "{scout_model}",
                        onchange: move |evt| {
                            if let Some(node) = graph.write().nodes.get_mut(&agent_for_scout) {
                                let val = evt.value();
                                node.skill_scout_model = if val.is_empty() { None } else { Some(val) };
                            }
                            let next = save_request().1 + 1;
                            save_request.set((SaveMode::Debounced, next));
                            save_status.set("");
                        },
                        option { value: "", selected: scout_model.is_empty(), "Default (canvas scout model)" }
                        // Unknown stored value first, mirroring the model picker.
                        if !scout_stored_known {
                            option {
                                value: "{scout_model}",
                                selected: true,
                                disabled: true,
                                "{scout_model} (unknown)"
                            }
                        }
                        optgroup {
                            label: "Tiers",
                            option { value: "cheap", selected: scout_model == "cheap", "Cheap tier" }
                            option { value: "normal", selected: scout_model == "normal", "Normal tier" }
                            option { value: "powerful", selected: scout_model == "powerful", "Powerful tier" }
                        }
                        for (group_label, entries) in grouped_entries.iter() {
                            optgroup {
                                label: "{group_label}",
                                for (value, label, is_disabled) in entries.iter() {
                                    option {
                                        value: "{value}",
                                        selected: value == &scout_model,
                                        disabled: *is_disabled,
                                        "{label}"
                                    }
                                }
                            }
                        }
                    }
                }

                div {
                    class: "flex flex-col gap-1.5",
                    label {
                        class: "text-xs font-medium text-gray-400 uppercase tracking-wider",
                        "Scout reasoning effort"
                    }
                    p {
                        class: "text-xs text-gray-500 flex-1",
                        if is_local {
                            "Available once the agent is created"
                        } else {
                            "Effort for skill-scout reviews"
                        }
                    }
                    select {
                        class: "w-full px-3 py-2 bg-gray-800 border border-gray-600 rounded-md \
                                text-sm text-gray-200 disabled:opacity-50 \
                                focus:outline-none focus:border-blue-500 focus:ring-1 focus:ring-blue-500",
                        disabled: scout_locked,
                        value: "{scout_effort}",
                        onchange: move |evt| {
                            if let Some(node) = graph.write().nodes.get_mut(&agent_for_scout_effort) {
                                let val = evt.value();
                                node.skill_scout_reasoning_effort =
                                    if val.is_empty() { None } else { Some(val) };
                            }
                            let next = save_request().1 + 1;
                            save_request.set((SaveMode::Debounced, next));
                            save_status.set("");
                        },
                        // Empty = the scout inherits this agent's effort.
                        option { value: "", selected: scout_effort.is_empty(), "Default (agent's)" }
                        option { value: "off", selected: scout_effort == "off", "Off" }
                        option { value: "low", selected: scout_effort == "low", "Low" }
                        option { value: "medium", selected: scout_effort == "medium", "Medium" }
                        option { value: "high", selected: scout_effort == "high", "High" }
                        // Anthropic-only tiers; runtime clamps to high elsewhere.
                        option { value: "xhigh", selected: scout_effort == "xhigh", "XHigh" }
                        option { value: "max", selected: scout_effort == "max", "Max" }
                    }
                }
            }

            if let Some(ref err) = error_msg() {
                p {
                    class: "text-xs text-red-400",
                    "{err}"
                }
            }

            div {
                class: "flex items-center justify-end pt-2",

                {
                    // Saturn voice: gold for primary action, --good token for "Saved".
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

/// Persist the agent's graph-node state: create if local (re-keys local-N →
/// UUID, stashes `just_saved`) else update; no-op on empty title. Context-only,
/// safe post-unmount. `Ok(Some(new_id))` on create, `Ok(None)` no-op/update.
pub(crate) async fn save_agent(sig: SaveSignals, id: String) -> Result<Option<String>, String> {
    let SaveSignals { graph, mut ui, .. } = sig;
    let (
        title,
        addendum,
        model,
        model_tier,
        model_binding_edited,
        reasoning_effort,
        scout_model,
        scout_effort,
        config_loaded,
    ) = {
        let g = graph.read();
        match g.nodes.get(&id) {
            Some(n) => (
                n.title.clone(),
                n.prompt_addendum.clone(),
                n.model.clone(),
                n.model_tier.clone(),
                n.model_binding_edited,
                n.reasoning_effort.clone(),
                n.skill_scout_model.clone(),
                n.skill_scout_reasoning_effort.clone(),
                n.config_loaded,
            ),
            None => return Ok(None),
        }
    };

    // Empty title = unsaved local draft waiting on the user; nothing to persist.
    if title.trim().is_empty() {
        return Ok(None);
    }

    let is_local = id.starts_with("local-");
    let result = if is_local {
        api::create_agent(
            &title,
            addendum.as_deref(),
            model.as_deref(),
            reasoning_effort.as_deref(),
        )
        .await
    } else {
        // Un-hydrated node (config never fetched): omit the model fields, or
        // a rename would clear overrides /graph and SSE payloads don't carry.
        api::update_agent(
            &id,
            Some(&title),
            addendum.as_deref(),
            legacy_model_write(config_loaded, model_binding_edited, model.as_deref()),
            config_loaded.then_some(reasoning_effort.as_deref()),
            config_loaded.then_some(scout_model.as_deref()),
            config_loaded.then_some(scout_effort.as_deref()),
        )
        .await
    };

    match result {
        Ok(resp) => {
            if is_local {
                replace_node_id(sig, &id, &resp.id);
                // We just POSTed this node's full config — it is the server state.
                let mut graph_w = graph;
                if let Some(node) = graph_w.write().nodes.get_mut(&resp.id) {
                    node.config_loaded = true;
                    node.model_binding_edited = false;
                }
                // Stash a transient marker on the new UUID's card: replace_node_id
                // unmounts this view; the re-seeded ConfigView reads it to flash once.
                if let Ok(mut ui_w) = ui.try_write() {
                    ui_w.card_mut(&resp.id).just_saved = true;
                }
                Ok(Some(resp.id))
            } else {
                let mut graph_w = graph;
                if let Some(node) = graph_w.write().nodes.get_mut(&id) {
                    if model_binding_edited && node.model == model && node.model_tier == model_tier
                    {
                        node.model_binding_edited = false;
                    }
                }
                Ok(None)
            }
        }
        Err(e) => {
            // Saturn 409s duplicates with `code: name_collision`; surface a
            // human message instead of the raw wire error.
            let msg = if e.contains("name_collision") {
                "This name already exists — rename that agent or pick a different name.".to_string()
            } else {
                e
            };
            Err(msg)
        }
    }
}

/// Drives the Save button's status label around [`save_agent`]; called from
/// both the debounced and immediate (Enter/Save click) save paths.
async fn perform_save(
    sig: SaveSignals,
    mut save_status: Signal<&'static str>,
    mut error_msg: Signal<Option<String>>,
    current_config_agent: Signal<String>,
    mounted: Mounted,
) {
    let id = current_config_agent.read().clone();
    // Don't flash "Saving..." for an empty-title no-op (an unsaved local draft).
    let empty = {
        let g = sig.graph.read();
        g.nodes
            .get(&id)
            .map(|n| n.title.trim().is_empty())
            .unwrap_or(true)
    };
    if empty {
        return;
    }

    save_status.set("Saving...");
    error_msg.set(None);

    let result = save_agent(sig, id).await;

    // save_agent may re-key local-N → UUID, unmounting this view — guard before use.
    if !mounted.get() {
        return;
    }
    match result {
        Ok(_) => save_status.set("Saved"),
        Err(msg) => {
            error_msg.set(Some(msg));
            save_status.set("");
        }
    }
}

/// Replace a local node ID with a server-assigned UUID across all state, then
/// broadcast the placement so it persists across refreshes.
fn replace_node_id(sig: SaveSignals, old_id: &str, new_id: &str) {
    let SaveSignals {
        mut graph,
        mut ui,
        mut positions,
        ws_socket,
        mut drafts,
    } = sig;
    let mut g = graph.write();
    if let Some(mut node) = g.nodes.remove(old_id) {
        node.id = new_id.to_string();
        g.nodes.insert(new_id.to_string(), node);
    }
    drop(g);

    let placement = positions.write().rekey_for_broadcast(old_id, new_id);
    if let Some((x, y, pinned)) = placement {
        ws::send_message(
            &ws_socket,
            &ws::ClientMessage::PositionUpdate {
                node_id: new_id.to_string(),
                x,
                y,
                pinned,
            },
        );
    }

    ui.write().rekey_node(old_id, new_id);
    drafts.write().rekey_node(old_id, new_id);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_picker_distinguishes_arbitrary_direct_aliases_from_tiers() {
        let tier = legacy_model_value(None, Some("cheap"));
        assert_eq!(tier, "tier:cheap");
        assert_eq!(legacy_model_value(None, None), "");
        for alias in ["cheap", "@tier:cheap", "tier:cheap", "model:tier:cheap"] {
            let direct = legacy_model_value(Some(alias), None);
            assert_ne!(direct, tier);
            assert_eq!(direct.strip_prefix("model:"), Some(alias));
        }
    }

    #[test]
    fn legacy_rename_unmount_and_unrelated_saves_preserve_tier() {
        for stale_model in [None, Some("cheap"), Some("claude-sonnet-4-6")] {
            assert_eq!(legacy_model_write(true, false, stale_model), None);
        }
        assert_eq!(legacy_model_write(false, true, None), None);
        // Picker replacement clears the hydrated tier before saving; both
        // direct replacement and deliberate default retain explicit semantics.
        assert_eq!(
            legacy_model_write(true, true, Some("cheap")),
            Some(Some("cheap"))
        );
        assert_eq!(legacy_model_write(true, true, None), Some(None));
    }

    #[test]
    fn marker_seeds_saved_for_server_agent() {
        // First-spawn path: re-keyed UUID card carries the marker → flashes "Saved".
        assert_eq!(initial_save_status("abc-123-uuid", true), "Saved");
    }

    #[test]
    fn no_marker_means_blank() {
        // No marker (normal open of an existing agent) → plain "Save" state.
        assert_eq!(initial_save_status("abc-123-uuid", false), "");
    }

    #[test]
    fn local_draft_never_seeds_saved() {
        // A still-local id was never re-keyed; a stray marker must not flash "Saved".
        assert_eq!(initial_save_status("local-3", true), "");
    }

    #[test]
    fn scout_selects_lock_on_local_drafts() {
        // POST create has no scout fields — an editable draft select would
        // silently drop the choice on save.
        assert!(scout_inputs_locked(true, false));
        assert!(scout_inputs_locked(false, true));
        assert!(!scout_inputs_locked(false, false));
    }
}
