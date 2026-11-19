//! GitHub App install flow: connects one App installation to the canvas.
//! Agents get scoped installation tokens (`GH_TOKEN`), not an OAuth App's
//! all-or-nothing token.
//!
//! 1. `GET /auth/github/start` issues a CSRF state cookie, 302s to install.
//! 2. GitHub redirects to `GET /auth/github/callback?installation_id=&state=`.
//! 3. Callback verifies state, fetches installation metadata, saves the row.

use super::{db_error, error_response, AppState};
use crate::api::auth::CurrentUser;
use crate::db;
use crate::events::{self, SystemEvent};
use crate::github_app;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite, SignedCookieJar};
use db::RepoPoolMode;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(super) mod authz;
use authz::{
    authorize_github, capabilities, require, Decision, GithubAction, GithubCapabilities,
    GithubScope,
};

/// CSRF state-cookie payload; binds the initiating session's `user.id` so
/// a callback in a different session is rejected (blocks an attacker
/// grafting their installation onto the victim's session). Signed (tamper-proof).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StateCookie {
    /// 128-bit random nonce; echoed via GitHub's `?state=` param.
    nonce: String,
    /// `user.id` of the session that initiated this OAuth flow.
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

/// Resolve the post-auth redirect base. The verified management origin WINS
/// when derivable — a stale config pin must never re-break an install whose real
/// origin is right there in the request. Config (`SATURN_GITHUB__POST_AUTH_
/// REDIRECT`) is the fallback for host-rewriting proxies / no-Host edges.
/// `None` only when neither is available — redirect helpers then use a
/// relative `/`, which the browser resolves against the current origin anyway.
fn resolve_post_auth_redirect(
    configured: Option<&str>,
    verified_origin: Option<&str>,
) -> Option<String> {
    verified_origin
        .map(|o| format!("{}/", o.trim_end_matches('/')))
        .or_else(|| configured.map(str::to_string))
}

/// Setup/install-callback URL for the App manifest: verified origin wins,
/// config (`SATURN_GITHUB__CALLBACK_URL`) is the fallback. Pinned into the
/// GitHub App at provision time only — origin moves need a re-provision.
fn resolve_callback_url(
    configured: Option<&str>,
    verified_origin: Option<&str>,
    api_base: &str,
) -> Option<String> {
    verified_origin
        .map(|o| format!("{}{api_base}/auth/github/callback", o.trim_end_matches('/')))
        .or_else(|| configured.map(str::to_string))
}

/// Routes that require a logged-in user. Gated by `require_auth` in `api::mod`.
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

/// Public routes. Callback may arrive with an invalid session cookie (DB
/// wiped/user deleted/expired); redirects `?github_auth=error&code=...` not 401.
pub fn public_routes() -> Router<AppState> {
    Router::new()
        .route("/auth/github/callback", get(callback))
        .route("/auth/github/app/callback", get(app_callback))
}

fn default_canvas(state: &AppState) -> bool {
    state.config.github.canvas_id == db::DEFAULT_CANVAS_ID
}

#[derive(Deserialize)]
struct AppNewQuery {
    /// Org login to create the App under; absent/empty = the user's own account.
    owner: Option<String>,
}

/// `GET /auth/github/app/new` — authed. Renders an auto-submitting form that
/// POSTs the manifest to GitHub (POST required, not 302). Gated to not-yet-provisioned.
async fn app_new(
    State(state): State<AppState>,
    CurrentUser(acting_user): CurrentUser,
    headers: HeaderMap,
    Query(q): Query<AppNewQuery>,
    jar: SignedCookieJar,
) -> Response {
    if let Err(refused) = require(&state, &acting_user, GithubAction::Install).await {
        return refused;
    }
    // Manifest URLs (app_url + setup/callback) follow the request origin;
    // provisioning from a browser always registers the origin it came in on.
    let mut cfg = state.config.github.clone();
    cfg.post_auth_redirect = resolve_post_auth_redirect(
        cfg.post_auth_redirect.as_deref(),
        super::operator::request_origin(&state, &headers).as_deref(),
    );
    cfg.callback_url = resolve_callback_url(
        cfg.callback_url.as_deref(),
        super::operator::request_origin(&state, &headers).as_deref(),
        &state.config.api.api_base(),
    );
    let cfg = &cfg;
    match github_app::resolve_app_credentials(&state.pool, cfg, &state.credential_key).await {
        github_app::Resolve::NotProvisioned => {}
        github_app::Resolve::Resolved(_) => {
            return error_response(
                StatusCode::CONFLICT,
                "github_already_provisioned",
                "A GitHub App is already configured on this server",
            )
        }
        github_app::Resolve::Unreadable => {
            return error_response(
                StatusCode::CONFLICT,
                "github_key_error",
                "A GitHub App registration exists but its key is unreadable",
            )
        }
    }

    let (Some(install_callback), Some(app_url)) = (
        cfg.callback_url.as_deref(),
        cfg.post_auth_redirect.as_deref(),
    ) else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "github_not_configured",
            "GitHub App URLs are not configured on this server",
        );
    };

    // Org login lands in a URL path + form; ASCII alnum+hyphen only (injection risk).
    let owner = match q.owner.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(org) if org.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') => Some(org),
        Some(_) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "bad_owner",
                "Invalid organization login",
            )
        }
        None => None,
    };

    let state_cookie = StateCookie {
        nonce: random_nonce(),
        uid: acting_user.id.clone(),
        session: session_binding(&headers),
    };
    let cookie_value = match serde_json::to_string(&state_cookie) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("Failed to serialize manifest state cookie: {}", e);
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Failed to mint state",
            );
        }
    };

    let manifest = github_app::build_app_manifest(install_callback, app_url);
    let target = match owner {
        Some(org) => format!(
            "{}/organizations/{}/settings/apps/new",
            cfg.github_base, org
        ),
        None => format!("{}/settings/apps/new", cfg.github_base),
    };
    let body = render_manifest_form(&target, &manifest.to_string(), &state_cookie.nonce);

    let cookie = Cookie::build((STATE_COOKIE_NAME, cookie_value))
        .http_only(true)
        .same_site(SameSite::Lax)
        .path("/")
        .build();
    (jar.add(cookie), Html(body)).into_response()
}

