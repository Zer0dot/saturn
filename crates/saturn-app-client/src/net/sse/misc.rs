use dioxus::prelude::*;

use crate::models::*;

use super::SseSignals;

pub(super) fn handle_github_connected(ctx: SseSignals, github_login: String, by_user_id: String) {
    let SseSignals {
        mut toasts,
        github_auth,
        current_user,
        users,
        ..
    } = ctx;
    let who = resolve_actor(&by_user_id, &current_user, &users);
    toasts.write().push(
        ToastKind::Success,
        format!("{who} connected GitHub as @{github_login}"),
    );
    let mut ga = github_auth;
    wasm_bindgen_futures::spawn_local(async move {
        if let Ok(state) = crate::net::api::fetch_github_status().await {
            ga.set(state);
        }
    });
}

pub(super) fn handle_github_disconnected(ctx: SseSignals, by_user_id: String) {
    let SseSignals {
        mut toasts,
        mut github_auth,
        current_user,
        users,
        ..
    } = ctx;
    github_auth.set(GithubAuthState::Disconnected);
    let who = resolve_actor(&by_user_id, &current_user, &users);
    toasts
        .write()
        .push(ToastKind::Info, format!("{who} disconnected GitHub"));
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
