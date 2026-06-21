use dioxus::prelude::*;

use crate::models::{CurrentUserState, GithubAuthState, ToastKind, ToastState};
use crate::net::api;

#[component]
pub fn GithubSection() -> Element {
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
                            "Ask the operator to set this instance's "
                            code { class: "text-gray-500", "callback_url" }
                            " and "
                            code { class: "text-gray-500", "post_auth_redirect" }
                            " URLs."
                        }
                    },
                    GithubAuthState::NotProvisioned => rsx! { GithubSetupView {} },
                    GithubAuthState::KeyError => rsx! { GithubKeyErrorView {} },
                    GithubAuthState::Provisioned { source, owner_login } => rsx! {
                        GithubProvisionedView { source, owner_login }
                    },
                    GithubAuthState::Connected { account, bot_login, repository_selection, connected_by, source } => rsx! {
                        GithubConnectedView {
                            account, bot_login, repository_selection, connected_by, source,
                        }
                    },
                }
            }
        }
    }
}

/// NOT_PROVISIONED: no App exists yet. Offer "Set up GitHub" with an owner
/// chooser (personal account vs an organization). The button navigates to
/// `/auth/github/app/new` (a server-rendered auto-submit manifest form), so it
/// is a plain link, not a fetch.
#[component]
fn GithubSetupView() -> Element {
    let mut use_org = use_signal(|| false);
    let mut org = use_signal(String::new);

    let org_raw = org.read().clone();
    let org_trimmed = org_raw.trim().to_string();
    // Mirror the server's org-login validation (ASCII alphanumeric + hyphen).
    let org_valid = !org_trimmed.is_empty()
        && org_trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-');
    let ready = !use_org() || org_valid;
    let href = if use_org() && org_valid {
        format!("/api/v1/auth/github/app/new?owner={org_trimmed}")
    } else {
        "/api/v1/auth/github/app/new".to_string()
    };
    let show_org_error = use_org() && !org_trimmed.is_empty() && !org_valid;

    rsx! {
        p {
            class: "text-xs text-gray-500",
            "Set up a GitHub App for this workspace. GitHub creates it and hands the key straight to Saturn — nothing to copy or paste."
        }
        div {
            class: "flex flex-col gap-1.5",
            label {
                class: "flex items-center gap-1.5 text-xs text-gray-300 cursor-pointer",
                input {
                    r#type: "radio",
                    name: "gh-app-owner",
                    checked: !use_org(),
                    onchange: move |_| use_org.set(false),
                }
                "Your personal account"
            }
            label {
                class: "flex items-center gap-1.5 text-xs text-gray-300 cursor-pointer",
                input {
                    r#type: "radio",
                    name: "gh-app-owner",
                    checked: use_org(),
                    onchange: move |_| use_org.set(true),
                }
                "An organization"
            }
            if use_org() {
                input {
                    class: "text-xs px-2 py-1 bg-gray-900 border border-gray-700 rounded text-gray-200 placeholder-gray-600",
                    r#type: "text",
                    placeholder: "organization-login",
                    value: "{org_raw}",
                    oninput: move |e| org.set(e.value()),
                }
                if show_org_error {
                    p {
                        class: "text-[10px] text-rose-400/80",
                        "Letters, numbers, and hyphens only."
                    }
                }
            }
        }
        div {
            class: "flex justify-end",
            a {
                class: if ready {
                    "text-xs px-3 py-1.5 bg-gray-800 hover:bg-gray-700 text-white rounded border border-gray-700 no-underline inline-flex items-center gap-1.5"
                } else {
                    "text-xs px-3 py-1.5 bg-gray-800/40 text-gray-600 rounded border border-gray-800 no-underline inline-flex items-center gap-1.5 pointer-events-none"
                },
                href: if ready { href } else { String::new() },
                GithubLogo { size: 14 }
                "Set up GitHub"
            }
        }
    }
}

