//! GitHub App install flow.
//!
//! A user-initiated redirect flow that connects a single GitHub App
//! installation to this Saturn canvas. Agents receive installation access
//! tokens minted scoped to the installed repositories (injected as `GH_TOKEN`
//! into the bash tool's environment) — not an OAuth App's all-or-nothing token.
//!
//! Flow:
//! 1. `GET /auth/github/start` issues a CSRF state cookie and 302s to the App's
//!    install page (`/apps/<slug>/installations/new`).
//! 2. GitHub redirects the user back to the Setup URL
//!    `GET /auth/github/callback?installation_id=&setup_action=&state=`.
//! 3. Callback verifies state, fetches installation metadata (authenticated as
//!    the App), saves the installation row, and 302s to the configured
//!    post-auth redirect (typically the visualizer root).

use super::{db_error, error_response, AppState};
use crate::api::auth::CurrentUser;
use crate::db;
use crate::events::{self, SystemEvent};
use crate::github_app;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_extra::extract::cookie::{Cookie, SameSite, SignedCookieJar};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// CSRF state-cookie payload. The state is no longer a bare nonce — it carries
/// the initiating session's `user.id` so a callback delivered into a *different*
/// session is rejected. Without this binding, attacker B could mint a state,
/// lure victim A into hitting the callback URL with B's `code`, and graft B's
/// GitHub token onto the singleton `github_connection` row that every agent on
/// the canvas reads. Signed by `SignedCookieJar` so the JSON can't be tampered
/// with after we mint it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StateCookie {
    /// 128-bit random nonce — kept for parity with the `?state=` parameter
    /// returned by GitHub (which only carries this half).
    nonce: String,
    /// `user.id` of the session that initiated this OAuth flow.
    uid: String,
}

const STATE_COOKIE_NAME: &str = "saturn_github_oauth_state";
/// Session cookie name — kept in sync with `api::auth::COOKIE_NAME`. We read it
/// directly in the callback handler instead of going through the `CurrentUser`
/// extractor so callback failures (stale session / user-not-found) can redirect
/// to the visualizer with a proper error code instead of blowing up with raw
/// JSON from the auth middleware.
const SESSION_COOKIE_NAME: &str = "saturn_session";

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

/// Public routes. The OAuth callback lives here because the browser following
/// GitHub's 302 may arrive with an invalid session cookie (the DB was wiped,
/// the user was deleted, the session expired). The handler reads the session
/// cookie itself and redirects to `post_auth_redirect?github_auth=error&code=...`
/// on any failure — far better UX than the auth middleware's raw 401 JSON.
pub fn public_routes() -> Router<AppState> {
    Router::new()
        .route("/auth/github/callback", get(callback))
        .route("/auth/github/app/callback", get(app_callback))
}

// =============================================================================
// Manifest provisioning: create the App from a server-built manifest
// =============================================================================

#[derive(Deserialize)]
struct AppNewQuery {
    /// Org login to create the App under; absent/empty = the user's own account.
    owner: Option<String>,
}

/// `GET /auth/github/app/new` — authed. Returns an auto-submitting HTML form
/// that POSTs a server-built manifest (+ CSRF state) to GitHub's App-create
/// page. GitHub can't accept the manifest via a 302 (it must be a POST body), so
/// this one step is a rendered form rather than a redirect. Gated to the
/// not-yet-provisioned state — re-provisioning an existing App is a separate,
/// warned flow.
async fn app_new(
    State(state): State<AppState>,
    CurrentUser(acting_user): CurrentUser,
    Query(q): Query<AppNewQuery>,
    jar: SignedCookieJar,
) -> Response {
    let cfg = &state.config.github;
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

    // Validate the org login (it lands in a URL path AND the rendered form):
    // GitHub logins are ASCII alphanumeric + hyphen, so anything else is a
    // path/HTML-injection attempt — reject rather than escape-and-hope.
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
    /// Single-use manifest-conversion code. A bearer secret — exchanged
    /// server-side, never logged, never threaded into any outbound URL.
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    #[allow(dead_code)]
    error_description: Option<String>,
}

