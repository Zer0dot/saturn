use dioxus::prelude::*;

use crate::models::*;

use super::SseSignals;

pub(super) fn handle_github_connected(
    ctx: SseSignals,
    github_login: String,
    by_user_id: Option<String>,
) {
    let SseSignals {
        mut toasts,
        github_auth,
        current_user,
        users,
        ..
    } = ctx;
    let who = resolve_actor_opt(by_user_id.as_deref(), &current_user, &users);
    toasts.write().push(
        ToastKind::Success,
        format!("{who} connected GitHub as @{github_login}"),
    );
    let mut ga = github_auth;
    wasm_bindgen_futures::spawn_local(async move {
        if let Ok(state) = crate::net::api::fetch_github_status(false).await {
            ga.set(state);
        }
    });
}

pub(super) fn handle_github_disconnected(ctx: SseSignals, by_user_id: Option<String>) {
    let SseSignals {
        mut toasts,
        github_auth,
        current_user,
        users,
        ..
    } = ctx;
    let who = resolve_actor_opt(by_user_id.as_deref(), &current_user, &users);
    toasts
        .write()
        .push(ToastKind::Info, format!("{who} disconnected GitHub"));
    // Forgetting the installation doesn't forget the App — result may be
    // Provisioned or NotProvisioned, so refetch rather than assume.
    let mut ga = github_auth;
    wasm_bindgen_futures::spawn_local(async move {
        if let Ok(state) = crate::net::api::fetch_github_status(false).await {
            ga.set(state);
        }
    });
}

pub(super) fn handle_github_app_deprovisioned(ctx: SseSignals, by_user_id: String) {
    let SseSignals {
        mut toasts,
        github_auth,
        current_user,
        users,
        ..
    } = ctx;
    let who = resolve_actor(&by_user_id, &current_user, &users);
    toasts
        .write()
        .push(ToastKind::Info, format!("{who} reset the GitHub App"));
    // Drops to NOT_PROVISIONED (or NotConfigured); refetch the authoritative shape.
    let mut ga = github_auth;
    wasm_bindgen_futures::spawn_local(async move {
        if let Ok(state) = crate::net::api::fetch_github_status(false).await {
            ga.set(state);
        }
    });
}

pub(super) fn handle_github_app_provisioned(
    ctx: SseSignals,
    owner_login: Option<String>,
    by_user_id: String,
) {
    let SseSignals {
        mut toasts,
        github_auth,
        current_user,
        users,
        ..
    } = ctx;
    let who = resolve_actor(&by_user_id, &current_user, &users);
    let where_ = owner_login
        .map(|o| format!(" under @{o}"))
        .unwrap_or_default();
    toasts.write().push(
        ToastKind::Success,
        format!("{who} set up the GitHub App{where_}"),
    );
    // Advances NOT_PROVISIONED → PROVISIONED; refetch for the authoritative shape.
    let mut ga = github_auth;
    wasm_bindgen_futures::spawn_local(async move {
        if let Ok(state) = crate::net::api::fetch_github_status(false).await {
            ga.set(state);
        }
    });
}

/// Actor string for events with an optional actor: `None` = GitHub-side
/// change discovered by reconcile, rendered as "GitHub sync".
fn resolve_actor_opt(
    user_id: Option<&str>,
    current_user: &Signal<CurrentUserState>,
    users: &Signal<UsersState>,
) -> String {
    match user_id {
        Some(id) => resolve_actor(id, current_user, users),
        None => "GitHub sync".to_string(),
    }
}

/// Resolve a user_id into a toast-friendly actor string: "You" when it matches
/// the current user, `@<display_name>` when known, otherwise a truncated id.
fn resolve_actor(
    user_id: &str,
    current_user: &Signal<CurrentUserState>,
    users: &Signal<UsersState>,
) -> String {
    if let Some(u) = current_user.read().user.as_ref() {
        if u.id == user_id {
            return "You".to_string();
        }
    }
    if let Some(user) = users.read().users.get(user_id) {
        return format!("@{}", user.display_name);
    }
    let short: String = user_id.chars().take(8).collect();
    format!("user {short}")
}
