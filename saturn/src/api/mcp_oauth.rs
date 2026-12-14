//! User-driven OAuth for remote MCP integrations: `POST
//! /integrations/{id}/mcp/authorize` returns setup or a URL. The browser gets a nonce
//! cookie; `GET /mcp/oauth/callback` redeems it and reconnects.

mod desktop;

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use serde::Deserialize;

use super::{auth, db_error, error_response, AppState};
use crate::db;
use crate::events::{self, IntegrationActor, SystemEvent};
use crate::mcp::remote::{self, oauth};

const NONCE_COOKIE: &str = "saturn_mcp_oauth_";
pub const CALLBACK_PATH: &str = "/mcp/oauth/callback";

pub(super) use desktop::Launches;

pub fn authed_routes(launches: Launches) -> Router<AppState> {
    Router::new()
        .route("/integrations/{int_id}/mcp/authorize", post(authorize))
        .layer(Extension(launches))
}

pub fn callback_routes(launches: Launches) -> Router<AppState> {
    Router::new()
        .route(desktop::PATH, get(desktop::landing).post(desktop::redeem))
        .route(CALLBACK_PATH, get(callback))
        .layer(Extension(launches))
}

fn cookie_name(integration_id: &str) -> String {
    format!("{NONCE_COOKIE}{integration_id}")
}

fn cookie_path(state: &AppState) -> String {
    format!("{}/mcp/oauth", state.config.api.api_base())
}

/// The redirect URI the provider sends the browser back to: the origin the
/// user is browsing Saturn from, else the configured public base.
fn redirect_uri(state: &AppState, headers: &HeaderMap) -> Result<String, String> {
    let base = match super::operator::request_origin(state, headers) {
        Some(origin) => origin,
        None => state.config.api.webhook_base()?,
    };
    Ok(format!(
        "{base}{}{CALLBACK_PATH}",
        state.config.api.api_base()
    ))
}

#[derive(Deserialize)]
struct AuthorizeQuery {
    #[serde(default)]
    desktop: bool,
    agent_id: Option<String>,
}

async fn authorize(
    State(state): State<AppState>,
    auth::CurrentUser(user): auth::CurrentUser,
    Extension(launches): Extension<Launches>,
    Path(int_id): Path<String>,
    Query(query): Query<AuthorizeQuery>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if crate::tools::ssrf_guard::running_on_fly() {
        return error_response(
            StatusCode::NOT_IMPLEMENTED,
            "oauth_unsupported_hosted",
            "Remote MCP OAuth is not available on hosted Saturn yet; use a bearer token",
        );
    }
    if !super::operator::has_callback_authority(&state, &headers) {
        return super::operator::forbidden();
    }
    let desktop_expiry = if query.desktop {
        let Some(expiry) = super::operator::local_launcher_expiry(&state, &headers) else {
            return super::operator::forbidden();
        };
        Some(expiry)
    } else {
        None
    };
    // Never reflect a deserializer error containing submitted credentials.
    let input = if body.is_empty() {
        None
    } else {
        let json = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/json"));
        match serde_json::from_slice::<oauth::ClientInput>(&body) {
            Ok(client) if json => Some(client),
            _ => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_oauth_client",
                    "Invalid OAuth client setup. Reopen setup and check the client details.",
                )
            }
        }
    };
    let row = match db::get_integration(&state.pool, &int_id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, "not_found", "Integration not found")
        }
        Err(e) => return db_error(e),
    };
    if let Some(agent_id) = &query.agent_id {
        match remote::waiters::agent_can_reach(&state.pool, &row.id, agent_id).await {
            Ok(true) => {}
            Ok(false) => {
                return error_response(StatusCode::NOT_FOUND, "not_found", "Integration not found")
            }
            Err(e) => return db_error(e),
        }
        if !remote::needs_authorization(&row) {
            return error_response(
                StatusCode::CONFLICT,
                "not_awaiting_authorization",
                "Integration is not waiting for authorization",
            );
        }
    }
    if !remote::is_oauth_remote(&row) {
        return error_response(
            StatusCode::CONFLICT,
            "not_oauth",
            "Only OAuth remote MCP integrations can be authorized",
        );
    }
    let Some(server) = row.config.get("server_target").and_then(|v| v.as_str()) else {
        return error_response(StatusCode::CONFLICT, "not_oauth", "Integration has no URL");
    };
    let inline = query.agent_id.map(|agent_id| oauth::InlineContext {
        user_id: user.id.clone(),
        agent_id,
        canvas_id: state.config.paths.canvas_id.clone(),
        server: server.to_string(),
    });
    let redirect = match redirect_uri(&state, &headers) {
        Ok(uri) => uri,
        Err(msg) => return error_response(StatusCode::CONFLICT, "callback_base_unavailable", &msg),
    };
    match oauth::start(
        &state.pool,
        &state.credential_key,
        &row.id,
        server,
        &redirect,
        inline,
        input,
    )
    .await
    {
        Ok(oauth::Start::Setup(setup)) => {
            let mut setup = serde_json::json!(setup);
            if let Some(guide) = row.config.get("oauth_guide").and_then(|value| {
                crate::tools::create_remote_mcp_integration::validated_guide(value).ok()
            }) {
                setup["guide"] = guide;
            }
            (
                [(header::CACHE_CONTROL, "no-store")],
                Json(serde_json::json!({"setup":setup})),
            )
                .into_response()
        }
        Ok(oauth::Start::Ready(started)) => match desktop_expiry {
            Some(expiry) => launches.prepare(&state, row.id, user.id, redirect, expiry, started),
            None => provider_link(
                &state,
                &row.id,
                &redirect,
                CookieJar::from_headers(&headers),
                started,
            ),
        },
        Err(msg) => {
            tracing::warn!(integration_id = %row.id, error = %msg, "mcp oauth: start failed");
            error_response(StatusCode::BAD_GATEWAY, "authorization_unavailable", &msg)
        }
    }
}

