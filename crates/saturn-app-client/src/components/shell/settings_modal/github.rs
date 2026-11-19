use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;

use crate::models::{
    GithubAuthMode, GithubAuthState, GithubCandidate, GithubPatState, ToastKind, ToastState,
};
use crate::net::{
    api::{self, BASE_URL},
    github_grant::GithubGrantStatus,
};
use saturn_app_client::canvas;

/// Refetch status into both context signals (the App + PAT halves).
async fn refresh_github(
    mut auth: Signal<GithubAuthState>,
    mut pat: Signal<GithubPatState>,
    grant: GithubGrantStatus,
    force: bool,
) {
    if let Ok(s) = grant.fetch(force).await {
        auth.set(s.auth);
        pat.set(s.pat);
    }
}

#[component]
pub fn GithubSection() -> Element {
    let github_auth = use_context::<Signal<GithubAuthState>>();
    let grant = use_context::<GithubGrantStatus>();
    let github_pat = use_context::<Signal<GithubPatState>>();
    let state = github_auth.read().clone();
    let pat = github_pat.read().clone();
    // Local radio override so the PAT setup form is browsable before any
    // token exists server-side; `None` follows the server's active mode.
    let mode_view = use_signal(|| None::<GithubAuthMode>);
    let shown_mode = mode_view().unwrap_or(pat.mode);

    // Opening the panel is the "is this still true?" moment: force a live
    // reconcile against GitHub instead of the server's 60s snapshot.
    use_hook(move || {
        wasm_bindgen_futures::spawn_local(async move {
            refresh_github(github_auth, github_pat, grant, true).await;
        });
    });

    rsx! {
        div {
            class: "p-4 flex flex-col gap-3",
            h4 {
                class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                "GitHub"
            }
            GithubModeToggle { shown_mode, pat: pat.clone(), mode_view }
            if shown_mode == GithubAuthMode::Pat {
                GithubPatView { pat }
            } else {
                {
                    match state {
                        GithubAuthState::Unknown => rsx! {
                            p {
                                class: "text-xs text-gray-500",
                                "Loading GitHub connection status..."
                            }
                        },
                        GithubAuthState::NotProvisioned => rsx! { GithubSetupView {} },
                        GithubAuthState::KeyError => rsx! { GithubKeyErrorView {} },
                        GithubAuthState::AppUnreachable { source, owner_login } => rsx! {
                            GithubAppGoneView { source, owner_login }
                        },
                        GithubAuthState::Provisioned { source, owner_login } => rsx! {
                            GithubProvisionedView { source, owner_login }
                        },
                        GithubAuthState::PickInstallation { candidates } => rsx! {
                            GithubPickerView { candidates }
                        },
                        GithubAuthState::Connected { account, bot_login, repository_selection, connected_by, source, suspended, stale } => rsx! {
                            GithubConnectedView {
                                account, bot_login, repository_selection, connected_by, source,
                                suspended, stale,
                            }
                        },
                    }
                }
            }
        }
    }
}