/// KEY_ERROR: a stored App registration exists but its key won't decrypt (the
/// instance credential key changed). Provisioned-but-unusable. Re-provisioning
/// (forget the broken App, then set up a fresh one) is the fix.
#[component]
fn GithubKeyErrorView() -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut github_auth = use_context::<Signal<GithubAuthState>>();
    let mut working = use_signal(|| false);

    // Forget the broken registration → NOT_PROVISIONED, which surfaces the
    // Set-up view so the user can provision a fresh App.
    let reprovision = move |_| {
        if working() {
            return;
        }
        let confirmed = web_sys::window()
            .and_then(|w| {
                w.confirm_with_message(
                    "Forget the unreadable GitHub App and set up a new one? The old App is left orphaned on GitHub for you to delete in its settings.",
                )
                .ok()
            })
            .unwrap_or(false);
        if !confirmed {
            return;
        }
        working.set(true);
        wasm_bindgen_futures::spawn_local(async move {
            match api::post_github_app_deprovision().await {
                Ok(()) => {
                    if let Ok(state) = api::fetch_github_status().await {
                        github_auth.set(state);
                    }
                }
                Err(e) => {
                    toasts
                        .write()
                        .push(ToastKind::Error, format!("Re-provision failed: {e}"));
                }
            }
            working.set(false);
        });
    };

    rsx! {
        div {
            class: "text-xs text-amber-300/90 bg-amber-950/30 border border-amber-900/50 rounded p-2.5 flex flex-col gap-1",
            div {
                class: "font-medium",
                "GitHub App key unreadable"
            }
            p {
                class: "text-[11px] text-amber-200/70 leading-relaxed",
                "A GitHub App is registered for this workspace, but its stored key can't be decrypted — usually because the instance's credentials key changed. Agents can't act on GitHub until it's re-provisioned."
            }
        }
        div {
            class: "flex justify-end",
            button {
                class: "text-xs px-3 py-1.5 bg-gray-800 hover:bg-gray-700 text-white rounded border border-gray-700 disabled:opacity-40 disabled:cursor-not-allowed",
                disabled: working(),
                onclick: reprovision,
                if working() { "Working…" } else { "Re-provision" }
            }
        }
    }
}

/// PROVISIONED: an App exists but isn't installed on any repos yet. Offer
/// "Install on repos" (the existing install flow at `/auth/github/start`).
#[component]
fn GithubProvisionedView(source: Option<String>, owner_login: Option<String>) -> Element {
    let provenance = match (source.as_deref(), owner_login.as_deref()) {
        (Some("manifest"), Some(owner)) => format!("App provisioned under @{owner}."),
        (Some("manifest"), None) => "App provisioned.".to_string(),
        (Some("config"), _) => "App configured by the operator.".to_string(),
        _ => "App provisioned.".to_string(),
    };
    rsx! {
        p {
            class: "text-xs text-gray-400",
            "{provenance}"
        }
        p {
            class: "text-[11px] text-gray-500",
            "Install it on the repositories agents should be able to push to and open PRs against."
        }
        div {
            class: "flex justify-end",
            a {
                class: "text-xs px-3 py-1.5 bg-gray-800 hover:bg-gray-700 text-white rounded border border-gray-700 no-underline inline-flex items-center gap-1.5",
                href: "/api/v1/auth/github/start",
                GithubLogo { size: 14 }
                "Install on repos"
            }
        }
    }
}

