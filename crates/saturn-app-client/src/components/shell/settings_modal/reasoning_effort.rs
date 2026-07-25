use dioxus::prelude::*;

use crate::helpers::errors::report_api_error;
use crate::models::{TierModelsState, ToastState};
use crate::net::api;

/// Default reasoning effort for agents that don't pin their own; genai
/// no-ops it for models that can't reason.
#[component]
pub fn DefaultReasoningEffortSection() -> Element {
    let tier_models = use_context::<Signal<TierModelsState>>();
    // Empty until bootstrap fetch resolves; server default is "medium".
    let current = tier_models.read().default_reasoning_effort.clone();

    rsx! {
        div {
            class: "p-4 flex flex-col gap-3",
            h4 {
                class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                "Default Reasoning Effort"
            }
            p {
                class: "text-xs text-gray-500",
                "Thinking budget for agents that don't override it. No effect on models without reasoning."
            }
            div {
                class: "flex gap-2",
                for effort in ["off", "low", "medium", "high", "xhigh", "max"] {
                    DefaultReasoningEffortButton { effort: effort.to_string(), current: current.clone() }
                }
            }
        }
    }
}

#[component]
fn DefaultReasoningEffortButton(effort: String, current: String) -> Element {
    let mut tier_models = use_context::<Signal<TierModelsState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut saving = use_signal(|| false);
    let mut just_saved = use_signal(|| false);

    let label = match effort.as_str() {
        "xhigh" => "XHigh".to_string(),
        _ => {
            let mut c = effort.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                None => effort.clone(),
            }
        }
    };
    let is_current = effort == current;

    rsx! {
        button {
            class: "flex-1 text-xs px-3 py-1.5 rounded border transition-colors disabled:opacity-50 flex items-center justify-center gap-1",
            class: if is_current { "border-gold text-gold bg-gold/10" } else { "border-gray-700 text-mute hover:text-cream hover:border-gray-600" },
            disabled: saving() || is_current,
            onclick: move |_| {
                if saving() { return; }
                saving.set(true);
                tier_models.write().default_reasoning_effort_pending += 1;
                let effort = effort.clone();
                wasm_bindgen_futures::spawn_local(async move {
                    let mut ok = false;
                    match api::set_default_reasoning_effort(&effort).await {
                        Ok(()) => match api::fetch_default_reasoning_effort().await {
                            Ok(fresh) => {
                                {
                                    let mut st = tier_models.write();
                                    st.default_reasoning_effort = fresh;
                                    if st.default_reasoning_effort_pending > 0 {
                                        st.default_reasoning_effort_pending -= 1;
                                    }
                                }
                                ok = true;
                            }
                            Err(e) => {
                                {
                                    let mut st = tier_models.write();
                                    if st.default_reasoning_effort_pending > 0 {
                                        st.default_reasoning_effort_pending -= 1;
                                    }
                                }
                                report_api_error(&mut toasts, "Refetch reasoning effort", &e);
                            }
                        },
                        Err(e) => {
                            {
                                let mut st = tier_models.write();
                                if st.default_reasoning_effort_pending > 0 {
                                    st.default_reasoning_effort_pending -= 1;
                                }
                            }
                            report_api_error(&mut toasts, "Set reasoning effort", e);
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