/// App-vs-PAT radio. Flipping to a configured-but-inactive credential
/// switches the server mode; flipping to an unconfigured PAT only changes
/// the local view (saving a token is what activates it).
#[component]
fn GithubModeToggle(
    shown_mode: GithubAuthMode,
    pat: GithubPatState,
    mode_view: Signal<Option<GithubAuthMode>>,
) -> Element {
    let toasts = use_context::<Signal<ToastState>>();
    let github_auth = use_context::<Signal<GithubAuthState>>();
    let grant = use_context::<GithubGrantStatus>();
    let github_pat = use_context::<Signal<GithubPatState>>();
    let switching = use_signal(|| false);

    let pat_active = pat.mode == GithubAuthMode::Pat;
    let pat_configured = pat.configured;
    // One entry point per click: guard against overlapping POSTs, and snap
    // the radio back to server truth if the switch is rejected.
    let select_mode = move |target: GithubAuthMode| {
        let mut mode_view = mode_view;
        let mut switching = switching;
        if switching() {
            return;
        }
        mode_view.set(Some(target));
        let server_target = match target {
            GithubAuthMode::App if pat_active => "app",
            GithubAuthMode::Pat if pat_configured && !pat_active => "pat",
            _ => return,
        };
        switching.set(true);
        let mut toasts = toasts;
        wasm_bindgen_futures::spawn_local(async move {
            if let Err(e) = api::post_github_auth_mode(server_target).await {
                toasts.write().push(
                    ToastKind::Error,
                    format!("Couldn't switch GitHub auth: {e}"),
                );
                if let Ok(mut m) = mode_view.try_write() {
                    *m = None;
                }
            }
            refresh_github(github_auth, github_pat, grant, false).await;
            if let Ok(mut s) = switching.try_write() {
                *s = false;
            }
        });
    };

    rsx! {
        div {
            class: "flex items-center gap-4",
            label {
                class: "flex items-center gap-1.5 text-xs text-gray-300 cursor-pointer",
                input {
                    r#type: "radio",
                    name: "gh-auth-mode",
                    checked: shown_mode == GithubAuthMode::App,
                    // checked is non-volatile in Dioxus: a click swallowed by the
                    // in-flight guard would leave the native state drifted.
                    disabled: switching(),
                    onchange: move |_| select_mode(GithubAuthMode::App),
                }
                "GitHub App"
            }
            label {
                class: "flex items-center gap-1.5 text-xs text-gray-300 cursor-pointer",
                input {
                    r#type: "radio",
                    name: "gh-auth-mode",
                    checked: shown_mode == GithubAuthMode::Pat,
                    disabled: switching(),
                    onchange: move |_| select_mode(GithubAuthMode::Pat),
                }
                "Personal access token"
                span { class: "text-[10px] text-gray-600", "advanced" }
            }
        }
    }
}

