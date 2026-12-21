use saturn_app_client::surfaces::loadout::{ScoutConfig, Scouts};
use std::cell::Cell;
use std::rc::Rc;

use dioxus::prelude::*;

use crate::helpers::hooks::{use_mounted, Mounted};
use crate::models::{
    AgentNode, DraftsState, GraphState, ModelsState, NodePositions, TierModelsState, ToastState,
    UiState,
};
use crate::net::{api, ws};
use saturn_app_client::surfaces::settings::providers::ladder::EFFORTS;

const DEBOUNCE_MS: u32 = 1000;
/// How long the first-save "Saved!" flash stays up before reverting to "Save".
const JUST_SAVED_FLASH_MS: u32 = 2000;

/// One model-picker `<option>`: `(value /* alias id */, display label, disabled)`.
type ModelOption = (String, String, bool);
/// One `<optgroup>`: `(group heading, its options)`.
type ModelGroup = (String, Vec<ModelOption>);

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

/// `(inputs, scout selects)` locked. Inputs wait for the config fetch, whose
/// hydration would clobber earlier edits; scout overrides are PUT-only, so a
/// local draft's POST create would silently drop them.
fn input_locks(is_local: bool, prompt_loaded: bool) -> (bool, bool) {
    let inputs = !is_local && !prompt_loaded;
    (inputs, is_local || inputs)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum SaveStatus {
    Idle,
    Saving,
    Saved,
}

/// A re-keyed draft (local-N → UUID) carries `just_saved` to flash "Saved".
fn initial_save_status(agent_id: &str, just_saved: bool) -> SaveStatus {
    if just_saved && !agent_id.starts_with("local-") {
        SaveStatus::Saved
    } else {
        SaveStatus::Idle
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

    // Bumped per edit (Debounced) or Enter/Save (Immediate); newest ticket wins.
    let mut save_request = use_signal(|| (SaveMode::Debounced, 0u32));
    // Highest ticket persisted or in flight: stops hide/timer double saves.
    let mut last_save_ticket = use_signal(|| 0u32);
    let mut save_status = use_signal(|| SaveStatus::Idle);
    let mut mark_dirty = move || {
        let next = save_request().1 + 1;
        save_request.set((SaveMode::Debounced, next));
        save_status.set(SaveStatus::Idle);
    };
    let mut error_msg = use_signal(|| None::<String>);
    let mut prompt_loaded = use_signal(|| false);
    let mut current_config_agent = use_signal(String::new);
    // One-shot guard: seed the first-save flash once, not every render.
    let mut did_seed = use_signal(|| false);
    let mut toasts = use_context::<Signal<ToastState>>();

    // Checked after every `.await`: a save can re-key local-N → UUID and
    // unmount this view, and a stale timer would panic (ValueDroppedError).
    let mounted = use_mounted();

    // Set at most once so only one in-flight unmount timer POSTs the pending edit.
    let flushed_on_unmount: Rc<Cell<bool>> = use_hook(|| Rc::new(Cell::new(false)));

    let is_local = agent_id.starts_with("local-");

    // Reset on component reuse; a re-keyed draft seeds its "Saved" flash.
    if *current_config_agent.read() != agent_id {
        current_config_agent.set(agent_id.clone());
        prompt_loaded.set(false);
        save_request.set((SaveMode::Debounced, 0));
        last_save_ticket.set(0);
        error_msg.set(None);
        did_seed.set(false);

        let marked = ui.read().cards.get(&agent_id).is_some_and(|c| c.just_saved);
        save_status.set(initial_save_status(&agent_id, marked));
    }

    // Consume just-saved marker once; timer then reverts "Saved!" → "Save".
    if !did_seed() && save_status() == SaveStatus::Saved {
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
                if *s == SaveStatus::Saved {
                    *s = SaveStatus::Idle;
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
                    // Unlocking a view that moved on would open the
                    // pre-hydration window for the wrong agent.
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

    // Debounced saves wait, then recheck their ticket; local drafts save only
    // on Enter/Create.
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
                        // save_agent is unmount-safe; one timer claims the flush.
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
            // Live read, not a captured bool: correct across component reuse.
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
        || matches!(
            scout_model.as_str(),
            "@chat" | "cheap" | "normal" | "powerful"
        )
        || grouped_entries
            .iter()
            .any(|(_, v)| v.iter().any(|(id, _, _)| id == &scout_model));

    let agent_for_model = agent_id.clone();
    // One optional text field edit: empty clears it; the save then debounces.
    let set_field = |apply: fn(&mut AgentNode, Option<String>)| {
        let id = agent_id.clone();
        move |value: String| {
            if let Some(node) = graph.write().nodes.get_mut(&id) {
                apply(node, (!value.is_empty()).then_some(value));
            }
            mark_dirty();
        }
    };
    let mut set_addendum = set_field(|node, value| node.prompt_addendum = value);

    let status = save_status();

    let (inputs_locked, scout_locked) = input_locks(is_local, prompt_loaded());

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
                    oninput: move |evt| set_addendum(evt.value()),
                }
            }

            div {
                class: "grid grid-cols-2 gap-3",
                ConfigSelect {
                    label: "Model",
                    hint: "Override the tier default",
                    disabled: inputs_locked,
                    value: model_value.clone(),
                    on_value: move |value: String| {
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
                        mark_dirty();
                    },
                    // Empty value = saved default; label shows the alias.
                    option {
                        value: "",
                        selected: model.is_empty() && model_tier.is_none(),
                        "{default_label}"
                    }
                    // Unregistered stored value (legacy names): disabled to force a replace.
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

                // Forwarded to genai as-is; empty inherits the global default.
                ConfigSelect {
                    label: "Reasoning effort",
                    hint: "Override the global default",
                    disabled: inputs_locked,
                    value: reasoning_effort.clone(),
                    on_value: set_field(|node, value| node.reasoning_effort = value),
                    EffortOptions { current: reasoning_effort.clone(), default_label: "Default" }
                }
            }

            div {
                class: "grid grid-cols-2 gap-3",
                // Tier keywords are valid here; the scout resolver maps them at fork time.
                ConfigSelect {
                    label: "Skill scout model",
                    hint: if is_local {
                        "Available once the agent is created"
                    } else {
                        "Model for skill-scout reviews"
                    },
                    disabled: scout_locked,
                    value: scout_model.clone(),
                    on_value: set_field(|node, value| node.skill_scout_model = value),
                    option { value: "", selected: scout_model.is_empty(), "Global – inherited" }
                    option { value: "@chat", selected: scout_model == "@chat", "Identical to chat" }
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

                ConfigSelect {
                    label: "Scout reasoning effort",
                    hint: if is_local {
                        "Available once the agent is created"
                    } else {
                        "Effort for skill-scout reviews"
                    },
                    disabled: scout_locked,
                    value: scout_effort.clone(),
                    on_value: set_field(|node, value| node.skill_scout_reasoning_effort = value),
                    // Empty: the scout inherits this agent's effort.
                    EffortOptions { current: scout_effort.clone(), default_label: "Default (agent's)" }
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
                    let (label, btn_class) = match status {
                        SaveStatus::Saving => ("Saving...", "text-xs px-3 py-1 bg-gray-700 text-mute rounded cursor-wait"),
                        SaveStatus::Saved => ("Saved!", "text-xs px-3 py-1 bg-good text-bg font-semibold rounded"),
                        SaveStatus::Idle => ("Save", "text-xs px-3 py-1 bg-gold hover:bg-amber text-bg font-semibold rounded transition-colors cursor-pointer"),
                    };
                    let is_saving = status == SaveStatus::Saving;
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
    let SaveSignals {
        mut graph, mut ui, ..
    } = sig;
    let Some(node) = graph.read().nodes.get(&id).cloned() else {
        return Ok(None);
    };
    // Empty title = unsaved local draft waiting on the user; nothing to persist.
    if node.title.trim().is_empty() {
        return Ok(None);
    }
    let loaded = node.config_loaded;
    let is_local = id.starts_with("local-");
    let result = if is_local {
        api::create_agent(
            &node.title,
            node.prompt_addendum.as_deref(),
            node.model.as_deref(),
            node.reasoning_effort.as_deref(),
        )
        .await
    } else {
        // Un-hydrated node (config never fetched): omit the model fields, or
        // a rename would clear overrides /graph and SSE payloads don't carry.
        api::update_agent(
            &id,
            Some(&node.title),
            node.prompt_addendum.as_deref(),
            legacy_model_write(loaded, node.model_binding_edited, node.model.as_deref()),
            None,
            loaded.then_some(node.reasoning_effort.as_deref()),
            Scouts {
                skill: ScoutConfig {
                    model: loaded.then_some(node.skill_scout_model.as_deref()),
                    effort: loaded.then_some(node.skill_scout_reasoning_effort.as_deref()),
                },
                ..Default::default()
            },
        )
        .await
    };
    // Saturn 409s duplicates with `code: name_collision`.
    let resp = result.map_err(|e| {
        if e.contains("name_collision") {
            "This name already exists — rename that agent or pick a different name.".to_string()
        } else {
            e
        }
    })?;
    if !is_local {
        if let Some(live) = graph.write().nodes.get_mut(&id) {
            if node.model_binding_edited
                && live.model == node.model
                && live.model_tier == node.model_tier
            {
                live.model_binding_edited = false;
            }
        }
        return Ok(None);
    }
    replace_node_id(sig, &id, &resp.id);
    // The POST carried this node's full config: it is the server state.
    if let Some(live) = graph.write().nodes.get_mut(&resp.id) {
        live.config_loaded = true;
        live.model_binding_edited = false;
    }
    // replace_node_id unmounts this view; the re-seeded one flashes once.
    if let Ok(mut ui_w) = ui.try_write() {
        ui_w.card_mut(&resp.id).just_saved = true;
    }
    Ok(Some(resp.id))
}

/// Drives the Save button's status label around [`save_agent`]; called from
/// both the debounced and immediate (Enter/Save click) save paths.
async fn perform_save(
    sig: SaveSignals,
    mut save_status: Signal<SaveStatus>,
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

    save_status.set(SaveStatus::Saving);
    error_msg.set(None);

    let result = save_agent(sig, id).await;

    // save_agent may re-key local-N and unmount this view; guard first.
    if !mounted.get() {
        return;
    }
    match result {
        Ok(_) => save_status.set(SaveStatus::Saved),
        Err(msg) => {
            error_msg.set(Some(msg));
            save_status.set(SaveStatus::Idle);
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

/// Labeled select card; `on_value` receives the chosen option's value.
#[component]
fn ConfigSelect(
    #[props(into)] label: String,
    #[props(into)] hint: String,
    disabled: bool,
    value: String,
    on_value: EventHandler<String>,
    children: Element,
) -> Element {
    rsx! {
        div {
            class: "flex flex-col gap-1.5",
            label {
                class: "text-xs font-medium text-gray-400 uppercase tracking-wider",
                "{label}"
            }
            p {
                class: "text-xs text-gray-500 flex-1",
                "{hint}"
            }
            select {
                class: "w-full px-3 py-2 bg-gray-800 border border-gray-600 rounded-md \
                        text-sm text-gray-200 disabled:opacity-50 \
                        focus:outline-none focus:border-blue-500 focus:ring-1 focus:ring-blue-500",
                disabled,
                value: "{value}",
                onchange: move |evt| on_value.call(evt.value()),
                {children}
            }
        }
    }
}

/// Default option plus the shared reasoning-effort levels.
#[component]
fn EffortOptions(current: String, default_label: &'static str) -> Element {
    rsx! {
        option { value: "", selected: current.is_empty(), "{default_label}" }
        for (id, label) in EFFORTS {
            option { value: id, selected: current == id, "{label}" }
        }
    }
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
    fn scout_selects_lock_on_local_drafts_and_inputs_until_hydrated() {
        assert_eq!(input_locks(true, false), (false, true));
        assert_eq!(input_locks(true, true), (false, true));
        assert_eq!(input_locks(false, false), (true, true));
        assert_eq!(input_locks(false, true), (false, false));
    }

    #[test]
    fn only_a_rekeyed_server_agent_seeds_the_saved_flash() {
        assert_eq!(initial_save_status("abc-123-uuid", true), SaveStatus::Saved);
        assert_eq!(initial_save_status("abc-123-uuid", false), SaveStatus::Idle);
        // A still-local id was never re-keyed; a stray marker must not flash.
        assert_eq!(initial_save_status("local-3", true), SaveStatus::Idle);
    }
}
