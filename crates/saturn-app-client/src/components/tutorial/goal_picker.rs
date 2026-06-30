//! Step 2 body: pick a goal, then — if this tenant has no LLM key yet — a BYOK +
//! model gate, all without leaving the modal so the chosen goal text survives.
//!
//! Flow: `GoalPhase` (prefilled prompt + chips + Spawn) → on Spawn, if a provider
//! key is already set we fire `on_spawn` immediately; otherwise we slide into the
//! gate (`KeyModelGate`) — paste a key, pick a model, then spawn. `on_spawn`
//! carries the final prompt plus the chosen model alias (`None` when the tenant
//! already had a key and keeps its existing default tier).

use dioxus::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

use crate::helpers::provider_models::{label_for, PROVIDERS};
use crate::models::{ModelEntry, ModelsState, ProviderKeysState, TierModelsState};
use crate::net::api;

const CUSTOM_GOAL_ID: &str = "tutorial-goal-custom";

/// rAF-deferred focus of the "Something else" text box. It mounts on the render
/// triggered by selecting Other, so focusing must wait a frame for it to exist.
fn focus_custom_goal() {
    let cb = Closure::once(move || {
        if let Some(ta) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id(CUSTOM_GOAL_ID))
            .and_then(|el| el.dyn_into::<web_sys::HtmlTextAreaElement>().ok())
        {
            let _ = ta.focus();
        }
    });
    if let Some(win) = web_sys::window() {
        let _ = win.request_animation_frame(cb.as_ref().unchecked_ref());
    }
    cb.forget();
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Goal,
    Gate,
}

/// Which goal the user has chosen: one of the presets by index, or the
/// free-text "Something else" box.
#[derive(Clone, Copy, PartialEq)]
enum Pick {
    Preset(usize),
    Other,
}

/// Resolve the staged goal from the current selection. A preset yields its full
/// prompt; "Something else" yields the trimmed custom text. `None` when nothing
/// usable is staged (blank custom text, or an out-of-range preset) — this drives
/// the Spawn button's disabled state.
fn resolve_goal(pick: Pick, chips: &[(String, String)], custom: &str) -> Option<String> {
    let goal = match pick {
        Pick::Preset(i) => chips.get(i).map(|c| c.1.clone()).unwrap_or_default(),
        Pick::Other => custom.trim().to_string(),
    };
    if goal.is_empty() {
        None
    } else {
        Some(goal)
    }
}

/// What the goal-picker hands back when the user commits. `model` is `Some(alias)`
/// only when the BYOK gate had them pick one; `None` means a key already existed
/// and the tenant keeps its current default tier.
#[derive(Clone, PartialEq)]
pub struct SpawnRequest {
    pub prompt: String,
    pub model: Option<String>,
}

#[component]
pub fn GoalPicker(
    chips: Vec<(String, String)>,
    on_spawn: Callback<SpawnRequest>,
    on_skip: Callback<()>,
) -> Element {
    // Goal text + which phase we're in are owned here so they survive the swap
    // between the goal UI and the gate UI (the staged goal is never lost). The
    // initial text is the first preset's prompt — pre-selected in `GoalPhase`.
    let initial = chips.first().map(|c| c.1.clone()).unwrap_or_default();
    let text = use_signal(move || initial);
    let phase = use_signal(|| Phase::Goal);

    match phase() {
        Phase::Goal => rsx! { GoalPhase { text, chips, on_spawn, phase } },
        Phase::Gate => rsx! { KeyModelGate { text, on_spawn, on_skip } },
    }
}

