//! Codex (ChatGPT subscription) sign-in — self-host only.
//!
//! `start` mints PKCE + state and binds the callback listener on the port
//! OpenAI's registration pins (`1455`); the browser lands there, the code is
//! exchanged, and the access token becomes the key of a managed
//! `custom_providers` row so dispatch reads it through the override map.
//!
//! That listener is not part of the main router — it answers on its own port,
//! unauthenticated, only while a login is live; the `codex` CLI needs 1455 too.

use super::{db_error, error_response, AppState};
use crate::api::auth::CurrentUser;
use crate::codex_oauth::{self, REDIRECT_PATH, REDIRECT_PORT};
use crate::db;
use crate::events::{self, SystemEvent};
use axum::extract::{Query, State};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;

/// `custom_providers.managed_by` tag for the row this flow owns.
pub const MANAGED_BY: &str = "codex";
const DISPLAY_NAME: &str = "Codex";
const WIRE_PROTOCOL: &str = "openai_resp";
/// A login the user walks away from must not hold the port forever.
const LOGIN_TTL: Duration = Duration::from_secs(600);
/// How often the listener re-checks whether its login is still live.
const LISTENER_POLL: Duration = Duration::from_secs(1);
/// Ceiling on one listener's life, drain included. Longer than a login TTL so
/// it never cuts a real sign-in short.
const LISTENER_DRAIN_MAX: Duration = Duration::from_secs(660);
/// Renew this far ahead of expiry so a turn never starts on a dying token.
const REFRESH_SKEW_SECS: i64 = 300;

/// In-flight login. Only one at a time — a second `start` replaces the first,
/// which is what a user clicking the button twice expects.
struct PendingLogin {
    state: String,
    verifier: String,
    started: Instant,
}

/// Login-flow state parked in `AppState`; the callback listener reads it from
/// a different port, so it cannot live in a request extension.
///
/// The pending slot and the listener flag share one mutex: releasing the
/// listener must be atomic with re-checking for a login that arrived while it
/// drained, or a `start` slips between and is told a listener still exists.
#[derive(Clone, Default)]
pub struct CodexLoginState {
    inner: Arc<Mutex<LoginSlots>>,
    /// Callbacks mid-exchange. The pending slot is consumed at the top of the
    /// handler, so without this the listener would tear down underneath it.
    in_flight: Arc<std::sync::atomic::AtomicUsize>,
    /// Where the flow talks to; tests point it at a local fake issuer.
    endpoints: Arc<codex_oauth::Endpoints>,
    /// Manual refreshes are rate-limited to one provider request at a time.
    model_refresh: Arc<tokio::sync::Mutex<()>>,
}

impl CodexLoginState {
    /// Drive the flow against a stand-in issuer + backend.
    pub fn with_endpoints(endpoints: codex_oauth::Endpoints) -> Self {
        Self {
            endpoints: Arc::new(endpoints),
            ..Self::default()
        }
    }

    /// Park a pending login without binding port 1455, returning its state
    /// nonce and PKCE challenge — lets a test drive [`callback_router`] as the
    /// browser would, and check the exchange sends the matching verifier.
    pub fn begin_login_for_test(&self) -> (String, String) {
        let pkce = codex_oauth::new_pkce();
        let csrf = codex_oauth::new_state();
        self.put(PendingLogin {
            state: csrf.clone(),
            verifier: pkce.verifier,
            started: Instant::now(),
        });
        (csrf, pkce.challenge)
    }

    /// Whether the listener would still refuse to shut down. Lets a test see
    /// that an in-flight callback holds it open past the pending slot.
    pub fn listener_is_busy_for_test(&self) -> bool {
        self.has_live_pending()
    }
}

/// The one-route router the callback listener serves on port 1455.
pub fn callback_router(state: AppState) -> Router {
    Router::new()
        .route(REDIRECT_PATH, get(callback))
        .with_state(state)
}

#[derive(Default)]
struct LoginSlots {
    pending: Option<PendingLogin>,
    /// True while the callback listener owns port 1455.
    listener_live: bool,
    /// Bumped by every sign-out, under this same mutex as the pending slot so
    /// a callback cannot take a login and then read a stale epoch.
    logout_epoch: usize,
}

/// Keeps the listener alive for one callback; releases on drop so an early
/// return or a panic can't pin the port.
struct InFlightGuard(Arc<std::sync::atomic::AtomicUsize>);

impl InFlightGuard {
    fn new(state: &CodexLoginState) -> Self {
        state
            .in_flight
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self(state.in_flight.clone())
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl CodexLoginState {
    fn lock(&self) -> std::sync::MutexGuard<'_, LoginSlots> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn put(&self, login: PendingLogin) {
        self.lock().pending = Some(login);
    }

    /// Takes the pending login iff `state` matches and it has not expired.
    /// Constant-time compare: `state` is attacker-supplied. Returns it with
    /// the epoch current at the moment it was taken;
    /// reading the epoch separately would race a sign-out landing in between.
    fn take_matching(&self, state: &str) -> Option<(PendingLogin, usize)> {
        let mut slots = self.lock();
        let matches = slots.pending.as_ref().is_some_and(|p| {
            p.started.elapsed() < LOGIN_TTL && p.state.as_bytes().ct_eq(state.as_bytes()).into()
        });
        if matches {
            let epoch = slots.logout_epoch;
            slots.pending.take().map(|p| (p, epoch))
        } else {
            None
        }
    }

    /// Clear only if the slot still holds `state` — an error path must not
    /// wipe a login a concurrent `start` put there in the meantime.
    fn clear_if_state(&self, state: &str) {
        let mut slots = self.lock();
        if slots.pending.as_ref().is_some_and(|p| p.state == state) {
            slots.pending = None;
        }
    }

    /// Whether the listener still has work: a login on its clock, or a
    /// callback mid-exchange. Drives listener shutdown.
    fn has_live_pending(&self) -> bool {
        if self.in_flight.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            return true;
        }
        self.lock()
            .pending
            .as_ref()
            .is_some_and(|p| p.started.elapsed() < LOGIN_TTL)
    }