#[component]
fn GithubConnectedView(
    account: String,
    bot_login: String,
    repository_selection: String,
    connected_by: Option<crate::models::UserRef>,
    source: Option<String>,
) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut github_auth = use_context::<Signal<GithubAuthState>>();
    let current_user = use_context::<Signal<CurrentUserState>>();
    let mut disconnecting = use_signal(|| false);
    let mut deprovisioning = use_signal(|| false);
    let mut show_help = use_signal(|| false);
    // Only a self-provisioned (manifest) App can be forgotten from the UI; a
    // config/env App is operator-managed.
    let is_manifest = source.as_deref() == Some("manifest");

    // Disconnect permission: only the user who connected can disconnect.
    // Edge case: if connected_by is absent (that Saturn user was deleted), the
    // connection is "orphaned" — allow anyone to clean it up.
    let current_user_id = current_user.read().user.as_ref().map(|u| u.id.clone());
    let can_disconnect = match &connected_by {
        Some(cb) => current_user_id.as_ref() == Some(&cb.id),
        None => true,
    };

    let disconnect_tooltip = if can_disconnect {
        "Forget the installation (keeps the App — reinstall without re-provisioning)"
    } else {
        "Only the user who connected can forget the installation"
    };

    let connected_account = account.clone();
    let connected_by_name = connected_by.as_ref().map(|cb| cb.display_name.clone());
    let disconnect = move |_| {
        if !can_disconnect || disconnecting() {
            return;
        }
        // Plain window.confirm — same pattern as other destructive actions
        let confirm_msg = match &connected_by_name {
            Some(who) => format!(
                "Forget the installation on @{connected_account} (connected by @{who})? Agents will immediately lose GitHub access; you can reinstall without re-provisioning."
            ),
            None => format!(
                "Forget the installation on @{connected_account}? Agents will immediately lose GitHub access; you can reinstall without re-provisioning."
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
                    // Forgetting the install leaves the App provisioned — refetch
                    // the authoritative state (Provisioned vs NotProvisioned)
                    // rather than assuming. The SSE event also arrives and
                    // refetches; this just snaps the acting user's UI sooner.
                    if let Ok(state) = api::fetch_github_status().await {
                        github_auth.set(state);
                    }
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

    // Forget the App entirely (manifest only): drops the stored key + install,
    // back to NOT_PROVISIONED. More destructive than forgetting the install.
    let deprovision = move |_| {
        if deprovisioning() {
            return;
        }
        let confirmed = web_sys::window()
            .and_then(|w| {
                w.confirm_with_message(
                    "Forget this GitHub App entirely? Agents lose access and you'll set up a new App from scratch. The old App is left orphaned on GitHub for you to delete in its settings.",
                )
                .ok()
            })
            .unwrap_or(false);
        if !confirmed {
            return;
        }
        deprovisioning.set(true);
        wasm_bindgen_futures::spawn_local(async move {
            match api::post_github_app_deprovision().await {
                Ok(()) => {
                    if let Ok(state) = api::fetch_github_status().await {
                        github_auth.set(state);
                    }
                }
                Err(e) => {
                    toasts
                        .write()
                        .push(ToastKind::Error, format!("Couldn't forget the App: {e}"));
                }
            }
            deprovisioning.set(false);
        });
    };

    let repo_label = match repository_selection.as_str() {
        "all" => "All repositories".to_string(),
        "selected" => "Selected repositories".to_string(),
        "" => String::new(),
        other => other.to_string(),
    };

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
                        "@{account}"
                    }
                    span {
                        class: "text-xs text-gray-500",
                        "as {bot_login}"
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
                if !repo_label.is_empty() {
                    p {
                        class: "text-[11px] text-gray-500",
                        "Access: {repo_label}"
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
                        "Agent commits appear on GitHub as {bot_login} (the App's bot account) regardless of which Saturn user spawned them. The ",
                        em { "connected by" }
                        " field only tracks who installed the App in this workspace — it does not appear in git history."
                    }
                }
            }
        }
        GithubRepoPool {}
        div {
            class: "flex gap-2",
            // Edit which repos the App is installed on (add/remove on GitHub).
            // Reuses the install flow, which routes an already-installed App to
            // GitHub's configure page.
            a {
                class: "flex-1 text-center text-xs px-3 py-1.5 bg-gray-800 hover:bg-gray-700 text-white rounded border border-gray-700 no-underline",
                href: "/api/v1/auth/github/start",
                title: "Add or remove repositories on GitHub",
                "Manage repositories"
            }
            button {
                class: "flex-1 text-xs px-3 py-1.5 bg-rose-900/60 hover:bg-rose-900 text-rose-200 rounded border border-rose-800/60 disabled:opacity-40 disabled:cursor-not-allowed",
                disabled: !can_disconnect || disconnecting(),
                title: "{disconnect_tooltip}",
                onclick: disconnect,
                if disconnecting() { "Forgetting…" } else { "Forget installation" }
            }
        }
        // Nuclear option (manifest Apps only): forget the App itself, not just
        // its installation. De-emphasized below the common actions.
        if is_manifest {
            div {
                class: "flex justify-end",
                button {
                    class: "text-[11px] text-rose-400/70 hover:text-rose-300 disabled:opacity-40 disabled:cursor-not-allowed underline",
                    disabled: deprovisioning(),
                    title: "Forget the App entirely and start over",
                    onclick: deprovision,
                    if deprovisioning() { "Forgetting App…" } else { "Forget App entirely" }
                }
            }
        }
    }
}

