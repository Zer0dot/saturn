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
use axum_extra::extract::cookie::{Cookie, SameSite, SignedCookieJar};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// CSRF state-cookie payload; binds the initiating session's `user.id` so
/// a callback in a different session is rejected (blocks an attacker
/// grafting their installation onto the victim's session). Signed (tamper-proof).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StateCookie {
    /// 128-bit random nonce; echoed via GitHub's `?state=` param.
    nonce: String,
    /// `user.id` of the session that initiated this OAuth flow.
    uid: String,
}

const STATE_COOKIE_NAME: &str = "saturn_github_oauth_state";
/// Session cookie name (sync with `api::auth::COOKIE_NAME`); read directly
/// so callback failures redirect with an error code, not the auth middleware's raw JSON.
const SESSION_COOKIE_NAME: &str = "__Host-saturn_session";

/// Resolve the post-auth redirect base. A configured value wins (prod/Fly pins a
/// fixed domain via `SATURN_GITHUB__POST_AUTH_REDIRECT`); when unset (self-host
/// default) derive it from the request origin so the browser lands back on
/// whatever host:port it came in on. `None` only when neither is available — the
/// redirect helpers then fall back to a relative `/`, which the browser resolves
/// against the current origin anyway.
fn resolve_post_auth_redirect(configured: Option<&str>, headers: &HeaderMap) -> Option<String> {
    if let Some(c) = configured {
        return Some(c.to_string());
    }
    derive_origin(headers).map(|o| format!("{}/", o.trim_end_matches('/')))
}

/// Scheme+host of the incoming request. Authority comes from the `Host` header
/// ONLY — a client cannot make a browser send a `Host` for an origin it isn't
/// on, so this can't be spoofed cross-origin into an open redirect. `Origin` and
/// `X-Forwarded-Host` are deliberately ignored (attacker-settable). Scheme comes
/// from `X-Forwarded-Proto` (TLS-terminating proxy); spoofing it only toggles
/// http/https on the SAME host — no hijack. Host-rewriting proxies pin the
/// config value instead. Fly-replay preserves the public Host, so prod is fine.
fn derive_origin(headers: &HeaderMap) -> Option<String> {
    let hv = |k: &str| headers.get(k).and_then(|v| v.to_str().ok());
    let host = hv("host")?;
    // Bare host[:port] only (allow IPv6 brackets); rejects userinfo `@`, path,
    // whitespace, and any smuggled scheme.
    let ok = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']');
    if host.is_empty() || !host.bytes().all(ok) {
        return None;
    }
    let scheme = if hv("x-forwarded-proto")
        .and_then(|s| s.split(',').next())
        .map(str::trim)
        == Some("https")
    {
        "https"
    } else {
        "http"
    };
    Some(format!("{scheme}://{host}"))
}

/// Routes that require a logged-in user. Gated by `require_auth` in `api::mod`.
pub fn authed_routes() -> Router<AppState> {
    Router::new()
        .route("/auth/github/start", get(start))
        .route("/auth/github/status", get(status))
        .route("/auth/github/disconnect", post(disconnect))
        .route("/auth/github/repositories", get(repositories))
        .route("/auth/github/pool", put(set_pool))
        .route("/auth/github/app/new", get(app_new))
        .route("/auth/github/app/deprovision", post(app_deprovision))
}