    fn clear_if_expired(&self) {
        let mut slots = self.lock();
        if slots
            .pending
            .as_ref()
            .is_some_and(|p| p.started.elapsed() >= LOGIN_TTL)
        {
            slots.pending = None;
        }
    }

    /// Claims the listener slot; false means one is already bound.
    fn claim_listener(&self) -> bool {
        let mut slots = self.lock();
        if slots.listener_live {
            return false;
        }
        slots.listener_live = true;
        true
    }

    /// Release the slot only if no login still needs a listener; `true` means
    /// released. Atomic with the check, so a `start` racing the teardown
    /// either keeps this listener or gets to claim a fresh one.
    fn release_listener_if_idle(&self) -> bool {
        let in_flight = self.in_flight.load(std::sync::atomic::Ordering::SeqCst) > 0;
        let mut slots = self.lock();
        let live = in_flight
            || slots
                .pending
                .as_ref()
                .is_some_and(|p| p.started.elapsed() < LOGIN_TTL);
        if live {
            return false;
        }
        slots.listener_live = false;
        true
    }

    fn release_listener(&self) {
        self.lock().listener_live = false;
    }

    fn logout_epoch(&self) -> usize {
        self.lock().logout_epoch
    }

    /// Open a sign-out: retire the epoch and drop any pending login in one
    /// critical section. The DB work that follows takes time, and a callback
    /// arriving during it must find either no pending login or a stale epoch —
    /// never a live login paired with the epoch that is being retired.
    fn begin_sign_out(&self) {
        let mut slots = self.lock();
        slots.logout_epoch += 1;
        slots.pending = None;
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/auth/codex/start", post(start))
        .route("/auth/codex/complete", post(complete))
        .route("/auth/codex/status", get(status))
        .route("/auth/codex/refresh-models", post(refresh_models))
        .route("/auth/codex/logout", post(logout))
}

#[derive(serde::Serialize)]
struct StatusResponse {
    connected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    account_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan: Option<String>,
    /// True once a refresh has failed: dispatch keeps erroring until re-login.
    needs_relogin: bool,
    /// A login is parked here or its exchange is in flight; the client keeps
    /// offering completion and polling while this holds.
    pending_login: bool,
    models: Vec<String>,
}

async fn status(State(state): State<AppState>) -> Response {
    let pending_login = state.codex_login.has_live_pending();
    let auth = match db::get_codex_auth(&state.pool).await {
        Ok(a) => a,
        Err(e) => return db_error(e),
    };
    let Some(auth) = auth else {
        return Json(StatusResponse {
            connected: false,
            account_id: None,
            plan: None,
            needs_relogin: false,
            pending_login,
            models: Vec::new(),
        })
        .into_response();
    };
    let models = match managed_model_ids(&state).await {
        Ok(m) => m,
        Err(e) => return db_error(e),
    };
    Json(StatusResponse {
        connected: true,
        account_id: auth.account_id,
        plan: auth.plan,
        needs_relogin: auth.refresh_failed,
        pending_login,
        models,
    })
    .into_response()
}

async fn managed_model_ids(state: &AppState) -> Result<Vec<String>, sqlx::Error> {
    let providers = db::list_custom_providers_with_key_status(&state.pool).await?;
    for (provider, _) in providers {
        if db::get_custom_provider_managed_by(&state.pool, &provider.id).await?
            == Some(MANAGED_BY.to_string())
        {
            let models = db::list_custom_models(&state.pool, &provider.id).await?;
            return Ok(models.into_iter().map(|m| m.model_id).collect());
        }
    }
    Ok(Vec::new())
}

async fn start(State(state): State<AppState>, CurrentUser(_user): CurrentUser) -> Response {
    // The redirect resolves on the *host*, so the listener must sit on an
    // address the launcher's forward can reach. Bound to loopback inside the
    // guest, the browser would hang on a callback that never arrives.
    if is_loopback_host(&state.config.api.host) {
        return error_response(
            axum::http::StatusCode::CONFLICT,
            "callback_unreachable",
            "the API is bound to loopback, so the OpenAI callback cannot reach it — \
             bind 0.0.0.0 to use ChatGPT sign-in",
        );
    }
    let pkce = codex_oauth::new_pkce();
    let csrf = codex_oauth::new_state();
    let url = codex_oauth::authorize_url(&state.codex_login.endpoints, &pkce.challenge, &csrf);

    state.codex_login.put(PendingLogin {
        state: csrf.clone(),
        verifier: pkce.verifier,
        started: Instant::now(),
    });

    if state.codex_login.claim_listener() {
        if let Err(e) = spawn_callback_listener(state.clone()).await {
            state.codex_login.release_listener();
            state.codex_login.clear_if_state(&csrf);
            return error_response(
                axum::http::StatusCode::CONFLICT,
                "callback_port_unavailable",
                &format!(
                    "could not bind the OpenAI-mandated callback port {REDIRECT_PORT}: {e}. \
                     Free it (a running `codex login` holds it) and try again."
                ),
            );
        }
    }

    Json(serde_json::json!({ "authorize_url": url })).into_response()
}

async fn logout(State(state): State<AppState>, CurrentUser(_user): CurrentUser) -> Response {
    match sign_out(&state).await {
        Ok(()) => axum::http::StatusCode::NO_CONTENT.into_response(),
        Err(e) => db_error(e),
    }
}

/// Drive a sign-out exactly as the route does; lets a test land one while a
/// callback is mid-exchange.
pub async fn logout_for_test(state: &AppState) {
    sign_out(state).await.expect("sign-out");
}

async fn sign_out(state: &AppState) -> Result<(), sqlx::Error> {
    // Before the delete: a callback that has already exchanged its code is
    // about to write a credential this sign-out is meant to remove.
    state.codex_login.begin_sign_out();
    // Agents mid-turn re-resolve auth per tool round, so unpinning alone lets
    // the rest of an in-flight turn run on whatever key the adapter falls back
    // to. Stop them; they resume on the default tier next dispatch.
    let executing = db::agents_executing_on_models(&state.pool, MANAGED_BY).await?;
    // One transaction: a half-applied logout leaves a never-refreshed provider
    // dispatching while `/status` reports disconnected.
    db::delete_codex_login(&state.pool, MANAGED_BY).await?;
    for agent_id in &executing {
        crate::interrupt::signal(
            &state.interrupt_map,
            agent_id,
            crate::interrupt::InterruptCause::OperatorStop,
        );
    }
    super::custom_providers::rebuild_and_swap(state).await?;
    events::emit(
        &state.events,
        SystemEvent::ModelsUpdated {
            provider: "custom".to_string(),
        },
    );
    super::heal_broken_tiers(state).await;
    Ok(())
}

/// Bind the callback listener on the port the client registration pins. Fails
/// loudly rather than picking another port — OpenAI would reject the redirect.
async fn spawn_callback_listener(state: AppState) -> std::io::Result<()> {
    // Same host as the API server: in the self-host guest that is the address
    // the launcher's host->guest forward lands on, not loopback.
    let addr = format!("{}:{REDIRECT_PORT}", state.config.api.host);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!("codex oauth callback listening on http://{addr}{REDIRECT_PATH}");

    tokio::spawn(async move {
        let mut listener = listener;
        loop {
            let app = callback_router(state.clone());
            // Poll rather than sleeping a fixed TTL: a second `start` extends
            // the deadline, and a completed login frees the port (and this
            // unauthenticated route) at once instead of at +10min.
            let shutdown = {
                let login = state.codex_login.clone();
                async move {
                    while login.has_live_pending() {
                        tokio::time::sleep(LISTENER_POLL).await;
                    }
                    login.clear_if_expired();
                }
            };
            // Bounded drain: this port is unauthenticated, so a half-open
            // connection would otherwise hold `listener_live` forever and
            // every later `start` would 200 with nothing bound.
            let serve = axum::serve(listener, app).with_graceful_shutdown(shutdown);
            match tokio::time::timeout(LISTENER_DRAIN_MAX, serve).await {
                Ok(Err(e)) => tracing::warn!(error = %e, "codex oauth callback listener stopped"),
                Err(_) => tracing::warn!("codex oauth callback listener drain timed out"),
                Ok(Ok(())) => {}
            }
            // Only now is the socket gone, so only now may another `start`
            // bind. A login that arrived while we drained keeps the slot and
            // is served by the next iteration, not answered by a dead port.
            if state.codex_login.release_listener_if_idle() {
                return;
            }
            listener = match tokio::net::TcpListener::bind(&addr).await {
                Ok(l) => l,
                Err(e) => {
                    state.codex_login.release_listener();
                    state.codex_login.clear_if_expired();
                    tracing::warn!(error = %e, "codex oauth listener could not rebind");
                    return;
                }
            };
        }
    });
    Ok(())
}

#[derive(Deserialize, Default)]
struct CallbackParams {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

async fn callback(State(app): State<AppState>, Query(params): Query<CallbackParams>) -> Response {
    // Held for the whole exchange: the pending slot is consumed below, and
    // without this the listener would shut down mid-request.
    let _in_flight = InFlightGuard::new(&app.codex_login);
    // Every branch that touches the pending slot goes through `state` first:
    // this route is unauthenticated, so an unmatched hit must not cancel a
    // login in progress.
    if let Some(error) = params.error {
        match params.state.as_deref() {
            Some(s) if app.codex_login.take_matching(s).is_some() => {
                return done_page(&format!("OpenAI declined the sign-in: {error}"));
            }
            _ => return done_page("Sign-in link was stale — start again from Saturn."),
        }
    }
    let (Some(code), Some(state_param)) = (params.code, params.state) else {
        return done_page("Sign-in callback was missing its code.");
    };
    match complete_login(&app, &code, &state_param).await {
        Ok(Completion::SignedIn) => {
            done_page("Signed in. You can close this tab and return to Saturn.")
        }
        Ok(Completion::SignedOutMeanwhile) => {
            done_page("You signed out while this was completing. Sign in again if you meant to.")
        }
        Err(CompleteError::Stale) => done_page("Sign-in link was stale — start again from Saturn."),
        Err(CompleteError::Exchange) => {
            done_page("Could not complete sign-in. Start again from Saturn.")
        }
        Err(CompleteError::NoRefreshToken) => {
            done_page("OpenAI returned no refresh token. Start again from Saturn.")
        }
        Err(CompleteError::Persist(_)) => {
            done_page("Signed in, but saving the credential failed. Try again.")
        }
    }
}

enum Completion {
    SignedIn,
    /// A logout landed mid-exchange; nothing was stored.
    SignedOutMeanwhile,
}

enum CompleteError {
    /// No live login matches the state nonce (consumed, expired, or forged).
    Stale,
    Exchange,
    NoRefreshToken,
    Persist(db::SaveLoginError),
}

/// Consume the login `state_param` names, exchange `code`, store the
/// credential. Shared by the port-1455 callback and the pasted-redirect route.
async fn complete_login(
    app: &AppState,
    code: &str,
    state_param: &str,
) -> Result<Completion, CompleteError> {
    // The slot is consumed before the exchange; without this the login reads
    // as gone (status `pending_login` false) for the whole OpenAI round-trip.
    let _in_flight = InFlightGuard::new(&app.codex_login);
    let Some((pending, epoch)) = app.codex_login.take_matching(state_param) else {
        return Err(CompleteError::Stale);
    };
    let tokens = codex_oauth::exchange_code(&app.codex_login.endpoints, code, &pending.verifier)
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, "codex code exchange failed");
            CompleteError::Exchange
        })?;
    let Some(refresh_token) = tokens.refresh_token.clone() else {
        return Err(CompleteError::NoRefreshToken);
    };
    match persist_and_sync(app, &tokens, &refresh_token, true, None, Some(epoch)).await {
        Ok(true) => Ok(Completion::SignedIn),
        Ok(false) => Ok(Completion::SignedOutMeanwhile),
        Err(e) => {
            tracing::warn!(error = %e, "codex credential persist failed");
            Err(CompleteError::Persist(e))
        }
    }
}