/// `GET /auth/github/app/callback` — public. GitHub's manifest redirect target.
/// Verifies the CSRF state nonce (reliably echoed here) + session-uid binding,
/// exchanges the `code` for the App credentials server-side, and stores them
/// encrypted. On success it redirects straight into the install flow (the App
/// is created but reaches no repos yet); on failure it redirects back to the
/// app with an `err` param. The conversion `code` and the conversions response
/// (which carries the private key) are never logged and never reflected into the
/// outbound redirect — the error param is `err`, distinct from the install
/// callback's `code` param.
async fn app_callback(
    State(state): State<AppState>,
    jar: SignedCookieJar,
    Query(q): Query<AppCallbackQuery>,
) -> Response {
    let cfg = &state.config.github;
    if cfg.post_auth_redirect.is_none() {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "github_not_configured",
            "GitHub App is not configured",
        );
    }
    let removal = Cookie::build((STATE_COOKIE_NAME, "")).path("/").build();

    // User declined on GitHub's create screen. Don't reflect error_description
    // (it can echo attacker-controlled text) — emit a generic label.
    if q.error.is_some() {
        return app_callback_redirect(jar.remove(removal), cfg, "error", Some("provision_denied"));
    }

    // CSRF: the nonce is reliably echoed by the manifest flow, so it's required
    // here (unlike the install Setup-URL). Session-uid binding blocks a
    // cross-session graft of someone else's freshly-created App.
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
        Some(c) => match db::get_user(&state.pool, c.value()).await {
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
                return app_callback_redirect(jar.remove(removal), cfg, "error", Some("db_error"));
            }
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

    // Re-check provisioning AFTER auth (double-submit / race): never overwrite an
    // already-provisioned App.
    if !matches!(
        github_app::resolve_app_credentials(&state.pool, cfg, &state.credential_key).await,
        github_app::Resolve::NotProvisioned
    ) {
        return app_callback_redirect(jar, cfg, "error", Some("already_provisioned"));
    }

    // Exchange server-side. The error is status-only by construction (carries no
    // code/body), so it's safe to log.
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

    // Create ≠ install: the App now exists but reaches no repositories yet.
    // Chain straight into the install flow (which resolves the just-stored App
    // and 302s to GitHub's install page) rather than dropping the user back on
    // the canvas. Relative path so it resolves against the same origin behind
    // any reverse proxy. The browser carries the session cookie, so the authed
    // `start` handler runs normally.
    (jar, Redirect::to(INSTALL_START_PATH)).into_response()
}

/// Install-flow entry path (relative). The manifest callback redirects here on
/// success to continue create → install in one hop.
const INSTALL_START_PATH: &str = "/api/v1/auth/github/start";

/// Redirect back to the visualizer after the manifest flow. Mirrors
/// [`callback_redirect`] but the error label rides an `err` param — NOT `code`,
/// which in this flow is the secret conversions code and must never appear in an
/// outbound URL.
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

/// Render the auto-submitting manifest form. All three interpolated values are
/// HTML-attribute-escaped; `action` is additionally constrained upstream
/// (validated org login + server-controlled base).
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

/// Minimal HTML-attribute escaping (ampersand first). Used for the manifest form.
fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

// =============================================================================
// Start: issue state cookie, 302 to GitHub authorize URL
// =============================================================================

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

    // The App install page redirects back to the App's configured Setup URL
    // (our callback) on completion — no `redirect_uri` param here. Only the
    // nonce half goes through the URL roundtrip; the `uid` half stays
    // cookie-side so GitHub never sees it and it can't be forged from a
    // crafted callback link.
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

