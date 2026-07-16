use dioxus::prelude::*;

use crate::helpers::errors::report_api_error;
use crate::helpers::provider_models::prefill_tiers;
use crate::models::{
    ModelsState, ProviderKeysState, TierModelsState, TierName, ToastKind, ToastState,
};
use crate::net::api;

#[component]
pub fn TierModelsSection() -> Element {
    let provider_keys = use_context::<Signal<ProviderKeysState>>();
    let mut tier_models = use_context::<Signal<TierModelsState>>();
    let models_registry = use_context::<Signal<ModelsState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut saving = use_signal(|| false);
    let mut just_saved = use_signal(|| false);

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
            let mut ok = false;
            match api::set_tier_models(pf_cheap, pf_normal, pf_powerful).await {
                Ok(()) => {
                    // canonical write; SSE skips refetch while pending>0
                    match api::fetch_tier_models().await {
                        Ok(fresh) => {
                            {
                                let mut st = tier_models.write();
                                st.tiers = fresh;
                                if st.tier_models_pending > 0 {
                                    st.tier_models_pending -= 1;
                                }
                            }
                            toasts
                                .write()
                                .push(ToastKind::Success, "Tier defaults set".to_string());
                            ok = true;
                        }
                        Err(e) => {
                            {
                                let mut st = tier_models.write();
                                if st.tier_models_pending > 0 {
                                    st.tier_models_pending -= 1;
                                }
                            }
                            report_api_error(&mut toasts, "Refetch tier models", &e);
                        }
                    }
                }
                Err(e) => {
                    {
                        let mut st = tier_models.write();
                        if st.tier_models_pending > 0 {
                            st.tier_models_pending -= 1;
                        }
                    }
                    report_api_error(&mut toasts, "Set tier models", e);
                }
            }
            if let Ok(mut s) = saving.try_write() {
                *s = false;
            }
            if ok {
                if let Ok(mut js) = just_saved.try_write() {
                    *js = true;
                }
                let mut js = just_saved;
                wasm_bindgen_futures::spawn_local(async move {
                    gloo_timers::future::TimeoutFuture::new(1500).await;
                    if let Ok(mut s) = js.try_write() {
                        *s = false;
                    }
                });
            }
        });
    };

    rsx! {
        div {
            class: "p-4 flex flex-col gap-3",
            div {
                class: "flex items-center justify-between gap-2",
                h4 {
                    class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                    "Model Tiers"
                }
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
                class: "text-xs text-gray-500",
                "Which model each tier maps to. Agents that don't pin a model use the default tier below."
            }
            if aliases.is_empty() {
                p {
                    class: "text-[11px] text-amber-400/80",
                    "No dispatchable models yet — add an LLM key or custom provider above."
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
                        "Pick a new model below, or add an LLM key or custom provider above."
                    }
                }
            }
            TierRow { tier: TierName::Cheap,    current: state.tiers.cheap.clone(),    aliases: aliases.clone() }
            TierRow { tier: TierName::Normal,   current: state.tiers.normal.clone(),   aliases: aliases.clone() }
            TierRow { tier: TierName::Powerful, current: state.tiers.powerful.clone(), aliases: aliases.clone() }
        }
    }
}

#[component]
fn TierRow(tier: TierName, current: String, aliases: Vec<String>) -> Element {
    let mut tier_models = use_context::<Signal<TierModelsState>>();
    let models_registry = use_context::<Signal<ModelsState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut saving = use_signal(|| false);
    let mut just_saved = use_signal(|| false);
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
    let (grouped, displayed_label) = {
        let reg = models_registry.read();
        (
            reg.dispatchable_grouped(),
            reg.label_for(&displayed)
                .unwrap_or_else(|| displayed.clone()),
        )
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
            let mut ok = false;
            match res {
                Ok(()) => match api::fetch_tier_models().await {
                    Ok(fresh) => {
                        // Warn if Saturn 204'd but didn't actually persist it.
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
                        {
                            let mut st = tier_models.write();
                            st.tiers = fresh;
                            if st.tier_models_pending > 0 {
                                st.tier_models_pending -= 1;
                            }
                        }
                        ok = true;
                    }
                    Err(e) => {
                        {
                            let mut st = tier_models.write();
                            if st.tier_models_pending > 0 {
                                st.tier_models_pending -= 1;
                            }
                        }
                        report_api_error(&mut toasts, "Refetch tier models", &e);
                    }
                },
                Err(e) => {
                    {
                        let mut st = tier_models.write();
                        if st.tier_models_pending > 0 {
                            st.tier_models_pending -= 1;
                        }
                    }
                    report_api_error(&mut toasts, "Set tier model", e);
                }
            }
            if let Ok(mut s) = saving.try_write() {
                *s = false;
            }
            if let Ok(mut p) = pending.try_write() {
                *p = None;
            }
            if ok {
                if let Ok(mut js) = just_saved.try_write() {
                    *js = true;
                }
                let mut js = just_saved;
                wasm_bindgen_futures::spawn_local(async move {
                    gloo_timers::future::TimeoutFuture::new(1500).await;
                    if let Ok(mut s) = js.try_write() {
                        *s = false;
                    }
                });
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
            let mut ok = false;
            match api::delete_tier_model(tier).await {
                // Unconditional toast — dropdown only visibly changes when default differs.
                Ok(()) => {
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
                    // Explicit refetch — SSE handler skips it while pending > 0.
                    match api::fetch_tier_models().await {
                        Ok(fresh) => {
                            {
                                let mut st = tier_models.write();
                                st.tiers = fresh;
                                if st.tier_models_pending > 0 {
                                    st.tier_models_pending -= 1;
                                }
                            }
                            ok = true;
                        }
                        Err(e) => {
                            {
                                let mut st = tier_models.write();
                                if st.tier_models_pending > 0 {
                                    st.tier_models_pending -= 1;
                                }
                            }
                            report_api_error(&mut toasts, "Refetch tier models", &e);
                        }
                    }
                }
                Err(e) => {
                    {
                        let mut st = tier_models.write();
                        if st.tier_models_pending > 0 {
                            st.tier_models_pending -= 1;
                        }
                    }
                    report_api_error(&mut toasts, "Reset tier model", e);
                }
            }
            if let Ok(mut s) = saving.try_write() {
                *s = false;
            }
            if ok {
                if let Ok(mut js) = just_saved.try_write() {
                    *js = true;
                }
                let mut js = just_saved;
                wasm_bindgen_futures::spawn_local(async move {
                    gloo_timers::future::TimeoutFuture::new(1500).await;
                    if let Ok(mut s) = js.try_write() {
                        *s = false;
                    }
                });
            }
        });
    };

    rsx! {
        div {
            class: "flex items-center gap-2",
            span {
                class: "text-xs text-mute w-20 flex-shrink-0",
                "{tier_label}"
            }
            select {
                class: "flex-1 bg-gray-800 border border-gray-700 text-cream text-xs rounded px-2 py-1.5 focus:outline-none focus:border-gold disabled:opacity-50",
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
    }
}
