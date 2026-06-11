//! GitHub OAuth App flow.
//!
//! A user-initiated OAuth redirect flow that connects a single GitHub account
//! to this Saturn canvas. The access token is shared by all agents (injected as
//! `GH_TOKEN` into the bash tool's environment).
//!
//! Flow:
//! 1. `GET /auth/github/start` issues a CSRF state cookie and 302s to GitHub
//! 2. GitHub redirects the user back to `GET /auth/github/callback?code=&state=`
//! 3. Callback verifies state, exchanges code for token, fetches the GitHub
//!    user profile, saves the connection row, and 302s to the configured
//!    post-auth redirect (typically the visualizer root).

use super::{db_error, error_response, AppState};
use crate::api::auth::CurrentUser;
use crate::config::GithubConfig;
use crate::db;
use crate::events::{self, SystemEvent};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::cookie::{Cookie, SameSite, SignedCookieJar};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::Duration;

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
}

/// Public routes. The OAuth callback lives here because the browser following
/// GitHub's 302 may arrive with an invalid session cookie (the DB was wiped,
/// the user was deleted, the session expired). The handler reads the session
/// cookie itself and redirects to `post_auth_redirect?github_auth=error&code=...`
/// on any failure — far better UX than the auth middleware's raw 401 JSON.
pub fn public_routes() -> Router<AppState> {
    Router::new().route("/auth/github/callback", get(callback))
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
    if !cfg.is_configured() {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "github_not_configured",
            "GitHub OAuth is not configured on this server",
        );
    }

    let client_id = cfg.client_id.as_deref().unwrap();
    let callback_url = cfg.callback_url.as_deref().unwrap();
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

    let authorize_url = match url::Url::parse_with_params(
        &format!("{}/login/oauth/authorize", cfg.oauth_base),
        &[
            ("client_id", client_id),
            ("redirect_uri", callback_url),
            ("scope", cfg.scope.as_str()),
            // Only the nonce half goes through the URL roundtrip — the
            // `uid` half stays cookie-side so GitHub never sees it and
            // it can't be forged from a crafted callback link.
            ("state", state_cookie.nonce.as_str()),
        ],
    ) {
        Ok(u) => u.to_string(),
        Err(e) => {
            tracing::error!("Failed to build GitHub authorize URL: {}", e);
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Failed to build authorize URL",
            );
        }
    };

    let cookie = Cookie::build((STATE_COOKIE_NAME, cookie_value))
        .http_only(true)
        .same_site(SameSite::Lax)
        .path("/")
        .build();

    (jar.add(cookie), Redirect::to(&authorize_url)).into_response()
}