/// Public routes. Callback may arrive with an invalid session cookie (DB
/// wiped/user deleted/expired); redirects `?github_auth=error&code=...` not 401.
pub fn public_routes() -> Router<AppState> {
    Router::new()
        .route("/auth/github/callback", get(callback))
        .route("/auth/github/app/callback", get(app_callback))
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
    // The manifest's app_url comes from post_auth_redirect; derive it from the
    // request origin when unset so provisioning works without a pinned dev port.
    let mut cfg = state.config.github.clone();
    cfg.post_auth_redirect =
        resolve_post_auth_redirect(cfg.post_auth_redirect.as_deref(), &headers);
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
    cfg.post_auth_redirect =
        resolve_post_auth_redirect(cfg.post_auth_redirect.as_deref(), &headers);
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

    let acting_user = match jar.get(SESSION_COOKIE_NAME) {
        // Cookie value is `<identity>:<nonce>`; the user row keys on identity.
        Some(c) => match super::auth::split_session_value(c.value()) {
            None => {
                return app_callback_redirect(
                    jar.remove(removal),
                    cfg,
                    "error",
                    Some("session_lost"),
                )
            }
            Some((id, _)) => match db::get_user(&state.pool, id).await {
                Ok(Some(u)) => u,
                Ok(None) => {
                    return app_callback_redirect(
                        jar.remove(removal),
                        cfg,
                        "error",
                        Some("session_lost"),
                    )
                }
                Err(e) => {
                    tracing::error!("GitHub app callback: session lookup failed: {}", e);
                    return app_callback_redirect(
                        jar.remove(removal),
                        cfg,
                        "error",
                        Some("db_error"),
                    );
                }
            },
        },
        None => {
            return app_callback_redirect(jar.remove(removal), cfg, "error", Some("session_lost"))
        }
    };
    if state_cookie.uid != acting_user.id {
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

    events::emit(
        &state.events,
        SystemEvent::GithubAppProvisioned {
            owner_login: captured.owner_login.clone(),
            by_user_id: acting_user.id.clone(),
        },
    );

    // Create ≠ install: the App reaches no repos yet, so chain into the
    // install flow rather than dropping the user; relative path survives a reverse proxy.
    (jar, Redirect::to(INSTALL_START_PATH)).into_response()
}

/// Install-flow entry path (relative) — chains create → install in one hop.
const INSTALL_START_PATH: &str = "/api/v1/auth/github/start";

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
    jar: SignedCookieJar,
) -> Response {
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
    if !cfg.url_configured() {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "github_not_configured",
            "GitHub App is not configured on this server",
        );
    }

    let app_slug = creds.slug.as_str();
    let state_cookie = StateCookie {
        nonce: random_nonce(),
        uid: acting_user.id.clone(),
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
    // Config wins; else derive the redirect origin from the request (self-host).
    let mut cfg = state.config.github.clone();
    cfg.post_auth_redirect =
        resolve_post_auth_redirect(cfg.post_auth_redirect.as_deref(), &headers);
    let cfg = &cfg;

    // Missing creds/callback_url → plain JSON error; every other path below
    // redirects to the visualizer with a toast instead.
    let creds =
        match github_app::resolve_app_credentials(&state.pool, cfg, &state.credential_key).await {
            github_app::Resolve::Resolved(c) if cfg.url_configured() => c,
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
    // GitHub doesn't reliably echo `state` on a fresh install, so the nonce
    // check is best-effort; signed cookie + session-uid binding stay required.
    let state_param = q.state;

    let Some(state_cookie_raw) = jar.get(STATE_COOKIE_NAME) else {
        return callback_redirect(jar.remove(removal), cfg, "error", Some("invalid_state"));
    };
    let state_cookie: StateCookie = match serde_json::from_str(state_cookie_raw.value()) {
        Ok(s) => s,
        Err(e) => {
            // Old-format (bare nonce) cookies fail to parse; treated as invalid_state.
            tracing::warn!("GitHub state cookie failed to parse: {}", e);
            return callback_redirect(jar.remove(removal), cfg, "error", Some("invalid_state"));
        }
    };
    if let Some(ref param) = state_param {
        if state_cookie.nonce != *param {
            tracing::warn!("GitHub state nonce mismatch (possible CSRF attempt)");
            return callback_redirect(jar.remove(removal), cfg, "error", Some("invalid_state"));
        }
    }

    // Public route (no require_auth) — session resolved manually; any problem
    // redirects to the visualizer with code=session_lost instead of a 401.
    let acting_user = match jar.get(SESSION_COOKIE_NAME) {
        // Cookie value is `<identity>:<nonce>`; the user row keys on identity.
        Some(c) => match super::auth::split_session_value(c.value()) {
            None => {
                return callback_redirect(jar.remove(removal), cfg, "error", Some("session_lost"));
            }
            Some((id, _)) => match db::get_user(&state.pool, id).await {
                Ok(Some(u)) => u,
                Ok(None) => {
                    tracing::warn!(
                        "GitHub callback: session cookie present but user row missing (DB wiped?)"
                    );
                    return callback_redirect(
                        jar.remove(removal),
                        cfg,
                        "error",
                        Some("session_lost"),
                    );
                }
                Err(e) => {
                    tracing::error!("GitHub callback: session lookup failed: {}", e);
                    return callback_redirect(jar.remove(removal), cfg, "error", Some("db_error"));
                }
            },
        },
        None => {
            return callback_redirect(jar.remove(removal), cfg, "error", Some("session_lost"));
        }
    };

    // Completing session must match the initiating one — otherwise attacker
    // B could lure victim A into grafting B's installation onto the shared row.
    if state_cookie.uid != acting_user.id {
        tracing::warn!(
            "GitHub OAuth state/session uid mismatch (initiator={}, callback session={})",
            state_cookie.uid,
            acting_user.id
        );
        return callback_redirect(jar.remove(removal), cfg, "error", Some("session_mismatch"));
    }

    // All verified — clear the state cookie now so every remaining exit path removes it.
    let jar = jar.remove(removal);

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

    events::emit(
        &state.events,
        SystemEvent::GithubConnected {
            github_login: conn.account_login.clone(),
            by_user_id: acting_user.id.clone(),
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
    /// True when install can run: redirect URLs set AND App identity resolves.
    configured: bool,
    /// True when App credentials resolve, regardless of redirect-URL config.
    provisioned: bool,
    /// True when callback_url + post_auth_redirect are set; separates "no URLs" from
    /// "URLs set, no App yet" (`configured` = this AND `provisioned`).
    url_configured: bool,
    /// `"manifest"` | `"config"` — App provenance; set even in `key_error`
    /// state. None only if no registration row and no config App exist.
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    /// App owner from github_app row (manifest flow); None for config/unprovisioned Apps.
    #[serde(skip_serializing_if = "Option::is_none")]
    owner_login: Option<String>,
    /// True when a stored App's key won't decrypt (vs not-provisioned); operator must act.
    key_error: bool,
    connected: bool,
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
}

#[derive(serde::Serialize)]
struct ConnectedBy {
    id: String,
    display_name: String,
}

async fn status(State(state): State<AppState>, CurrentUser(_): CurrentUser) -> Response {
    let cfg = &state.config.github;
    let resolve =
        github_app::resolve_app_credentials(&state.pool, cfg, &state.credential_key).await;
    let provisioned = matches!(resolve, github_app::Resolve::Resolved(_));
    let key_error = matches!(resolve, github_app::Resolve::Unreadable);
    let url_configured = cfg.url_configured();
    let configured = url_configured && provisioned;

    // A stored registration reports its own `source` + owner; a
    // config-resolved App reports `"config"` with no owner.
    let app_row = db::get_github_app(&state.pool).await.ok().flatten();
    let source = match &app_row {
        Some(a) => a.source.clone(),
        None if provisioned => Some("config".to_string()),
        None => None,
    };
    let owner_login = app_row.and_then(|a| a.owner_login);

    match db::get_github_installation(&state.pool).await {
        Ok(None) => Json(StatusResponse {
            configured,
            provisioned,
            url_configured,
            source,
            owner_login,
            key_error,
            connected: false,
            account_login: None,
            bot_login: None,
            repository_selection: None,
            connected_by: None,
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
                configured,
                provisioned,
                url_configured,
                source,
                owner_login,
                key_error,
                connected: true,
                account_login: Some(inst.account_login.clone()),
                bot_login: Some(inst.bot_login.clone()),
                repository_selection: inst.repository_selection.clone(),
                connected_by,
            })
            .into_response()
        }
        Err(e) => db_error(e),
    }
}

async fn disconnect(State(state): State<AppState>, CurrentUser(user): CurrentUser) -> Response {
    match db::clear_github_installation(&state.pool).await {
        Ok(()) => {
            events::emit(
                &state.events,
                SystemEvent::GithubDisconnected {
                    by_user_id: user.id.clone(),
                },
            );
            Json(serde_json::json!({ "ok": true })).into_response()
        }
        Err(e) => db_error(e),
    }
}

/// `POST /auth/github/app/deprovision` — forgets the self-provisioned App
/// (drops registration + installation, back to NOT_PROVISIONED). Only
/// manifest-stored Apps qualify; does NOT delete the App on GitHub.
async fn app_deprovision(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
) -> Response {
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

    events::emit(
        &state.events,
        SystemEvent::GithubAppDeprovisioned {
            by_user_id: user.id.clone(),
        },
    );
    Json(serde_json::json!({ "ok": true })).into_response()
}

#[derive(serde::Serialize)]
struct RepoListResponse {
    repositories: Vec<RepoListItem>,
    /// True when a pool restriction is active; false means every repo is in scope.
    selection_active: bool,
}

#[derive(serde::Serialize)]
struct RepoListItem {
    id: i64,
    full_name: String,
    in_pool: bool,
}

/// `GET /auth/github/repositories` — the universe of installed repos, each
/// flagged with whether it's in the active canvas pool.
async fn repositories(State(state): State<AppState>, CurrentUser(_): CurrentUser) -> Response {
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
            return error_response(
                StatusCode::BAD_GATEWAY,
                "github_unreachable",
                "Could not list installed repositories",
            );
        }
    };

    let pool = match db::get_repo_pool(&state.pool).await {
        Ok(p) => p,
        Err(e) => return db_error(e),
    };

    // Self-heal: drop pool entries no longer in the installation — a stale
    // id makes GitHub reject the scoped-token mint, stranding ALL agent access.
    let universe_ids: std::collections::HashSet<i64> = universe.iter().map(|r| r.id).collect();
    let pruned: Vec<_> = pool
        .iter()
        .filter(|r| universe_ids.contains(&r.id))
        .cloned()
        .collect();
    if pruned.len() != pool.len() {
        if let Err(e) = db::set_repo_pool(&state.pool, &pruned).await {
            return db_error(e);
        }
    }
    // Same self-heal for per-agent extras — a stale one strands access at mint time.
    let universe_vec: Vec<i64> = universe_ids.iter().copied().collect();
    if let Err(e) = db::prune_agent_extras_to_universe(&state.pool, &universe_vec).await {
        return db_error(e);
    }

    let pool_ids: std::collections::HashSet<i64> = pruned.iter().map(|r| r.id).collect();
    let selection_active = !pool_ids.is_empty();

    let repositories = universe
        .into_iter()
        .map(|r| RepoListItem {
            // With no active restriction every repo is effectively in scope.
            in_pool: !selection_active || pool_ids.contains(&r.id),
            id: r.id,
            full_name: r.full_name,
        })
        .collect();

    Json(RepoListResponse {
        repositories,
        selection_active,
    })
    .into_response()
}

