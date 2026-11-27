use dioxus::prelude::*;

use crate::models::*;

use super::SseSignals;

/// Refetch GitHub status into both halves of the panel state (App + PAT)
/// and whether this user may approve repo grants.
fn refetch_github(
    github_auth: Signal<GithubAuthState>,
    github_pat: Signal<GithubPatState>,
    github_can_grant: crate::net::github_grant::GithubGrantStatus,
) {
    let mut ga = github_auth;
    let mut gp = github_pat;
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
    let SseSignals {
        mut toasts,
        github_auth,
        github_pat,
        github_can_grant,
        current_user,
        users,
        ..
    } = ctx;
    let who = resolve_actor_opt(by_user_id.as_deref(), &current_user, &users);
    toasts.write().push(
        ToastKind::Success,
        format!("{who} connected GitHub as @{github_login}"),
    );
    refetch_github(github_auth, github_pat, github_can_grant);
}

pub(super) fn handle_github_disconnected(ctx: SseSignals, by_user_id: Option<String>) {
    let SseSignals {
        mut toasts,
        github_auth,
        github_pat,
        github_can_grant,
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
    refetch_github(github_auth, github_pat, github_can_grant);
}

pub(super) fn handle_github_app_deprovisioned(ctx: SseSignals, by_user_id: String) {
    let SseSignals {
        mut toasts,
        github_auth,
        github_pat,
        github_can_grant,
        current_user,
        users,
        ..
    } = ctx;
    let who = resolve_actor(&by_user_id, &current_user, &users);
    toasts
        .write()
        .push(ToastKind::Info, format!("{who} reset the GitHub App"));
    // Drops to NOT_PROVISIONED (or NotConfigured); refetch the authoritative shape.
    refetch_github(github_auth, github_pat, github_can_grant);
}

pub(super) fn handle_github_app_provisioned(
    ctx: SseSignals,
    owner_login: Option<String>,
    by_user_id: String,
) {
    let SseSignals {
        mut toasts,
        github_auth,
        github_pat,
        github_can_grant,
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
    refetch_github(github_auth, github_pat, github_can_grant);
}

pub(super) fn handle_github_pat_updated(ctx: SseSignals, login: String, by_user_id: String) {
    let SseSignals {
        mut toasts,
        github_auth,
        github_pat,
        github_can_grant,
        current_user,
        users,
        ..
    } = ctx;
    let who = resolve_actor(&by_user_id, &current_user, &users);
    toasts.write().push(
        ToastKind::Success,
        format!("{who} set a GitHub access token for @{login}"),
    );
    refetch_github(github_auth, github_pat, github_can_grant);
}

pub(super) fn handle_github_pat_cleared(ctx: SseSignals, by_user_id: String) {
    let SseSignals {
        mut toasts,
        github_auth,
        github_pat,
        github_can_grant,
        current_user,
        users,
        ..
    } = ctx;
    let who = resolve_actor(&by_user_id, &current_user, &users);
    toasts.write().push(
        ToastKind::Info,
        format!("{who} removed the GitHub access token"),
    );
    refetch_github(github_auth, github_pat, github_can_grant);
}

pub(super) fn handle_github_auth_mode_changed(ctx: SseSignals, mode: String, by_user_id: String) {
    let SseSignals {
        mut toasts,
        github_auth,
        github_pat,
        github_can_grant,
        current_user,
        users,
        ..
    } = ctx;
    let who = resolve_actor(&by_user_id, &current_user, &users);
    let label = match mode.as_str() {
        "pat" => "personal access token",
        _ => "GitHub App",
    };
    toasts.write().push(
        ToastKind::Info,
        format!("{who} switched GitHub auth to the {label}"),
    );
    refetch_github(github_auth, github_pat, github_can_grant);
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

pub(super) fn handle_tool_blocked(ctx: SseSignals, agent_id: String, tool: String, reason: String) {
    let SseSignals {
        mut toasts,
        graph,
        tool_approval_rev,
        ..
    } = ctx;
    let title = graph
        .read()
        .nodes
        .get(&agent_id)
        .map(|n| n.title.clone())
        .unwrap_or_else(|| "An agent".into());
    toasts
        .write()
        .push(ToastKind::Info, blocked_toast_text(&title, &tool, &reason));
    super::bump_rev(tool_approval_rev, |r| r.0 = r.0.wrapping_add(1));
}
