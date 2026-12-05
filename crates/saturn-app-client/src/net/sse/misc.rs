use dioxus::prelude::*;

use crate::models::*;

use super::SseSignals;

/// Toast a GitHub change, then refetch App + PAT state and the grant right;
/// the event never carries the resulting state. `by: None` = reconcile.
fn github_changed(
    ctx: SseSignals,
    kind: ToastKind,
    by: Option<&str>,
    message: impl FnOnce(&str) -> String,
) {
    let SseSignals {
        mut toasts,
        github_auth: mut ga,
        github_pat: mut gp,
        github_can_grant,
        current_user,
        users,
        ..
    } = ctx;
    let who = match by {
        Some(id) => resolve_actor(id, &current_user, &users),
        None => "GitHub sync".to_string(),
    };
    toasts.write().push(kind, message(&who));
    wasm_bindgen_futures::spawn_local(async move {
        if let Ok(s) = github_can_grant.fetch(false).await {
            ga.set(s.auth);
            gp.set(s.pat);
        }
    });
}

pub(super) fn handle_github_connected(
    ctx: SseSignals,
    github_login: String,
    by_user_id: Option<String>,
) {
    github_changed(ctx, ToastKind::Success, by_user_id.as_deref(), |who| {
        format!("{who} connected GitHub as @{github_login}")
    });
}

pub(super) fn handle_github_disconnected(ctx: SseSignals, by_user_id: Option<String>) {
    github_changed(ctx, ToastKind::Info, by_user_id.as_deref(), |who| {
        format!("{who} disconnected GitHub")
    });
}

pub(super) fn handle_github_app_deprovisioned(ctx: SseSignals, by_user_id: String) {
    github_changed(ctx, ToastKind::Info, Some(&by_user_id), |who| {
        format!("{who} reset the GitHub App")
    });
}

pub(super) fn handle_github_app_provisioned(
    ctx: SseSignals,
    owner_login: Option<String>,
    by_user_id: String,
) {
    let where_ = owner_login
        .map(|o| format!(" under @{o}"))
        .unwrap_or_default();
    github_changed(ctx, ToastKind::Success, Some(&by_user_id), |who| {
        format!("{who} set up the GitHub App{where_}")
    });
}

pub(super) fn handle_github_pat_updated(ctx: SseSignals, login: String, by_user_id: String) {
    github_changed(ctx, ToastKind::Success, Some(&by_user_id), |who| {
        format!("{who} set a GitHub access token for @{login}")
    });
}

pub(super) fn handle_github_pat_cleared(ctx: SseSignals, by_user_id: String) {
    github_changed(ctx, ToastKind::Info, Some(&by_user_id), |who| {
        format!("{who} removed the GitHub access token")
    });
}

pub(super) fn handle_github_auth_mode_changed(ctx: SseSignals, mode: String, by_user_id: String) {
    let label = match mode.as_str() {
        "pat" => "personal access token",
        _ => "GitHub App",
    };
    github_changed(ctx, ToastKind::Info, Some(&by_user_id), |who| {
        format!("{who} switched GitHub auth to the {label}")
    });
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