/// Repo-pool editor: lists the App-installed repositories with checkboxes and
/// saves the selection as the canvas pool. Selecting all (or none) restores the
/// "all installed repos" default. Lives inside the connected view.
#[component]
fn GithubRepoPool() -> Element {
    use std::collections::HashSet;

    let mut toasts = use_context::<Signal<ToastState>>();
    let repos = use_resource(|| async move { api::fetch_github_repositories().await });
    // Local checked set, seeded once from the fetched `in_pool` flags.
    let mut checked = use_signal(HashSet::<i64>::new);
    let mut seeded = use_signal(|| false);
    let mut saving = use_signal(|| false);
    // Latest desired selection recorded while a PUT is in flight. The running
    // saver drains it after each request, so rapid toggles coalesce to a single
    // tail PUT and the server always lands on the *last* selection — not
    // whichever overlapping request happened to arrive last.
    let mut pending = use_signal(|| None::<Vec<i64>>);

    // Seed the checked set the first time the list resolves. Reading `repos`
    // here establishes the reactive dependency; the snapshot drops the read
    // guard before we touch the other signals.
    use_effect(move || {
        if seeded() {
            return;
        }
        let snapshot = repos
            .read()
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .map(|list| {
                list.repositories
                    .iter()
                    .filter(|r| r.in_pool)
                    .map(|r| r.id)
                    .collect::<HashSet<i64>>()
            });
        if let Some(init) = snapshot {
            checked.set(init);
            seeded.set(true);
        }
    });

    let snapshot = repos.read().clone();
    let checked_now = checked.read().clone();
    let total = snapshot
        .as_ref()
        .and_then(|r| r.as_ref().ok())
        .map(|l| l.repositories.len())
        .unwrap_or(0);
    // Mirror the server's normalization: all-selected or none-selected = unrestricted.
    let restricted = !checked_now.is_empty() && checked_now.len() < total;
    let is_saving = saving();
    rsx! {
        div {
            class: "mt-2 pt-2 border-t border-gray-800 flex flex-col gap-1.5",
            div {
                class: "flex items-center gap-2",
                span {
                    class: "text-[11px] font-semibold uppercase tracking-wide text-gray-500",
                    "Repository access"
                }
                if is_saving {
                    span { class: "text-[10px] text-gray-600", "Saving…" }
                }
            }
            match snapshot {
                None => rsx! {
                    p { class: "text-[11px] text-gray-500", "Loading repositories…" }
                },
                Some(Err(e)) => rsx! {
                    p { class: "text-[11px] text-rose-400/80", "Could not load repositories: {e}" }
                },
                Some(Ok(list)) => rsx! {
                    p {
                        class: "text-[10px] text-gray-600",
                        if restricted {
                            "Agents can act on the checked repositories only."
                        } else {
                            "All installed repositories are in scope. Check a subset to restrict."
                        }
                    }
                    div {
                        class: "flex flex-col gap-0.5 max-h-40 overflow-y-auto",
                        for r in list.repositories.iter() {
                            label {
                                key: "{r.id}",
                                class: "flex items-center gap-1.5 text-xs text-gray-300 cursor-pointer",
                                input {
                                    r#type: "checkbox",
                                    checked: checked_now.contains(&r.id),
                                    // Auto-save: toggle locally, then persist the
                                    // full set. Saves are serialized — if one is
                                    // already in flight, record the latest set as
                                    // `pending` and let the running saver pick it
                                    // up, so the server ends on the last selection
                                    // (no out-of-order overlap). The checkbox is
                                    // the feedback; only failures toast. Safe under
                                    // WASM's single thread: the check-and-take steps
                                    // never interleave across the `.await`.
                                    onchange: {
                                        let id = r.id;
                                        move |_| {
                                            {
                                                let mut c = checked.write();
                                                if !c.remove(&id) {
                                                    c.insert(id);
                                                }
                                            }
                                            let ids: Vec<i64> =
                                                checked.read().iter().copied().collect();
                                            if saving() {
                                                pending.set(Some(ids));
                                                return;
                                            }
                                            saving.set(true);
                                            wasm_bindgen_futures::spawn_local(async move {
                                                let mut next = ids;
                                                loop {
                                                    if let Err(e) =
                                                        api::put_github_pool(next).await
                                                    {
                                                        toasts.write().push(
                                                            ToastKind::Error,
                                                            format!(
                                                                "Couldn't update repository access: {e}"
                                                            ),
                                                        );
                                                    }
                                                    match pending.write().take() {
                                                        Some(n) => next = n,
                                                        None => break,
                                                    }
                                                }
                                                saving.set(false);
                                            });
                                        }
                                    },
                                }
                                "{r.full_name}"
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Inline GitHub octocat logo. Size is in pixels.
#[component]
fn GithubLogo(size: i32) -> Element {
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
