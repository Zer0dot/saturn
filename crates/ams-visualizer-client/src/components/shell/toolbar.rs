use dioxus::prelude::*;

use crate::models::{AskUserState, CurrentUserState, GithubAuthState, GraphState, UiState, WorkstreamState};
use super::settings_modal::{GithubLogo, SettingsModal};
use super::QUESTIONS_PANEL_ANCHOR_ID;

#[component]
pub fn Toolbar() -> Element {
    let graph = use_context::<Signal<GraphState>>();
    let workstreams = use_context::<Signal<WorkstreamState>>();
    let mut ui = use_context::<Signal<UiState>>();
    let current_user = use_context::<Signal<CurrentUserState>>();

    let ask_user = use_context::<Signal<AskUserState>>();
    let github_auth = use_context::<Signal<GithubAuthState>>();

    let mut show_settings = use_signal(|| false);

    let agent_count = graph.read().agent_count();
    let message_count = graph.read().message_count();
    let ws_count = workstreams.read().count();
    let display_name = current_user
        .read()
        .user
        .as_ref()
        .map(|u| u.display_name.clone());

    rsx! {
        div {
            class: "flex items-center justify-between px-4 py-2 bg-gray-900 border-b border-gray-700 text-sm text-gray-300 select-none relative z-[9999]",
            div {
                class: "flex items-center gap-6",
                // Sidebar toggle
                button {
                    class: "text-gray-400 hover:text-white p-1 rounded transition-colors",
                    title: "Toggle nodes panel (N)",
                    onclick: move |_| {
                        let current = ui.read().sidebar_open;
                        ui.write().sidebar_open = !current;
                    },
                    svg {
                        class: "w-4 h-4",
                        view_box: "0 0 20 20",
                        fill: "currentColor",
                        path {
                            d: "M3 5a1 1 0 011-1h12a1 1 0 110 2H4a1 1 0 01-1-1zM3 10a1 1 0 011-1h6a1 1 0 110 2H4a1 1 0 01-1-1zM3 15a1 1 0 011-1h12a1 1 0 110 2H4a1 1 0 01-1-1z",
                        }
                    }
                }
                span {
                    class: "text-white font-bold text-base tracking-wide",
                    "AMS"
                }
                span { "agents: {agent_count}" }
                span { "messages: {message_count}" }
                span { "workstreams: {ws_count}" }
                if let Some(name) = display_name {
                    span {
                        class: "text-blue-300",
                        "@{name}"
                    }
                }
            }
            div {
                class: "flex items-center gap-4 text-xs text-gray-500",
                span { "N: nodes" }
                span { "M: chat" }
                span { "D: dev panel" }
                span { "F: fit view" }
                span { "Ctrl+E: search" }
                // Files panel toggle
                button {
                    class: "text-gray-400 hover:text-white p-1 rounded transition-colors",
                    title: "Files received from agents",
                    onclick: move |_| {
                        let current = ui.read().files_panel_open;
                        ui.write().files_panel_open = !current;
                    },
                    svg {
                        class: "w-4 h-4",
                        view_box: "0 0 20 20",
                        fill: "currentColor",
                        path {
                            d: "M4 4a2 2 0 012-2h4.586A2 2 0 0112 2.586L15.414 6A2 2 0 0116 7.414V16a2 2 0 01-2 2H6a2 2 0 01-2-2V4zm2 6a1 1 0 011-1h6a1 1 0 110 2H7a1 1 0 01-1-1zm1 3a1 1 0 100 2h6a1 1 0 100-2H7z",
                        }
                    }
                }
                // Questions inbox badge
                {
                    let q_count = ask_user.read().pending.len();
                    let btn_class = if q_count > 0 {
                        "relative text-purple-400 hover:text-purple-300 p-1 rounded transition-colors"
                    } else {
                        "relative text-gray-400 hover:text-white p-1 rounded transition-colors"
                    };
                    rsx! {
                        button {
                            // The id matches `QUESTIONS_PANEL_OUTSIDE_SELECTOR` in
                            // `shell/mod.rs`, so a click on this badge while the
                            // panel is open bypasses the window-level close
                            // listener and lets the toggle below run cleanly
                            // (no close-then-reopen race).
                            id: QUESTIONS_PANEL_ANCHOR_ID,
                            class: "{btn_class}",
                            title: "Pending questions",
                            onclick: move |_| {
                                let current = ui.read().questions_panel_open;
                                ui.write().questions_panel_open = !current;
                            },
                            svg {
                                class: "w-4 h-4",
                                view_box: "0 0 20 20",
                                fill: "currentColor",
                                path {
                                    fill_rule: "evenodd",
                                    d: "M18 10a8 8 0 11-16 0 8 8 0 0116 0zm-8-3a1 1 0 00-.867.5 1 1 0 11-1.731-1A3 3 0 0113 8a3.001 3.001 0 01-2 2.83V11a1 1 0 11-2 0v-1a1 1 0 011-1 1 1 0 100-2zm0 8a1 1 0 100-2 1 1 0 000 2z",
                                    clip_rule: "evenodd",
                                }
                            }
                            if q_count > 0 {
                                span {
                                    class: "absolute -top-1 -right-1 bg-purple-600 text-white text-[9px] font-bold rounded-full w-4 h-4 flex items-center justify-center",
                                    "{q_count}"
                                }
                            }
                        }
                    }
                }
                // GitHub connection indicator — visible when server is
                // configured; filled when connected, outlined when not. Click
                // opens settings modal where the user can connect/disconnect.
                {
                    let gh = github_auth.read().clone();
                    let (visible, connected, tooltip) = match gh {
                        GithubAuthState::Connected { ref login, .. } => {
                            (true, true, format!("GitHub: @{login}"))
                        }
                        GithubAuthState::Disconnected => (
                            true,
                            false,
                            "GitHub not connected — click to connect".to_string(),
                        ),
                        GithubAuthState::NotConfigured | GithubAuthState::Unknown => {
                            (false, false, String::new())
                        }
                    };
                    rsx! {
                        if visible {
                            button {
                                class: if connected {
                                    "text-white hover:text-gray-200 p-1 rounded transition-colors"
                                } else {
                                    "text-gray-500 hover:text-gray-300 p-1 rounded transition-colors"
                                },
                                title: "{tooltip}",
                                onclick: move |_| {
                                    ui.write().questions_panel_open = false;
                                    show_settings.set(true);
                                },
                                GithubLogo { size: 16 }
                            }
                        }
                    }
                }
                // Settings gear icon
                button {
                    class: "text-gray-400 hover:text-white p-1 rounded transition-colors",
                    title: "Settings",
                    onclick: move |_| show_settings.set(true),
                    svg {
                        class: "w-4 h-4",
                        view_box: "0 0 20 20",
                        fill: "currentColor",
                        path {
                            fill_rule: "evenodd",
                            d: "M11.49 3.17c-.38-1.56-2.6-1.56-2.98 0a1.532 1.532 0 01-2.286.948c-1.372-.836-2.942.734-2.106 2.106.54.886.062 2.042-.947 2.287-1.561.379-1.561 2.6 0 2.978a1.532 1.532 0 01.947 2.287c-.836 1.372.734 2.942 2.106 2.106a1.532 1.532 0 012.287.947c.379 1.561 2.6 1.561 2.978 0a1.533 1.533 0 012.287-.947c1.372.836 2.942-.734 2.106-2.106a1.533 1.533 0 01.947-2.287c1.561-.379 1.561-2.6 0-2.978a1.532 1.532 0 01-.947-2.287c.836-1.372-.734-2.942-2.106-2.106a1.532 1.532 0 01-2.287-.947zM10 13a3 3 0 100-6 3 3 0 000 6z",
                            clip_rule: "evenodd",
                        }
                    }
                }
            }
        }
        if show_settings() {
            SettingsModal {
                on_close: move |_| show_settings.set(false),
            }
        }
    }
}