#[derive(Deserialize)]
struct AppCallbackQuery {
    /// Single-use manifest-conversion code (bearer secret); never logged or in a URL.
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    #[allow(dead_code)]
    error_description: Option<String>,
}

/// `GET /auth/github/app/callback` — public manifest redirect target.
/// Verifies CSRF nonce + session-uid binding, exchanges `code` for App
/// credentials (stored encrypted, never logged/reflected). Error param
/// is `err`, not `code` (avoids colliding with the install callback's param).
async fn app_callback(
    State(state): State<AppState>,
    jar: SignedCookieJar,
    headers: HeaderMap,
    Query(q): Query<AppCallbackQuery>,
) -> Response {
    // Config wins; else derive the redirect origin from the request so self-host
    // lands back on the same host:port instead of a hardcoded dev port.
    let mut cfg = state.config.github.clone();
    cfg.post_auth_redirect = resolve_post_auth_redirect(
        cfg.post_auth_redirect.as_deref(),
        super::operator::request_origin(&state, &headers).as_deref(),
    );
    let cfg = &cfg;
    let removal = Cookie::build((STATE_COOKIE_NAME, "")).path("/").build();

    // User declined; don't reflect attacker-controlled error_description in response.
    if q.error.is_some() {
        return app_callback_redirect(jar.remove(removal), cfg, "error", Some("provision_denied"));
    }

    // CSRF: nonce is required here (echoed, unlike the install Setup-URL);
    // uid binding blocks cross-session App grafting.
    let Some(state_param) = q.state else {
        return app_callback_redirect(jar.remove(removal), cfg, "error", Some("invalid_state"));
    };
    let Some(state_cookie_raw) = jar.get(STATE_COOKIE_NAME) else {
        return app_callback_redirect(jar.remove(removal), cfg, "error", Some("invalid_state"));
    };
    let state_cookie: StateCookie = match serde_json::from_str(state_cookie_raw.value()) {
        Ok(s) => s,
        Err(_) => {
            return app_callback_redirect(jar.remove(removal), cfg, "error", Some("invalid_state"))
        }
    };
    if state_cookie.nonce != state_param {
        return app_callback_redirect(jar.remove(removal), cfg, "error", Some("invalid_state"));
    }

    // Public route (no require_auth) — session resolved manually so a
    // failure redirects with an error code instead of the middleware's 401.
    let acting_user = match super::auth::session_user(&state, &headers).await {
        Ok(Some(u)) => u,
        Ok(None) => {
            return app_callback_redirect(jar.remove(removal), cfg, "error", Some("session_lost"))
        }
        Err(e) => {
            tracing::error!("GitHub app callback: session lookup failed: {}", e);
            return app_callback_redirect(jar.remove(removal), cfg, "error", Some("db_error"));
        }
    };
    if state_cookie.uid != acting_user.id || state_cookie.session != session_binding(&headers) {
        tracing::warn!("GitHub manifest state/session uid mismatch");
        return app_callback_redirect(jar.remove(removal), cfg, "error", Some("session_mismatch"));
    }
    let jar = jar.remove(removal);

    let Some(code) = q.code else {
        return app_callback_redirect(jar, cfg, "error", Some("missing_code"));
    };

    // Re-check provisioning after auth (race/double-submit); never overwrite existing App.
    if !matches!(
        github_app::resolve_app_credentials(&state.pool, cfg, &state.credential_key).await,
        github_app::Resolve::NotProvisioned
    ) {
        return app_callback_redirect(jar, cfg, "error", Some("already_provisioned"));
    }

    // Exchange server-side; error is status-only (no code/body), safe to log.
    let captured = match github_app::exchange_manifest_code(&cfg.api_base, &code).await {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("GitHub manifest conversion failed: {e}");
            return app_callback_redirect(jar, cfg, "error", Some("conversion_failed"));
        }
    };

    if let Err(e) = github_app::store_captured_app(
        &state.pool,
        &state.credential_key,
        &captured,
        "manifest",
        Some(&acting_user.id),
    )
    .await
    {
        tracing::error!("Failed to store provisioned GitHub App: {e}");
        return app_callback_redirect(jar, cfg, "error", Some("db_error"));
    }

    state.github_reconcile.invalidate().await;
    events::emit(
        &state.events,
        SystemEvent::GithubAppProvisioned {
            owner_login: captured.owner_login.clone(),
            by_user_id: acting_user.id.clone(),
        },
    );

    // Create ≠ install: the App reaches no repos yet, so chain into the
    // install flow rather than dropping the user; relative path survives a reverse proxy.
    let install_start = format!("{}/auth/github/start", state.config.api.api_base());
    (jar, Redirect::to(&install_start)).into_response()
}