#[derive(Deserialize)]
struct CompleteRequest {
    redirect_url: String,
}

/// Finishes a sign-in whose redirect landed on the browser's own machine
/// (OpenAI pins it to `localhost:1455`): the user pastes the address that tab
/// ended up on. Authed, unlike the listener — the pasted code is a bearer
/// of nothing until it meets the PKCE verifier the pending login holds.
async fn complete(
    State(state): State<AppState>,
    CurrentUser(_user): CurrentUser,
    Json(body): Json<CompleteRequest>,
) -> Response {
    use axum::http::StatusCode;
    let params = match parse_redirect(&body.redirect_url) {
        Ok(p) => p,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, "invalid_redirect_url", msg),
    };
    if let Some(error) = params.error {
        if let Some(s) = params.state.as_deref() {
            let _ = state.codex_login.take_matching(s);
        }
        return error_response(
            StatusCode::BAD_REQUEST,
            "sign_in_declined",
            &format!("OpenAI declined the sign-in: {error}"),
        );
    }
    let (Some(code), Some(state_param)) = (params.code, params.state) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_url",
            "that address carries no sign-in code",
        );
    };
    match complete_login(&state, &code, &state_param).await {
        Ok(Completion::SignedIn) => Json(serde_json::json!({ "connected": true })).into_response(),
        Ok(Completion::SignedOutMeanwhile) => error_response(
            StatusCode::CONFLICT,
            "signed_out",
            "you signed out while this was completing — sign in again",
        ),
        Err(CompleteError::Stale) => error_response(
            StatusCode::CONFLICT,
            "stale_login",
            "that sign-in link is stale — start the sign-in again",
        ),
        Err(CompleteError::Exchange) => error_response(
            StatusCode::BAD_GATEWAY,
            "exchange_failed",
            "OpenAI rejected the code — start the sign-in again",
        ),
        Err(CompleteError::NoRefreshToken) => error_response(
            StatusCode::BAD_GATEWAY,
            "no_refresh_token",
            "OpenAI returned no refresh token — start the sign-in again",
        ),
        Err(CompleteError::Persist(db::SaveLoginError::CatalogCollisionExhausted)) => {
            error_response(
                StatusCode::CONFLICT,
                "catalog_collision",
                "every model in this account's catalog is already provided by another provider; nothing was saved",
            )
        }
        Err(CompleteError::Persist(db::SaveLoginError::Sqlx(e))) => db_error(e),
    }
}

