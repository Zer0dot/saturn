use dioxus::prelude::*;

use crate::components::shell::{LabeledTextarea, ModalBackdrop};
use crate::models::{CurrentUserState, GithubAuthState, ToastKind, ToastState};
use crate::net::api;

#[component]
pub fn SettingsModal(on_close: EventHandler) -> Element {
    rsx! {
        ModalBackdrop {
            on_close: move |_| on_close.call(()),
            backdrop_class: "fixed inset-0 bg-black/50 z-50 flex items-center justify-center".to_string(),
            div {
                class: "relative shadow-2xl w-[440px] max-h-[85vh] flex flex-col",
                style: "background-color: rgba(20,26,36,0.85); backdrop-filter: blur(8px); border: 1px solid rgba(212,168,87,0.55); border-radius: 2px;",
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
                    SystemPromptSection { on_close }
                    div { class: "border-t border-gray-800" }
                    GithubSection {}
                }
            }
        }
    }
}

#[component]
fn SystemPromptSection(on_close: EventHandler) -> Element {
    let mut prompt_text = use_signal(String::new);
    let mut saving = use_signal(|| false);
    let mut loaded = use_signal(|| false);
    let mut error_msg = use_signal(|| None::<String>);

    use_effect(move || {
        if !loaded() {
            wasm_bindgen_futures::spawn_local(async move {
                match api::fetch_system_prompt().await {
                    Ok(Some(val)) => prompt_text.set(val),
                    Ok(None) => prompt_text.set(String::new()),
                    Err(e) => error_msg.set(Some(e)),
                }
                loaded.set(true);
            });
        }
    });

    let save_handler = move |_| {
        let text = prompt_text.read().clone();
        saving.set(true);
        error_msg.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            match api::set_system_prompt(&text).await {
                Ok(()) => {
                    saving.set(false);
                    on_close.call(());
                }
                Err(e) => {
                    error_msg.set(Some(e));
                    saving.set(false);
                }
            }
        });
    };

    let save_text = if saving() { "Saving..." } else { "Save" };

    rsx! {
        div {
            class: "p-4 flex flex-col gap-3",
            h4 {
                class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                "System Prompt Addendum"
            }
            p {
                class: "text-xs text-gray-500",
                "Text appended to every agent's system prompt. Read fresh each turn."
            }
            LabeledTextarea {
                label: "".to_string(),
                placeholder: "Enter system prompt addendum...".to_string(),
                value: prompt_text.read().clone(),
                rows: 6u32,
                on_input: move |v| prompt_text.set(v),
            }
            if let Some(ref err) = *error_msg.read() {
                p {
                    class: "text-xs text-red-400",
                    "{err}"
                }
            }
            div {
                class: "flex justify-end",
                button {
                    class: "text-xs px-3 py-1.5 rounded font-medium disabled:opacity-50",
                    class: if saving() { "text-mute/60 border border-gray-700 bg-transparent" } else { "text-bg bg-gold hover:bg-amber" },
                    disabled: saving(),
                    onclick: save_handler,
                    "{save_text}"
                }
            }
        }
    }
}

#[component]
fn GithubSection() -> Element {
    let github_auth = use_context::<Signal<GithubAuthState>>();
    let state = github_auth.read().clone();

    rsx! {
        div {
            class: "p-4 flex flex-col gap-3",
            h4 {
                class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                "GitHub"
            }
            {
                match state {
                    GithubAuthState::Unknown => rsx! {
                        p {
                            class: "text-xs text-gray-500",
                            "Loading GitHub connection status..."
                        }
                    },
                    GithubAuthState::NotConfigured => rsx! {
                        p {
                            class: "text-xs text-gray-500",
                            "GitHub integration is not available on this server."
                        }
                        p {
                            class: "text-[10px] text-gray-600",
                            "Ask the operator to set "
                            code { class: "text-gray-500", "SATURN_GITHUB__CLIENT_ID" }
                            " and related env vars."
                        }
                    },
                    GithubAuthState::Disconnected => rsx! { GithubDisconnectedView {} },
                    GithubAuthState::Connected { login, name, scopes, connected_by } => rsx! {
                        GithubConnectedView {
                            login, name, scopes, connected_by,
                        }
                    },
                }
            }
        }
    }
}

#[component]
fn GithubDisconnectedView() -> Element {
    rsx! {
        p {
            class: "text-xs text-gray-500",
            "Agents cannot push to GitHub or create PRs until a user connects an account."
        }
        div {
            class: "flex justify-end",
            a {
                class: "text-xs px-3 py-1.5 bg-gray-800 hover:bg-gray-700 text-white rounded border border-gray-700 no-underline inline-flex items-center gap-1.5",
                href: "/api/v1/auth/github/start",
                GithubLogo { size: 14 }
                "Connect GitHub"
            }
        }
    }
}

