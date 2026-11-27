use dioxus::prelude::*;

use crate::components::shell::ModalBackdrop;

mod backup;
mod canvas_controls;
mod codex_sign_in;
mod connection;
mod default_tier;
mod display;
mod display_name;
mod github;
mod host_grants;
mod keyboard;
mod model_context;
mod provider_keys;
mod reasoning_effort;
mod rtk_savings;
mod save_flow;
mod system_prompt;
mod tier_models;
mod tool_approval;
mod web_search;

use backup::BackupSection;
use canvas_controls::CanvasControlsSection;
use connection::ConnectionSection;
use default_tier::DefaultTierSection;
use display::DisplaySection;
use display_name::DisplayNameSection;
use github::GithubSection;
use host_grants::HostGrantsSection;
use keyboard::KeyboardSection;
use provider_keys::ProvidersAndModelsSection;
use reasoning_effort::DefaultReasoningEffortSection;
use rtk_savings::RtkSavingsRow;
use system_prompt::SystemPromptSection;
use tier_models::TierModelsSection;
use tool_approval::ToolApprovalSection;
use web_search::WebSearchSection;

#[component]
pub fn SettingsModal(on_close: EventHandler) -> Element {
    rsx! {
        ModalBackdrop {
            on_close: move |_| on_close.call(()),
            backdrop_class: "fixed inset-0 bg-black/50 z-50 flex items-center justify-center".to_string(),
            div {
                class: "relative shadow-2xl w-[440px] max-h-[85vh] flex flex-col",
                style: "max-width: calc(100vw - 2rem); background-color: rgba(20,26,36,0.85); backdrop-filter: blur(8px); border: 1px solid rgba(212,168,87,0.55); border-radius: 2px;",
                span { class: "brk tl" }
                span { class: "brk tr" }
                span { class: "brk bl" }
                span { class: "brk br" }
                div {
                    class: "flex items-center justify-between p-4 border-b border-gray-700",
                    div {
                        class: "flex items-center gap-2",
                        span { class: "w-1.5 h-1.5 bg-gold", style: "border-radius: 1px;" }
                        h3 {
                            class: "font-mono text-[11px] text-cream font-bold",
                            style: "letter-spacing: 0.22em;",
                            "SETTINGS"
                        }
                    }
                    button {
                        class: "text-mute hover:text-cream text-lg leading-none",
                        onclick: move |_| on_close.call(()),
                        "\u{00d7}"
                    }
                }
                div {
                    class: "flex-1 overflow-y-auto",
                    RtkSavingsRow {}
                    div { class: "border-t border-gray-800" }
                    SystemPromptSection { on_close }
                    div { class: "border-t border-gray-800" }
                    ProvidersAndModelsSection {}
                    div { class: "border-t border-gray-800" }
                    TierModelsSection {}
                    div { class: "border-t border-gray-800" }
                    DefaultTierSection {}
                    div { class: "border-t border-gray-800" }
                    DefaultReasoningEffortSection {}
                    div { class: "border-t border-gray-800" }
                    WebSearchSection {}
                    div { class: "border-t border-gray-800" }
                    ToolApprovalSection {}
                    div { class: "border-t border-gray-800" }
                    DisplaySection {}
                    div { class: "border-t border-gray-800" }
                    KeyboardSection {}
                    div { class: "border-t border-gray-800" }
                    DisplayNameSection {}
                    div { class: "border-t border-gray-800" }
                    GithubSection {}
                    div { class: "border-t border-gray-800" }
                    HostGrantsSection {}
                    div { class: "border-t border-gray-800" }
                    BackupSection {}
                    div { class: "border-t border-gray-800" }
                    CanvasControlsSection {}
                    div { class: "border-t border-gray-800" }
                    ConnectionSection {}
                }
            }
        }
    }
}

#[component]
pub(super) fn SettingsSection(
    title: &'static str,
    description: Option<&'static str>,
    children: Element,
) -> Element {
    rsx! {
        div {
            class: "p-4 flex flex-col gap-3",
            h4 {
                class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                "{title}"
            }
            if let Some(description) = description {
                p { class: "text-xs text-gray-500", "{description}" }
            }
            {children}
        }
    }
}
