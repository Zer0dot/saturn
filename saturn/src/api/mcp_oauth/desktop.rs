//! WebKit and the system browser do not share cookies. Only the latter
//! receives the OAuth nonce, never the desktop's login or operator cookie.

use super::{cookie_name, cookie_path, db, oauth, AppState};
use crate::api::operator;
use axum::extract::State;
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::{Extension, Json};
use axum_extra::extract::cookie::CookieJar;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use subtle::ConstantTimeEq;

pub(super) const PATH: &str = "/mcp/oauth/launch";
const TTL: i64 = 120;

struct Launch {
    user: String,
    redirect: String,
    expires: i64,
    phase: Phase,
}

enum Phase {
    Pending {
        hash: String,
        until: i64,
        started: oauth::Started,
    },
    Browser {
        nonce_hash: String,
    },
}

/// One slot per integration in this canvas router. A restart drops all grants.
#[derive(Clone, Default)]
pub(crate) struct Launches(Arc<Mutex<HashMap<String, Launch>>>);

impl Launches {
    pub(super) fn prepare(
        &self,
        state: &AppState,
        integration: String,
        user: String,
        redirect: String,
        expiry: i64,
        started: oauth::Started,
    ) -> Response {
        let ticket = hex::encode(rand::random::<[u8; 32]>());
        let now = chrono::Utc::now().timestamp();
        let until = expiry.min(now + TTL);
        let body = serde_json::json!({
            "authorization_url": format!("{}/launch#{ticket}", cookie_path(state)),
            "authorization_server": started.authorization_server,
            "server": started.server,
            "expires_in": until - now,
        });
        let mut launches = self.0.lock().unwrap_or_else(|e| e.into_inner());
        launches.retain(|_, x| {
            x.expires > now && !matches!(x.phase, Phase::Pending { until, .. } if until <= now)
        });
        if launches.len() >= 32 && !launches.contains_key(&integration) {
            return StatusCode::TOO_MANY_REQUESTS.into_response();
        }
        launches.insert(
            integration,
            Launch {
                user,
                redirect,
                expires: expiry.min(now + oauth::STATE_TTL_SECS),
                phase: Phase::Pending {
                    hash: oauth::digest(&ticket),
                    until,
                    started,
                },
            },
        );
        ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
    }

    fn take(&self, ticket: &str, redirect: &str) -> Result<(String, oauth::Started), StatusCode> {
        let mut launches = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let hash = oauth::digest(ticket);
        let now = chrono::Utc::now().timestamp();
        for (id, launch) in launches.iter_mut() {
            if let Phase::Pending {
                hash: expected,
                until,
                started,
            } = &launch.phase
            {
                if expected == &hash && *until > now && redirect == launch.redirect {
                    let browser = Phase::Browser {
                        nonce_hash: oauth::digest(&started.nonce),
                    };
                    if let Phase::Pending { started, .. } =
                        std::mem::replace(&mut launch.phase, browser)
                    {
                        return Ok((id.clone(), started));
                    }
                }
            }
        }
        Err(StatusCode::GONE)
    }

    pub(super) async fn callback_user(
        &self,
        state: &AppState,
        headers: &HeaderMap,
        jar: &CookieJar,
        csrf: Option<&str>,
    ) -> Option<String> {
        if !jar
            .iter()
            .any(|c| c.name().starts_with(super::NONCE_COOKIE))
        {
            return None;
        }
        let pending = db::peek_mcp_oauth_state(&state.pool, &oauth::digest(csrf?))
            .await
            .ok()??;
        let nonce = jar.get(&cookie_name(&pending.integration_id))?.value();
        let redirect = super::redirect_uri(state, headers).ok()?;
        let user = {
            let launches = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let launch = launches.get(&pending.integration_id)?;
            let Phase::Browser { nonce_hash } = &launch.phase else {
                return None;
            };
            if launch.expires <= chrono::Utc::now().timestamp()
                || launch.redirect != redirect
                || *nonce_hash != pending.nonce_hash
                || !bool::from(nonce_hash.as_bytes().ct_eq(oauth::digest(nonce).as_bytes()))
            {
                return None;
            }
            launch.user.clone()
        };
        db::get_user(&state.pool, &user).await.ok()??;
        if db::user_store::is_attached(&state.pool).await.ok()?
            && !db::may_use_canvas(&state.pool, &state.config.paths.canvas_id, &user)
                .await
                .ok()?
        {
            return None;
        }
        Some(user)
    }
}

pub(super) async fn landing() -> Response {
    const POLICY: &str = "default-src 'none'; script-src 'unsafe-inline'; connect-src 'self'; \
                          frame-ancestors 'none'; base-uri 'none'; form-action 'none'";
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::CONTENT_SECURITY_POLICY, POLICY),
        ],
        Html(include_str!("launch.html")),
    )
        .into_response()
}

#[derive(Deserialize)]
pub(super) struct Redemption {
    ticket: String,
}

pub(super) async fn redeem(
    State(state): State<AppState>,
    Extension(launches): Extension<Launches>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(body): Json<Redemption>,
) -> Result<Response, StatusCode> {
    if !operator::same_origin(&state, &headers, &Method::POST, false) {
        return Err(StatusCode::FORBIDDEN);
    }
    let redirect = super::redirect_uri(&state, &headers).map_err(|_| StatusCode::FORBIDDEN)?;
    let (integration, started) = launches.take(&body.ticket, &redirect)?;
    if !oauth::current_attempt(
        &state.pool,
        &state.credential_key,
        &integration,
        &started.nonce,
    )
    .await
    {
        return Err(StatusCode::GONE);
    }
    Ok(super::provider_link(
        &state,
        &integration,
        &redirect,
        jar,
        started,
    ))
}