/// PAT panel: token entry (validated server-side against GitHub), the
/// connected identity, invalid/unreadable alerts, replace + remove.
#[component]
fn GithubPatView(pat: GithubPatState) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let github_auth = use_context::<Signal<GithubAuthState>>();
    let grant = use_context::<GithubGrantStatus>();
    let github_pat = use_context::<Signal<GithubPatState>>();
    let mut token = use_signal(String::new);
    let mut editing = use_signal(|| false);
    let mut working = use_signal(|| false);
    let mut save_error = use_signal(|| None::<String>);

    let show_form = !pat.configured || editing();
    let token_now = token.read().clone();
    let can_save = !token_now.trim().is_empty() && !working();

    let save = move |_| {
        let value = token.read().trim().to_string();
        if value.is_empty() || working() {
            return;
        }
        working.set(true);
        save_error.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            match api::put_github_pat(value).await {
                Ok(()) => {
                    if let Ok(mut t) = token.try_write() {
                        *t = String::new();
                    }
                    if let Ok(mut e) = editing.try_write() {
                        *e = false;
                    }
                    refresh_github(github_auth, github_pat, grant, false).await;
                }
                Err(e) => {
                    if let Ok(mut s) = save_error.try_write() {
                        *s = Some(e);
                    }
                }
            }
            if let Ok(mut w) = working.try_write() {
                *w = false;
            }
        });
    };

    let remove = move |_| {
        if working() {
            return;
        }
        let confirmed = web_sys::window()
            .and_then(|w| {
                w.confirm_with_message(
                    "Remove the stored token? Agents fall back to the GitHub App (if connected). The token itself stays valid on GitHub — revoke it there if you're done with it.",
                )
                .ok()
            })
            .unwrap_or(false);
        if !confirmed {
            return;
        }
        working.set(true);
        wasm_bindgen_futures::spawn_local(async move {
            match api::delete_github_pat().await {
                Ok(()) => refresh_github(github_auth, github_pat, grant, false).await,
                Err(e) => {
                    toasts
                        .write()
                        .push(ToastKind::Error, format!("Couldn't remove the token: {e}"));
                }
            }
            if let Ok(mut w) = working.try_write() {
                *w = false;
            }
        });
    };

    rsx! {
        if pat.invalid {
            div {
                class: "text-[11px] text-amber-300/90 bg-amber-950/30 border border-amber-900/50 rounded px-2.5 py-1.5",
                "GitHub rejects this token — it was revoked or expired. Replace it below."
            }
        }
        if pat.key_error {
            div {
                class: "text-[11px] text-amber-300/90 bg-amber-950/30 border border-amber-900/50 rounded px-2.5 py-1.5",
                "The stored token can't be decrypted — usually because the instance's credentials key changed. Replace it below."
            }
        }
        if pat.stale {
            div {
                class: "text-[11px] text-gray-500 bg-gray-900/60 border border-gray-800 rounded px-2.5 py-1.5",
                "Couldn't verify with GitHub just now — showing last-known state."
            }
        }
        if pat.configured {
            div {
                class: "flex items-start gap-2",
                GithubLogo { size: 16 }
                div {
                    class: "flex-1 flex flex-col gap-0.5 min-w-0",
                    div {
                        class: "flex items-center gap-1.5 flex-wrap",
                        span {
                            class: "text-sm text-gray-200 font-medium",
                            {pat.login.as_deref().map(|l| format!("@{l}")).unwrap_or_else(|| "Token stored".to_string())}
                        }
                        span { class: "text-xs text-gray-500", "personal access token" }
                    }
                    p {
                        class: "text-[11px] text-gray-500",
                        "Agents act as this account with the token's full access; commits are attributed to it."
                    }
                }
            }
        } else {
            p {
                class: "text-xs text-gray-500",
                "Agents authenticate with your token and act as its owner — commits are attributed to that account. The canvas repository pool doesn't apply; scope access with a fine-grained token instead."
            }
        }
        if show_form {
            div {
                class: "flex flex-col gap-1.5",
                input {
                    class: "text-xs px-2 py-1 bg-gray-900 border border-gray-700 rounded text-gray-200 placeholder-gray-600",
                    r#type: "password",
                    autocomplete: "off",
                    placeholder: "github_pat_… or ghp_…",
                    value: "{token_now}",
                    oninput: move |e| token.set(e.value()),
                }
                if let Some(err) = save_error.read().as_ref() {
                    p { class: "text-[10px] text-rose-400/80", "{err}" }
                }
                div {
                    class: "flex justify-end gap-2",
                    if pat.configured {
                        button {
                            class: "text-xs px-3 py-1.5 text-gray-400 hover:text-gray-200",
                            onclick: move |_| {
                                editing.set(false);
                                save_error.set(None);
                                token.set(String::new());
                            },
                            "Cancel"
                        }
                    }
                    button {
                        class: "text-xs px-3 py-1.5 bg-gray-800 hover:bg-gray-700 text-white rounded border border-gray-700 disabled:opacity-40 disabled:cursor-not-allowed",
                        disabled: !can_save,
                        onclick: save,
                        if working() { "Validating…" } else { "Save token" }
                    }
                }
            }
        } else {
            div {
                class: "flex gap-2",
                button {
                    class: "flex-1 text-xs px-3 py-1.5 bg-gray-800 hover:bg-gray-700 text-white rounded border border-gray-700",
                    onclick: move |_| editing.set(true),
                    "Replace token"
                }
                button {
                    class: "flex-1 text-xs px-3 py-1.5 bg-rose-900/60 hover:bg-rose-900 text-rose-200 rounded border border-rose-800/60 disabled:opacity-40 disabled:cursor-not-allowed",
                    disabled: working(),
                    onclick: remove,
                    if working() { "Removing…" } else { "Remove token" }
                }
            }
        }
    }
}

/// NOT_PROVISIONED: no App yet. Owner chooser + a plain link (not a fetch) to
/// `/auth/github/app/new`, a server-rendered auto-submit manifest form.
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
        format!("{BASE_URL}/auth/github/app/new?owner={org_trimmed}")
    } else {
        format!("{BASE_URL}/auth/github/app/new")
    };
    let show_org_error = use_org() && !org_trimmed.is_empty() && !org_valid;
    if !canvas::is_default() {
        return rsx! { GithubDefaultCanvasNote {} };
    }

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

/// GitHub's callbacks are registered for the default canvas only.
#[component]
fn GithubDefaultCanvasNote() -> Element {
    rsx! {
        p {
            class: "text-[11px] text-gray-500",
            "Connect GitHub from the default canvas; the connection applies to every canvas."
        }
    }
}

