//! GitHub App install flow: connects one App installation to the canvas.
//! Agents get scoped installation tokens (`GH_TOKEN`), not an OAuth App's
//! all-or-nothing token.
//!
//! 1. `GET /auth/github/start` issues a CSRF state cookie, 302s to install.
//! 2. GitHub redirects to `GET /auth/github/callback?installation_id=&state=`.
//! 3. Callback verifies state, fetches installation metadata, saves the row.

use super::{ApiError, AppState};
use crate::api::auth::CurrentUser;
use crate::db;
use crate::events::{self, SystemEvent};
use crate::github_app::{self, Resolve};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite, SignedCookieJar};
use db::RepoPoolMode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub(super) mod authz;
use authz::{
    authorize_github, capabilities, require, Decision, GithubAction, GithubCapabilities,
    GithubScope,
};

/// Signed CSRF state-cookie payload. Binding the initiating session's
/// `user.id` rejects a callback in another session (an attacker grafting
/// their installation onto the victim's session).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StateCookie {
    /// Random nonce; echoed via GitHub's `?state=` param.
    nonce: String,
    uid: String,
    session: String,
}

const STATE_COOKIE_NAME: &str = "saturn_github_oauth_state";

fn session_binding(headers: &HeaderMap) -> String {
    let jar = CookieJar::from_headers(headers);
    #[cfg(feature = "hosted")]
    let identity_cookie = "__Host-saturn_session";
    #[cfg(not(feature = "hosted"))]
    let identity_cookie = super::auth::OPEN_COOKIE_NAME;
    let mut hash = Sha256::new();
    for name in [identity_cookie, "saturn_operator"] {
        hash.update(name.as_bytes());
        hash.update([0]);
        if let Some(cookie) = jar.get(name) {
            hash.update(cookie.value().as_bytes());
        }
        hash.update([0]);
    }
    hex::encode(hash.finalize())
}

/// Post-auth redirect base: the verified request origin wins (a stale pin
/// must never re-break an install), else config. `None` makes redirect
/// helpers use a relative `/`.
fn resolve_post_auth_redirect(
    configured: Option<&str>,
    verified_origin: Option<&str>,
) -> Option<String> {
    verified_origin
        .map(|o| format!("{}/", o.trim_end_matches('/')))
        .or_else(|| configured.map(str::to_string))
}

/// Setup/install-callback URL for the App manifest: verified origin wins,
/// config is the fallback. Pinned into the App at provision time only.
fn resolve_callback_url(
    configured: Option<&str>,
    verified_origin: Option<&str>,
    api_base: &str,
) -> Option<String> {
    verified_origin
        .map(|o| format!("{}{api_base}/auth/github/callback", o.trim_end_matches('/')))
        .or_else(|| configured.map(str::to_string))
}

pub fn authed_routes() -> Router<AppState> {
    Router::new()
        .route("/auth/github/start", get(start))
        .route("/auth/github/status", get(status))
        .route("/auth/github/disconnect", post(disconnect))
        .route("/auth/github/installation", post(select_installation))
        .route("/auth/github/repositories", get(repositories))
        .route("/auth/github/pool", put(set_pool).delete(clear_pool))
        .route("/auth/github/app/new", get(app_new))
        .route("/auth/github/app/deprovision", post(app_deprovision))
        .route("/auth/github/pat", put(set_pat).delete(delete_pat))
        .route("/auth/github/mode", post(set_auth_mode))
}

/// Callbacks may arrive with an invalid session cookie, so they redirect
/// with `?github_auth=error&code=...` instead of 401ing.
pub fn public_routes() -> Router<AppState> {
    Router::new()
        .route("/auth/github/callback", get(callback))
        .route("/auth/github/app/callback", get(app_callback))
}

/// GitHub config whose post-auth redirect follows the request origin.
fn origin_config(state: &AppState, headers: &HeaderMap) -> crate::config::GithubConfig {
    let mut cfg = state.config.github.clone();
    cfg.post_auth_redirect = resolve_post_auth_redirect(
        cfg.post_auth_redirect.as_deref(),
        super::operator::request_origin(state, headers).as_deref(),
    );
    cfg
}

/// Mints the signed CSRF state cookie bound to `uid` and this session;
/// returns the jar carrying it and the nonce GitHub echoes back.
fn mint_state(
    jar: SignedCookieJar,
    uid: &str,
    headers: &HeaderMap,
) -> Result<(SignedCookieJar, String), ApiError> {
    let state_cookie = StateCookie {
        nonce: super::oauth_common::random_token(),
        uid: uid.to_string(),
        session: session_binding(headers),
    };
    let cookie_value = serde_json::to_string(&state_cookie).map_err(|e| {
        tracing::error!("Failed to serialize GitHub state cookie: {}", e);
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Failed to mint state",
        )
    })?;
    let cookie = Cookie::build((STATE_COOKIE_NAME, cookie_value))
        .http_only(true)
        .same_site(SameSite::Lax)
        .path("/")
        .build();
    Ok((jar.add(cookie), state_cookie.nonce))
}

/// Checks the echoed `state_param` against the state cookie, then that the
/// completing session is the initiating one. `Err` is the redirect error label.
async fn verify_state(
    state: &AppState,
    headers: &HeaderMap,
    cookie_raw: &str,
    state_param: &str,
) -> Result<db::User, &'static str> {
    let state_cookie: StateCookie = serde_json::from_str(cookie_raw).map_err(|e| {
        tracing::warn!("GitHub state cookie failed to parse: {}", e);
        "invalid_state"
    })?;
    if state_cookie.nonce != state_param {
        return Err("invalid_state");
    }
    let acting_user = match super::auth::session_user(state, headers).await {
        Ok(Some(u)) => u,
        Ok(None) => return Err("session_lost"),
        Err(e) => {
            tracing::error!("GitHub callback: session lookup failed: {}", e);
            return Err("db_error");
        }
    };
    // Otherwise attacker B could lure victim A into grafting B's
    // installation or App onto A's session.
    if state_cookie.uid != acting_user.id || state_cookie.session != session_binding(headers) {
        tracing::warn!(
            "GitHub OAuth state/session uid mismatch (initiator={}, callback session={})",
            state_cookie.uid,
            acting_user.id
        );
        return Err("session_mismatch");
    }
    Ok(acting_user)
}