#[derive(Deserialize)]
struct SetPoolRequest {
    repo_ids: Vec<i64>,
}

/// `PUT /auth/github/pool` — set the canvas repo pool. Ids must be a subset
/// of the installation; selecting all normalizes to an empty pool (inherit all).
async fn set_pool(
    State(state): State<AppState>,
    CurrentUser(_): CurrentUser,
    Json(req): Json<SetPoolRequest>,
) -> Response {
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
            return error_response(
                StatusCode::BAD_GATEWAY,
                "github_unreachable",
                "Could not validate repositories against the installation",
            );
        }
    };
    let by_id: std::collections::HashMap<i64, String> =
        universe.into_iter().map(|r| (r.id, r.full_name)).collect();

    // Dedup ids so duplicates can't defeat the "all selected" normalization below.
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
    // Normalize "everything selected" to empty pool → mints an unscoped token.
    let store = if !repos.is_empty() && repos.len() == by_id.len() {
        Vec::new()
    } else {
        repos
    };

    if let Err(e) = db::set_repo_pool(&state.pool, &store).await {
        return db_error(e);
    }
    Json(serde_json::json!({ "ok": true, "selection_active": !store.is_empty() })).into_response()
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
    use super::{derive_origin, html_escape, resolve_post_auth_redirect};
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
            derive_origin(&hm(&[("host", "localhost:9000")])).as_deref(),
            Some("http://localhost:9000")
        );
    }

    #[test]
    fn xforwarded_proto_sets_scheme_but_host_ignored() {
        // Scheme honors X-Forwarded-Proto (TLS proxy); authority stays the real
        // Host, never X-Forwarded-Host — spoofing scheme can't change the host.
        assert_eq!(
            derive_origin(&hm(&[
                ("x-forwarded-proto", "https"),
                ("x-forwarded-host", "evil.example.com"),
                ("host", "saturn.example.com:8080"),
            ]))
            .as_deref(),
            Some("https://saturn.example.com:8080")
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
        assert_eq!(derive_origin(&h).as_deref(), Some("http://localhost:8080"));
    }

    #[test]
    fn rejects_garbage_host_and_missing_headers() {
        assert_eq!(derive_origin(&hm(&[])), None);
        assert_eq!(derive_origin(&hm(&[("host", "a/b")])), None);
        assert_eq!(derive_origin(&hm(&[("host", "a b")])), None);
        assert_eq!(derive_origin(&hm(&[("host", "user@evil.com")])), None);
    }

    #[test]
    fn configured_value_wins_over_request_origin() {
        // prod: the pinned domain is used verbatim even when a Host header exists.
        let h = hm(&[("host", "localhost:8080")]);
        assert_eq!(
            resolve_post_auth_redirect(Some("https://saturn.example.com/"), &h).as_deref(),
            Some("https://saturn.example.com/")
        );
        // self-host: unset config derives origin + a trailing slash root.
        assert_eq!(
            resolve_post_auth_redirect(None, &h).as_deref(),
            Some("http://localhost:8080/")
        );
    }
}