/// Query params of a pasted redirect: the full
/// `http://localhost:1455/auth/callback?code=…&state=…` address, or just its
/// query with or without the leading `?`.
fn parse_redirect(input: &str) -> Result<CallbackParams, &'static str> {
    let input = input.trim();
    if input.is_empty() {
        return Err("paste the address the sign-in redirected you to");
    }
    let query = match url::Url::parse(input) {
        Ok(u) => u.query().unwrap_or_default().to_string(),
        Err(_) => input.trim_start_matches('?').to_string(),
    };
    let mut params = CallbackParams::default();
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        match &*k {
            "code" => params.code = Some(v.into_owned()),
            "state" => params.state = Some(v.into_owned()),
            "error" => params.error = Some(v.into_owned()),
            _ => {}
        }
    }
    if params.code.is_none() && params.state.is_none() && params.error.is_none() {
        return Err("that address carries no sign-in code");
    }
    Ok(params)
}

/// Store the credential and republish the managed provider. Provider row and
/// refresh token are written in one transaction, so a failure leaves the
/// previous credential intact rather than half-applied.
///
/// `seed_catalog` permits the login to create its managed provider. Static
/// slugs are used only when no catalog is stored yet; a re-login fetch failure
/// keeps the existing catalog and every agent or tier pinned to it.
///
/// `Ok(false)` means a logout landed while this was in flight and the write was
/// abandoned. `expect_logout_epoch` is checked after the catalog fetch, which
/// is itself a network round-trip — checking before it leaves that whole span
/// unguarded.
async fn persist_and_sync(
    app: &AppState,
    tokens: &codex_oauth::TokenSet,
    refresh_token: &str,
    seed_catalog: bool,
    expect_generation: Option<&str>,
    expect_logout_epoch: Option<usize>,
) -> Result<bool, db::SaveLoginError> {
    let fetched = codex_oauth::fetch_models(&app.codex_login.endpoints, &tokens.access_token).await;
    let has_stored_catalog = !managed_model_ids(app).await?.is_empty();
    let models = match (fetched, seed_catalog, has_stored_catalog) {
        (Some(models), _, _) => Some(models),
        (None, true, false) => Some(codex_oauth::fallback_models()),
        (None, _, _) => None,
    };
    persist_selected(
        app,
        tokens,
        refresh_token,
        seed_catalog,
        expect_generation,
        expect_logout_epoch,
        models,
    )
    .await
    .map(|result| result.applied)
}