#[derive(Deserialize)]
struct AppNewQuery {
    /// Org login to create the App under; absent/empty = the user's own account.
    owner: Option<String>,
}

/// Renders an auto-submitting form that POSTs the manifest to GitHub (POST
/// required, not 302). Gated to not-yet-provisioned.
async fn app_new(
    State(state): State<AppState>,
    CurrentUser(acting_user): CurrentUser,
    headers: HeaderMap,
    Query(q): Query<AppNewQuery>,
    jar: SignedCookieJar,
) -> Result<Response, ApiError> {
    require(&state, &acting_user, GithubAction::Install).await?;
    // Manifest URLs register the origin this request came in on.
    let mut cfg = origin_config(&state, &headers);
    cfg.callback_url = resolve_callback_url(
        cfg.callback_url.as_deref(),
        super::operator::request_origin(&state, &headers).as_deref(),
        &state.config.api.api_base(),
    );
    match github_app::resolve_app_credentials(&state.pool, &cfg, &state.credential_key).await {
        Resolve::NotProvisioned => {}
        Resolve::Resolved(_) => {
            return Err(ApiError::conflict(
                "github_already_provisioned",
                "A GitHub App is already configured on this server",
            ))
        }
        Resolve::Unreadable => {
            return Err(ApiError::conflict(
                "github_key_error",
                "A GitHub App registration exists but its key is unreadable",
            ))
        }
    }
    let (Some(install_callback), Some(app_url)) = (
        cfg.callback_url.as_deref(),
        cfg.post_auth_redirect.as_deref(),
    ) else {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "github_not_configured",
            "GitHub App URLs are not configured on this server",
        ));
    };
    // The org login lands in a URL path and form: ASCII alnum and '-' only.
    let owner = match q.owner.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(org) if org.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') => Some(org),
        Some(_) => {
            return Err(ApiError::bad_request(
                "bad_owner",
                "Invalid organization login",
            ))
        }
        None => None,
    };
    let (jar, nonce) = mint_state(jar, &acting_user.id, &headers)?;
    let manifest = github_app::build_app_manifest(install_callback, app_url);
    let target = match owner {
        Some(org) => format!(
            "{}/organizations/{}/settings/apps/new",
            cfg.github_base, org
        ),
        None => format!("{}/settings/apps/new", cfg.github_base),
    };
    let body = render_manifest_form(&target, &manifest.to_string(), &nonce);
    Ok((jar, Html(body)).into_response())
}

#[derive(Deserialize)]
struct AppCallbackQuery {
    /// Single-use manifest-conversion code (bearer secret); never logged or in a URL.
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// Public manifest redirect target: verifies the CSRF nonce and session
/// binding, then exchanges `code` for App credentials (stored encrypted).
/// Its error param is `err`, since `code` is the secret conversion code.
async fn app_callback(
    State(state): State<AppState>,
    jar: SignedCookieJar,
    headers: HeaderMap,
    Query(q): Query<AppCallbackQuery>,
) -> Response {
    let cfg = &origin_config(&state, &headers);
    let cookie = jar.get(STATE_COOKIE_NAME);
    let jar = jar.remove(Cookie::build((STATE_COOKIE_NAME, "")).path("/").build());
    match provision_app(&state, &headers, cfg, cookie.as_ref().map(Cookie::value), q).await {
        // Create ≠ install: the App reaches no repos yet, so chain into the
        // install flow; the relative path survives a reverse proxy.
        Ok(()) => {
            let install_start = format!("{}/auth/github/start", state.config.api.api_base());
            (jar, Redirect::to(&install_start)).into_response()
        }
        Err(label) => auth_redirect("err", jar, cfg, "error", Some(label)),
    }
}

async fn provision_app(
    state: &AppState,
    headers: &HeaderMap,
    cfg: &crate::config::GithubConfig,
    cookie: Option<&str>,
    q: AppCallbackQuery,
) -> Result<(), &'static str> {
    // Never reflect the attacker-controlled error_description.
    if q.error.is_some() {
        return Err("provision_denied");
    }
    // The nonce is required here, unlike the install Setup URL.
    let (Some(state_param), Some(cookie)) = (q.state, cookie) else {
        return Err("invalid_state");
    };
    let acting_user = verify_state(state, headers, cookie, &state_param).await?;
    let code = q.code.ok_or("missing_code")?;
    // Re-check after auth (race/double-submit); never overwrite an App.
    if !matches!(
        github_app::resolve_app_credentials(&state.pool, cfg, &state.credential_key).await,
        Resolve::NotProvisioned
    ) {
        return Err("already_provisioned");
    }
    // The conversion error is status-only (no code/body), so safe to log.
    let captured = github_app::exchange_manifest_code(&cfg.api_base, &code)
        .await
        .map_err(|e| {
            tracing::error!("GitHub manifest conversion failed: {e}");
            "conversion_failed"
        })?;
    github_app::store_captured_app(
        &state.pool,
        &state.credential_key,
        &captured,
        "manifest",
        Some(&acting_user.id),
    )
    .await
    .map_err(|e| {
        tracing::error!("Failed to store provisioned GitHub App: {e}");
        "db_error"
    })?;
    state.github_reconcile.invalidate().await;
    events::emit(
        &state.events,
        SystemEvent::GithubAppProvisioned {
            owner_login: captured.owner_login.clone(),
            by_user_id: acting_user.id.clone(),
        },
    );
    Ok(())
}