/// KEY_ERROR: a stored App registration exists but its key won't decrypt.
/// Fix is re-provisioning: forget the broken App, set up a fresh one.
#[component]
fn GithubKeyErrorView() -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let github_auth = use_context::<Signal<GithubAuthState>>();
    let grant = use_context::<GithubGrantStatus>();
    let github_pat = use_context::<Signal<GithubPatState>>();
    let mut working = use_signal(|| false);

    // Forget the registration → NOT_PROVISIONED, surfacing the Set-up view.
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
                Ok(()) => refresh_github(github_auth, github_pat, grant, false).await,
                Err(e) => {
                    toasts
                        .write()
                        .push(ToastKind::Error, format!("Re-provision failed: {e}"));
                }
            }
            if let Ok(mut w) = working.try_write() {
                *w = false;
            }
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

/// Shared "Forget App" (deprovision) button: confirm → POST → refetch.
/// Rendered wherever a manifest App needs an exit — no state is a dead end.
#[component]
fn ForgetAppButton(label: String, confirm_msg: String) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let github_auth = use_context::<Signal<GithubAuthState>>();
    let grant = use_context::<GithubGrantStatus>();
    let github_pat = use_context::<Signal<GithubPatState>>();
    let mut working = use_signal(|| false);

    let forget = move |_| {
        if working() {
            return;
        }
        let confirmed = web_sys::window()
            .and_then(|w| w.confirm_with_message(&confirm_msg).ok())
            .unwrap_or(false);
        if !confirmed {
            return;
        }
        working.set(true);
        wasm_bindgen_futures::spawn_local(async move {
            match api::post_github_app_deprovision().await {
                Ok(()) => refresh_github(github_auth, github_pat, grant, false).await,
                Err(e) => {
                    toasts
                        .write()
                        .push(ToastKind::Error, format!("Couldn't forget the App: {e}"));
                }
            }
            if let Ok(mut w) = working.try_write() {
                *w = false;
            }
        });
    };

    rsx! {
        button {
            class: "text-[11px] text-rose-400/70 hover:text-rose-300 disabled:opacity-40 disabled:cursor-not-allowed underline",
            disabled: working(),
            onclick: forget,
            if working() { "Forgetting App…" } else { "{label}" }
        }
    }
}

/// PROVISIONED: an App exists but isn't installed on any repos yet.
#[component]
fn GithubProvisionedView(source: Option<String>, owner_login: Option<String>) -> Element {
    let is_manifest = source.as_deref() == Some("manifest");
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
            class: "flex justify-between items-center",
            if is_manifest {
                ForgetAppButton {
                    label: "Forget App",
                    confirm_msg: "Forget this GitHub App? You'll set up a new one from scratch. If it still exists on GitHub, it's left orphaned for you to delete in its settings.",
                }
            } else {
                span {}
            }
            if canvas::is_default() {
                a {
                    class: "text-xs px-3 py-1.5 bg-gray-800 hover:bg-gray-700 text-white rounded border border-gray-700 no-underline inline-flex items-center gap-1.5",
                    href: "{BASE_URL}/auth/github/start",
                    GithubLogo { size: 14 }
                    "Install on repos"
                }
            } else {
                GithubDefaultCanvasNote {}
            }
        }
    }
}

/// APP_UNREACHABLE: GitHub says the App doesn't exist (deleted or key
/// revoked there). Local state is preserved; the only fix is to forget it.
#[component]
fn GithubAppGoneView(source: Option<String>, owner_login: Option<String>) -> Element {
    let is_manifest = source.as_deref() == Some("manifest");
    let owner = owner_login
        .map(|o| format!(" (was under @{o})"))
        .unwrap_or_default();
    rsx! {
        div {
            class: "text-xs text-amber-300/90 bg-amber-950/30 border border-amber-900/50 rounded p-2.5 flex flex-col gap-1",
            div {
                class: "font-medium",
                "GitHub App no longer exists on GitHub"
            }
            p {
                class: "text-[11px] text-amber-200/70 leading-relaxed",
                "GitHub rejects this workspace's App credentials{owner} — the App was deleted there, or its key was revoked. Agents can't act on GitHub until a new App is set up."
            }
        }
        div {
            class: "flex justify-end",
            if is_manifest {
                ForgetAppButton {
                    label: "Forget App and start over",
                    confirm_msg: "Forget the dead GitHub App and set up a new one?",
                }
            } else {
                p {
                    class: "text-[11px] text-gray-500",
                    "This App comes from server config — ask the operator to update or remove it."
                }
            }
        }
    }
}