struct PersistResult {
    applied: bool,
    changed: bool,
    models: Vec<String>,
    last_success_at: i64,
}

#[allow(clippy::too_many_arguments)]
async fn persist_selected(
    app: &AppState,
    tokens: &codex_oauth::TokenSet,
    refresh_token: &str,
    seed_catalog: bool,
    expect_generation: Option<&str>,
    expect_logout_epoch: Option<usize>,
    models: Option<Vec<String>>,
) -> Result<PersistResult, db::SaveLoginError> {
    let claims = tokens
        .id_token
        .as_deref()
        .map(codex_oauth::parse_account_claims)
        .unwrap_or_default();
    let expires_at = chrono::Utc::now()
        .timestamp()
        .saturating_add(tokens.expires_in);
    let models = models.map(|models| filter_reserved_models(app, models));
    let models = models.filter(|models| !models.is_empty());
    let previous = managed_model_ids(app).await?;

    if expect_logout_epoch.is_some_and(|e| e != app.codex_login.logout_epoch()) {
        tracing::warn!("codex sign-in completed after a logout — discarding it");
        return Ok(PersistResult {
            applied: false,
            changed: false,
            models: Vec::new(),
            last_success_at: 0,
        });
    }

    let saved = db::save_managed_provider_login(
        &app.pool,
        &app.credential_key,
        MANAGED_BY,
        DISPLAY_NAME,
        codex_oauth::BASE_URL,
        WIRE_PROTOCOL,
        &tokens.access_token,
        // Every successful catalog reaches the BEGIN IMMEDIATE collision
        // guard, even when its pre-filtered set matches the stored set. Only
        // the transaction has an authoritative view of other providers.
        models.as_deref(),
        seed_catalog,
        db::CodexRefresh {
            token: refresh_token,
            account_id: claims.account_id.as_deref(),
            plan: claims.plan.as_deref(),
            expires_at,
            expect_generation,
        },
    )
    .await?;
    if saved.is_none() {
        return Ok(PersistResult {
            applied: false,
            changed: false,
            models: Vec::new(),
            last_success_at: 0,
        });
    }

    let current = managed_model_ids(app).await?;
    let changed = !same_model_ids(&previous, &current);
    super::custom_providers::rebuild_and_swap(app).await?;
    if changed {
        events::emit(
            &app.events,
            SystemEvent::ModelsUpdated {
                provider: "custom".to_string(),
            },
        );
        super::heal_broken_tiers(app).await;
    }
    let last_success_at = db::get_codex_auth(&app.pool)
        .await?
        .map(|auth| auth.updated_at)
        .unwrap_or_default();
    Ok(PersistResult {
        applied: true,
        changed,
        models: current,
        last_success_at,
    })
}

fn filter_reserved_models(app: &AppState, models: Vec<String>) -> Vec<String> {
    models
        .into_iter()
        .filter(|slug| {
            let reserved = app
                .config
                .genai_name_is_reserved(&format!("{WIRE_PROTOCOL}::{slug}"));
            if reserved {
                tracing::warn!("skipping a Codex model whose name is already taken");
            }
            !reserved
        })
        .collect()
}

fn same_model_ids(left: &[String], right: &[String]) -> bool {
    let left: std::collections::HashSet<_> = left.iter().collect();
    let right: std::collections::HashSet<_> = right.iter().collect();
    left == right
}

#[derive(serde::Serialize)]
struct RefreshModelsResponse {
    changed: bool,
    count: usize,
    added: Vec<String>,
    removed: Vec<String>,
    last_success_at: i64,
}