/// Redirect to the visualizer with `?github_auth=<status>&<err_key>=<label>`,
/// preserving existing params.
fn auth_redirect(
    err_key: &str,
    jar: SignedCookieJar,
    cfg: &crate::config::GithubConfig,
    status: &str,
    err_label: Option<&str>,
) -> Response {
    let base = cfg.post_auth_redirect.as_deref().unwrap_or("/");
    let url = match url::Url::parse(base) {
        Ok(mut u) => {
            u.query_pairs_mut().append_pair("github_auth", status);
            if let Some(l) = err_label {
                u.query_pairs_mut().append_pair(err_key, l);
            }
            u.to_string()
        }
        Err(_) => base.to_string(),
    };
    (jar, Redirect::to(&url)).into_response()
}

/// Render the auto-submitting manifest form; all interpolated values are
/// HTML-attribute-escaped (`action` also validated upstream).
fn render_manifest_form(action: &str, manifest_json: &str, state_nonce: &str) -> String {
    let action = html_escape(action);
    let manifest = html_escape(manifest_json);
    let nonce = html_escape(state_nonce);
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Connecting to GitHub…</title></head>\
         <body onload=\"document.forms[0].submit()\">\
         <form method=\"post\" action=\"{action}\">\
         <input type=\"hidden\" name=\"manifest\" value=\"{manifest}\">\
         <input type=\"hidden\" name=\"state\" value=\"{nonce}\">\
         <noscript><button type=\"submit\">Continue to GitHub</button></noscript>\
         </form></body></html>"
    )
}

/// Minimal HTML-attribute escaping (ampersand first), for the manifest form.
fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

async fn start(
    State(state): State<AppState>,
    CurrentUser(acting_user): CurrentUser,
    headers: HeaderMap,
    jar: SignedCookieJar,
) -> Result<Response, ApiError> {
    require(&state, &acting_user, GithubAction::Install).await?;
    let cfg = &state.config.github;
    let Resolve::Resolved(creds) =
        github_app::resolve_app_credentials(&state.pool, cfg, &state.credential_key).await
    else {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "github_not_configured",
            "GitHub App is not configured on this server",
        ));
    };
    let (jar, nonce) = mint_state(jar, &acting_user.id, &headers)?;
    // Only the nonce roundtrips via URL; uid stays cookie-side so a crafted
    // link cannot forge it.
    let install_url = url::Url::parse_with_params(
        &format!("{}/apps/{}/installations/new", cfg.github_base, creds.slug),
        &[("state", nonce.as_str())],
    )
    .map_err(|e| {
        tracing::error!("Failed to build GitHub install URL: {}", e);
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Failed to build install URL",
        )
    })?;
    Ok((jar, Redirect::to(install_url.as_str())).into_response())
}

#[derive(Deserialize)]
struct CallbackQuery {
    installation_id: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

async fn callback(
    State(state): State<AppState>,
    jar: SignedCookieJar,
    headers: HeaderMap,
    Query(q): Query<CallbackQuery>,
) -> Response {
    let cfg = &origin_config(&state, &headers);
    // Missing creds are a plain JSON error; every other path redirects.
    let Resolve::Resolved(creds) =
        github_app::resolve_app_credentials(&state.pool, cfg, &state.credential_key).await
    else {
        return ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "github_not_configured",
            "GitHub App is not configured",
        )
        .into_response();
    };
    let cookie = jar.get(STATE_COOKIE_NAME);
    // The state cookie is single-use; every redirect clears it.
    let jar = jar.remove(Cookie::build((STATE_COOKIE_NAME, "")).path("/").build());
    match install(
        &state,
        &headers,
        &creds,
        cookie.as_ref().map(Cookie::value),
        q,
    )
    .await
    {
        Ok(status) => auth_redirect("code", jar, cfg, status, None),
        Err(label) => auth_redirect("code", jar, cfg, "error", Some(label)),
    }
}

/// `Ok` is the redirect status; `Err` the error label.
async fn install(
    state: &AppState,
    headers: &HeaderMap,
    creds: &github_app::AppCreds,
    cookie: Option<&str>,
    q: CallbackQuery,
) -> Result<&'static str, &'static str> {
    if let Some(err) = q.error {
        let desc = q.error_description.unwrap_or_default();
        tracing::warn!("GitHub App install denied: {} ({})", err, desc);
        return Err("install_denied");
    }
    let installation_id = q
        .installation_id
        .ok_or("missing_installation")?
        .parse::<i64>()
        .map_err(|_| "bad_installation")?;
    // A missing echo or cookie (an install started on github.com) is not a
    // CSRF failure: land neutrally and let human-protected reconcile adopt it.
    let (Some(state_param), Some(cookie)) = (q.state, cookie) else {
        return Ok("pending");
    };
    let acting_user = verify_state(state, headers, cookie, &state_param).await?;
    // The installation id comes from the query, so finishing GitHub's flow
    // proves nothing: whoever may not install must not write it either.
    let scope = GithubScope::of(state);
    match authorize_github(state, &acting_user, GithubAction::Install, scope).await {
        Ok(Decision::Allow) => {}
        Ok(Decision::Deny(reason)) => return Err(reason.code()),
        Err(e) => {
            tracing::error!("GitHub callback: authorization failed: {}", e);
            return Err("db_error");
        }
    }
    let meta = github_app::fetch_installation(creds, installation_id, github_app::now_secs())
        .await
        .map_err(|e| {
            tracing::error!("Failed to fetch GitHub installation: {}", e);
            "installation_fetch_failed"
        })?;
    let conn = save_installation(state, installation_id, &meta, &acting_user.id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to save GitHub installation: {}", e);
            "db_error"
        })?;
    state.github_reconcile.invalidate().await;
    events::emit(
        &state.events,
        SystemEvent::GithubConnected {
            github_login: conn.account_login.clone(),
            by_user_id: Some(acting_user.id.clone()),
        },
    );
    Ok("success")
}