#[component]
fn GoalPhase(
    text: Signal<String>,
    chips: Vec<(String, String)>,
    on_spawn: Callback<SpawnRequest>,
    phase: Signal<Phase>,
) -> Element {
    let mut text = text;
    let mut phase = phase;
    let provider_keys = use_context::<Signal<ProviderKeysState>>();
    // First preset pre-selected so Spawn works in one click; the prefill is
    // recoverable because it IS a preset (no hidden default text to lose).
    let mut selected = use_signal(|| Pick::Preset(0));
    let mut custom = use_signal(String::new);

    let is_other = selected() == Pick::Other;
    let custom_now = custom.read().clone();
    let spawn_disabled = resolve_goal(selected(), &chips, &custom_now).is_none();
    let chips_for_spawn = chips.clone();

    rsx! {
        div {
            // 400px fits the card's content box (max-w-440 − p-5×2); min() keeps
            // it from overflowing the card on narrow viewports.
            class: "flex flex-col gap-3",
            style: "width: min(400px, 80vw);",
            div {
                h3 {
                    class: "font-mono text-[11px] text-gold font-bold mb-1",
                    style: "letter-spacing: 0.18em;",
                    "PICK A GOAL"
                }
                p {
                    class: "text-cream/70 text-xs",
                    "Give your agent something interesting. It'll build a team to handle it."
                }
            }
            // Preset goals + a "Something else" escape into free text. Picking a
            // row only stages the goal; the user confirms with Spawn.
            div {
                class: "flex flex-col gap-1.5",
                for (i, chip) in chips.iter().enumerate() {
                    OptionRow {
                        key: "{i}",
                        selected: selected() == Pick::Preset(i),
                        title: chip.0.clone(),
                        preview: Some(chip.1.clone()),
                        on_pick: move |_| selected.set(Pick::Preset(i)),
                    }
                }
                OptionRow {
                    key: "other",
                    selected: is_other,
                    title: "Something else\u{2026}".to_string(),
                    preview: None,
                    on_pick: move |_| {
                        selected.set(Pick::Other);
                        focus_custom_goal();
                    },
                }
            }
            // Free-text box — only when "Something else" is the active choice.
            if is_other {
                textarea {
                    id: CUSTOM_GOAL_ID,
                    class: "w-full h-24 p-2 text-sm text-cream resize-none focus:outline-none",
                    style: "background-color: rgba(0,0,0,0.3); border: 1px solid var(--border); border-radius: 2px;",
                    placeholder: "Describe your own goal\u{2026}",
                    value: "{custom}",
                    oninput: move |e| custom.set(e.value()),
                }
            }
            div {
                class: "flex justify-end",
                button {
                    r#type: "button",
                    class: "px-3 py-1.5 rounded-sm text-xs font-mono bg-gold text-bg hover:bg-amber font-medium cursor-pointer disabled:opacity-40 disabled:pointer-events-none",
                    disabled: spawn_disabled,
                    onclick: move |_| {
                        let custom_val = custom.read().clone();
                        let Some(prompt) = resolve_goal(selected(), &chips_for_spawn, &custom_val)
                        else {
                            return;
                        };
                        // Stage the goal so the gate phase reads the right text.
                        text.set(prompt.clone());
                        // Key already set → spawn now on the existing default
                        // tier. No key → drop into the BYOK + model gate so the
                        // swarm has something to dispatch on.
                        if provider_keys.read().summary.any_set() {
                            on_spawn.call(SpawnRequest { prompt, model: None });
                        } else {
                            phase.set(Phase::Gate);
                        }
                    },
                    "Spawn \u{2192}"
                }
            }
        }
    }
}

