use dioxus::prelude::*;

use crate::components::shell::settings_modal::save_flow::{finish_write, flash_saved};
use crate::helpers::provider_models::prefill_tiers;
use crate::models::{
    ModelsState, ProviderKeysState, TierModels, TierModelsState, TierName, ToastKind, ToastState,
};
use crate::net::api;
use saturn_app_client::surfaces::settings::providers::ladder::effort_label;

/// Effort levels the tier's chosen model accepts. Empty when the model is not
/// adjustable or not in the registry — unknown models get no invented levels.
fn model_effort_levels(models: &ModelsState, model: &str) -> Vec<String> {
    models
        .models
        .iter()
        .find(|entry| entry.id == model || entry.genai_name == model)
        .map(|entry| entry.effort_levels())
        .unwrap_or_default()
}

/// Stored per-tier effort. Outer `None` = server has no per-tier efforts
/// (older Saturn); inner `None` = the tier's model is not effort-adjustable.
fn stored_tier_effort(tiers: &TierModels, tier: TierName) -> Option<Option<String>> {
    let efforts = tiers.efforts.as_ref()?;
    Some(match tier {
        TierName::Cheap => efforts.cheap.clone(),
        TierName::Normal => efforts.normal.clone(),
        TierName::Powerful => efforts.powerful.clone(),
    })
}

/// Sparse tier-models body writing only `tier`'s effort. `None` when `level`
/// is already stored or the tier's model does not support it.
fn tier_effort_body(
    tier: TierName,
    level: &str,
    levels: &[String],
    current: Option<&str>,
) -> Option<serde_json::Value> {
    if current == Some(level) || !levels.iter().any(|l| l == level) {
        return None;
    }
    let mut efforts = serde_json::Map::new();
    efforts.insert(tier.as_str().into(), level.into());
    let mut body = serde_json::Map::new();
    body.insert("efforts".into(), efforts.into());
    Some(body.into())
}

#[component]
pub fn TierModelsSection() -> Element {
    let provider_keys = use_context::<Signal<ProviderKeysState>>();
    let mut tier_models = use_context::<Signal<TierModelsState>>();
    let models_registry = use_context::<Signal<ModelsState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut saving = use_signal(|| false);
    let just_saved = use_signal(|| false);

    let summary = provider_keys.read().summary.clone();
    // Dispatchable set: Saturn's /models registry, a live BYOK-state snapshot.
    let aliases = models_registry.read().dispatchable_ids();
    let state = tier_models.read().clone();

    let (pf_cheap, pf_normal, pf_powerful) = prefill_tiers(&summary);
    let prefill_available = pf_cheap.is_some() || pf_normal.is_some() || pf_powerful.is_some();

    // Hide the button when current tiers already match the recommendation.
    let prefill_would_change = (pf_cheap.is_some_and(|v| v != state.tiers.cheap))
        || (pf_normal.is_some_and(|v| v != state.tiers.normal))
        || (pf_powerful.is_some_and(|v| v != state.tiers.powerful));

    // Skip if a recommended alias isn't dispatchable yet (registry not loaded).
    let prefill_aliases_dispatchable = [pf_cheap, pf_normal, pf_powerful]
        .iter()
        .flatten()
        .all(|alias| aliases.iter().any(|a| a == alias));

    // Removed-key tiers drive the warning banner instead of a dispatch-time error.
    let broken_tiers: Vec<&'static str> = [
        ("Cheap", &state.tiers.cheap),
        ("Normal", &state.tiers.normal),
        ("Powerful", &state.tiers.powerful),
    ]
    .iter()
    .filter(|(_, alias)| !alias.is_empty() && !aliases.iter().any(|a| a == *alias))
    .map(|(name, _)| *name)
    .collect();
    let broken_tiers_list = broken_tiers.join(", ");

    let do_prefill = move |_| {
        if saving() {
            return;
        }
        saving.set(true);
        tier_models.write().tier_models_pending += 1;
        wasm_bindgen_futures::spawn_local(async move {
            let res = api::set_tier_models(pf_cheap, pf_normal, pf_powerful).await;
            let ok = finish_write(
                res,
                &mut tier_models,
                &mut toasts,
                |st| &mut st.tier_models_pending,
                api::fetch_tier_models,
                |fresh, st| st.tiers = fresh,
                ("Set tier models", "Refetch tier models"),
            )
            .await;
            if let Ok(mut s) = saving.try_write() {
                *s = false;
            }
            if ok {
                toasts
                    .write()
                    .push(ToastKind::Success, "Tier defaults set".to_string());
                flash_saved(just_saved);
            }
        });
    };

    rsx! {
        div {
            class: "sl-section",
            div {
                class: "sl-section-head",
                h3 { class: "sl-section-title", "Model tiers" }
                if prefill_available && prefill_would_change && prefill_aliases_dispatchable {
                    div {
                        class: "flex items-center gap-1.5",
                        button {
                            class: "text-[11px] px-2 py-0.5 rounded border border-gold/50 text-gold hover:bg-gold/10 disabled:opacity-50",
                            disabled: saving(),
                            onclick: do_prefill,
                            "Auto-prefill from keys"
                        }
                        span {
                            class: "w-4 text-center text-xs flex-shrink-0",
                            if saving() {
                                span { class: "inline-block animate-spin text-mute", title: "Saving…", "⟳" }
                            } else if just_saved() {
                                span { class: "text-gold", title: "Saved", "✓" }
                            }
                        }
                    }
                }
            }
            p {
                class: "sl-note",
                "Which model each tier maps to, and the reasoning effort that model runs at. Agents that don't pin a model use the default tier below."
            }
            if aliases.is_empty() {
                p {
                    class: "text-[11px] text-amber-400/80",
                    "No dispatchable models yet — add an LLM key or custom provider under Providers below."
                }
            } else if !broken_tiers.is_empty() {
                // Tier-config drift after a BYOK change; Auto-prefill above
                // is the one-click fix when the heuristic resolves.
                div {
                    class: "text-[11px] text-amber-400/80 bg-amber-950/30 border border-amber-700/40 rounded px-2 py-1.5",
                    "{broken_tiers_list} point at a model whose provider has no key set. "
                    if prefill_aliases_dispatchable {
                        "Click "
                        em { "Auto-prefill from keys" }
                        " above to fix, or pick a new model below."
                    } else {
                        "Pick a new model below, or add an LLM key or custom provider under Providers."
                    }
                }
            }
            for (tier, current) in [
                (TierName::Cheap, state.tiers.cheap.clone()),
                (TierName::Normal, state.tiers.normal.clone()),
                (TierName::Powerful, state.tiers.powerful.clone()),
            ] {
                TierRow {
                    key: "{tier.as_str()}",
                    tier: tier,
                    current: current,
                    per_tier_efforts: state.tiers.efforts.is_some(),
                    effort: stored_tier_effort(&state.tiers, tier).flatten(),
                    aliases: aliases.clone(),
                }
            }
        }
    }
}