async fn save_installation(
    state: &AppState,
    installation_id: i64,
    meta: &github_app::InstallationMeta,
    user_id: &str,
) -> Result<db::GithubInstallation, sqlx::Error> {
    db::save_github_installation(
        &state.pool,
        installation_id,
        &meta.account_login,
        meta.account_type.as_deref(),
        &meta.app_slug,
        &format!("{}[bot]", meta.app_slug),
        meta.bot_user_id,
        meta.repository_selection.as_deref(),
        Some(user_id),
    )
    .await
}

#[derive(Serialize)]
struct StatusResponse {
    /// True when App credentials resolve (DB registration or config).
    provisioned: bool,
    /// `"manifest"` | `"config"`; set even in `key_error` state.
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    /// App owner; live from GitHub when reconcile succeeded, else last-known.
    #[serde(skip_serializing_if = "Option::is_none")]
    owner_login: Option<String>,
    /// A stored App's key won't decrypt (vs not provisioned).
    key_error: bool,
    /// GitHub answered 401/404 to the App probe; state is preserved.
    app_unreachable: bool,
    /// GitHub was unreachable this pass; fields are last-known DB state.
    stale: bool,
    connected: bool,
    /// The stored installation is suspended on GitHub; token mints will fail.
    suspended: bool,
    /// Live installations awaiting an explicit pick (none stored, several on
    /// GitHub); connect one via `POST /auth/github/installation`.
    #[serde(skip_serializing_if = "Option::is_none")]
    candidates: Option<Vec<CandidateItem>>,
    /// Account (org/user) the App is installed on.
    #[serde(skip_serializing_if = "Option::is_none")]
    account_login: Option<String>,
    /// Bot identity `{slug}[bot]` agents act as.
    #[serde(skip_serializing_if = "Option::is_none")]
    bot_login: Option<String>,
    /// `"all"` | `"selected"`, as scoped at install time.
    #[serde(skip_serializing_if = "Option::is_none")]
    repository_selection: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    connected_by: Option<ConnectedBy>,
    #[serde(flatten)]
    pat: PatStatus,
    can: GithubCapabilities,
}

/// PAT half of the status. The probe may refresh the stored owner identity
/// but never clears or deactivates.
#[derive(Serialize)]
struct PatStatus {
    /// `"app"` | `"pat"` — which credential agents use right now.
    auth_mode: &'static str,
    /// A PAT is stored, whether or not it is the active mode.
    pat_configured: bool,
    /// Token owner's login; live when the active-PAT probe succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pat_login: Option<String>,
    /// GitHub answered a definitive 401 to the active-PAT probe.
    pat_invalid: bool,
    /// The stored PAT won't decrypt with this instance's credential key.
    pat_key_error: bool,
    /// GitHub was unreachable for the PAT probe; PAT fields are last-known.
    pat_stale: bool,
}

async fn pat_status(state: &AppState, force: bool) -> PatStatus {
    let pat = db::get_github_pat(&state.pool).await.ok().flatten();
    let active = pat.as_ref().is_some_and(|p| p.active);
    let mut out = PatStatus {
        auth_mode: if active { "pat" } else { "app" },
        pat_configured: pat.is_some(),
        pat_login: pat.as_ref().map(|p| p.login.clone()),
        pat_invalid: false,
        pat_key_error: false,
        pat_stale: false,
    };
    // Only the active credential is probed; an idle PAT burns no rate limit.
    let Some(pat) = pat.filter(|p| p.active) else {
        return out;
    };
    match crate::credentials::decrypt(&state.credential_key, &pat.enc_token) {
        Ok(token) => {
            let snap = state
                .github_pat_reconcile
                .get(&state.pool, &state.config.github.api_base, &token, force)
                .await;
            out.pat_invalid = snap.invalid;
            out.pat_stale = snap.stale;
            if let Some(login) = snap.login {
                out.pat_login = Some(login);
            }
        }
        Err(_) => out.pat_key_error = true,
    }
    out
}

#[derive(Serialize)]
struct ConnectedBy {
    id: String,
    display_name: String,
}

#[derive(Serialize)]
struct CandidateItem {
    installation_id: i64,
    account_login: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    account_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repository_selection: Option<String>,
    suspended: bool,
}

impl From<&github_app::InstallationSummary> for CandidateItem {
    fn from(s: &github_app::InstallationSummary) -> Self {
        Self {
            installation_id: s.installation_id,
            account_login: s.account_login.clone(),
            account_type: s.account_type.clone(),
            repository_selection: s.repository_selection.clone(),
            suspended: s.suspended,
        }
    }
}

#[derive(Deserialize)]
struct StatusQuery {
    /// `?refresh=1` bypasses the reconcile TTL (settings-panel open).
    #[serde(default)]
    refresh: Option<String>,
}