/// Redirect after manifest flow; uses `err` not `code` (the secret conversion code here).
fn app_callback_redirect(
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
                u.query_pairs_mut().append_pair("err", l);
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
) -> Response {
    if let Err(refused) = require(&state, &acting_user, GithubAction::Install).await {
        return refused;
    }
    let cfg = &state.config.github;
    let creds =
        match github_app::resolve_app_credentials(&state.pool, cfg, &state.credential_key).await {
            github_app::Resolve::Resolved(c) => c,
            _ => {
                return error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "github_not_configured",
                    "GitHub App is not configured on this server",
                )
            }
        };

    let app_slug = creds.slug.as_str();
    let state_cookie = StateCookie {
        nonce: random_nonce(),
        uid: acting_user.id.clone(),
        session: session_binding(&headers),
    };
    let cookie_value = match serde_json::to_string(&state_cookie) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("Failed to serialize OAuth state cookie: {}", e);
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Failed to mint state",
            );
        }
    };

    // Install page has no redirect_uri; only the nonce roundtrips via URL —
    // uid stays cookie-side so it can't be forged from a crafted link.
    let install_url = match url::Url::parse_with_params(
        &format!("{}/apps/{}/installations/new", cfg.github_base, app_slug),
        &[("state", state_cookie.nonce.as_str())],
    ) {
        Ok(u) => u.to_string(),
        Err(e) => {
            tracing::error!("Failed to build GitHub install URL: {}", e);
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Failed to build install URL",
            );
        }
    };

    let cookie = Cookie::build((STATE_COOKIE_NAME, cookie_value))
        .http_only(true)
        .same_site(SameSite::Lax)
        .path("/")
        .build();

    (jar.add(cookie), Redirect::to(&install_url)).into_response()
}

#[derive(Deserialize)]
struct CallbackQuery {
    installation_id: Option<String>,
    #[allow(dead_code)]
    setup_action: Option<String>,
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
    // Redirect origin follows the request; config is the fallback.
    let mut cfg = state.config.github.clone();
    cfg.post_auth_redirect = resolve_post_auth_redirect(
        cfg.post_auth_redirect.as_deref(),
        super::operator::request_origin(&state, &headers).as_deref(),
    );
    let cfg = &cfg;

    // Missing creds → plain JSON error; every other path below redirects to
    // the visualizer with a toast instead.
    let creds =
        match github_app::resolve_app_credentials(&state.pool, cfg, &state.credential_key).await {
            github_app::Resolve::Resolved(c) => c,
            _ => {
                return error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "github_not_configured",
                    "GitHub App is not configured",
                )
            }
        };

    // State cookie is single-use; cleared on every exit path below.
    let removal = Cookie::build((STATE_COOKIE_NAME, "")).path("/").build();

    // User cancelled on GitHub's install screen.
    if let Some(err) = q.error {
        let desc = q.error_description.unwrap_or_default();
        tracing::warn!("GitHub App install denied: {} ({})", err, desc);
        return callback_redirect(jar.remove(removal), cfg, "error", Some("install_denied"));
    }

    let Some(installation_id_raw) = q.installation_id else {
        return callback_redirect(
            jar.remove(removal),
            cfg,
            "error",
            Some("missing_installation"),
        );
    };
    let Some(installation_id) = installation_id_raw.parse::<i64>().ok() else {
        return callback_redirect(jar.remove(removal), cfg, "error", Some("bad_installation"));
    };
    // Missing echoes complete through human-protected reconciliation, not here.
    let Some(state_param) = q.state else {
        return callback_redirect(jar.remove(removal), cfg, "pending", None);
    };

    // No state cookie = the install started on github.com, not here (the
    // Setup URL redirect). Not a CSRF failure — land neutrally and let
    // reconcile adopt the installation from GitHub's authenticated list.
    let Some(state_cookie_raw) = jar.get(STATE_COOKIE_NAME) else {
        return callback_redirect(jar.remove(removal), cfg, "pending", None);
    };
    let state_cookie: StateCookie = match serde_json::from_str(state_cookie_raw.value()) {
        Ok(s) => s,
        Err(e) => {
            // Old-format (bare nonce) cookies fail to parse; treated as invalid_state.
            tracing::warn!("GitHub state cookie failed to parse: {}", e);
            return callback_redirect(jar.remove(removal), cfg, "error", Some("invalid_state"));
        }
    };
    if state_cookie.nonce != state_param {
        return callback_redirect(jar.remove(removal), cfg, "error", Some("invalid_state"));
    }

    // Public route (no require_auth) — session resolved manually; any problem
    // redirects to the visualizer with code=session_lost instead of a 401.
    let acting_user = match super::auth::session_user(&state, &headers).await {
        Ok(Some(u)) => u,
        Ok(None) => {
            return callback_redirect(jar.remove(removal), cfg, "error", Some("session_lost"));
        }
        Err(e) => {
            tracing::error!("GitHub callback: session lookup failed: {}", e);
            return callback_redirect(jar.remove(removal), cfg, "error", Some("db_error"));
        }
    };

    // Completing session must match the initiating one — otherwise attacker
    // B could lure victim A into grafting B's installation onto the shared row.
    if state_cookie.uid != acting_user.id || state_cookie.session != session_binding(&headers) {
        tracing::warn!(
            "GitHub OAuth state/session uid mismatch (initiator={}, callback session={})",
            state_cookie.uid,
            acting_user.id
        );
        return callback_redirect(jar.remove(removal), cfg, "error", Some("session_mismatch"));
    }

    // All verified — clear the state cookie now so every remaining exit path removes it.
    let jar = jar.remove(removal);

    // The installation id comes from the query, so finishing GitHub's flow
    // proves nothing: whoever may not install must not write it either.
    let scope = GithubScope::of(&state);
    match authorize_github(&state, &acting_user, GithubAction::Install, scope).await {
        Ok(Decision::Allow) => {}
        Ok(Decision::Deny(reason)) => {
            return callback_redirect(jar, cfg, "error", Some(reason.code()));
        }
        Err(e) => {
            tracing::error!("GitHub callback: authorization failed: {}", e);
            return callback_redirect(jar, cfg, "error", Some("db_error"));
        }
    }

    // Authenticate as the App (JWT) and fetch the install account + {slug}[bot] identity.
    let now = github_app::now_secs();
    let meta = match github_app::fetch_installation(&creds, installation_id, now).await {
        Ok(m) => m,
        Err(e) => {
            tracing::error!("Failed to fetch GitHub installation: {}", e);
            return callback_redirect(jar, cfg, "error", Some("installation_fetch_failed"));
        }
    };

    let bot_login = format!("{}[bot]", meta.app_slug);
    let conn = match db::save_github_installation(
        &state.pool,
        installation_id,
        &meta.account_login,
        meta.account_type.as_deref(),
        &meta.app_slug,
        &bot_login,
        meta.bot_user_id,
        meta.repository_selection.as_deref(),
        Some(&acting_user.id),
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("Failed to save GitHub installation: {}", e);
            return callback_redirect(jar, cfg, "error", Some("db_error"));
        }
    };

    state.github_reconcile.invalidate().await;
    events::emit(
        &state.events,
        SystemEvent::GithubConnected {
            github_login: conn.account_login.clone(),
            by_user_id: Some(acting_user.id.clone()),
        },
    );

    callback_redirect(jar, cfg, "success", None)
}