/// BYOK + model gate. Two reactive states keyed on whether any provider key is
/// set: paste-a-key, then (once the `provider_key.updated` SSE flips `any_set`)
/// pick-a-model. The model the user picks is handed to `on_spawn`, which pins
/// all three tiers to it so the orchestrator *and* its sub-agents dispatch on it.
#[component]
fn KeyModelGate(
    text: Signal<String>,
    on_spawn: Callback<SpawnRequest>,
    on_skip: Callback<()>,
) -> Element {
    let provider_keys = use_context::<Signal<ProviderKeysState>>();
    let models = use_context::<Signal<ModelsState>>();
    let tiers = use_context::<Signal<TierModelsState>>();

    let mut selected_provider = use_signal(|| default_provider(&models.read()));
    let mut selected_model = use_signal(String::new);
    let mut key_input = use_signal(String::new);
    let mut saving = use_signal(|| false);
    let mut error_msg = use_signal(|| None::<String>);

    let any_set = provider_keys.read().summary.any_set();
    let registry = models.read().models.clone();

    // Providers actually backed by registry models (today anthropic + moonshot),
    // in PROVIDERS display order. Clamp the selection to one that's available so
    // an async registry load can't strand us on a dead provider.
    let avail = available_providers(&registry);
    let provider = clamp(&selected_provider.read(), &avail, "anthropic");

    // Save the pasted key for the chosen provider. Mirrors settings_modal's
    // do_save (try_write guards so a mid-flight modal unmount can't panic).
    let mut do_save = move || {
        if saving() {
            return;
        }
        let value = key_input.read().trim().to_string();
        if value.is_empty() {
            error_msg.set(Some("Paste a key first.".into()));
            return;
        }
        let prov = selected_provider.read().clone();
        saving.set(true);
        error_msg.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            match api::set_provider_key(&prov, &value).await {
                Ok(()) => {
                    if let Ok(mut k) = key_input.try_write() {
                        *k = String::new();
                    }
                    // `any_set` flips via the provider_key.updated SSE and the
                    // registry refetches via models.updated — the model picker
                    // renders itself reactively, no further action here.
                }
                Err(e) => {
                    web_sys::console::warn_1(&format!("set_provider_key failed: {e}").into());
                    if let Ok(mut em) = error_msg.try_write() {
                        *em =
                            Some("Couldn't save that key — double-check it and try again.".into());
                    }
                }
            }
            if let Ok(mut s) = saving.try_write() {
                *s = false;
            }
        });
    };

    // Model options for the chosen provider + the default selection. Filter on
    // provider only (NOT `dispatchable`) so a just-saved key whose models.updated
    // refetch hasn't landed yet still lists its models — they ARE dispatchable
    // server-side the instant the key is stored.
    let model_opts: Vec<ModelEntry> = registry
        .iter()
        .filter(|m| m.provider == provider)
        .cloned()
        .collect();
    let default_model = tiers.read().tiers.normal.clone();
    let current_model = pick_model(&selected_model.read(), &model_opts, &default_model);

    rsx! {
        div {
            class: "flex flex-col gap-3",
            style: "width: min(400px, 80vw);",

            if !any_set {
                // ── Paste a key ──────────────────────────────────────────────
                div {
                    h3 {
                        class: "font-mono text-[11px] text-gold font-bold mb-1",
                        style: "letter-spacing: 0.18em;",
                        "ONE THING FIRST"
                    }
                    p {
                        class: "text-cream/70 text-xs",
                        "Saturn runs on your own LLM key — encrypted at rest, never echoed back. Your agents think with it."
                    }
                }
                div {
                    class: "flex gap-2",
                    select {
                        class: "flex-shrink-0 bg-gray-800 border border-gray-700 text-cream text-xs rounded px-2 py-1.5 focus:outline-none focus:border-gold",
                        value: "{provider}",
                        onchange: move |e| selected_provider.set(e.value()),
                        // `selected:` per option is load-bearing: a bare `value:`
                        // on a Dioxus <select> doesn't survive the re-render storm
                        // from the adjacent key field's oninput, and the selection
                        // snaps back. (Same fix as card/config.rs.)
                        for p in avail.iter() {
                            option {
                                value: "{p}",
                                selected: provider.as_str() == *p,
                                "{label_for(p)}"
                            }
                        }
                    }
                    input {
                        r#type: "password",
                        autocomplete: "off",
                        spellcheck: "false",
                        placeholder: "Paste API key…",
                        class: "flex-1 min-w-0 bg-gray-800 border border-gray-700 text-cream text-xs rounded px-2 py-1.5 font-mono focus:outline-none focus:border-gold",
                        value: "{key_input}",
                        oninput: move |e| key_input.set(e.value()),
                        onkeydown: move |e: KeyboardEvent| {
                            if e.key() == Key::Enter {
                                e.prevent_default();
                                do_save();
                            }
                        },
                    }
                    button {
                        r#type: "button",
                        class: "text-xs px-3 py-1.5 rounded font-medium disabled:opacity-50 flex-shrink-0",
                        class: if saving() { "text-mute/60 border border-gray-700 bg-transparent" } else { "text-bg bg-gold hover:bg-amber" },
                        disabled: saving(),
                        onclick: move |_| do_save(),
                        if saving() { "Saving…" } else { "Save" }
                    }
                }
                if let Some(err) = error_msg.read().clone() {
                    p { class: "text-xs text-red-400", "{err}" }
                }
            } else {
                // ── Pick a model ─────────────────────────────────────────────
                div {
                    h3 {
                        class: "font-mono text-[11px] text-gold font-bold mb-1",
                        style: "letter-spacing: 0.18em;",
                        "\u{2713} KEY SAVED"
                    }
                    p {
                        class: "text-cream/70 text-xs",
                        "Which model should your council think with?"
                    }
                }
                if model_opts.len() > 1 {
                    select {
                        class: "bg-gray-800 border border-gray-700 text-cream text-xs rounded px-2 py-1.5 focus:outline-none focus:border-gold",
                        value: "{current_model}",
                        onchange: move |e| selected_model.set(e.value()),
                        for m in model_opts.iter() {
                            option {
                                value: "{m.id}",
                                selected: current_model == m.id,
                                "{m.label}"
                            }
                        }
                    }
                } else if let Some(only) = model_opts.first() {
                    p { class: "text-cream/80 text-xs", "Model: {only.label}" }
                }
                div {
                    class: "flex justify-end",
                    button {
                        r#type: "button",
                        class: "px-3 py-1.5 rounded-sm text-xs font-mono bg-gold text-bg hover:bg-amber font-medium",
                        onclick: move |_| {
                            let prompt = text.read().clone();
                            // Empty options (e.g. registry failed to load) → spawn
                            // on the default tier rather than block onboarding.
                            let model = if current_model.is_empty() {
                                None
                            } else {
                                Some(current_model.clone())
                            };
                            on_spawn.call(SpawnRequest { prompt, model });
                        },
                        "Spawn the swarm \u{2192}"
                    }
                }
            }

            // The "won't BYOK" escape hatch — closes the whole tutorial.
            button {
                r#type: "button",
                class: "self-center text-[11px] text-cream/40 hover:text-cream/70 transition-colors",
                onclick: move |_| on_skip.call(()),
                "Skip for now"
            }
        }
    }
}