async fn status(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Query(q): Query<StatusQuery>,
) -> Result<Json<StatusResponse>, ApiError> {
    let force = q.refresh.as_deref() == Some("1");
    let resolve = github_app::resolve_app_credentials(
        &state.pool,
        &state.config.github,
        &state.credential_key,
    )
    .await;
    let provisioned = matches!(resolve, Resolve::Resolved(_));
    // Converge local rows to GitHub before reading them; needs a usable JWT.
    let snap = match &resolve {
        Resolve::Resolved(creds) => Some(
            state
                .github_reconcile
                .get(&state.pool, creds, &state.events, force)
                .await,
        ),
        _ => None,
    };
    let pat = pat_status(&state, force).await;
    // A config-resolved App reports `"config"` with no owner.
    let app_row = db::get_github_app(&state.pool).await.ok().flatten();
    let source = match &app_row {
        Some(a) => a.source.clone(),
        None if provisioned => Some("config".to_string()),
        None => None,
    };
    let owner_login = snap
        .as_ref()
        .and_then(|s| s.owner_login.clone())
        .or(app_row.and_then(|a| a.owner_login));
    let can = capabilities(&state.pool, &state.config.github.canvas_id, &user).await;
    let inst = db::get_github_installation(&state.pool).await?;
    let connected_by = match inst
        .as_ref()
        .and_then(|i| i.connected_by_user_id.as_deref())
    {
        Some(uid) => db::get_user(&state.pool, uid)
            .await
            .ok()
            .flatten()
            .map(|u| ConnectedBy {
                id: u.id,
                display_name: u.display_name,
            }),
        None => None,
    };
    Ok(Json(StatusResponse {
        provisioned,
        source,
        owner_login,
        key_error: matches!(resolve, Resolve::Unreadable),
        app_unreachable: snap.as_ref().is_some_and(|s| s.app_unreachable),
        stale: snap.as_ref().is_some_and(|s| s.stale),
        connected: inst.is_some(),
        suspended: snap.as_ref().is_some_and(|s| s.suspended),
        candidates: snap
            .as_ref()
            .filter(|s| !s.candidates.is_empty())
            .map(|s| s.candidates.iter().map(CandidateItem::from).collect()),
        account_login: inst.as_ref().map(|i| i.account_login.clone()),
        bot_login: inst.as_ref().map(|i| i.bot_login.clone()),
        repository_selection: inst.and_then(|i| i.repository_selection),
        connected_by,
        pat,
        can,
    }))
}

/// Uninstalls the App from its account ON GITHUB (404 = already gone), then
/// clears local state. GitHub-unreachable is a 502 with local state kept; a
/// dead App's exit is `/app/deprovision` instead (local-only by design).
async fn disconnect(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
) -> Result<Json<Value>, ApiError> {
    require(&state, &user, GithubAction::Disconnect).await?;
    let creds = resolve_creds_or_error(&state).await?;
    let inst = connected_installation(&state).await?;
    github_app::delete_installation(&creds, inst.installation_id, github_app::now_secs())
        .await
        .map_err(|e| {
            tracing::error!("GitHub uninstall failed: {e}");
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "github_unreachable",
                "Could not uninstall the App on GitHub; nothing was changed",
            )
        })?;
    db::clear_github_installation(&state.pool).await?;
    state.github_reconcile.invalidate().await;
    events::emit(
        &state.events,
        SystemEvent::GithubDisconnected {
            by_user_id: Some(user.id.clone()),
        },
    );
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct SelectInstallationRequest {
    installation_id: i64,
}

/// Connects one of the App's live installations (the picker's submit). The
/// id must be in GitHub's authenticated list; the previous installation's
/// pool/extras are dropped first so stale repo ids can't poison token mints.
async fn select_installation(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(req): Json<SelectInstallationRequest>,
) -> Result<Json<Value>, ApiError> {
    require(&state, &user, GithubAction::SelectInstallation).await?;
    let creds = resolve_creds_or_error(&state).await?;
    let now = github_app::now_secs();
    let live = github_app::list_app_installations(&creds, now)
        .await
        .map_err(|e| {
            tracing::error!("Failed to list installations for select: {e}");
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "github_unreachable",
                "Could not validate the installation against GitHub",
            )
        })?;
    if !live
        .iter()
        .any(|l| l.installation_id == req.installation_id)
    {
        return Err(ApiError::not_found(
            "installation_not_found",
            "That installation does not exist for this App on GitHub",
        ));
    }
    let meta = github_app::fetch_installation(&creds, req.installation_id, now)
        .await
        .map_err(|e| {
            tracing::error!("Failed to fetch installation for select: {e}");
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "installation_fetch_failed",
                "Could not fetch the installation from GitHub",
            )
        })?;
    db::clear_github_installation(&state.pool).await?;
    let conn = save_installation(&state, req.installation_id, &meta, &user.id).await?;
    state.github_reconcile.invalidate().await;
    events::emit(
        &state.events,
        SystemEvent::GithubConnected {
            github_login: conn.account_login.clone(),
            by_user_id: Some(user.id.clone()),
        },
    );
    Ok(Json(
        json!({ "ok": true, "account_login": conn.account_login }),
    ))
}

