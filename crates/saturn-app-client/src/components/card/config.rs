use std::cell::Cell;
use std::rc::Rc;

use dioxus::prelude::*;

use crate::models::{GraphState, ModelsState, TierModelsState, ToastState, UiState};
use crate::net::api;

const DEBOUNCE_MS: u32 = 1000;
/// How long the first-save "Saved!" flash stays up before reverting to "Save".
const JUST_SAVED_FLASH_MS: u32 = 2000;

/// One model-picker `<option>`: `(value /* alias id */, display label, disabled)`.
type ModelOption = (String, String, bool);
/// One `<optgroup>`: `(group heading, its options)`.
type ModelGroup = (String, Vec<ModelOption>);

/// Decide the initial `save_status` for a (re-)seeded ConfigView. Returns
/// `"Saved"` when this agent carries a fresh `just_saved` marker (the local-N →
/// UUID re-key path), so the reused panel flashes "Saved!" on first spawn;
/// otherwise `""`. Pure so it can be unit-tested without a Dioxus runtime.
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

#[component]
pub fn ConfigView(agent_id: String) -> Element {
    let mut graph = use_context::<Signal<GraphState>>();
    let mut ui = use_context::<Signal<UiState>>();
    let models_registry = use_context::<Signal<ModelsState>>();
    let tier_models = use_context::<Signal<TierModelsState>>();

    // Monotonic ticket bumped on every keystroke (Debounced) and every Enter /
    // Save click (Immediate). The single save effect reads `(mode, ticket)`,
    // sleeps in Debounced mode, then re-checks the ticket to see if a newer
    // edit superseded it.
    let mut save_request = use_signal(|| (SaveMode::Debounced, 0u32));
    // Highest edit ticket that has already been persisted (or whose save is in
    // flight). Lets the flush-on-hide handler tell whether a debounced edit is
    // still pending, and lets the debounce timer skip a save the flush already
    // performed.
    let mut last_save_ticket = use_signal(|| 0u32);
    let mut save_status = use_signal(|| "");
    let mut error_msg = use_signal(|| None::<String>);
    let mut prompt_loaded = use_signal(|| false);
    let mut current_config_agent = use_signal(String::new);
    let mut confirming_delete = use_signal(|| false);
    // One-shot guard so the first-save "Saved!" flash is seeded once per
    // matching agent id, not re-seeded on every render of the reused panel.
    let mut did_seed = use_signal(|| false);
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

    // Set at most once when a debounce timer wakes to find this ConfigView
    // already unmounted, so only one of several in-flight timers POSTs the
    // pending edit on the way out.
    let flushed_on_unmount: Rc<Cell<bool>> = use_hook(|| Rc::new(Cell::new(false)));

    let is_local = agent_id.starts_with("local-");

    // Reset state on agent switch (component reuse). Saving a local draft
    // re-keys the card local-N → UUID, which changes this component's prop and
    // routes through here; if that re-key stashed a `just_saved` marker on the
    // new UUID's card, seed the Save button to "Saved" so the first-spawn save
    // flashes "Saved!" like every subsequent save does.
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

    // One-shot consume of the just-saved marker: clear it so re-opening the
    // agent later doesn't re-flash, and arm a timer to revert "Saved!" → "Save".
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
            // Don't clobber a fresh "Saving..."/error the user kicked off
            // during the flash; only revert if we're still showing "Saved".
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
                        node.reasoning_effort = resp.reasoning_effort;
                    }
                    prompt_loaded.set(true);
                }
                Err(e) => {
                    crate::helpers::errors::report_api_error(&mut toasts, "Load agent config", e);
                }
            }
        });
    });

    // Unified save effect. Debounced waits DEBOUNCE_MS then checks for
    // supersession (newer ticket). Immediate skips the wait. Local-* agents
    // skip Debounced (they save only on Enter / Create click) but honour
    // Immediate so the create-button still works.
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
                        // Unmounted while the debounce slept — e.g. the card was
                        // switched from the Config tab to the Chat tab, tearing
                        // down this ConfigView. The edit still lives in the
                        // app-lifetime graph node but would otherwise be dropped
                        // (and clobbered by the refetch on the next mount).
                        // The component-local signals are gone, so route around
                        // perform_save: save_agent touches only the
                        // GraphState/UiState contexts and is safe post-unmount.
                        // claim_unmount_flush dedups the in-flight timers to one.
                        if crate::helpers::hooks::claim_unmount_flush(&flushed_on_unmount) {
                            let _ = save_agent(graph, ui, aid_for_save).await;
                        }
                        return;
                    }
                    if save_request().1 != ticket {
                        return;
                    }
                    // A flush-on-hide may have already persisted this edit while
                    // the timer slept; don't re-POST it.
                    if last_save_ticket() == ticket {
                        return;
                    }
                }
                last_save_ticket.set(ticket);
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

    // Flush a pending debounced edit the moment the page is hidden / unloaded,
    // so a fast tab-switch or click-away still persists instead of dropping the
    // edit when the debounce timer never elapses. Local drafts never debounce
    // (they save only on Enter / Create), so there's nothing to flush for them.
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
            // Derive local-draft status live from the agent signal — not a
            // captured per-render bool — so the gate is correct even if this
            // component is ever reused instead of remounted. A draft persists
            // only on Enter/Create, so there's nothing to flush for it.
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
    let (addendum, model, reasoning_effort) = match node {
        Some(n) => (
            n.prompt_addendum.clone().unwrap_or_default(),
            n.model.clone().unwrap_or_default(),
            n.reasoning_effort.clone().unwrap_or_default(),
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
    // Bucket entries by their `group` (provider family for built-ins, provider
    // display name for custom providers) so the picker renders one `<optgroup>`
    // per provider and custom models read under their own heading instead of
    // flat alongside the built-ins. First-seen order is preserved, which keeps
    // built-ins (returned first by `/models`) above the custom groups.
    let mut grouped_entries: Vec<ModelGroup> = Vec::new();
    for m in registry.models.iter() {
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

    let agent_for_addendum = agent_id.clone();
    let agent_for_model = agent_id.clone();
    let agent_for_effort = agent_id.clone();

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
                    for (group_label, entries) in grouped_entries.iter() {
                        optgroup {
                            label: "{group_label}",
                            for (value, label, is_disabled) in entries.iter() {
                                option {
                                    value: "{value}",
                                    selected: value == &model,
                                    disabled: *is_disabled,
                                    "{label}"
                                }
                            }
                        }
                    }
                }
            }

            // Reasoning effort selector. Model-agnostic: Saturn forwards the
            // value to genai, which no-ops it for models that can't reason.
            // Empty value = inherit the global default; explicit "off" forces
            // thinking off even when the global default is on.
            div {
                class: "flex flex-col gap-1.5",
                label {
                    class: "text-xs font-medium text-gray-400 uppercase tracking-wider",
                    "Reasoning effort"
                }
                p {
                    class: "text-xs text-gray-500",
                    "Override the global default for this agent"
                }
                select {
                    class: "w-full px-3 py-2 bg-gray-800 border border-gray-600 rounded-md \
                            text-sm text-gray-200 \
                            focus:outline-none focus:border-blue-500 focus:ring-1 focus:ring-blue-500",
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

/// Persist the agent's current graph-node state: create it if it's a local
/// draft (re-keying the node local-N → UUID and stashing the `just_saved`
/// marker), otherwise update the server-backed agent. Skips empty-title drafts.
/// Operates only on the app-lifetime GraphState/UiState contexts, so it needs
/// no mounted guard. Returns `Ok(Some(new_id))` when a draft was created,
/// `Ok(None)` on a no-op or update, `Err(msg)` on failure (name collisions
/// mapped to a human line). Shared by the Config-tab save effect and the card
/// header's inline name editor.
pub(crate) async fn save_agent(
    mut graph: Signal<GraphState>,
    mut ui: Signal<UiState>,
    id: String,
) -> Result<Option<String>, String> {
    let (title, addendum, model, reasoning_effort) = {
        let g = graph.read();
        match g.nodes.get(&id) {
            Some(n) => (
                n.title.clone(),
                n.prompt_addendum.clone(),
                n.model.clone(),
                n.reasoning_effort.clone(),
            ),
            None => return Ok(None),
        }
    };

    // Saturn requires a name; for local drafts the empty title is the "unsaved"
    // state waiting on the user, so there's nothing to persist yet.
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
        api::update_agent(
            &id,
            Some(&title),
            addendum.as_deref(),
            model.as_deref(),
            reasoning_effort.as_deref(),
        )
        .await
    };

    match result {
        Ok(resp) => {
            if is_local {
                replace_node_id(&mut graph, &mut ui, &id, &resp.id);
                // Stash a transient "just saved" marker on the *new* UUID's
                // card. `replace_node_id` re-keys the panel, unmounting the
                // saving ConfigView; the re-seeded one reads this marker (keyed
                // by `resp.id`, the server id) to flash "Saved!" once.
                if let Ok(mut ui_w) = ui.try_write() {
                    ui_w.card_mut(&resp.id).just_saved = true;
                }
                Ok(Some(resp.id))
            } else {
                Ok(None)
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
            Err(msg)
        }
    }
}

/// Config-tab save: drives the Save button's status label around
/// [`save_agent`]. Called from both the debounced auto-save effect and the
/// immediate-save effect (Enter / Save click).
async fn perform_save(
    graph: Signal<GraphState>,
    ui: Signal<UiState>,
    mut save_status: Signal<&'static str>,
    mut error_msg: Signal<Option<String>>,
    current_config_agent: Signal<String>,
    mounted: Rc<Cell<bool>>,
) {
    let id = current_config_agent.read().clone();
    // Don't flash "Saving..." for an empty-title no-op (an unsaved local draft).
    let empty = {
        let g = graph.read();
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

    let result = save_agent(graph, ui, id).await;

    // `save_agent` may have re-keyed the card (local-N → UUID), unmounting this
    // ConfigView and dropping `save_status`/`error_msg`. Guard before touching
    // them; the `just_saved` marker carries "Saved!" to the re-seeded survivor.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_seeds_saved_for_server_agent() {
        // First-spawn path: the re-keyed UUID card carries the marker → the
        // re-seeded ConfigView flashes "Saved".
        assert_eq!(initial_save_status("abc-123-uuid", true), "Saved");
    }

    #[test]
    fn no_marker_means_blank() {
        // No marker (normal open of an existing agent) → plain "Save" state.
        assert_eq!(initial_save_status("abc-123-uuid", false), "");
    }

    #[test]
    fn local_draft_never_seeds_saved() {
        // A still-local id can never have been re-keyed, so even a stray marker
        // must not flash "Saved" on the unsaved draft.
        assert_eq!(initial_save_status("local-3", true), "");
    }
}
