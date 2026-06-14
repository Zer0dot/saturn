use dioxus::prelude::*;

use crate::helpers::errors::report_api_error;
use crate::models::{TierModelsState, TierName, ToastState};
use crate::net::api;

#[component]
pub fn DefaultTierSection() -> Element {
    let tier_models = use_context::<Signal<TierModelsState>>();
    let current = tier_models.read().default_tier;

    rsx! {
        div {
            class: "p-4 flex flex-col gap-3",
            h4 {
                class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                "Default Tier"
            }
            p {
                class: "text-xs text-gray-500",
                "Tier used by agents that don't pin a model."
            }
            div {
                class: "flex gap-2",
                DefaultTierButton { tier: TierName::Cheap,    current }
                DefaultTierButton { tier: TierName::Normal,   current }
                DefaultTierButton { tier: TierName::Powerful, current }
            }
        }
    }
}

#[component]
fn DefaultTierButton(tier: TierName, current: TierName) -> Element {
    let mut tier_models = use_context::<Signal<TierModelsState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut saving = use_signal(|| false);
    let mut just_saved = use_signal(|| false);

    // Show the resolved alias alongside the tier name (e.g. "Cheap (haiku)")
    // so the user can see at a glance which model each tier maps to.
    let alias = {
        let st = tier_models.read();
        match tier {
            TierName::Cheap => st.tiers.cheap.clone(),
            TierName::Normal => st.tiers.normal.clone(),
            TierName::Powerful => st.tiers.powerful.clone(),
        }
    };
    let tier_name = match tier {
        TierName::Cheap => "Cheap",
        TierName::Normal => "Normal",
        TierName::Powerful => "Powerful",
    };
    let label = if alias.is_empty() {
        tier_name.to_string()
    } else {
        format!("{tier_name} ({alias})")
    };
    let is_current = tier == current;

    rsx! {
        button {
            class: "flex-1 text-xs px-3 py-1.5 rounded border transition-colors disabled:opacity-50 flex items-center justify-center gap-1",
            class: if is_current { "border-gold text-gold bg-gold/10" } else { "border-gray-700 text-mute hover:text-cream hover:border-gray-600" },
            disabled: saving() || is_current,
            onclick: move |_| {
                if saving() { return; }
                saving.set(true);
                tier_models.write().default_tier_pending += 1;
                wasm_bindgen_futures::spawn_local(async move {
                    let mut ok = false;
                    match api::set_default_tier(tier).await {
                        Ok(()) => {
                            // No optimistic write — refetch is authoritative.
                            // SSE handler skips its refetch while
                            // default_tier_pending > 0.
                            match api::fetch_default_tier().await {
                                Ok(fresh) => {
                                    {
                                        let mut st = tier_models.write();
                                        st.default_tier = fresh;
                                        if st.default_tier_pending > 0 {
                                            st.default_tier_pending -= 1;
                                        }
                                    }
                                    ok = true;
                                }
                                Err(e) => {
                                    {
                                        let mut st = tier_models.write();
                                        if st.default_tier_pending > 0 {
                                            st.default_tier_pending -= 1;
                                        }
                                    }
                                    report_api_error(&mut toasts, "Refetch default tier", &e);
                                }
                            }
                        }
                        Err(e) => {
                            {
                                let mut st = tier_models.write();
                                if st.default_tier_pending > 0 {
                                    st.default_tier_pending -= 1;
                                }
                            }
                            report_api_error(&mut toasts, "Set default tier", e);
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
            },
            "{label}"
            if saving() {
                span { class: "inline-block animate-spin", title: "Saving…", "⟳" }
            } else if just_saved() {
                span { title: "Saved", "✓" }
            }
        }
    }
}