/// PICK_INSTALLATION: several live installations on GitHub, none connected —
/// the user picks which account this canvas uses.
#[component]
fn GithubPickerView(candidates: Vec<GithubCandidate>) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let github_auth = use_context::<Signal<GithubAuthState>>();
    let grant = use_context::<GithubGrantStatus>();
    let github_pat = use_context::<Signal<GithubPatState>>();
    let mut working = use_signal(|| false);

    rsx! {
        p {
            class: "text-xs text-gray-400",
            "The App is installed on several GitHub accounts. Pick the one this workspace should use:"
        }
        div {
            class: "flex flex-col gap-1",
            for c in candidates.iter() {
                div {
                    key: "{c.installation_id}",
                    class: "flex items-center gap-2 text-xs text-gray-300 border border-gray-800 rounded px-2.5 py-1.5",
                    GithubLogo { size: 13 }
                    span { class: "font-medium", "@{c.account_login}" }
                    if let Some(t) = c.account_type.as_ref() {
                        span { class: "text-gray-600", "{t}" }
                    }
                    if c.suspended {
                        span { class: "text-amber-400/80", "suspended" }
                    }
                    span { class: "flex-1" }
                    button {
                        class: "text-xs px-2.5 py-1 bg-gray-800 hover:bg-gray-700 text-white rounded border border-gray-700 disabled:opacity-40 disabled:cursor-not-allowed",
                        disabled: working(),
                        onclick: {
                            let id = c.installation_id;
                            move |_| {
                                if working() {
                                    return;
                                }
                                working.set(true);
                                wasm_bindgen_futures::spawn_local(async move {
                                    match api::post_github_select_installation(id).await {
                                        Ok(()) => {
                                            refresh_github(github_auth, github_pat, grant, false).await
                                        }
                                        Err(e) => {
                                            toasts.write().push(
                                                ToastKind::Error,
                                                format!("Couldn't connect installation: {e}"),
                                            );
                                        }
                                    }
                                    if let Ok(mut w) = working.try_write() {
                                        *w = false;
                                    }
                                });
                            }
                        },
                        "Connect"
                    }
                }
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
    suspended: bool,
    stale: bool,
) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let github_auth = use_context::<Signal<GithubAuthState>>();
    let grant = use_context::<GithubGrantStatus>();
    let github_pat = use_context::<Signal<GithubPatState>>();
    let mut disconnecting = use_signal(|| false);
    let mut show_help = use_signal(|| false);
    // Only a self-provisioned (manifest) App can be forgotten from the UI.
    let is_manifest = source.as_deref() == Some("manifest");

    let connected_account = account.clone();
    let connected_by_name = connected_by.as_ref().map(|cb| cb.display_name.clone());
    let disconnect = move |_| {
        if disconnecting() {
            return;
        }
        let confirm_msg = match &connected_by_name {
            Some(who) => format!(
                "Uninstall the App from @{connected_account} on GitHub (connected by @{who})? Agents immediately lose GitHub access; you can reinstall any time."
            ),
            None => format!(
                "Uninstall the App from @{connected_account} on GitHub? Agents immediately lose GitHub access; you can reinstall any time."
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
                // Refetch rather than assume; SSE refetches too, just snaps sooner.
                Ok(()) => refresh_github(github_auth, github_pat, grant, false).await,
                Err(e) => {
                    toasts
                        .write()
                        .push(ToastKind::Error, format!("Uninstall failed: {e}"));
                }
            }
            if let Ok(mut d) = disconnecting.try_write() {
                *d = false;
            }
        });
    };

    let repo_label = match repository_selection.as_str() {
        "all" => "All repositories".to_string(),
        "selected" => "Selected repositories".to_string(),
        "" => String::new(),
        other => other.to_string(),
    };

    rsx! {
        if suspended {
            div {
                class: "text-[11px] text-amber-300/90 bg-amber-950/30 border border-amber-900/50 rounded px-2.5 py-1.5",
                "Installation suspended on GitHub — agent GitHub access fails until it's unsuspended there."
            }
        }
        if stale {
            div {
                class: "text-[11px] text-gray-500 bg-gray-900/60 border border-gray-800 rounded px-2.5 py-1.5",
                "Couldn't verify with GitHub just now — showing last-known state."
            }
        }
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
            // Reuses install flow; GitHub routes an installed App to its configure page.
            if canvas::is_default() {
                a {
                    class: "flex-1 text-center text-xs px-3 py-1.5 bg-gray-800 hover:bg-gray-700 text-white rounded border border-gray-700 no-underline",
                    href: "{BASE_URL}/auth/github/start",
                    title: "Add or remove repositories on GitHub",
                    "Manage repositories"
                }
            }
            button {
                class: "flex-1 text-xs px-3 py-1.5 bg-rose-900/60 hover:bg-rose-900 text-rose-200 rounded border border-rose-800/60 disabled:opacity-40 disabled:cursor-not-allowed",
                disabled: disconnecting(),
                title: "Uninstall the App from this account on GitHub (keeps the App — reinstall any time)",
                onclick: disconnect,
                if disconnecting() { "Uninstalling…" } else { "Uninstall from GitHub" }
            }
        }
        // Nuclear option (manifest Apps only), de-emphasized below.
        if is_manifest {
            div {
                class: "flex justify-end",
                ForgetAppButton {
                    label: "Forget App entirely",
                    confirm_msg: "Forget this GitHub App entirely? Agents lose access and you'll set up a new App from scratch. The old App is left orphaned on GitHub for you to delete in its settings.",
                }
            }
        }
    }
}