/// Redirect to the visualizer with the auth outcome in query params (for a
/// toast): appends `?github_auth=success|error&code=<code>`, preserving existing params.
fn callback_redirect(
    jar: SignedCookieJar,
    cfg: &crate::config::GithubConfig,
    status: &str,
    error_code: Option<&str>,
) -> Response {
    let base = cfg.post_auth_redirect.as_deref().unwrap_or("/");
    let url = match url::Url::parse(base) {
        Ok(mut u) => {
            u.query_pairs_mut().append_pair("github_auth", status);
            if let Some(c) = error_code {
                u.query_pairs_mut().append_pair("code", c);
            }
            u.to_string()
        }
        Err(_) => base.to_string(),
    };
    (jar, Redirect::to(&url)).into_response()
}

#[derive(serde::Serialize)]
struct StatusResponse {
    /// Legacy alias for `provisioned` (older clients read this).
    configured: bool,
    /// True when App credentials resolve (DB registration or config).
    provisioned: bool,
    /// `"manifest"` | `"config"` — App provenance; set even in `key_error`
    /// state. None only if no registration row and no config App exist.
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    /// App owner; live from GitHub when reconcile succeeded, else last-known.
    #[serde(skip_serializing_if = "Option::is_none")]
    owner_login: Option<String>,
    /// True when a stored App's key won't decrypt (vs not-provisioned); operator must act.
    key_error: bool,
    /// GitHub answered 401/404 to the App probe: App deleted or key revoked
    /// there. State is preserved; the UI offers explicit cleanup.
    app_unreachable: bool,
    /// GitHub was unreachable this pass — fields are last-known DB state.
    stale: bool,
    connected: bool,
    /// The stored installation is suspended on GitHub (token mints will fail).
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
    /// `"all"` | `"selected"` — how the user scoped the App at install time.
    #[serde(skip_serializing_if = "Option::is_none")]
    repository_selection: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    connected_by: Option<ConnectedBy>,
    /// `"app"` | `"pat"` — which credential agents use right now.
    auth_mode: &'static str,
    /// A PAT is stored (whether or not it is the active mode).
    pat_configured: bool,
    /// Token owner's login; live when the active-PAT probe succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pat_login: Option<String>,
    /// GitHub answered a definitive 401 to the active-PAT probe.
    pat_invalid: bool,
    /// The stored PAT won't decrypt with this instance's credential key.
    pat_key_error: bool,
    /// GitHub was unreachable for the PAT probe — PAT fields are last-known.
    pat_stale: bool,
    /// What the caller may change.
    can: GithubCapabilities,
}

/// PAT half of the status: probes the active PAT (cached ~60s). The probe
/// may refresh the stored owner identity but never clears or deactivates.
struct PatStatus {
    auth_mode: &'static str,
    configured: bool,
    login: Option<String>,
    invalid: bool,
    key_error: bool,
    stale: bool,
}

async fn pat_status(state: &AppState, force: bool) -> PatStatus {
    let row = db::get_github_pat(&state.pool).await.ok().flatten();
    let Some(pat) = row else {
        return PatStatus {
            auth_mode: "app",
            configured: false,
            login: None,
            invalid: false,
            key_error: false,
            stale: false,
        };
    };
    let mut out = PatStatus {
        auth_mode: if pat.active { "pat" } else { "app" },
        configured: true,
        login: Some(pat.login.clone()),
        invalid: false,
        key_error: false,
        stale: false,
    };
    // Only the active credential is probed — an idle PAT burns no rate limit.
    if pat.active {
        match crate::credentials::decrypt(&state.credential_key, &pat.enc_token) {
            Ok(token) => {
                let snap = state
                    .github_pat_reconcile
                    .get(&state.pool, &state.config.github.api_base, &token, force)
                    .await;
                out.invalid = snap.invalid;
                out.stale = snap.stale;
                if let Some(login) = snap.login {
                    out.login = Some(login);
                }
            }
            Err(_) => out.key_error = true,
        }
    }
    out
}

