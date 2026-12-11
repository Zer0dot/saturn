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

/// Navigation categories of the legacy modal. Purely presentational: every
/// section stays mounted so drafts and in-flight saves survive switching.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Category {
    Profile,
    Keyboard,
    Connection,
    Models,
    Instructions,
    ToolApproval,
    WebSearch,
    Github,
    Network,
    Runtime,
}

impl Category {
    const PERSONAL: [Self; 3] = [Self::Profile, Self::Keyboard, Self::Connection];
    const CANVAS: [Self; 7] = [
        Self::Models,
        Self::Instructions,
        Self::ToolApproval,
        Self::WebSearch,
        Self::Github,
        Self::Network,
        Self::Runtime,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Profile => "Profile & display",
            Self::Keyboard => "Keyboard shortcuts",
            Self::Connection => "Connection",
            Self::Models => "Models & providers",
            Self::Instructions => "Instructions",
            Self::ToolApproval => "Tool approval",
            Self::WebSearch => "Web search",
            Self::Github => "GitHub",
            Self::Network => "Network access",
            Self::Runtime => "Runtime & data",
        }
    }

    fn slug(self) -> &'static str {
        match self {
            Self::Profile => "profile",
            Self::Keyboard => "keyboard",
            Self::Connection => "connection",
            Self::Models => "models",
            Self::Instructions => "instructions",
            Self::ToolApproval => "tool-approval",
            Self::WebSearch => "web-search",
            Self::Github => "github",
            Self::Network => "network",
            Self::Runtime => "runtime",
        }
    }
}

#[component]
pub fn SettingsModal(on_close: EventHandler) -> Element {
    // Opens on provider keys: the no-key spawn gate sends people here.
    let mut active = use_signal(|| Category::Models);
    let current = active();
    let groups = [
        ("Personal", Category::PERSONAL.to_vec()),
        ("Canvas", Category::CANVAS.to_vec()),
    ];
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-settings-legacy.css") }
        ModalBackdrop {
            on_close: move |_| on_close.call(()),
            backdrop_class: "fixed inset-0 bg-black/50 z-50 flex items-center justify-center".to_string(),
            div {
                class: "settings-legacy shadow-2xl",
                role: "dialog",
                aria_modal: "true",
                aria_labelledby: "settings-legacy-heading",
                div {
                    class: "sl-bar",
                    h2 { id: "settings-legacy-heading", "Settings" }
                    button {
                        class: "sl-close",
                        r#type: "button",
                        aria_label: "Close settings",
                        onclick: move |_| on_close.call(()),
                        "\u{00d7}"
                    }
                }
                div {
                    class: "sl-body",
                    nav {
                        class: "sl-nav",
                        aria_label: "Settings categories",
                        for (group, items) in groups {
                            div {
                                key: "{group}",
                                class: "sl-nav-group",
                                p { class: "sl-nav-heading", "{group}" }
                                for item in items {
                                    button {
                                        key: "{item.slug()}",
                                        class: "sl-nav-item",
                                        r#type: "button",
                                        aria_current: if item == current { "page" } else { "false" },
                                        onclick: move |_| active.set(item),
                                        {item.label()}
                                    }
                                }
                            }
                        }
                    }
                    div {
                        class: "sl-main",
                        Panel { category: Category::Profile, active: current,
                            DisplayNameSection {}
                            DisplaySection {}
                        }
                        Panel { category: Category::Keyboard, active: current, solo: true,
                            KeyboardSection {}
                        }
                        Panel { category: Category::Connection, active: current, solo: true,
                            ConnectionSection {}
                        }
                        Panel { category: Category::Models, active: current,
                            TierModelsSection {}
                            DefaultTierSection {}
                            DefaultReasoningEffortSection {}
                            ProvidersAndModelsSection {}
                        }
                        Panel { category: Category::Instructions, active: current,
                            SystemPromptSection { on_close }
                        }
                        Panel { category: Category::ToolApproval, active: current, solo: true,
                            ToolApprovalSection {}
                        }
                        Panel { category: Category::WebSearch, active: current, solo: true,
                            WebSearchSection {}
                        }
                        Panel { category: Category::Github, active: current, solo: true,
                            GithubSection {}
                        }
                        Panel { category: Category::Network, active: current, solo: true,
                            HostGrantsSection {}
                        }
                        Panel { category: Category::Runtime, active: current,
                            div { class: "sl-card", RtkSavingsRow {} }
                            CanvasControlsSection {}
                            BackupSection {}
                        }
                    }
                }
            }
        }
    }
}

/// One category's sections. Inactive panels are hidden, never unmounted.
/// `solo` marks a panel whose single section repeats the category title.
#[component]
fn Panel(
    category: Category,
    active: Category,
    #[props(default)] solo: bool,
    children: Element,
) -> Element {
    let slug = category.slug();
    rsx! {
        section {
            class: "sl-panel",
            id: "settings-legacy-{slug}",
            aria_labelledby: "settings-legacy-{slug}-title",
            "data-active": if category == active { "true" } else { "false" },
            "data-solo": if solo { "true" } else { "false" },
            h2 { class: "sl-title", id: "settings-legacy-{slug}-title", {category.label()} }
            {children}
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
            class: "sl-section",
            h3 { class: "sl-section-title", "{title}" }
            if let Some(description) = description {
                p { class: "sl-note", "{description}" }
            }
            {children}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Category;

    #[test]
    fn every_category_is_reachable_from_exactly_one_group() {
        let all: Vec<Category> = Category::PERSONAL
            .into_iter()
            .chain(Category::CANVAS)
            .collect();
        assert_eq!(all.len(), 10);
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(a, b);
                assert_ne!(a.slug(), b.slug());
                assert_ne!(a.label(), b.label());
            }
        }
    }
}