/// Providers that have at least one model in the registry, in PROVIDERS display
/// order. Empty registry → `[]` (caller falls back to a sane default).
fn available_providers(registry: &[ModelEntry]) -> Vec<&'static str> {
    PROVIDERS
        .iter()
        .map(|p| p.id)
        .filter(|id| registry.iter().any(|m| m.provider.as_str() == *id))
        .collect()
}

/// Default provider for the gate: Moonshot (Kimi) when available, else the first
/// available, else a bare "anthropic" so the dropdown is never empty.
fn default_provider(models: &ModelsState) -> String {
    let avail = available_providers(&models.models);
    if avail.contains(&"moonshot") {
        "moonshot".to_string()
    } else {
        avail.first().copied().unwrap_or("anthropic").to_string()
    }
}

/// Clamp a stored selection to one of `avail`, falling back to the first
/// available (or `fallback` if `avail` is empty). Guards against a stale
/// selection when the registry loads/changes underneath us.
fn clamp(selected: &str, avail: &[&'static str], fallback: &'static str) -> String {
    if avail.contains(&selected) {
        selected.to_string()
    } else {
        avail.first().copied().unwrap_or(fallback).to_string()
    }
}

/// Resolve the model selection: the stored pick if it's still a valid option,
/// else the tenant's normal-tier alias if that's an option, else the first
/// option (empty string when there are no options at all).
fn pick_model(selected: &str, opts: &[ModelEntry], default_alias: &str) -> String {
    if opts.iter().any(|m| m.id == selected) {
        selected.to_string()
    } else if opts.iter().any(|m| m.id == default_alias) {
        default_alias.to_string()
    } else {
        opts.first().map(|m| m.id.clone()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, provider: &str) -> ModelEntry {
        ModelEntry {
            id: id.into(),
            genai_name: format!("{provider}::{id}"),
            provider: provider.into(),
            label: id.into(),
            group: provider.into(),
            dispatchable: true,
        }
    }

    #[test]
    fn available_providers_follows_display_order_filtered_to_registry() {
        // PROVIDERS lists moonshot before anthropic, so both-present → moonshot
        // first. A provider with no registry models is dropped.
        let reg = vec![entry("sonnet", "anthropic"), entry("kimi", "moonshot")];
        assert_eq!(available_providers(&reg), vec!["moonshot", "anthropic"]);
        assert!(available_providers(&[]).is_empty());
    }

    #[test]
    fn default_provider_prefers_moonshot_else_first_else_fallback() {
        let both = ModelsState {
            models: vec![entry("sonnet", "anthropic"), entry("kimi", "moonshot")],
            loaded: true,
        };
        assert_eq!(default_provider(&both), "moonshot");
        let anthropic_only = ModelsState {
            models: vec![entry("sonnet", "anthropic")],
            loaded: true,
        };
        // Moonshot absent → first available (anthropic).
        assert_eq!(default_provider(&anthropic_only), "anthropic");
        let empty = ModelsState {
            models: vec![],
            loaded: true,
        };
        assert_eq!(default_provider(&empty), "anthropic");
    }

    #[test]
    fn moonshot_default_gate_preselects_kimi() {
        // Moonshot-default gate with an unset initial selection resolves the
        // model dropdown to kimi (moonshot's registry model), so the spawn
        // follows the moonshot key rather than an anthropic alias.
        let registry = vec![entry("sonnet", "anthropic"), entry("kimi", "moonshot")];
        let models = ModelsState {
            models: registry.clone(),
            loaded: true,
        };
        let provider = default_provider(&models);
        assert_eq!(provider, "moonshot");
        let opts: Vec<ModelEntry> = registry
            .iter()
            .filter(|m| m.provider == provider)
            .cloned()
            .collect();
        // Empty initial selection + an anthropic-tier default still lands on kimi.
        assert_eq!(pick_model("", &opts, "sonnet"), "kimi");
    }

    #[test]
    fn clamp_keeps_valid_else_first_else_fallback() {
        let avail = ["moonshot", "anthropic"];
        assert_eq!(clamp("anthropic", &avail, "anthropic"), "anthropic");
        assert_eq!(clamp("openai", &avail, "anthropic"), "moonshot"); // stale → first
        assert_eq!(clamp("openai", &[], "anthropic"), "anthropic"); // empty → fallback
    }

    fn sample_chips() -> Vec<(String, String)> {
        vec![
            ("Product".into(), "debate the best product".into()),
            ("Focus".into(), "what to focus on".into()),
        ]
    }

    #[test]
    fn resolve_goal_preset_returns_full_prompt() {
        let chips = sample_chips();
        assert_eq!(
            resolve_goal(Pick::Preset(0), &chips, ""),
            Some("debate the best product".to_string())
        );
        assert_eq!(
            resolve_goal(Pick::Preset(1), &chips, "ignored"),
            Some("what to focus on".to_string())
        );
    }

    #[test]
    fn resolve_goal_other_uses_trimmed_custom() {
        let chips = sample_chips();
        assert_eq!(
            resolve_goal(Pick::Other, &chips, "  build a thing  "),
            Some("build a thing".to_string())
        );
        // Blank custom text → nothing staged (Spawn stays disabled).
        assert_eq!(resolve_goal(Pick::Other, &chips, "   "), None);
    }

    #[test]
    fn resolve_goal_out_of_range_preset_is_none() {
        assert_eq!(resolve_goal(Pick::Preset(9), &sample_chips(), ""), None);
    }

    #[test]
    fn pick_model_prefers_stored_then_default_tier_then_first() {
        let opts = vec![
            entry("haiku", "anthropic"),
            entry("sonnet", "anthropic"),
            entry("opus", "anthropic"),
        ];
        assert_eq!(pick_model("opus", &opts, "sonnet"), "opus"); // stored valid
        assert_eq!(pick_model("gpt5", &opts, "sonnet"), "sonnet"); // stored stale → default tier
        assert_eq!(pick_model("gpt5", &opts, "gpt5"), "haiku"); // both stale → first
        assert_eq!(pick_model("x", &[], "y"), ""); // no options → empty (caller spawns on default tier)
    }
}

/// One selectable goal row: a radio glyph + title, with the full prompt as a
/// clamped muted preview (omitted for the "Something else" row). Border/bg live
/// in Tailwind classes (not inline `style`) so the unselected hover applies.
#[component]
fn OptionRow(
    selected: bool,
    title: String,
    preview: Option<String>,
    on_pick: EventHandler<()>,
) -> Element {
    let state_cls = if selected {
        "border-gold/70 bg-gold/10 text-cream"
    } else {
        "border-gray-700 bg-transparent text-cream/80 hover:border-gold/40 hover:bg-gold/5"
    };
    let glyph = if selected { "\u{25C9}" } else { "\u{25CB}" }; // ◉ selected, ○ not
    rsx! {
        button {
            r#type: "button",
            class: "text-left w-full px-2 py-1.5 border rounded-sm transition-colors cursor-pointer {state_cls}",
            onclick: move |_| on_pick.call(()),
            div {
                class: "flex items-center gap-1.5",
                span { class: "text-xs", "{glyph}" }
                span { class: "text-xs font-medium", "{title}" }
            }
            if let Some(p) = preview {
                p {
                    class: "text-[11px] text-cream/45 mt-0.5 line-clamp-2",
                    style: "padding-left: 1.25rem;",
                    "{p}"
                }
            }
        }
    }
}