#[derive(serde::Serialize)]
struct ConnectedBy {
    id: String,
    display_name: String,
}

#[derive(serde::Serialize)]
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
) -> Response {
    let cfg = &state.config.github;
    let force = q.refresh.as_deref() == Some("1");
    let resolve =
        github_app::resolve_app_credentials(&state.pool, cfg, &state.credential_key).await;
    let provisioned = matches!(resolve, github_app::Resolve::Resolved(_));
    let key_error = matches!(resolve, github_app::Resolve::Unreadable);

    // Converge local rows to GitHub before reading them; skipped without a
    // usable JWT (not provisioned / unreadable key).
    let snap = match &resolve {
        github_app::Resolve::Resolved(creds) => Some(
            state
                .github_reconcile
                .get(&state.pool, creds, &state.events, force)
                .await,
        ),
        _ => None,
    };
    let pat = pat_status(&state, force).await;

    // A stored registration reports its own `source` + owner; a
    // config-resolved App reports `"config"` with no owner.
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
    let app_unreachable = snap.as_ref().is_some_and(|s| s.app_unreachable);
    let stale = snap.as_ref().is_some_and(|s| s.stale);
    let suspended = snap.as_ref().is_some_and(|s| s.suspended);
    let candidates = snap
        .as_ref()
        .filter(|s| !s.candidates.is_empty())
        .map(|s| s.candidates.iter().map(CandidateItem::from).collect());
    let can = capabilities(&state, &user).await;

    match db::get_github_installation(&state.pool).await {
        Ok(None) => Json(StatusResponse {
            configured: provisioned,
            provisioned,
            source,
            owner_login,
            key_error,
            app_unreachable,
            stale,
            connected: false,
            suspended,
            candidates,
            account_login: None,
            bot_login: None,
            repository_selection: None,
            connected_by: None,
            auth_mode: pat.auth_mode,
            pat_configured: pat.configured,
            pat_login: pat.login,
            pat_invalid: pat.invalid,
            pat_key_error: pat.key_error,
            pat_stale: pat.stale,
            can,
        })
        .into_response(),
        Ok(Some(inst)) => {
            let connected_by = match &inst.connected_by_user_id {
                Some(uid) => match db::get_user(&state.pool, uid).await {
                    Ok(Some(u)) => Some(ConnectedBy {
                        id: u.id,
                        display_name: u.display_name,
                    }),
                    _ => None,
                },
                None => None,
            };
            Json(StatusResponse {
                configured: provisioned,
                provisioned,
                source,
                owner_login,
                key_error,
                app_unreachable,
                stale,
                connected: true,
                suspended,
                candidates,
                account_login: Some(inst.account_login.clone()),
                bot_login: Some(inst.bot_login.clone()),
                repository_selection: inst.repository_selection.clone(),
                connected_by,
                auth_mode: pat.auth_mode,
                pat_configured: pat.configured,
                pat_login: pat.login,
                pat_invalid: pat.invalid,
                pat_key_error: pat.key_error,
                pat_stale: pat.stale,
                can,
            })
            .into_response()
        }
        Err(e) => db_error(e),
    }
}

/// `POST /auth/github/disconnect` — uninstalls the App from its account ON
/// GITHUB (404 = already gone), then clears local state. GitHub-unreachable
/// → 502 with local state kept, so Saturn never silently diverges; a dead
/// App's exit is `/app/deprovision` instead (local-only by design).
async fn disconnect(State(state): State<AppState>, CurrentUser(user): CurrentUser) -> Response {
    if let Err(refused) = require(&state, &user, GithubAction::Disconnect).await {
        return refused;
    }
    let cfg = &state.config.github;
    let creds = match resolve_creds_or_error(&state, cfg).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let inst = match db::get_github_installation(&state.pool).await {
        Ok(Some(i)) => i,
        Ok(None) => {
            return error_response(
                StatusCode::CONFLICT,
                "github_not_connected",
                "No GitHub App installation is connected",
            )
        }
        Err(e) => return db_error(e),
    };

    if let Err(e) =
        github_app::delete_installation(&creds, inst.installation_id, github_app::now_secs()).await
    {
        tracing::error!("GitHub uninstall failed: {e}");
        return error_response(
            StatusCode::BAD_GATEWAY,
            "github_unreachable",
            "Could not uninstall the App on GitHub; nothing was changed",
        );
    }

    match db::clear_github_installation(&state.pool).await {
        Ok(()) => {
            state.github_reconcile.invalidate().await;
            events::emit(
                &state.events,
                SystemEvent::GithubDisconnected {
                    by_user_id: Some(user.id.clone()),
                },
            );
            Json(serde_json::json!({ "ok": true })).into_response()
        }
        Err(e) => db_error(e),
    }
}

#[derive(Deserialize)]
struct SelectInstallationRequest {
    installation_id: i64,
}