/// Forgets the self-provisioned App (registration + installation, back to
/// not provisioned). Only manifest-stored Apps qualify; the App on GitHub
/// is not deleted.
async fn app_deprovision(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
) -> Result<Json<Value>, ApiError> {
    require(&state, &user, GithubAction::ForgetApp).await?;
    if db::get_github_app(&state.pool).await?.is_none() {
        return Err(ApiError::conflict(
            "no_manifest_app",
            "No self-provisioned GitHub App to forget (a config-provided App is operator-managed)",
        ));
    }
    db::clear_github_app(&state.pool).await?;
    // The installation belongs to the forgotten App; never leave it dangling.
    db::clear_github_installation(&state.pool).await?;
    state.github_reconcile.invalidate().await;
    events::emit(
        &state.events,
        SystemEvent::GithubAppDeprovisioned {
            by_user_id: user.id.clone(),
        },
    );
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct SetPatRequest {
    token: String,
}

/// Stores (or replaces) a personal access token, validated live against
/// `GET /user` before anything is written; saving activates PAT mode.
/// SECURITY: the token is never logged or echoed.
async fn set_pat(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(req): Json<SetPatRequest>,
) -> Result<Json<Value>, ApiError> {
    require(&state, &user, GithubAction::PatSave).await?;
    let token = req.token.trim();
    if token.is_empty() {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "pat_empty",
            "Provide a personal access token",
        ));
    }
    let ident = match github_app::fetch_pat_user(&state.config.github.api_base, token).await {
        github_app::PatProbe::Valid(ident) => ident,
        github_app::PatProbe::Invalid => {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "pat_invalid",
                "GitHub rejected the token — check it isn't expired or revoked",
            ))
        }
        github_app::PatProbe::Indeterminate(_) => {
            return Err(ApiError::new(
                StatusCode::BAD_GATEWAY,
                "github_unreachable",
                "Could not validate the token with GitHub; nothing was saved",
            ))
        }
    };
    let enc = crate::credentials::encrypt(&state.credential_key, token);
    db::save_github_pat(
        &state.pool,
        &enc,
        &ident.login,
        ident.user_id,
        Some(&user.id),
    )
    .await?;
    state.github_pat_reconcile.invalidate().await;
    events::emit(
        &state.events,
        SystemEvent::GithubPatUpdated {
            login: ident.login.clone(),
            by_user_id: user.id.clone(),
        },
    );
    Ok(Json(json!({ "ok": true, "login": ident.login })))
}

/// Forgets the stored token (local-only; revoke it on GitHub yourself).
/// Auth falls back to the App, if one is connected.
async fn delete_pat(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
) -> Result<Json<Value>, ApiError> {
    require(&state, &user, GithubAction::PatRemove).await?;
    if db::get_github_pat(&state.pool).await?.is_none() {
        return Err(ApiError::conflict(
            "no_pat",
            "No personal access token is stored",
        ));
    }
    db::clear_github_pat(&state.pool).await?;
    state.github_pat_reconcile.invalidate().await;
    events::emit(
        &state.events,
        SystemEvent::GithubPatCleared {
            by_user_id: user.id.clone(),
        },
    );
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct SetModeRequest {
    mode: String,
}

/// Picks which credential agents use: `"pat"` requires a stored token;
/// `"app"` always succeeds (deactivates the PAT).
async fn set_auth_mode(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(req): Json<SetModeRequest>,
) -> Result<Json<Value>, ApiError> {
    require(&state, &user, GithubAction::PatMode).await?;
    let active = match req.mode.as_str() {
        "pat" => true,
        "app" => false,
        _ => {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_mode",
                "mode must be \"app\" or \"pat\"",
            ))
        }
    };
    if active && db::get_github_pat(&state.pool).await?.is_none() {
        return Err(ApiError::conflict(
            "no_pat",
            "Store a personal access token before switching to PAT auth",
        ));
    }
    db::set_github_pat_active(&state.pool, active).await?;
    state.github_pat_reconcile.invalidate().await;
    events::emit(
        &state.events,
        SystemEvent::GithubAuthModeChanged {
            mode: req.mode.clone(),
            by_user_id: user.id.clone(),
        },
    );
    Ok(Json(json!({ "ok": true, "auth_mode": req.mode })))
}

#[derive(Serialize)]
struct RepoListResponse {
    repositories: Vec<RepoListItem>,
    /// False when every installed repository is in scope (`mode` is `all`).
    selection_active: bool,
    mode: RepoPoolMode,
    can: GithubCapabilities,
}

#[derive(Serialize)]
struct RepoListItem {
    id: i64,
    full_name: String,
    in_pool: bool,
}

/// The installation's repos, with this canvas's pool and agent grants
/// self-healed against them (a stale id makes GitHub reject the scoped-token
/// mint, stranding ALL agent access).
struct InstalledUniverse {
    installation_id: i64,
    universe: Vec<github_app::RepoInfo>,
    scope: db::RepoScope,
}

/// `unreachable_msg` is the per-endpoint text for a failed list.
async fn installed_universe(
    state: &AppState,
    unreachable_msg: &'static str,
) -> Result<InstalledUniverse, ApiError> {
    let creds = resolve_creds_or_error(state).await?;
    let inst = connected_installation(state).await?;
    let universe = github_app::list_installation_repositories(
        &creds,
        inst.installation_id,
        github_app::now_secs(),
    )
    .await
    .map_err(|e| {
        tracing::error!("Failed to list installation repositories: {}", e);
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "github_unreachable",
            unreachable_msg,
        )
    })?;
    let ids: Vec<i64> = universe.iter().map(|r| r.id).collect();
    let default_canvas = state.config.github.canvas_id == db::DEFAULT_CANVAS_ID;
    let scope = db::prune_repo_scope(&state.pool, inst.installation_id, default_canvas, &ids)
        .await?
        .ok_or_else(installation_changed)?;
    Ok(InstalledUniverse {
        installation_id: inst.installation_id,
        universe,
        scope,
    })
}

/// Another installation was connected while this request was in flight.
fn installation_changed() -> ApiError {
    ApiError::conflict(
        "github_installation_changed",
        "The GitHub installation changed; reload the repositories",
    )
}

async fn connected_installation(state: &AppState) -> Result<db::GithubInstallation, ApiError> {
    db::get_github_installation(&state.pool)
        .await?
        .ok_or_else(|| {
            ApiError::conflict(
                "github_not_connected",
                "No GitHub App installation is connected",
            )
        })
}