// =============================================================================
// Callback: verify state, exchange code, fetch user, save
// =============================================================================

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
    Query(q): Query<CallbackQuery>,
) -> Response {
    let cfg = &state.config.github;

    // If the server has no `post_auth_redirect` URL we can't redirect anywhere,
    // and without resolvable App credentials we can't fetch the installation —
    // either way fall back to a plain JSON error. In a properly-configured
    // deployment every other error path below redirects the user back to the
    // visualizer so they see a proper toast instead of raw JSON.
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

    // Helper closure to clear the state cookie (single-use) and return a
    // redirect back to the visualizer. Used from every exit path below so
    // the state cookie is always cleared on the way out, regardless of
    // whether the flow succeeded or failed.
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
    // GitHub does not reliably echo a custom `state` nonce back to the App's
    // Setup URL on a fresh install (only the OAuth/manifest flows guarantee
    // it). So the query nonce is best-effort — verified when present — but the
    // signed state cookie and its session-uid binding (below) are always
    // required. The uid binding, not the nonce, is what actually blocks a
    // cross-session installation graft.
    let state_param = q.state;

    let Some(state_cookie_raw) = jar.get(STATE_COOKIE_NAME) else {
        return callback_redirect(jar.remove(removal), cfg, "error", Some("invalid_state"));
    };
    let state_cookie: StateCookie = match serde_json::from_str(state_cookie_raw.value()) {
        Ok(s) => s,
        Err(e) => {
            // A stale pre-fix cookie (bare nonce string) lands here.
            // Treat as invalid_state — user retries the flow.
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

    // Resolve the acting user from the session cookie. This route is public
    // (not gated by `require_auth`) so the middleware can't 401 us out to raw
    // JSON before the redirect logic runs. Any session problem — cookie
    // missing, cookie present but user row gone (e.g. DB wiped mid-debug),
    // DB error — redirects to the visualizer with `code=session_lost`.
    let acting_user = match jar.get(SESSION_COOKIE_NAME) {
        Some(c) => match db::get_user(&state.pool, c.value()).await {
            Ok(Some(u)) => u,
            Ok(None) => {
                tracing::warn!(
                    "GitHub callback: session cookie present but user row missing (DB wiped?)"
                );
                return callback_redirect(jar.remove(removal), cfg, "error", Some("session_lost"));
            }
            Err(e) => {
                tracing::error!("GitHub callback: session lookup failed: {}", e);
                return callback_redirect(jar.remove(removal), cfg, "error", Some("db_error"));
            }
        },
        None => {
            return callback_redirect(jar.remove(removal), cfg, "error", Some("session_lost"));
        }
    };

    // Bind: the session that completes the flow must be the same session
    // that started it. Without this check, attacker B can mint a state, lure
    // victim A (logged in) into hitting the callback with B's installation,
    // and graft B's installation onto the canvas-shared row.
    if state_cookie.uid != acting_user.id {
        tracing::warn!(
            "GitHub OAuth state/session uid mismatch (initiator={}, callback session={})",
            state_cookie.uid,
            acting_user.id
        );
        return callback_redirect(jar.remove(removal), cfg, "error", Some("session_mismatch"));
    }

    // State, nonce, and session-uid binding all verified — clear the one-shot
    // state cookie before any subsequent fallible step so every exit path
    // emits the removal.
    let jar = jar.remove(removal);

    // Authenticate as the App (App JWT) and fetch installation metadata —
    // the account it's installed on and the `{slug}[bot]` identity used for
    // commit attribution.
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

/// Build the final redirect response back to the visualizer, carrying the
/// auth outcome in query params so the UI can show a toast. Appends
/// `?github_auth=success` or `?github_auth=error&code=<code>` to the
/// configured `post_auth_redirect` URL. Preserves any existing query
/// params on that URL.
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

// =============================================================================
// Status
// =============================================================================

#[derive(serde::Serialize)]
struct StatusResponse {
    /// True when this deployment can run the install flow: the redirect URLs are
    /// set AND an App identity resolves. When false, Connect is unavailable.
    configured: bool,
    /// True when App credentials resolve (DB registration or config/env),
    /// independent of whether the redirect URLs are set.
    provisioned: bool,
    /// True when the install/provision redirect URLs (`callback_url` +
    /// `post_auth_redirect`) are configured. Lets the UI distinguish "operator
    /// hasn't set the instance URLs" (can't provision) from "URLs set, just no
    /// App yet" (offer Set up) — `configured` (= this AND `provisioned`) can't.
    url_configured: bool,
    /// `"manifest"` | `"config"` — provenance of the *stored or resolved* App.
    /// Reflects a `github_app` registration row whenever one exists, so it is
    /// still populated in the `key_error` state (a stored row whose key won't
    /// decrypt is provisioned-but-unusable, `provisioned: false`). `None` only
    /// when no registration row and no config App exist at all.
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    /// Account that owns the App, from a `github_app` registration row (manifest
    /// flow). Like `source`, it follows the stored row — present even in the
    /// `key_error` state; `None` for config-resolved or unprovisioned Apps.
    #[serde(skip_serializing_if = "Option::is_none")]
    owner_login: Option<String>,
    /// True when a stored App registration exists but its key won't decrypt with
    /// this instance's credential key — the operator must re-provision or restore
    /// the original credential key. Distinct from "not provisioned".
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

    // Provenance for the UI: a stored registration reports its own `source` +
    // owner; a config-resolved App reports `"config"` with no owner.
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

// =============================================================================
// Disconnect
// =============================================================================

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

/// `POST /auth/github/app/deprovision` — forget the *self-provisioned* App
/// entirely: drop the encrypted `github_app` registration AND the installation,
/// returning the instance to NOT_PROVISIONED. Used for re-provisioning after a
/// key-rotation (`key_error`) or to start fresh. Only a manifest-stored App can
/// be forgotten here; a config/env App is operator-managed (no DB row) and is
/// rejected. Does NOT delete the App on GitHub — it's left orphaned for the user
/// to remove in GitHub's App settings.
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
    // The installation belongs to the now-forgotten App; drop it too so the
    // canvas lands cleanly in NOT_PROVISIONED rather than a dangling install.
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

// =============================================================================
// Repo pool (Phase 2): curate which installed repos the canvas uses
// =============================================================================

#[derive(serde::Serialize)]
struct RepoListResponse {
    repositories: Vec<RepoListItem>,
    /// True when a pool restriction is active (non-empty pool). When false,
    /// every installed repo is in scope and all items report `in_pool: true`.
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

    // Self-heal: drop pool entries for repos no longer in the installation
    // (e.g. uninstalled on GitHub after being added). A stale id would make
    // GitHub reject the scoped token mint and strand ALL agent GitHub access,
    // not just that repo. This is the natural reconciliation point — the
    // settings UI hits it whenever the panel opens.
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
    // Same self-heal for per-agent extras: a stale extra would strand that
    // agent's entire GitHub access at mint time.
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

/// `PUT /auth/github/pool` — set the canvas repo pool to the given repo ids.
/// Ids must be a subset of the installation; selecting the whole installation
/// is normalized to an empty pool (inherit all). Takes effect on agents' next
/// turn.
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

    // Dedup the request so duplicate ids can't inflate the count and defeat the
    // "everything selected → unrestricted" normalization below.
    let mut requested = req.repo_ids.clone();
    requested.sort_unstable();
    requested.dedup();

    // Validate every requested id is in the installation; reject unknown ids so
    // a bad pool can't strand agents with a token GitHub refuses to mint.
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
    // Normalize "everything selected" to an empty pool so the canonical "all"
    // state mints an unscoped (full-installation) token.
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

// =============================================================================
// Helpers
// =============================================================================

/// Resolve App credentials for an authed endpoint, mapping the non-resolved
/// cases to a JSON error response (a stored-but-unreadable key vs. nothing
/// provisioned surface distinct codes so the UI can guide the operator).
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
    use super::html_escape;

    #[test]
    fn html_escape_covers_all_entities() {
        // Ampersand must be escaped first so the others' entities aren't re-escaped.
        assert_eq!(
            html_escape("a&b<c>d\"e'f"),
            "a&amp;b&lt;c&gt;d&quot;e&#39;f"
        );
    }
}