/// `POST /auth/github/installation` — connect one of the App's live
/// installations (the picker's submit). The id must be in GitHub's
/// authenticated list; the previous installation's pool/extras are dropped
/// first so stale repo ids can't poison scoped-token mints.
async fn select_installation(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(req): Json<SelectInstallationRequest>,
) -> Response {
    if let Err(refused) = require(&state, &user, GithubAction::SelectInstallation).await {
        return refused;
    }
    let cfg = &state.config.github;
    let creds = match resolve_creds_or_error(&state, cfg).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let now = github_app::now_secs();
    let live = match github_app::list_app_installations(&creds, now).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("Failed to list installations for select: {e}");
            return error_response(
                StatusCode::BAD_GATEWAY,
                "github_unreachable",
                "Could not validate the installation against GitHub",
            );
        }
    };
    if !live
        .iter()
        .any(|l| l.installation_id == req.installation_id)
    {
        return error_response(
            StatusCode::NOT_FOUND,
            "installation_not_found",
            "That installation does not exist for this App on GitHub",
        );
    }

    let meta = match github_app::fetch_installation(&creds, req.installation_id, now).await {
        Ok(m) => m,
        Err(e) => {
            tracing::error!("Failed to fetch installation for select: {e}");
            return error_response(
                StatusCode::BAD_GATEWAY,
                "installation_fetch_failed",
                "Could not fetch the installation from GitHub",
            );
        }
    };

    if let Err(e) = db::clear_github_installation(&state.pool).await {
        return db_error(e);
    }
    let bot_login = format!("{}[bot]", meta.app_slug);
    let conn = match db::save_github_installation(
        &state.pool,
        req.installation_id,
        &meta.account_login,
        meta.account_type.as_deref(),
        &meta.app_slug,
        &bot_login,
        meta.bot_user_id,
        meta.repository_selection.as_deref(),
        Some(&user.id),
    )
    .await
    {
        Ok(c) => c,
        Err(e) => return db_error(e),
    };

    state.github_reconcile.invalidate().await;
    events::emit(
        &state.events,
        SystemEvent::GithubConnected {
            github_login: conn.account_login.clone(),
            by_user_id: Some(user.id.clone()),
        },
    );
    Json(serde_json::json!({ "ok": true, "account_login": conn.account_login })).into_response()
}

/// `POST /auth/github/app/deprovision` — forgets the self-provisioned App
/// (drops registration + installation, back to NOT_PROVISIONED). Only
/// manifest-stored Apps qualify; does NOT delete the App on GitHub.
async fn app_deprovision(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
) -> Response {
    if let Err(refused) = require(&state, &user, GithubAction::ForgetApp).await {
        return refused;
    }
    match db::get_github_app(&state.pool).await {
        Ok(Some(_)) => {}
        Ok(None) => return error_response(
            StatusCode::CONFLICT,
            "no_manifest_app",
            "No self-provisioned GitHub App to forget (a config-provided App is operator-managed)",
        ),
        Err(e) => return db_error(e),
    }

    if let Err(e) = db::clear_github_app(&state.pool).await {
        return db_error(e);
    }
    // Installation belongs to the forgotten App; drop it too to avoid a dangling install.
    if let Err(e) = db::clear_github_installation(&state.pool).await {
        return db_error(e);
    }

    state.github_reconcile.invalidate().await;
    events::emit(
        &state.events,
        SystemEvent::GithubAppDeprovisioned {
            by_user_id: user.id.clone(),
        },
    );
    Json(serde_json::json!({ "ok": true })).into_response()
}

#[derive(Deserialize)]
struct SetPatRequest {
    token: String,
}

/// `PUT /auth/github/pat` — store (or replace) a personal access token.
/// Validated live against `GET /user` before anything is written; saving
/// activates PAT mode. SECURITY: the token is never logged or echoed.
async fn set_pat(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(req): Json<SetPatRequest>,
) -> Response {
    if let Err(refused) = require(&state, &user, GithubAction::PatSave).await {
        return refused;
    }
    let token = req.token.trim();
    if token.is_empty() {
        return error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "pat_empty",
            "Provide a personal access token",
        );
    }
    match github_app::fetch_pat_user(&state.config.github.api_base, token).await {
        github_app::PatProbe::Valid(ident) => {
            let enc = crate::credentials::encrypt(&state.credential_key, token);
            if let Err(e) = db::save_github_pat(
                &state.pool,
                &enc,
                &ident.login,
                ident.user_id,
                Some(&user.id),
            )
            .await
            {
                return db_error(e);
            }
            state.github_pat_reconcile.invalidate().await;
            events::emit(
                &state.events,
                SystemEvent::GithubPatUpdated {
                    login: ident.login.clone(),
                    by_user_id: user.id.clone(),
                },
            );
            Json(serde_json::json!({ "ok": true, "login": ident.login })).into_response()
        }
        github_app::PatProbe::Invalid => error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "pat_invalid",
            "GitHub rejected the token — check it isn't expired or revoked",
        ),
        github_app::PatProbe::Indeterminate(_) => error_response(
            StatusCode::BAD_GATEWAY,
            "github_unreachable",
            "Could not validate the token with GitHub; nothing was saved",
        ),
    }
}

/// `DELETE /auth/github/pat` — forget the stored token (local-only; revoke it
/// on GitHub yourself). Auth falls back to the App, if one is connected.
async fn delete_pat(State(state): State<AppState>, CurrentUser(user): CurrentUser) -> Response {
    if let Err(refused) = require(&state, &user, GithubAction::PatRemove).await {
        return refused;
    }
    match db::get_github_pat(&state.pool).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return error_response(
                StatusCode::CONFLICT,
                "no_pat",
                "No personal access token is stored",
            )
        }
        Err(e) => return db_error(e),
    }
    if let Err(e) = db::clear_github_pat(&state.pool).await {
        return db_error(e);
    }
    state.github_pat_reconcile.invalidate().await;
    events::emit(
        &state.events,
        SystemEvent::GithubPatCleared {
            by_user_id: user.id.clone(),
        },
    );
    Json(serde_json::json!({ "ok": true })).into_response()
}