async fn refresh_models(
    State(state): State<AppState>,
    CurrentUser(_user): CurrentUser,
) -> Response {
    let Ok(_guard) = state.codex_login.model_refresh.try_lock() else {
        return error_response(
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            "refresh_in_progress",
            "a Codex model refresh is already in progress",
        );
    };
    // Held to the end: this path may spend the refresh token too.
    let _lease = match db::user_store::acquire_refresh_lease(&state.pool, "codex").await {
        Ok(Some(lease)) => lease,
        Ok(None) => {
            return error_response(
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                "refresh_in_progress",
                "a Codex model refresh is already in progress",
            )
        }
        Err(e) => return db_error(e),
    };
    let auth = match db::get_codex_auth(&state.pool).await {
        Ok(Some(auth)) if !auth.refresh_failed => auth,
        Ok(Some(_)) => {
            return error_response(
                axum::http::StatusCode::CONFLICT,
                "relogin_required",
                "reconnect Codex before refreshing models",
            )
        }
        Ok(None) => {
            return error_response(
                axum::http::StatusCode::CONFLICT,
                "not_connected",
                "connect Codex before refreshing models",
            )
        }
        Err(e) => return db_error(e),
    };
    let before = match managed_model_ids(&state).await {
        Ok(models) => models,
        Err(e) => return db_error(e),
    };
    let Some((refresh_token, generation)) =
        (match db::get_codex_refresh_state(&state.pool, &state.credential_key).await {
            Ok(state) => state,
            Err(e) => return db_error(e),
        })
    else {
        return error_response(
            axum::http::StatusCode::CONFLICT,
            "relogin_required",
            "reconnect Codex before refreshing models",
        );
    };

    let tokens = if should_attempt_refresh(&auth, chrono::Utc::now().timestamp()) {
        match codex_oauth::refresh_tokens(&state.codex_login.endpoints, &refresh_token).await {
            Ok(tokens) => tokens,
            Err(_) => {
                return error_response(
                    axum::http::StatusCode::BAD_GATEWAY,
                    "token_refresh_failed",
                    "Codex authentication could not be refreshed; try again",
                )
            }
        }
    } else {
        let access_token = match db::get_managed_provider_access_token(
            &state.pool,
            &state.credential_key,
            MANAGED_BY,
        )
        .await
        {
            Ok(Some(token)) => token,
            Ok(None) => {
                return error_response(
                    axum::http::StatusCode::CONFLICT,
                    "relogin_required",
                    "reconnect Codex before refreshing models",
                )
            }
            Err(e) => return db_error(e),
        };
        codex_oauth::TokenSet {
            access_token,
            refresh_token: None,
            id_token: None,
            expires_in: auth
                .expires_at
                .saturating_sub(chrono::Utc::now().timestamp()),
        }
    };
    let Some(models) =
        codex_oauth::fetch_models(&state.codex_login.endpoints, &tokens.access_token).await
    else {
        return error_response(
            axum::http::StatusCode::BAD_GATEWAY,
            "catalog_refresh_failed",
            "Codex models could not be refreshed; the previous list was kept",
        );
    };
    let models = filter_reserved_models(&state, models);
    if models.is_empty() {
        return error_response(
            axum::http::StatusCode::BAD_GATEWAY,
            "catalog_refresh_failed",
            "Codex models could not be refreshed; the previous list was kept",
        );
    }
    let next_refresh = tokens.refresh_token.clone().unwrap_or(refresh_token);
    let result = match persist_selected(
        &state,
        &tokens,
        &next_refresh,
        false,
        Some(&generation),
        None,
        Some(models.clone()),
    )
    .await
    {
        Ok(result) if result.applied => result,
        Ok(_) => {
            return error_response(
                axum::http::StatusCode::CONFLICT,
                "login_changed",
                "the Codex login changed during refresh; try again",
            )
        }
        Err(db::SaveLoginError::CatalogCollisionExhausted) => {
            return error_response(
                axum::http::StatusCode::CONFLICT,
                "catalog_collision",
                "every refreshed Codex model is already provided by another provider; the previous list was kept",
            )
        }
        Err(db::SaveLoginError::Sqlx(e)) => return db_error(e),
    };
    let before_set: std::collections::HashSet<_> = before.iter().cloned().collect();
    let after_set: std::collections::HashSet<_> = result.models.iter().cloned().collect();
    let mut added: Vec<_> = after_set.difference(&before_set).cloned().collect();
    let mut removed: Vec<_> = before_set.difference(&after_set).cloned().collect();
    added.sort();
    removed.sort();
    Json(RefreshModelsResponse {
        changed: result.changed,
        count: after_set.len(),
        added,
        removed,
        last_success_at: result.last_success_at,
    })
    .into_response()
}

/// Terminal page for the browser tab; no styling beyond a readable line.
fn done_page(message: &str) -> Response {
    let escaped = html_escape(message);
    Html(format!(
        "<!doctype html><meta charset=\"utf-8\"><title>Saturn</title>\
         <body style=\"font-family:system-ui;padding:3rem;background:#0b0b0d;color:#f2e9d8\">\
         <p>{escaped}</p></body>"
    ))
    .into_response()
}

/// The message can carry a provider-supplied `error` string.
fn html_escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Renew the access token before it lapses. Runs only when the feature is on.
/// A refresh rejection, or an unreadable stored token, flags the credential so
/// the UI can prompt a re-login; the stale token stays in place and dispatch
/// surfaces the provider's own 401.
pub async fn run_refresh_loop(state: AppState) {
    let mut ticker = tokio::time::interval(Duration::from_secs(60));
    loop {
        ticker.tick().await;
        if let Err(e) = refresh_if_due(&state).await {
            tracing::warn!(error = %e, "codex refresh tick failed");
        }
    }
}

/// One refresh tick. `Ok(false)` covers every outcome but a reached issuer:
/// nothing stored, nothing due, flagged, or the attempt failed.
pub async fn refresh_if_due(state: &AppState) -> Result<bool, sqlx::Error> {
    // Another runtime sharing the user store may be spending the same
    // rotating refresh token; the stored token is re-read under the lease.
    let Some(lease) = db::user_store::acquire_refresh_lease(&state.pool, "codex").await? else {
        return Ok(false);
    };
    let refreshed = refresh_leased(state).await;
    lease.release().await;
    refreshed
}