/// `per_tier_efforts` is false on servers without per-tier efforts (control
/// hidden); `effort` is the tier's stored level, `None` when not adjustable.
#[component]
fn TierRow(
    tier: TierName,
    current: String,
    per_tier_efforts: bool,
    effort: Option<String>,
    aliases: Vec<String>,
) -> Element {
    let mut tier_models = use_context::<Signal<TierModelsState>>();
    let models_registry = use_context::<Signal<ModelsState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut saving = use_signal(|| false);
    let just_saved = use_signal(|| false);
    // Local pick while posting; kept out of TierModelsState so others see cache.
    let mut pending: Signal<Option<String>> = use_signal(|| None);

    let tier_label = match tier {
        TierName::Cheap => "Cheap",
        TierName::Normal => "Normal",
        TierName::Powerful => "Powerful",
    };

    let pending_val = pending.read().clone();
    let displayed = pending_val.clone().unwrap_or_else(|| current.clone());
    // `displayed` may be missing from the list (key removed) — show as disabled.
    let current_in_list = aliases.iter().any(|a| a == &displayed);
    let displayed_for_handler = displayed.clone();
    // Labels are friendly names; option `value` stays the raw genai id.
    let (grouped, displayed_label, effort_levels) = {
        let reg = models_registry.read();
        (
            reg.dispatchable_grouped(),
            reg.picker_label_for(&displayed)
                .unwrap_or_else(|| displayed.clone()),
            model_effort_levels(&reg, &displayed),
        )
    };

    // Local effort pick while posting; shares `saving` with the model select
    // so a row has one write in flight at a time.
    let mut pending_effort: Signal<Option<String>> = use_signal(|| None);
    let stored_effort = effort;
    let shown_effort = pending_effort.read().clone().or(stored_effort.clone());
    // 6 levels wrap 3-up on narrow screens; fewer stay on one full-width line.
    let effort_wrap = effort_levels.len() > 5;

    let mut save_effort = move |level: String, body: serde_json::Value| {
        if saving() {
            return;
        }
        pending_effort.set(Some(level));
        saving.set(true);
        tier_models.write().tier_models_pending += 1;
        wasm_bindgen_futures::spawn_local(async move {
            let res = api::apply_tier_settings(&body).await;
            let ok = finish_write(
                res,
                &mut tier_models,
                &mut toasts,
                |st| &mut st.tier_models_pending,
                api::fetch_tier_models,
                |fresh, st| st.tiers = fresh,
                ("Set tier effort", "Refetch tier models"),
            )
            .await;
            if let Ok(mut s) = saving.try_write() {
                *s = false;
            }
            if let Ok(mut p) = pending_effort.try_write() {
                *p = None;
            }
            if ok {
                flash_saved(just_saved);
            }
        });
    };

    let on_change = move |evt: Event<FormData>| {
        if saving() {
            return;
        }
        let value = evt.value();
        if value.is_empty() || value == displayed_for_handler {
            return;
        }
        pending.set(Some(value.clone()));
        saving.set(true);
        tier_models.write().tier_models_pending += 1;
        wasm_bindgen_futures::spawn_local(async move {
            let res = match tier {
                TierName::Cheap => api::set_tier_models(Some(&value), None, None).await,
                TierName::Normal => api::set_tier_models(None, Some(&value), None).await,
                TierName::Powerful => api::set_tier_models(None, None, Some(&value)).await,
            };
            let ok = finish_write(
                res,
                &mut tier_models,
                &mut toasts,
                |st| &mut st.tier_models_pending,
                api::fetch_tier_models,
                |fresh, st| {
                    let actual = match tier {
                        TierName::Cheap => fresh.cheap.clone(),
                        TierName::Normal => fresh.normal.clone(),
                        TierName::Powerful => fresh.powerful.clone(),
                    };
                    if actual != value {
                        web_sys::console::warn_1(&format!(
                            "[tier-models] POSTed {tier:?}={value} but Saturn returned {actual} on refetch"
                        ).into());
                    }
                    st.tiers = fresh;
                },
                ("Set tier model", "Refetch tier models"),
            )
            .await;
            if let Ok(mut s) = saving.try_write() {
                *s = false;
            }
            if let Ok(mut p) = pending.try_write() {
                *p = None;
            }
            if ok {
                flash_saved(just_saved);
            }
        });
    };

    let on_reset = move |_| {
        if saving() {
            return;
        }
        saving.set(true);
        tier_models.write().tier_models_pending += 1;
        wasm_bindgen_futures::spawn_local(async move {
            let res = api::delete_tier_model(tier).await;
            if res.is_ok() {
                // Unconditional toast — dropdown only visibly changes when default differs.
                toasts.write().push(
                    ToastKind::Info,
                    format!(
                        "{} tier reset to default",
                        match tier {
                            TierName::Cheap => "Cheap",
                            TierName::Normal => "Normal",
                            TierName::Powerful => "Powerful",
                        }
                    ),
                );
            }
            let ok = finish_write(
                res,
                &mut tier_models,
                &mut toasts,
                |st| &mut st.tier_models_pending,
                api::fetch_tier_models,
                |fresh, st| st.tiers = fresh,
                ("Reset tier model", "Refetch tier models"),
            )
            .await;
            if let Ok(mut s) = saving.try_write() {
                *s = false;
            }
            if ok {
                flash_saved(just_saved);
            }
        });
    };

    rsx! {
      div {
        class: "flex flex-col gap-1.5 min-w-0",
        div {
            class: "sl-tier-row",
            span {
                class: "text-xs text-mute",
                "{tier_label}"
            }
            select {
                class: "text-xs px-2 py-1.5 focus:outline-none disabled:opacity-50",
                aria_label: "{tier_label} tier model",
                disabled: saving() || aliases.is_empty(),
                value: "{displayed}",
                onchange: on_change,
                if !current_in_list && !displayed.is_empty() {
                    option {
                        value: "{displayed}",
                        selected: true,
                        disabled: true,
                        "{displayed_label} (no key)"
                    }
                }
                for (group_label, entries) in grouped.iter() {
                    optgroup {
                        label: "{group_label}",
                        for (id, label) in entries.iter() {
                            option {
                                value: "{id}",
                                selected: id == &displayed,
                                "{label}"
                            }
                        }
                    }
                }
            }
            button {
                class: "text-[11px] px-2 py-1 rounded text-mute hover:text-cream hover:bg-gray-800 disabled:opacity-30 flex-shrink-0",
                title: "Reset to compile default",
                disabled: saving(),
                onclick: on_reset,
                "Reset"
            }
            span {
                class: "w-4 text-center text-xs flex-shrink-0",
                if saving() {
                    span { class: "inline-block animate-spin text-mute", title: "Saving…", "⟳" }
                } else if just_saved() {
                    span { class: "text-gold", title: "Saved", "✓" }
                }
            }
        }
        if per_tier_efforts && !effort_levels.is_empty() {
            div {
                class: "sl-seg",
                role: "group",
                aria_label: "{tier_label} tier effort",
                title: "{tier_label} tier reasoning effort",
                "data-wrap": if effort_wrap { "true" } else { "false" },
                for level in effort_levels.iter().cloned() {
                    button {
                        key: "{level}",
                        class: "sl-seg-btn",
                        r#type: "button",
                        aria_pressed: if shown_effort.as_deref() == Some(level.as_str()) { "true" } else { "false" },
                        disabled: saving() || shown_effort.as_deref() == Some(level.as_str()),
                        onclick: {
                            let levels = effort_levels.clone();
                            let stored = stored_effort.clone();
                            let level = level.clone();
                            move |_| {
                                if let Some(body) = tier_effort_body(tier, &level, &levels, stored.as_deref()) {
                                    save_effort(level.clone(), body);
                                }
                            }
                        },
                        {effort_label(&level)}
                    }
                }
            }
        } else if per_tier_efforts && current_in_list {
            p {
                class: "text-[11px] text-mute",
                "Effort isn't adjustable for this model."
            }
        }
      }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{ModelEntry, TierEfforts};

    fn entry(id: &str, efforts: Option<&[&str]>) -> ModelEntry {
        let mut value = serde_json::json!({
            "id": id, "genai_name": id, "provider": "anthropic", "label": id,
            "dispatchable": true,
        });
        if let Some(efforts) = efforts {
            value["reasoning_efforts"] = serde_json::json!(efforts);
        }
        serde_json::from_value(value).unwrap()
    }

    fn registry() -> ModelsState {
        ModelsState {
            models: vec![
                entry("opus", Some(&["low", "medium", "high", "xhigh", "max"])),
                entry("haiku", Some(&[])),
                entry("legacy", None),
            ],
            loaded: true,
        }
    }

    #[test]
    fn levels_come_only_from_the_chosen_model() {
        let models = registry();
        assert_eq!(
            model_effort_levels(&models, "opus"),
            ["low", "medium", "high", "xhigh", "max"]
        );
        assert!(model_effort_levels(&models, "haiku").is_empty());
        // Older server omits the field: the registry's implied levels.
        assert_eq!(
            model_effort_levels(&models, "legacy"),
            ["low", "medium", "high"]
        );
        // Unknown model: nothing invented.
        assert!(model_effort_levels(&models, "gone").is_empty());
    }

    #[test]
    fn stored_effort_distinguishes_old_server_from_not_adjustable() {
        let mut tiers = TierModels::default();
        assert_eq!(stored_tier_effort(&tiers, TierName::Normal), None);
        tiers.efforts = Some(TierEfforts {
            cheap: None,
            normal: Some("high".into()),
            powerful: Some("max".into()),
        });
        assert_eq!(stored_tier_effort(&tiers, TierName::Cheap), Some(None));
        assert_eq!(
            stored_tier_effort(&tiers, TierName::Normal),
            Some(Some("high".into()))
        );
        assert_eq!(
            stored_tier_effort(&tiers, TierName::Powerful),
            Some(Some("max".into()))
        );
    }

    #[test]
    fn effort_body_is_sparse_to_one_tier() {
        let levels = model_effort_levels(&registry(), "opus");
        assert_eq!(
            tier_effort_body(TierName::Powerful, "max", &levels, Some("high")),
            Some(serde_json::json!({ "efforts": { "powerful": "max" } }))
        );
        // A stored level outside the model's set can still be replaced.
        assert_eq!(
            tier_effort_body(TierName::Cheap, "low", &levels, Some("off")),
            Some(serde_json::json!({ "efforts": { "cheap": "low" } }))
        );
    }

    #[test]
    fn effort_body_skips_unsupported_and_unchanged_levels() {
        let levels = model_effort_levels(&registry(), "opus");
        assert_eq!(
            tier_effort_body(TierName::Normal, "off", &levels, Some("high")),
            None
        );
        assert_eq!(
            tier_effort_body(TierName::Normal, "high", &levels, Some("high")),
            None
        );
        assert_eq!(tier_effort_body(TierName::Normal, "low", &[], None), None);
    }
}