#[derive(Deserialize)]
struct SetModeRequest {
    mode: String,
}

/// `POST /auth/github/mode` — pick which credential agents use. `"pat"`
/// requires a stored token; `"app"` always succeeds (deactivates the PAT).
async fn set_auth_mode(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(req): Json<SetModeRequest>,
) -> Response {
    if let Err(refused) = require(&state, &user, GithubAction::PatMode).await {
        return refused;
    }
    let active = match req.mode.as_str() {
        "pat" => true,
        "app" => false,
        _ => {
            return error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_mode",
                "mode must be \"app\" or \"pat\"",
            )
        }
    };
    if active {
        match db::get_github_pat(&state.pool).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                return error_response(
                    StatusCode::CONFLICT,
                    "no_pat",
                    "Store a personal access token before switching to PAT auth",
                )
            }
            Err(e) => return db_error(e),
        }
    }
    if let Err(e) = db::set_github_pat_active(&state.pool, active).await {
        return db_error(e);
    }
    state.github_pat_reconcile.invalidate().await;
    events::emit(
        &state.events,
        SystemEvent::GithubAuthModeChanged {
            mode: req.mode.clone(),
            by_user_id: user.id.clone(),
        },
    );
    Json(serde_json::json!({ "ok": true, "auth_mode": req.mode })).into_response()
}

#[derive(serde::Serialize)]
struct RepoListResponse {
    repositories: Vec<RepoListItem>,
    /// False when every installed repository is in scope (`mode` is `all`).
    selection_active: bool,
    mode: RepoPoolMode,
    /// What the caller may change.
    can: GithubCapabilities,
}

#[derive(serde::Serialize)]
struct RepoListItem {
    id: i64,
    full_name: String,
    in_pool: bool,
}

/// Shared install-universe preamble for the pool endpoints: resolves creds,
/// loads the installation, lists its repos, then self-heals this canvas's
/// pool and agent grants against that universe (a stale id makes GitHub
/// reject the scoped-token mint, stranding ALL agent access).
struct InstalledUniverse {
    installation_id: i64,
    universe: Vec<github_app::RepoInfo>,
    scope: db::RepoScope,
}

/// `unreachable_msg` is the operator-facing text for a failed list — it differs
/// per endpoint, so callers supply it.
async fn installed_universe(
    state: &AppState,
    unreachable_msg: &'static str,
) -> Result<InstalledUniverse, Response> {
    let cfg = &state.config.github;
    let creds = resolve_creds_or_error(state, cfg).await?;
    let inst = connected_installation(state).await?;

    let universe = match github_app::list_installation_repositories(
        &creds,
        inst.installation_id,
        github_app::now_secs(),
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("Failed to list installation repositories: {}", e);
            return Err(error_response(
                StatusCode::BAD_GATEWAY,
                "github_unreachable",
                unreachable_msg,
            ));
        }
    };

    let ids: Vec<i64> = universe.iter().map(|r| r.id).collect();
    let scope = db::prune_repo_scope(
        &state.pool,
        inst.installation_id,
        default_canvas(state),
        &ids,
    )
    .await
    .map_err(db_error)?
    .ok_or_else(installation_changed)?;
    Ok(InstalledUniverse {
        installation_id: inst.installation_id,
        universe,
        scope,
    })
}

/// Another installation was connected while this request was in flight.
fn installation_changed() -> Response {
    error_response(
        StatusCode::CONFLICT,
        "github_installation_changed",
        "The GitHub installation changed; reload the repositories",
    )
}

async fn connected_installation(state: &AppState) -> Result<db::GithubInstallation, Response> {
    match db::get_github_installation(&state.pool).await {
        Ok(Some(i)) => Ok(i),
        Ok(None) => Err(error_response(
            StatusCode::CONFLICT,
            "github_not_connected",
            "No GitHub App installation is connected",
        )),
        Err(e) => Err(db_error(e)),
    }
}

fn pool_response(mode: RepoPoolMode) -> Response {
    Json(serde_json::json!({
        "ok": true,
        "selection_active": mode != RepoPoolMode::All,
        "mode": mode,
    }))
    .into_response()
}

/// `GET /auth/github/repositories` — the universe of installed repos, each
/// flagged with whether this canvas's pool covers it.
async fn repositories(State(state): State<AppState>, CurrentUser(user): CurrentUser) -> Response {
    let InstalledUniverse {
        universe, scope, ..
    } = match installed_universe(&state, "Could not list installed repositories").await {
        Ok(u) => u,
        Err(resp) => return resp,
    };

    let pool_ids: std::collections::HashSet<i64> = scope.repos.iter().map(|r| r.id).collect();
    let repositories = universe
        .into_iter()
        .map(|r| RepoListItem {
            in_pool: scope.mode == RepoPoolMode::All || pool_ids.contains(&r.id),
            id: r.id,
            full_name: r.full_name,
        })
        .collect();

    Json(RepoListResponse {
        repositories,
        selection_active: scope.mode != RepoPoolMode::All,
        mode: scope.mode,
        can: capabilities(&state, &user).await,
    })
    .into_response()
}

#[derive(Deserialize)]
struct SetPoolRequest {
    repo_ids: Vec<i64>,
}