/// The pool write's response, or `installation_changed` when it lost a race.
fn pool_response(written: bool, mode: RepoPoolMode) -> Result<Json<Value>, ApiError> {
    if !written {
        return Err(installation_changed());
    }
    Ok(Json(json!({
        "ok": true,
        "selection_active": mode != RepoPoolMode::All,
        "mode": mode,
    })))
}

/// The installed repos, each flagged with whether this canvas's pool covers it.
async fn repositories(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
) -> Result<Json<RepoListResponse>, ApiError> {
    let InstalledUniverse {
        universe, scope, ..
    } = installed_universe(&state, "Could not list installed repositories").await?;
    let pool_ids: std::collections::HashSet<i64> = scope.repos.iter().map(|r| r.id).collect();
    let repositories = universe
        .into_iter()
        .map(|r| RepoListItem {
            in_pool: scope.mode == RepoPoolMode::All || pool_ids.contains(&r.id),
            id: r.id,
            full_name: r.full_name,
        })
        .collect();
    Ok(Json(RepoListResponse {
        repositories,
        selection_active: scope.mode != RepoPoolMode::All,
        mode: scope.mode,
        can: capabilities(&state.pool, &state.config.github.canvas_id, &user).await,
    }))
}

#[derive(Deserialize)]
struct SetPoolRequest {
    repo_ids: Vec<i64>,
}

/// Sets this canvas's repo pool. Ids must be a subset of the installation;
/// an empty list selects all of them.
async fn set_pool(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(req): Json<SetPoolRequest>,
) -> Result<Json<Value>, ApiError> {
    require(&state, &user, GithubAction::PoolEdit).await?;
    let InstalledUniverse {
        installation_id,
        universe,
        ..
    } = installed_universe(
        &state,
        "Could not validate repositories against the installation",
    )
    .await?;
    let mut by_id: std::collections::HashMap<i64, String> =
        universe.into_iter().map(|r| (r.id, r.full_name)).collect();
    let mut requested = req.repo_ids;
    requested.sort_unstable();
    requested.dedup();
    // A pool naming an uninstalled repo would mint a token GitHub refuses.
    let repos = requested
        .into_iter()
        .map(|id| {
            let full_name = by_id.remove(&id).ok_or_else(|| {
                ApiError::bad_request(
                    "repo_not_installed",
                    "A requested repository is not part of the App installation",
                )
            })?;
            Ok(db::GithubRepo { id, full_name })
        })
        .collect::<Result<Vec<_>, ApiError>>()?;
    // `All` is an explicit choice (an empty list): a list naming every
    // installed repository stays `Selected` and does not follow new ones.
    let mode = if repos.is_empty() {
        RepoPoolMode::All
    } else {
        RepoPoolMode::Selected
    };
    pool_response(
        db::set_repo_scope(&state.pool, installation_id, mode, &repos).await?,
        mode,
    )
}

/// This canvas's App tokens cover no repository beyond each agent's grants.
async fn clear_pool(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
) -> Result<Json<Value>, ApiError> {
    require(&state, &user, GithubAction::PoolEdit).await?;
    let inst = connected_installation(&state).await?;
    let none = RepoPoolMode::None;
    pool_response(
        db::set_repo_scope(&state.pool, inst.installation_id, none, &[]).await?,
        none,
    )
}