/// Whether the canvas pool is every installed repo or an explicit subset. The
/// wire has no third state: an empty pool *is* "all", so the UI never lets the
/// user save an empty selection.
#[derive(Clone, Copy, PartialEq)]
enum PoolMode {
    All,
    Selected,
}

/// All repos flagged `in_pool` means the server holds an empty (unrestricted)
/// pool; anything narrower is an explicit selection.
fn seed_pool_mode(in_pool: usize, total: usize) -> PoolMode {
    if total > 0 && in_pool < total {
        PoolMode::Selected
    } else {
        PoolMode::All
    }
}

/// The ids to PUT for a pool edit, or `None` when the edit isn't saveable yet.
/// An empty selection is never sent: the server would read it as "all repos"
/// and bounce the UI back to every box ticked.
fn pool_put_ids(mode: PoolMode, checked: &std::collections::HashSet<i64>) -> Option<Vec<i64>> {
    match mode {
        PoolMode::All => Some(Vec::new()),
        PoolMode::Selected if checked.is_empty() => None,
        PoolMode::Selected => Some(checked.iter().copied().collect()),
    }
}

/// Repo-pool editor: All-vs-Selected over the App-installed repos.
#[component]
fn GithubRepoPool() -> Element {
    use std::collections::HashSet;

    let mut toasts = use_context::<Signal<ToastState>>();
    let repos = use_resource(|| async move { api::fetch_github_repositories().await });
    // Local checked set, seeded once from the fetched `in_pool` flags.
    let mut checked = use_signal(HashSet::<i64>::new);
    let mut mode = use_signal(|| PoolMode::All);
    let mut seeded = use_signal(|| false);
    let mut saving = use_signal(|| false);
    // Latest desired selection while a PUT is in flight; the running saver
    // drains it after each request so rapid toggles coalesce to one tail PUT.
    // Not a signal: the drain must still land if Settings closes mid-flight.
    let pending: Rc<RefCell<Option<Vec<i64>>>> = use_hook(|| Rc::new(RefCell::new(None)));

    // Reading `repos` here establishes the reactive dependency; drop the read
    // guard before touching other signals.
    use_effect(move || {
        if seeded() {
            return;
        }
        let snapshot = repos
            .read()
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .map(|list| {
                let init = list
                    .repositories
                    .iter()
                    .filter(|r| r.in_pool)
                    .map(|r| r.id)
                    .collect::<HashSet<i64>>();
                let seeded_mode = seed_pool_mode(init.len(), list.repositories.len());
                (init, seeded_mode)
            });
        if let Some((init, seeded_mode)) = snapshot {
            checked.set(init);
            mode.set(seeded_mode);
            seeded.set(true);
        }
    });

    let snapshot = repos.read().clone();
    let checked_now = checked.read().clone();
    let mode_now = mode();
    let is_saving = saving();

    // One drain for every edit path; rapid changes coalesce into a tail PUT.
    // Auto-save serializes via `pending`; single-threaded WASM never
    // interleaves check/take across `.await`.
    let save_pool = {
        let pending = pending.clone();
        move |ids: Vec<i64>| {
            if saving() {
                *pending.borrow_mut() = Some(ids);
                return;
            }
            saving.set(true);
            let pending = pending.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let mut next = ids;
                loop {
                    if let Err(e) = api::put_github_pool(next).await {
                        toasts.write().push(
                            ToastKind::Error,
                            format!("Couldn't update repository access: {e}"),
                        );
                    }
                    match pending.borrow_mut().take() {
                        Some(n) => next = n,
                        None => break,
                    }
                }
                if let Ok(mut s) = saving.try_write() {
                    *s = false;
                }
            });
        }
    };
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
                    div {
                        class: "flex flex-col gap-0.5",
                        label {
                            class: "flex items-center gap-1.5 text-xs text-gray-300 cursor-pointer",
                            input {
                                r#type: "radio",
                                name: "github-pool-mode",
                                checked: mode_now == PoolMode::All,
                                onchange: {
                                    let mut save_pool = save_pool.clone();
                                    let all_ids: Vec<i64> = list.repositories.iter().map(|r| r.id).collect();
                                    move |_| {
                                        mode.set(PoolMode::All);
                                        checked.set(all_ids.iter().copied().collect());
                                        save_pool(Vec::new());
                                    }
                                },
                            }
                            "All installed repositories"
                        }
                        label {
                            class: "flex items-center gap-1.5 text-xs text-gray-300 cursor-pointer",
                            input {
                                r#type: "radio",
                                name: "github-pool-mode",
                                checked: mode_now == PoolMode::Selected,
                                // Start empty: carrying every box over would PUT
                                // "all", which the server stores as unrestricted.
                                onchange: move |_| {
                                    mode.set(PoolMode::Selected);
                                    checked.write().clear();
                                },
                            }
                            "Only selected"
                        }
                    }
                    p {
                        class: "text-[10px] text-gray-600",
                        match mode_now {
                            PoolMode::All => "Every installed repository is in scope.",
                            PoolMode::Selected if checked_now.is_empty() => {
                                "Pick at least one repository — nothing saved yet."
                            }
                            PoolMode::Selected => "Agents can act on the checked repositories only.",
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
                                    disabled: mode_now == PoolMode::All,
                                    onchange: {
                                        let id = r.id;
                                        let mut save_pool = save_pool.clone();
                                        move |_| {
                                            {
                                                let mut c = checked.write();
                                                if !c.remove(&id) {
                                                    c.insert(id);
                                                }
                                            }
                                            let next = pool_put_ids(mode(), &checked.read());
                                            if let Some(ids) = next {
                                                save_pool(ids);
                                            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_repo_in_pool_seeds_all_mode() {
        assert!(seed_pool_mode(3, 3) == PoolMode::All);
        // No installation yet — nothing to restrict.
        assert!(seed_pool_mode(0, 0) == PoolMode::All);
    }

    #[test]
    fn a_subset_seeds_selected_mode() {
        assert!(seed_pool_mode(1, 3) == PoolMode::Selected);
    }

    #[test]
    fn all_mode_saves_the_empty_unrestricted_pool() {
        assert_eq!(pool_put_ids(PoolMode::All, &HashSet::new()), Some(vec![]));
    }

    // The snap-back: an empty PUT is stored as "all repos", so the user's
    // cleared selection came back fully ticked.
    #[test]
    fn selected_mode_never_saves_an_empty_pool() {
        assert_eq!(pool_put_ids(PoolMode::Selected, &HashSet::new()), None);
    }

    #[test]
    fn selected_mode_saves_the_checked_ids() {
        let checked: HashSet<i64> = [7].into_iter().collect();
        assert_eq!(pool_put_ids(PoolMode::Selected, &checked), Some(vec![7]));
    }
}