async fn refresh_leased(state: &AppState) -> Result<bool, sqlx::Error> {
    let Some(auth) = db::get_codex_auth(&state.pool).await? else {
        return Ok(false);
    };
    if !should_attempt_refresh(&auth, chrono::Utc::now().timestamp()) {
        return Ok(false);
    }
    let Some((refresh_token, generation)) =
        db::get_codex_refresh_state(&state.pool, &state.credential_key).await?
    else {
        return Ok(false);
    };

    match codex_oauth::refresh_tokens(&state.codex_login.endpoints, &refresh_token).await {
        Ok(tokens) => {
            // OpenAI may or may not rotate; keep the old token when it doesn't.
            let next_refresh = tokens.refresh_token.clone().unwrap_or(refresh_token);
            match persist_and_sync(
                state,
                &tokens,
                &next_refresh,
                false,
                Some(&generation),
                None,
            )
            .await
            {
                Ok(_) => Ok(true),
                // The stored catalog and pins were kept; the next tick retries.
                Err(db::SaveLoginError::CatalogCollisionExhausted) => {
                    tracing::warn!(
                        "codex catalog refresh aborted: every model is claimed by another provider"
                    );
                    Ok(false)
                }
                Err(db::SaveLoginError::Sqlx(e)) => Err(e),
            }
        }
        // Only a rejection latches. A blip inside the 5-minute skew window
        // would otherwise disable auto-refresh until a manual re-login.
        Err(e) if is_credential_rejection(&e) => {
            tracing::warn!(error = %e, "codex token rejected — re-login required");
            if db::mark_codex_refresh_failed_for(&state.pool, &generation).await? {
                // Authoritative invalidation: mounted clients close
                // authenticated actions now instead of on their next 409.
                events::emit(&state.events, SystemEvent::CodexAuthInvalidated {});
            }
            Ok(false)
        }
        Err(e) => {
            tracing::warn!(error = %e, "codex token refresh failed — retrying next tick");
            Ok(false)
        }
    }
}

/// Whether a bind host keeps the callback listener unreachable from outside
/// the guest. Bare hostnames are assumed routable — only the literals are.
fn is_loopback_host(host: &str) -> bool {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    // Parse rather than match literals: 127.0.0.2 and 0:0:0:0:0:0:0:1 are
    // loopback too, and a missed one silently hangs the sign-in.
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => host == "localhost",
    }
}

/// Whether the issuer refused the credential itself rather than failing to
/// answer. Only these are unrecoverable without a re-login — 403/408/429 are
/// throttling or edge responses, and latching on one would disable
/// auto-refresh for good over a rate limit.
fn is_credential_rejection(err: &codex_oauth::CodexError) -> bool {
    matches!(
        err,
        codex_oauth::CodexError::Status { status, .. } if matches!(status, 400 | 401)
    )
}

/// Whether this tick should reach the issuer at all. A flagged credential
/// only recovers through a re-login, so retrying it burns a request and a
/// warn line every minute, forever.
fn should_attempt_refresh(auth: &db::CodexAuth, now: i64) -> bool {
    !auth.refresh_failed && refresh_is_due(auth.expires_at, now)
}