/// `PUT /auth/github/pool` — set this canvas's repo pool. Ids must be a
/// subset of the installation; none, or every one, selects all of them.
async fn set_pool(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(req): Json<SetPoolRequest>,
) -> Response {
    if let Err(refused) = require(&state, &user, GithubAction::PoolEdit).await {
        return refused;
    }
    let InstalledUniverse {
        installation_id,
        universe,
        ..
    } = match installed_universe(
        &state,
        "Could not validate repositories against the installation",
    )
    .await
    {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let by_id: std::collections::HashMap<i64, String> =
        universe.into_iter().map(|r| (r.id, r.full_name)).collect();

    let mut requested = req.repo_ids.clone();
    requested.sort_unstable();
    requested.dedup();

    // Reject ids not in the installation — a bad pool would mint a token GitHub refuses.
    let mut repos = Vec::with_capacity(requested.len());
    for id in &requested {
        match by_id.get(id) {
            Some(full_name) => repos.push(crate::db::GithubRepo {
                id: *id,
                full_name: full_name.clone(),
            }),
            None => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "repo_not_installed",
                    "A requested repository is not part of the App installation",
                )
            }
        }
    }
    // `All` is an explicit choice (an empty list): a list naming every
    // installed repository stays `Selected` and does not follow ones
    // installed later.
    let mode = if repos.is_empty() {
        RepoPoolMode::All
    } else {
        RepoPoolMode::Selected
    };

    match db::set_repo_scope(&state.pool, installation_id, mode, &repos).await {
        Ok(true) => pool_response(mode),
        Ok(false) => installation_changed(),
        Err(e) => db_error(e),
    }
}

/// `DELETE /auth/github/pool` — this canvas's App tokens cover no
/// repository beyond each agent's own grants.
async fn clear_pool(State(state): State<AppState>, CurrentUser(user): CurrentUser) -> Response {
    if let Err(refused) = require(&state, &user, GithubAction::PoolEdit).await {
        return refused;
    }
    let inst = match connected_installation(&state).await {
        Ok(i) => i,
        Err(resp) => return resp,
    };
    match db::set_repo_scope(&state.pool, inst.installation_id, RepoPoolMode::None, &[]).await {
        Ok(true) => pool_response(RepoPoolMode::None),
        Ok(false) => installation_changed(),
        Err(e) => db_error(e),
    }
}

/// Resolve App credentials, mapping non-resolved cases to distinct JSON
/// error codes (unreadable key vs. not provisioned) so the UI can guide the operator.
async fn resolve_creds_or_error(
    state: &AppState,
    cfg: &crate::config::GithubConfig,
) -> Result<github_app::AppCreds, Response> {
    match github_app::resolve_app_credentials(&state.pool, cfg, &state.credential_key).await {
        github_app::Resolve::Resolved(c) => Ok(c),
        github_app::Resolve::Unreadable => Err(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "github_key_error",
            "The stored GitHub App key could not be read on this server",
        )),
        github_app::Resolve::NotProvisioned => Err(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "github_not_configured",
            "GitHub App is not configured on this server",
        )),
    }
}

fn random_nonce() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let id = uuid::Uuid::new_v4();
    let mut h = Sha256::new();
    h.update(nanos.to_le_bytes());
    h.update(id.as_bytes());
    hex::encode(&h.finalize()[..16])
}

#[cfg(test)]
mod tests {
    use super::{html_escape, resolve_callback_url, resolve_post_auth_redirect};
    use crate::api::operator::request_origin_from_headers as derive_origin;
    use axum::http::{HeaderMap, HeaderName};

    #[test]
    fn html_escape_covers_all_entities() {
        // Ampersand must be escaped first so the others' entities aren't re-escaped.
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

    #[test]
    fn authority_from_host_default_http() {
        // bare Host, default http (self-host loopback with any --port).
        assert_eq!(
            derive_origin(&hm(&[("host", "localhost:9000")]), false).as_deref(),
            Some("http://localhost:9000")
        );
    }

    #[test]
    fn unverified_forwarding_headers_cannot_change_origin() {
        // Unproved client headers control neither host nor external protocol.
        assert_eq!(
            derive_origin(
                &hm(&[
                    ("x-forwarded-proto", "https"),
                    ("x-saturn-external-proto", "https"),
                    ("x-forwarded-host", "evil.example.com"),
                    ("host", "saturn.example.com:8080"),
                ]),
                false
            )
            .as_deref(),
            Some("http://saturn.example.com:8080")
        );
    }

    #[test]
    fn origin_and_forwarded_host_cannot_hijack() {
        // Regression: attacker-settable Origin / X-Forwarded-Host must NOT become
        // the redirect authority — only the unspoofable Host does.
        let h = hm(&[
            ("origin", "http://evil.example.com"),
            ("x-forwarded-host", "evil.example.com"),
            ("host", "localhost:8080"),
        ]);
        assert_eq!(
            derive_origin(&h, false).as_deref(),
            Some("http://localhost:8080")
        );
    }

    #[test]
    fn rejects_garbage_host_and_missing_headers() {
        assert_eq!(derive_origin(&hm(&[]), false), None);
        assert_eq!(derive_origin(&hm(&[("host", "a/b")]), false), None);
        assert_eq!(derive_origin(&hm(&[("host", "a b")]), false), None);
        assert_eq!(
            derive_origin(&hm(&[("host", "user@evil.com")]), false),
            None
        );
    }

    #[test]
    fn request_origin_wins_config_is_fallback() {
        // The real origin beats any pin — a stale config value must never
        // re-break an install whose true origin is in the request.
        let h = hm(&[("host", "localhost:8080")]);
        let origin = derive_origin(&h, false);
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
        // No derivable origin: the pin is the fallback.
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
}