#[component]
fn GithubConnectedView(
    login: String,
    name: Option<String>,
    scopes: String,
    connected_by: Option<crate::models::UserRef>,
) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut github_auth = use_context::<Signal<GithubAuthState>>();
    let current_user = use_context::<Signal<CurrentUserState>>();
    let mut disconnecting = use_signal(|| false);
    let mut show_help = use_signal(|| false);

    // Disconnect permission: only the user who connected can disconnect.
    // Edge case: if connected_by is absent (that Saturn user was deleted), the
    // connection is "orphaned" — allow anyone to clean it up.
    let current_user_id = current_user.read().user.as_ref().map(|u| u.id.clone());
    let can_disconnect = match &connected_by {
        Some(cb) => current_user_id.as_ref() == Some(&cb.id),
        None => true,
    };

    let disconnect_tooltip = if can_disconnect {
        "Disconnect GitHub"
    } else {
        "Only the user who connected can disconnect"
    };

    let connected_login = login.clone();
    let connected_by_name = connected_by.as_ref().map(|cb| cb.display_name.clone());
    let disconnect = move |_| {
        if !can_disconnect || disconnecting() {
            return;
        }
        // Plain window.confirm — same pattern as other destructive actions
        let confirm_msg = match &connected_by_name {
            Some(who) => format!(
                "Disconnect @{connected_login} (connected by @{who})? Agents will immediately lose the ability to push to GitHub or create PRs."
            ),
            None => format!(
                "Disconnect @{connected_login}? Agents will immediately lose the ability to push to GitHub or create PRs."
            ),
        };
        let confirmed = web_sys::window()
            .and_then(|w| w.confirm_with_message(&confirm_msg).ok())
            .unwrap_or(false);
        if !confirmed {
            return;
        }

        disconnecting.set(true);
        wasm_bindgen_futures::spawn_local(async move {
            match api::post_github_disconnect().await {
                Ok(()) => {
                    // Optimistic update — the SSE github.disconnected event
                    // will also arrive and flip state, but this snaps the UI
                    // immediately for the acting user.
                    github_auth.set(GithubAuthState::Disconnected);
                }
                Err(e) => {
                    toasts
                        .write()
                        .push(ToastKind::Error, format!("Disconnect failed: {e}"));
                }
            }
            disconnecting.set(false);
        });
    };

    let display_name = name.unwrap_or_else(|| login.clone());
    let has_profile_name = display_name != login;

    rsx! {
        div {
            class: "flex items-start gap-2",
            GithubLogo { size: 16 }
            div {
                class: "flex-1 flex flex-col gap-0.5 min-w-0",
                div {
                    class: "flex items-center gap-1.5 flex-wrap",
                    span {
                        class: "text-sm text-gray-200 font-medium",
                        "@{login}"
                    }
                    if has_profile_name {
                        span {
                            class: "text-xs text-gray-500",
                            "({display_name})"
                        }
                    }
                    // Inline (?) help icon explaining commit attribution
                    button {
                        class: "text-gray-500 hover:text-gray-300 text-[10px] w-4 h-4 rounded-full border border-gray-700 hover:border-gray-500 flex items-center justify-center leading-none",
                        onclick: move |_| {
                            let cur = show_help();
                            show_help.set(!cur);
                        },
                        title: "About commit attribution",
                        "?"
                    }
                }
                if !scopes.is_empty() {
                    p {
                        class: "text-[11px] text-gray-500",
                        "Scopes: {scopes}"
                    }
                }
                if let Some(cb) = connected_by.as_ref() {
                    p {
                        class: "text-[11px] text-gray-500",
                        "Connected by @{cb.display_name}"
                    }
                } else {
                    p {
                        class: "text-[11px] text-amber-400/80",
                        "Connected by a deleted user — anyone can disconnect."
                    }
                }
                if show_help() {
                    div {
                        class: "mt-1 text-[11px] text-gray-400 bg-gray-800/60 border border-gray-700 rounded p-2 leading-relaxed",
                        "Agent commits appear on GitHub as @{login} regardless of which Saturn user spawned them. The ",
                        em { "connected by" }
                        " field only tracks who linked the GitHub account in this app — it does not appear in git history."
                    }
                }
            }
        }
        div {
            class: "flex justify-end",
            button {
                class: "text-xs px-3 py-1.5 bg-rose-900/60 hover:bg-rose-900 text-rose-200 rounded border border-rose-800/60 disabled:opacity-40 disabled:cursor-not-allowed",
                disabled: !can_disconnect || disconnecting(),
                title: "{disconnect_tooltip}",
                onclick: disconnect,
                if disconnecting() { "Disconnecting..." } else { "Disconnect" }
            }
        }
    }
}

/// Inline GitHub octocat logo. Size is in pixels.
#[component]
pub fn GithubLogo(size: i32) -> Element {
    rsx! {
        svg {
            width: "{size}",
            height: "{size}",
            view_box: "0 0 16 16",
            fill: "currentColor",
            class: "flex-shrink-0",
            path {
                d: "M8 0C3.58 0 0 3.58 0 8c0 3.54 2.29 6.53 5.47 7.59.4.07.55-.17.55-.38 0-.19-.01-.82-.01-1.49-2.01.37-2.53-.49-2.69-.94-.09-.23-.48-.94-.82-1.13-.28-.15-.68-.52-.01-.53.63-.01 1.08.58 1.23.82.72 1.21 1.87.87 2.33.66.07-.52.28-.87.51-1.07-1.78-.2-3.64-.89-3.64-3.95 0-.87.31-1.59.82-2.15-.08-.2-.36-1.02.08-2.12 0 0 .67-.21 2.2.82.64-.18 1.32-.27 2-.27.68 0 1.36.09 2 .27 1.53-1.04 2.2-.82 2.2-.82.44 1.1.16 1.92.08 2.12.51.56.82 1.27.82 2.15 0 3.07-1.87 3.75-3.65 3.95.29.25.54.73.54 1.48 0 1.07-.01 1.93-.01 2.2 0 .21.15.46.55.38A8.013 8.013 0 0 0 16 8c0-4.42-3.58-8-8-8z",
            }
        }
    }
}