/// Refresh once the token is inside the skew window (or already expired).
fn refresh_is_due(expires_at: i64, now: i64) -> bool {
    expires_at - now <= REFRESH_SKEW_SECS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_redirect_parses_full_url_bare_query_and_encoded_values() {
        let full =
            parse_redirect(" http://localhost:1455/auth/callback?code=ab%2Fcd&state=st-1&x=y ")
                .unwrap();
        assert_eq!(full.code.as_deref(), Some("ab/cd"));
        assert_eq!(full.state.as_deref(), Some("st-1"));
        assert!(full.error.is_none());

        let bare = parse_redirect("code=abc&state=st").unwrap();
        assert_eq!(bare.code.as_deref(), Some("abc"));
        let questioned = parse_redirect("?code=abc&state=st").unwrap();
        assert_eq!(questioned.state.as_deref(), Some("st"));

        let declined =
            parse_redirect("http://localhost:1455/auth/callback?error=denied&state=st").unwrap();
        assert_eq!(declined.error.as_deref(), Some("denied"));
    }

    #[test]
    fn pasted_redirect_rejects_blank_and_codeless_input() {
        assert!(parse_redirect("   ").is_err());
        assert!(parse_redirect("not a redirect").is_err());
        assert!(parse_redirect("http://localhost:1455/auth/callback").is_err());
    }

    fn pending(state: &str) -> PendingLogin {
        PendingLogin {
            state: state.to_string(),
            verifier: "verifier".to_string(),
            started: Instant::now(),
        }
    }

    #[test]
    fn callback_state_must_match_exactly() {
        let login = CodexLoginState::default();
        login.put(pending("expected"));
        assert!(login.take_matching("wrong").is_none());
        assert!(login.take_matching("expected").is_some());
    }

    #[test]
    fn a_consumed_login_cannot_be_replayed() {
        let login = CodexLoginState::default();
        login.put(pending("st"));
        assert!(login.take_matching("st").is_some());
        assert!(login.take_matching("st").is_none());
    }

    #[test]
    fn an_expired_login_is_rejected() {
        let login = CodexLoginState::default();
        login.put(PendingLogin {
            state: "st".to_string(),
            verifier: "v".to_string(),
            started: Instant::now() - LOGIN_TTL - Duration::from_secs(1),
        });
        assert!(login.take_matching("st").is_none());
    }

    #[test]
    fn a_second_start_supersedes_the_first() {
        let login = CodexLoginState::default();
        login.put(pending("first"));
        login.put(pending("second"));
        assert!(login.take_matching("first").is_none());
        assert!(login.take_matching("second").is_some());
    }

    /// The listener shuts down on this signal, so a second `start` must keep
    /// it alive past the first login's deadline rather than drop the port.
    #[test]
    fn a_second_start_keeps_the_listener_alive_past_the_first_deadline() {
        let login = CodexLoginState::default();
        login.put(PendingLogin {
            state: "first".to_string(),
            verifier: "v".to_string(),
            started: Instant::now() - LOGIN_TTL - Duration::from_secs(1),
        });
        assert!(!login.has_live_pending());

        login.put(pending("second"));

        assert!(login.has_live_pending());
        login.clear_if_expired();
        assert!(
            login.take_matching("second").is_some(),
            "expiry cleanup must not clobber a login started meanwhile"
        );
    }

    #[test]
    fn expiry_cleanup_drops_only_a_dead_login() {
        let login = CodexLoginState::default();
        login.put(PendingLogin {
            state: "stale".to_string(),
            verifier: "v".to_string(),
            started: Instant::now() - LOGIN_TTL - Duration::from_secs(1),
        });
        login.clear_if_expired();
        assert!(!login.has_live_pending());
    }

    /// A consumed login ends the listener's shutdown wait, freeing port 1455
    /// for the `codex` CLI instead of holding it for the full TTL.
    #[test]
    fn consuming_a_login_ends_the_listener_wait() {
        let login = CodexLoginState::default();
        login.put(pending("st"));
        assert!(login.has_live_pending());
        login.take_matching("st").unwrap();
        assert!(!login.has_live_pending());
    }

    /// The teardown check and the release must be one step: a login that
    /// arrives while the listener drains has to keep the slot, or `start`
    /// hands back an authorize URL with nothing bound to answer it.
    #[test]
    fn the_slot_is_not_released_while_a_login_still_needs_it() {
        let login = CodexLoginState::default();
        assert!(login.claim_listener());
        login.put(pending("live"));

        assert!(!login.release_listener_if_idle());
        assert!(
            !login.claim_listener(),
            "the slot must still be held for the live login"
        );

        login.take_matching("live").unwrap();
        assert!(login.release_listener_if_idle());
        assert!(login.claim_listener());
    }

    /// The pending slot is consumed at the top of the callback, so only the
    /// in-flight count keeps the listener up for the rest of the exchange.
    #[test]
    fn an_in_flight_callback_holds_the_listener_open() {
        let login = CodexLoginState::default();
        assert!(login.claim_listener());
        login.put(pending("st"));
        let guard = InFlightGuard::new(&login);
        login.take_matching("st").unwrap();

        assert!(login.has_live_pending(), "exchange still running");
        assert!(!login.release_listener_if_idle());

        drop(guard);
        assert!(!login.has_live_pending());
        assert!(login.release_listener_if_idle());
    }

    #[test]
    fn listener_slot_admits_one_holder_until_released() {
        let login = CodexLoginState::default();
        assert!(login.claim_listener());
        assert!(!login.claim_listener());
        login.release_listener();
        assert!(login.claim_listener());
    }

    #[test]
    fn loopback_binds_are_rejected_as_unreachable_callback_hosts() {
        for host in ["127.0.0.1", "::1", "[::1]", "localhost", " 127.0.0.1 "] {
            assert!(is_loopback_host(host), "{host} cannot receive the forward");
        }
        for host in ["0.0.0.0", "::", "192.168.1.10"] {
            assert!(!is_loopback_host(host), "{host} is reachable");
        }
    }

    /// Only the issuer refusing the credential is unrecoverable. Latching on a
    /// timeout, a throttle, or a 5xx would disable auto-refresh for good over
    /// a transient blip.
    #[test]
    fn only_a_credential_rejection_latches_the_relogin_flag() {
        use crate::codex_oauth::CodexError;
        for status in [400, 401] {
            assert!(is_credential_rejection(&CodexError::Status { status }));
        }

        let transient = [
            CodexError::Http("connection refused".to_string()),
            CodexError::Malformed("not json".to_string()),
            CodexError::Status { status: 403 },
            CodexError::Status { status: 408 },
            CodexError::Status { status: 429 },
            CodexError::Status { status: 503 },
        ];
        for err in transient {
            assert!(
                !is_credential_rejection(&err),
                "{err} must be retried, not latched"
            );
        }
    }

    fn auth(expires_at: i64, refresh_failed: bool) -> db::CodexAuth {
        db::CodexAuth {
            account_id: None,
            plan: None,
            expires_at,
            refresh_failed,
            updated_at: 0,
        }
    }

    #[test]
    fn a_flagged_credential_is_never_attempted() {
        let now = 1_000_000;
        assert!(!should_attempt_refresh(&auth(0, true), now));
        assert!(
            should_attempt_refresh(&auth(0, false), now),
            "an expired-but-healthy credential must still be attempted"
        );
    }

    #[test]
    fn a_healthy_credential_outside_the_window_is_left_alone() {
        let now = 1_000_000;
        let far = now + REFRESH_SKEW_SECS + 1;
        assert!(!should_attempt_refresh(&auth(far, false), now));
    }

    #[test]
    fn refresh_fires_inside_the_skew_window_and_after_expiry() {
        let now = 1_000_000;
        assert!(!refresh_is_due(now + REFRESH_SKEW_SECS + 1, now));
        assert!(refresh_is_due(now + REFRESH_SKEW_SECS, now));
        assert!(refresh_is_due(now - 1, now));
    }

    #[test]
    fn done_page_escapes_a_provider_supplied_error() {
        let escaped = html_escape("<script>alert('x')</script>");
        assert!(!escaped.contains("<script>"));
        assert!(escaped.contains("&lt;script&gt;"));
    }
}