// =============================================================================
// Callback: verify state, exchange code, fetch user, save
// =============================================================================

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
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

    // If the server has no OAuth credentials we also have no
    // `post_auth_redirect` URL, so we can't redirect anywhere. Fall back to
    // a plain JSON error. In any properly-configured deployment, every other
    // error path below redirects the user back to the visualizer so they see
    // a proper toast instead of raw JSON.
    if !cfg.is_configured() {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "github_not_configured",
            "GitHub OAuth is not configured",
        );
    }

    // Helper closure to clear the state cookie (single-use) and return a
    // redirect back to the visualizer. Used from every exit path below so
    // the state cookie is always cleared on the way out, regardless of
    // whether the flow succeeded or failed.
    let removal = Cookie::build((STATE_COOKIE_NAME, "")).path("/").build();

    // User denied on GitHub's consent screen.
    if let Some(err) = q.error {
        let desc = q.error_description.unwrap_or_default();
        tracing::warn!("GitHub OAuth denied: {} ({})", err, desc);
        return callback_redirect(jar.remove(removal), cfg, "error", Some("oauth_denied"));
    }

    let Some(code) = q.code else {
        return callback_redirect(jar.remove(removal), cfg, "error", Some("missing_code"));
    };
    let Some(state_param) = q.state else {
        return callback_redirect(jar.remove(removal), cfg, "error", Some("missing_state"));
    };

    let Some(state_cookie_raw) = jar.get(STATE_COOKIE_NAME) else {
        return callback_redirect(jar.remove(removal), cfg, "error", Some("invalid_state"));
    };
    let state_cookie: StateCookie = match serde_json::from_str(state_cookie_raw.value()) {
        Ok(s) => s,
        Err(e) => {
            // A stale pre-fix cookie (bare nonce string) lands here.
            // Treat as invalid_state — user retries the flow.
            tracing::warn!("GitHub OAuth state cookie failed to parse: {}", e);
            return callback_redirect(jar.remove(removal), cfg, "error", Some("invalid_state"));
        }
    };
    if state_cookie.nonce != state_param {
        tracing::warn!("GitHub OAuth state mismatch (possible CSRF attempt)");
        return callback_redirect(jar.remove(removal), cfg, "error", Some("invalid_state"));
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
    // victim A (logged in) into hitting the callback with B's code, and write
    // B's GitHub token to the canvas-shared `github_connection` row.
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

    let token_resp = match exchange_code(cfg, &code).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("GitHub code exchange failed: {}", e);
            return callback_redirect(jar, cfg, "error", Some("oauth_exchange_failed"));
        }
    };

    let gh_user = match fetch_github_user(cfg, &token_resp.access_token).await {
        Ok(u) => u,
        Err(e) => {
            tracing::error!("Failed to fetch GitHub user: {}", e);
            return callback_redirect(jar, cfg, "error", Some("github_user_fetch_failed"));
        }
    };

    let conn = match db::save_github_connection(
        &state.pool,
        &token_resp.access_token,
        &token_resp.scope,
        &gh_user.login,
        gh_user.name.as_deref(),
        gh_user.email.as_deref(),
        Some(&acting_user.id),
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("Failed to save GitHub connection: {}", e);
            return callback_redirect(jar, cfg, "error", Some("db_error"));
        }
    };

    events::emit(
        &state.events,
        SystemEvent::GithubConnected {
            github_login: conn.github_login.clone(),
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
    /// True when this Saturn deployment has GitHub OAuth credentials configured.
    /// When false, Connect/Disconnect are unavailable regardless of connection
    /// state. Lets the visualizer pick the right UI on a single status call.
    configured: bool,
    connected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    github_login: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    github_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scopes: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    connected_by: Option<ConnectedBy>,
}

#[derive(serde::Serialize)]
struct ConnectedBy {
    id: String,
    display_name: String,
}

async fn status(State(state): State<AppState>, CurrentUser(_): CurrentUser) -> Response {
    let configured = state.config.github.is_configured();
    match db::get_github_connection(&state.pool).await {
        Ok(None) => Json(StatusResponse {
            configured,
            connected: false,
            github_login: None,
            github_name: None,
            scopes: None,
            connected_by: None,
        })
        .into_response(),
        Ok(Some(conn)) => {
            let connected_by = match &conn.connected_by_user_id {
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
                connected: true,
                github_login: Some(conn.github_login.clone()),
                github_name: conn.github_name.clone(),
                scopes: Some(conn.scopes.clone()),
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
    match db::clear_github_connection(&state.pool).await {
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

// =============================================================================
// GitHub HTTP calls
// =============================================================================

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

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    scope: String,
}

async fn exchange_code(cfg: &GithubConfig, code: &str) -> Result<TokenResponse, String> {
    let url = format!("{}/login/oauth/access_token", cfg.oauth_base);
    let client = reqwest::Client::new();
    let resp = client
        .post(&url)
        .header("Accept", "application/json")
        .header("User-Agent", "saturn")
        .form(&[
            ("client_id", cfg.client_id.as_deref().unwrap_or_default()),
            (
                "client_secret",
                cfg.client_secret.as_deref().unwrap_or_default(),
            ),
            ("code", code),
            (
                "redirect_uri",
                cfg.callback_url.as_deref().unwrap_or_default(),
            ),
        ])
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("request failed: {}", e))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("GitHub returned {}: {}", status, body));
    }

    resp.json::<TokenResponse>()
        .await
        .map_err(|e| format!("decode failed: {}", e))
}

#[derive(Deserialize)]
struct GithubUser {
    login: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    email: Option<String>,
}

async fn fetch_github_user(cfg: &GithubConfig, token: &str) -> Result<GithubUser, String> {
    let url = format!("{}/user", cfg.api_base);
    let client = reqwest::Client::new();
    let resp = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "saturn")
        .bearer_auth(token)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("request failed: {}", e))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("GitHub /user returned {}: {}", status, body));
    }

    resp.json::<GithubUser>()
        .await
        .map_err(|e| format!("decode failed: {}", e))
}