fn provider_link(
    state: &AppState,
    integration: &str,
    redirect: &str,
    jar: CookieJar,
    started: oauth::Started,
) -> Response {
    let secure = redirect.starts_with("https://");
    let cookie = Cookie::build((cookie_name(integration), started.nonce))
        .http_only(true)
        .secure(secure)
        .same_site(SameSite::Lax)
        .path(cookie_path(state))
        .max_age(cookie::time::Duration::seconds(oauth::STATE_TTL_SECS))
        .build();
    (
        jar.add(cookie),
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({
            "authorization_url": started.authorization_url,
            "expires_in": oauth::STATE_TTL_SECS,
            "authorization_server": started.authorization_server,
            "server": started.server,
        })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct CallbackQuery {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    iss: Option<String>,
}

fn page(status: StatusCode, title: &str, detail: &str) -> Response {
    let escape = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    let body = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>Saturn</title>\
         <body style=\"font-family:system-ui;background:#0b0b0c;color:#eee;padding:3rem\">\
         <h1 style=\"font-size:1.25rem\">{}</h1><p>{}</p></body>",
        escape(title),
        escape(detail)
    );
    (
        status,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        Html(body),
    )
        .into_response()
}

async fn callback(
    State(state): State<AppState>,
    Extension(launches): Extension<Launches>,
    Query(query): Query<CallbackQuery>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Response {
    if !super::operator::same_origin(&state, &headers, &axum::http::Method::GET, true) {
        return super::operator::origin_rejected();
    }
    let desktop_user = launches
        .callback_user(&state, &headers, &jar, query.state.as_deref())
        .await;
    if desktop_user.is_none() && !super::operator::has_callback_authority(&state, &headers) {
        return super::operator::forbidden();
    }
    let Some(state_param) = query.state.as_deref().filter(|s| !s.is_empty()) else {
        return page(
            StatusCode::BAD_REQUEST,
            "Authorization failed",
            "Missing state.",
        );
    };
    let lookup = |integration_id: &str| {
        jar.get(&cookie_name(integration_id))
            .map(|c| c.value().to_string())
    };
    let inline_allowed = |integration_id: String, inline: oauth::InlineContext| {
        let (state, headers, desktop_user) = (&state, &headers, desktop_user.as_deref());
        async move {
            match check_inline_context(state, headers, desktop_user, &integration_id, &inline).await
            {
                Ok(allowed) => allowed,
                Err(e) => {
                    tracing::warn!(error = %e, "mcp oauth: could not validate inline context");
                    false
                }
            }
        }
    };
    if let Some(error) = query.error.as_deref() {
        let _ = oauth::cancel(
            &state.pool,
            &state.credential_key,
            state_param,
            lookup,
            inline_allowed,
        )
        .await;
        let detail = match error {
            "invalid_client" | "unauthorized_client" | "redirect_uri_mismatch" =>
                "Check the client type, client ID and exact redirect URI, then try again from Saturn.",
            "invalid_scope" => "Review the selected permissions and try again from Saturn.",
            "access_denied" => "Access was denied. Start again from Saturn to retry.",
            _ => "The provider cancelled authorization. Start again from Saturn.",
        };
        return page(StatusCode::BAD_REQUEST, "Authorization cancelled", detail);
    }
    let Some(code) = query.code.as_deref().filter(|c| !c.is_empty()) else {
        return page(
            StatusCode::BAD_REQUEST,
            "Authorization failed",
            "Missing code.",
        );
    };
    let integration_id = match oauth::complete(
        &state.pool,
        &state.credential_key,
        state_param,
        code,
        query.iss.as_deref(),
        lookup,
        inline_allowed,
    )
    .await
    {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(error = %e, "mcp oauth: callback refused");
            return page(
                StatusCode::BAD_REQUEST,
                "Authorization failed",
                &e.to_string(),
            );
        }
    };
    let cleared = jar.remove(Cookie::build(cookie_name(&integration_id)).path(cookie_path(&state)));
    let row = match db::get_integration(&state.pool, &integration_id).await {
        Ok(Some(row)) => row,
        _ => {
            return page(
                StatusCode::GONE,
                "Integration removed",
                "Nothing to connect.",
            )
        }
    };
    let connected = match remote::spec_from_row(&state.pool, &state.credential_key, &row).await {
        Ok(spec) => state.mcp.register_remote(spec).await.map(|_| ()),
        Err(e) => Err(e),
    };
    let agent_id = crate::tools::integration_auth::integration_target_for_event(
        &state.pool,
        &row.created_by_id,
        &row,
    )
    .await;
    events::emit(
        &state.events,
        SystemEvent::IntegrationUpdated {
            id: row.id.clone(),
            agent_id,
            kind: "mcp".into(),
            fields_changed: vec!["status".into()],
            by: if row.created_by_kind == "user" {
                IntegrationActor::User(row.created_by_id.clone())
            } else {
                IntegrationActor::Agent(row.created_by_id.clone())
            },
        },
    );
    let response = match connected {
        Ok(()) => page(
            StatusCode::OK,
            &format!("{} is connected", row.title),
            "Saturn's agents can use it now. You can close this tab.",
        ),
        Err(e) => page(
            StatusCode::OK,
            &format!("{} was authorized", row.title),
            &format!("But connecting failed: {e}"),
        ),
    };
    (cleared, response).into_response()
}

async fn check_inline_context(
    state: &AppState,
    headers: &HeaderMap,
    desktop_user: Option<&str>,
    integration_id: &str,
    inline: &oauth::InlineContext,
) -> Result<bool, sqlx::Error> {
    let viewer = match desktop_user {
        Some(id) => id.to_owned(),
        None => match auth::session_user(state, headers).await? {
            Some(user) => user.id,
            None => return Ok(false),
        },
    };
    if viewer != inline.user_id || state.config.paths.canvas_id != inline.canvas_id {
        return Ok(false);
    }
    if db::user_store::is_attached(&state.pool).await?
        && !db::may_use_canvas(&state.pool, &state.config.paths.canvas_id, &viewer).await?
    {
        return Ok(false);
    }
    remote::waiters::inline_agent_can_authorize(
        &state.pool,
        integration_id,
        &inline.agent_id,
        &inline.server,
    )
    .await
}
