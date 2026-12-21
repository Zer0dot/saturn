use dioxus::prelude::*;

use super::save_flow::{finish_write, flash_saved};
use super::tier_models::{tier_label, tier_model};
use super::SettingsSection;
use crate::models::{TierModelsState, TierName, ToastState};
use crate::net::api;
use saturn_app_client::surfaces::settings::providers::ladder::{effort_label, EFFORTS};

#[derive(Clone, PartialEq)]
enum Choice {
    Tier(TierName),
    Effort(String),
}

impl Choice {
    /// One mapping for the click's increment and the write's decrement.
    fn pending(&self) -> fn(&mut TierModelsState) -> &mut u32 {
        match self {
            Choice::Tier(_) => |st| &mut st.default_tier_pending,
            Choice::Effort(_) => |st| &mut st.default_reasoning_effort_pending,
        }
    }
}

#[component]
pub fn DefaultTierSection() -> Element {
    let tier_models = use_context::<Signal<TierModelsState>>();
    let st = tier_models.read();

    rsx! {
        SettingsSection {
            title: "Default Tier", description: "Tier used by agents that don't pin a model.",
            div {
                class: "sl-seg",
                role: "group",
                aria_label: "Default tier",
                for tier in [TierName::Cheap, TierName::Normal, TierName::Powerful] {
                    DefaultButton {
                        choice: Choice::Tier(tier),
                        label: match tier_model(&st.tiers, tier) {
                            "" => tier_label(tier).to_string(),
                            alias => format!("{} ({alias})", tier_label(tier)),
                        },
                        is_current: tier == st.default_tier,
                    }
                }
            }
        }
    }
}

/// Default reasoning effort for agents that don't pin their own; genai
/// no-ops it for models that can't reason.
#[component]
pub fn DefaultReasoningEffortSection() -> Element {
    let tier_models = use_context::<Signal<TierModelsState>>();
    // Empty until bootstrap fetch resolves; server default is "medium".
    let current = tier_models.read().default_reasoning_effort.clone();

    rsx! {
        SettingsSection {
            title: "Default Reasoning Effort", description: "Thinking budget for agents that don't override it. No effect on models without reasoning.",
            div {
                class: "sl-seg",
                role: "group",
                aria_label: "Default reasoning effort",
                "data-wrap": "true",
                for (effort, _) in EFFORTS {
                    DefaultButton {
                        choice: Choice::Effort(effort.to_string()),
                        label: effort_label(effort).to_string(),
                        is_current: effort == current,
                    }
                }
            }
        }
    }
}

async fn save_default(
    choice: Choice,
    mut tier_models: Signal<TierModelsState>,
    mut toasts: Signal<ToastState>,
) -> bool {
    let pending = choice.pending();
    match choice {
        Choice::Tier(tier) => {
            let res = api::set_default_tier(tier).await;
            finish_write(
                res,
                &mut tier_models,
                &mut toasts,
                pending,
                api::fetch_default_tier,
                |fresh, st| st.default_tier = fresh,
                ("Set default tier", "Refetch default tier"),
            )
            .await
        }
        Choice::Effort(effort) => {
            let res = api::set_default_reasoning_effort(&effort).await;
            finish_write(
                res,
                &mut tier_models,
                &mut toasts,
                pending,
                api::fetch_default_reasoning_effort,
                |fresh, st| st.default_reasoning_effort = fresh,
                ("Set reasoning effort", "Refetch reasoning effort"),
            )
            .await
        }
    }
}

#[component]
fn DefaultButton(choice: Choice, label: String, is_current: bool) -> Element {
    let mut tier_models = use_context::<Signal<TierModelsState>>();
    let toasts = use_context::<Signal<ToastState>>();
    let mut saving = use_signal(|| false);
    let just_saved = use_signal(|| false);

    rsx! {
        button {
            class: "sl-seg-btn",
            r#type: "button",
            aria_pressed: if is_current { "true" } else { "false" },
            disabled: saving() || is_current,
            onclick: move |_| {
                if saving() { return; }
                saving.set(true);
                *choice.pending()(&mut tier_models.write()) += 1;
                let choice = choice.clone();
                wasm_bindgen_futures::spawn_local(async move {
                    let ok = save_default(choice, tier_models, toasts).await;
                    if let Ok(mut s) = saving.try_write() {
                        *s = false;
                    }
                    if ok {
                        flash_saved(just_saved);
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