/// App credentials, with an unreadable key and no App as distinct errors
/// so the UI can guide the operator.
async fn resolve_creds_or_error(state: &AppState) -> Result<github_app::AppCreds, ApiError> {
    let cfg = &state.config.github;
    match github_app::resolve_app_credentials(&state.pool, cfg, &state.credential_key).await {
        Resolve::Resolved(c) => Ok(c),
        Resolve::Unreadable => Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "github_key_error",
            "The stored GitHub App key could not be read on this server",
        )),
        Resolve::NotProvisioned => Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "github_not_configured",
            "GitHub App is not configured on this server",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{html_escape, resolve_callback_url, resolve_post_auth_redirect};
    use crate::api::operator::request_origin_from_headers as derive_origin;
    use axum::extract::{Query, State};
    use axum::http::{header, HeaderMap, HeaderName, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum_extra::extract::cookie::{Cookie, SignedCookieJar};

    #[test]
    fn html_escape_covers_all_entities() {
        assert_eq!(
            html_escape("a&b<c>d\"e'f"),
            "a&amp;b&lt;c&gt;d&quot;e&#39;f"
        );
    }

    fn hm(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                v.parse().unwrap(),
            );
        }
        h
    }

    /// Attacker-settable Origin / forwarding headers never become the
    /// redirect authority; only the Host header does.
    #[test]
    fn only_the_host_header_sets_the_request_origin() {
        let forwarded = [
            ("x-forwarded-proto", "https"),
            ("x-saturn-external-proto", "https"),
            ("x-forwarded-host", "evil.example.com"),
            ("host", "saturn.example.com:8080"),
        ];
        let origin = [
            ("origin", "http://evil.example.com"),
            ("x-forwarded-host", "evil.example.com"),
            ("host", "localhost:8080"),
        ];
        for (headers, expected) in [
            (
                &[("host", "localhost:9000")][..],
                Some("http://localhost:9000"),
            ),
            (&forwarded[..], Some("http://saturn.example.com:8080")),
            (&origin[..], Some("http://localhost:8080")),
            (&[][..], None),
            (&[("host", "a/b")][..], None),
            (&[("host", "a b")][..], None),
            (&[("host", "user@evil.com")][..], None),
        ] {
            let derived = derive_origin(&hm(headers), false);
            assert_eq!(derived.as_deref(), expected, "{headers:?}");
        }
    }

    #[test]
    fn request_origin_wins_config_is_fallback() {
        let origin = derive_origin(&hm(&[("host", "localhost:8080")]), false);
        assert_eq!(
            resolve_post_auth_redirect(Some("https://saturn.example.com/"), origin.as_deref())
                .as_deref(),
            Some("http://localhost:8080/")
        );
        assert_eq!(
            resolve_callback_url(
                Some("http://localhost:9000/api/v1/auth/github/callback"),
                origin.as_deref(),
                "/api/v1"
            )
            .as_deref(),
            Some("http://localhost:8080/api/v1/auth/github/callback")
        );
        let none = derive_origin(&hm(&[]), false);
        assert_eq!(
            resolve_post_auth_redirect(Some("https://saturn.example.com/"), none.as_deref())
                .as_deref(),
            Some("https://saturn.example.com/")
        );
        assert_eq!(
            resolve_callback_url(
                Some("https://s.example/api/v1/auth/github/callback"),
                none.as_deref(),
                "/api/v1"
            )
            .as_deref(),
            Some("https://s.example/api/v1/auth/github/callback")
        );
        assert_eq!(resolve_callback_url(None, none.as_deref(), "/api/v1"), None);
        assert_eq!(
            resolve_callback_url(None, origin.as_deref(), "/c/work/api/v1").as_deref(),
            Some("http://localhost:8080/c/work/api/v1/auth/github/callback")
        );
    }

    async fn app_state(provisioned: bool) -> super::AppState {
        use std::sync::{atomic::AtomicUsize, Arc, Mutex, RwLock};
        let mut config = crate::config::Config::default();
        config.github.post_auth_redirect = Some("https://app.test/".into());
        if provisioned {
            config.github.app_id = Some("1".into());
            config.github.app_slug = Some("slug".into());
            config.github.private_key = Some("pem".into());
        }
        let tiers = config.resolve_tiers().unwrap();
        let pool = crate::test_support::pool().await;
        super::AppState {
            pool: pool.clone(),
            config: Arc::new(config),
            events: crate::events::EventBus::channel(8).0,
            interrupt_map: Default::default(),
            session_key: crate::config::derive_session_key(&"s".repeat(64)),
            credential_key: Arc::new(crate::credentials::CredentialKey::from_secret("k")),
            mcp: crate::mcp::McpSupervisor::new(pool, Default::default()),
            watcher: crate::watcher::WatcherRuntime::new(),
            demos: Default::default(),
            dispatcher_control: Arc::new(Mutex::new(Default::default())),
            dispatcher_cap: Arc::new(AtomicUsize::new(1)),
            provider_keys: Arc::new(RwLock::new(crate::provider_keys::ProviderKeys::empty())),
            tiers: Arc::new(RwLock::new(tiers)),
            models_overrides: Default::default(),
            model_context: Default::default(),
            model_context_write: Default::default(),
            discovered_models: Default::default(),
            last_heal: Default::default(),
            github_reconcile: crate::github_reconcile::ReconcileCache::new(),
            github_pat_reconcile: crate::github_reconcile::PatReconcileCache::new(),
            user_store: crate::user_store_sync::UserStoreSync::disabled(),
            codex_login: Default::default(),
        }
    }

    /// A jar holding a signed state cookie whose nonce is `n`.
    fn jar_with_state_cookie(state: &super::AppState) -> SignedCookieJar {
        let raw = serde_json::to_string(&super::StateCookie {
            nonce: "n".into(),
            uid: "u".into(),
            session: super::session_binding(&HeaderMap::new()),
        })
        .unwrap();
        let minted = SignedCookieJar::new(state.session_key.clone())
            .add(Cookie::new(super::STATE_COOKIE_NAME, raw))
            .into_response();
        let set_cookie = minted.headers()[header::SET_COOKIE].to_str().unwrap();
        let mut headers = HeaderMap::new();
        let pair = set_cookie.split(';').next().unwrap();
        headers.insert(header::COOKIE, pair.parse().unwrap());
        SignedCookieJar::from_headers(&headers, state.session_key.clone())
    }

    fn clears_state_cookie(resp: &Response) -> bool {
        resp.headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .any(|v| v.starts_with("saturn_github_oauth_state=;") && v.contains("Max-Age=0"))
    }

    async fn drive(state: &super::AppState, route: &str, query: &str) -> Response {
        let uri = format!("/{route}?{query}").parse().unwrap();
        let jar = jar_with_state_cookie(state);
        let state = State(state.clone());
        let headers = HeaderMap::new();
        if route == "app" {
            let query = Query::try_from_uri(&uri).unwrap();
            super::app_callback(state, jar, headers, query).await
        } else {
            let query = Query::try_from_uri(&uri).unwrap();
            super::callback(state, jar, headers, query).await
        }
    }

    #[tokio::test]
    async fn every_callback_redirect_clears_the_state_cookie() {
        let state = app_state(true).await;
        for (route, query, location) in [
            ("install", "error=denied", "code=install_denied"),
            ("install", "installation_id=5", "github_auth=pending"),
            ("install", "installation_id=5&state=x", "code=invalid_state"),
            ("app", "error=denied", "err=provision_denied"),
            ("app", "code=c", "err=invalid_state"),
        ] {
            let resp = drive(&state, route, query).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{route}?{query}");
            let target = resp.headers()[header::LOCATION].to_str().unwrap();
            assert!(target.contains(location), "{route}?{query}: {target}");
            assert!(clears_state_cookie(&resp), "{route}?{query}");
        }

        let unprovisioned = app_state(false).await;
        let resp = drive(&unprovisioned, "install", "installation_id=5&state=n").await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            !clears_state_cookie(&resp),
            "the JSON error keeps the cookie"
        );
    }
}
