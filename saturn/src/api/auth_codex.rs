//! Codex (ChatGPT subscription) sign-in — self-host only.
//!
//! The access token becomes the key of a managed `custom_providers` row, so
//! dispatch reads it through the override map. The callback listener answers
//! unauthenticated on its own port, only while a login is live: the `codex`
//! CLI needs 1455 too.

use super::oauth_common::{self, PendingLogin, LOGIN_TTL};
use super::{ApiError, AppState};
use crate::api::auth::CurrentUser;
use crate::codex_oauth::{self, REDIRECT_PATH, REDIRECT_PORT};
use crate::db;
use crate::events::{self, SystemEvent};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;

/// `custom_providers.managed_by` tag for the row this flow owns.
pub const MANAGED_BY: &str = "codex";
const DISPLAY_NAME: &str = "Codex";
const WIRE_PROTOCOL: &str = "openai_resp";
/// How often the listener re-checks whether its login is still live.
const LISTENER_POLL: Duration = Duration::from_secs(1);
/// Ceiling on one listener's life, drain included; must exceed the login TTL.
const LISTENER_DRAIN_MAX: Duration = Duration::from_secs(660);
/// Outlasts the token and catalog requests of a live lease holder.
const LEASE_PATIENCE: Duration = Duration::from_secs(75);
/// How often a pasted address asks whether its own exchange has ended.
const EXCHANGE_POLL: Duration = Duration::from_millis(100);
/// Renew this far ahead of expiry so a turn never starts on a dying token.
const REFRESH_SKEW_SECS: i64 = 300;

/// Login-flow state shared by the API and the callback listener's own port.
/// Pending slot and listener flag share one mutex: release must be atomic
/// with the re-check for a login that arrived during the drain.
#[derive(Clone, Default)]
pub struct CodexLoginState {
    inner: Arc<Mutex<LoginSlots>>,
    /// Callbacks mid-exchange; keeps the listener up once `pending` is taken.
    in_flight: Arc<AtomicUsize>,
    /// Where the flow talks to; tests point it at a local fake issuer.
    endpoints: Arc<codex_oauth::Endpoints>,
    /// Manual refreshes are rate-limited to one provider request at a time.
    model_refresh: Arc<tokio::sync::Mutex<()>>,
    /// Held while a token that Codex refused is renewed.
    renewal: Arc<tokio::sync::Mutex<()>>,
}

impl CodexLoginState {
    /// Drive the flow against a stand-in issuer + backend.
    pub fn with_endpoints(endpoints: codex_oauth::Endpoints) -> Self {
        Self {
            endpoints: Arc::new(endpoints),
            ..Self::default()
        }
    }

    /// Park a login without binding port 1455; returns its state nonce and
    /// PKCE challenge.
    pub fn begin_login_for_test(&self) -> (String, String) {
        let pkce = oauth_common::new_pkce();
        let csrf = oauth_common::random_token();
        self.put(PendingLogin::new(csrf.clone(), pkce.verifier));
        (csrf, pkce.challenge)
    }

    /// Whether the listener would still refuse to shut down.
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
    spent: Option<SpentLogin>,
    /// True while the callback listener owns port 1455.
    listener_live: bool,
    /// Bumped by every sign-out, under the same mutex as `pending`.
    logout_epoch: usize,
}

/// The login last taken from `pending`.
struct SpentLogin {
    state: String,
    at: Instant,
    /// Set once its credential is stored.
    signed_in: Option<codex_oauth::AccountClaims>,
    declined: bool,
}

/// How a sign-in ended, whatever credential is stored.
#[derive(serde::Serialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
enum SignInOutcome {
    Succeeded,
    /// OpenAI answered the consent with an error.
    Declined,
    Failed,
}

/// Keeps the listener alive for one callback; drop releases it even on panic.
struct InFlightGuard(Arc<AtomicUsize>);

impl InFlightGuard {
    fn new(state: &CodexLoginState) -> Self {
        state.in_flight.fetch_add(1, SeqCst);
        Self(state.in_flight.clone())
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
    }
}

impl CodexLoginState {
    fn lock(&self) -> std::sync::MutexGuard<'_, LoginSlots> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn put(&self, login: PendingLogin) {
        let mut slots = self.lock();
        slots.pending = Some(login);
        slots.spent = None;
    }

    /// Takes the pending login iff `state` matches and it has not expired,
    /// with the epoch read under the same lock so no sign-out lands between.
    fn take_matching(&self, state: &str) -> Option<(PendingLogin, usize)> {
        let mut slots = self.lock();
        let login = oauth_common::take_matching(&mut slots.pending, state)?;
        slots.spent = Some(SpentLogin {
            state: login.state.clone(),
            at: Instant::now(),
            signed_in: None,
            declined: false,
        });
        Some((login, slots.logout_epoch))
    }

    /// Spends the login that `state` names as declined; false if none matches.
    fn decline(&self, state: &str) -> bool {
        let mut slots = self.lock();
        let matched = oauth_common::take_matching(&mut slots.pending, state);
        let Some(login) = matched else {
            return false;
        };
        slots.spent = Some(SpentLogin {
            state: login.state,
            at: Instant::now(),
            signed_in: None,
            declined: true,
        });
        true
    }

    /// Whether a login is still live, else how the last one ended.
    fn progress(&self) -> (bool, Option<SignInOutcome>) {
        let slots = self.lock();
        if self.busy(&slots) {
            return (true, None);
        }
        let spent = slots.spent.as_ref();
        let outcome = spent.filter(|s| s.at.elapsed() < LOGIN_TTL).map(|spent| {
            if spent.signed_in.is_some() {
                SignInOutcome::Succeeded
            } else if spent.declined {
                SignInOutcome::Declined
            } else {
                SignInOutcome::Failed
            }
        });
        (false, outcome)
    }

    /// Records that `state` signed in, unless a sign-out or a newer login has
    /// replaced it.
    fn complete(&self, state: &str, account: codex_oauth::AccountClaims) {
        let mut slots = self.lock();
        if let Some(spent) = slots.spent.as_mut().filter(|spent| spent.state == state) {
            spent.signed_in = Some(account);
        }
    }

    /// Reads the login that `state` spent, for as long as it is remembered.
    fn spent<T>(&self, state: &str, read: impl FnOnce(&SpentLogin) -> T) -> Option<T> {
        let slots = self.lock();
        let spent = slots.spent.as_ref()?;
        let named = spent.at.elapsed() < LOGIN_TTL
            && bool::from(spent.state.as_bytes().ct_eq(state.as_bytes()));
        named.then(|| read(spent))
    }

    /// Whether the login that `state` spent is still being exchanged.
    fn is_exchanging(&self, state: &str) -> bool {
        self.in_flight.load(SeqCst) > 0
            && self.spent(state, |spent| spent.signed_in.is_none()) == Some(true)
    }

    /// Clears only `state`, never a login a concurrent `start` put there.
    fn clear_if_state(&self, state: &str) {
        let mut slots = self.lock();
        if slots.pending.as_ref().is_some_and(|p| p.state == state) {
            slots.pending = None;
        }
    }

    /// Whether the listener still has work; call under the `slots` lock.
    fn busy(&self, slots: &LoginSlots) -> bool {
        self.in_flight.load(SeqCst) > 0 || slots.pending.as_ref().is_some_and(PendingLogin::is_live)
    }

    fn has_live_pending(&self) -> bool {
        self.busy(&self.lock())
    }

    fn clear_if_expired(&self) {
        let mut slots = self.lock();
        if slots.pending.as_ref().is_some_and(|p| !p.is_live()) {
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

    /// Releases the slot unless a login still needs it; `true` means released.
    /// Atomic, so a racing `start` keeps this listener or claims a fresh one.
    fn release_listener_if_idle(&self) -> bool {
        let mut slots = self.lock();
        if self.busy(&slots) {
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

    /// Retires the epoch and drops every login in one critical section, so no
    /// callback pairs a live login with the retired epoch.
    fn begin_sign_out(&self) {
        let mut slots = self.lock();
        slots.logout_epoch += 1;
        slots.pending = None;
        slots.spent = None;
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

#[derive(serde::Serialize, Default)]
struct StatusResponse {
    connected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    account_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan: Option<String>,
    /// True once a refresh has failed: dispatch keeps erroring until re-login.
    needs_relogin: bool,
    /// A login is parked or mid-exchange; the client polls while this holds.
    pending_login: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_sign_in: Option<SignInOutcome>,
    models: Vec<String>,
}

async fn status(State(state): State<AppState>) -> Result<Json<StatusResponse>, ApiError> {
    let (pending_login, last_sign_in) = state.codex_login.progress();
    let Some(auth) = db::get_codex_auth(&state.pool).await? else {
        return Ok(Json(StatusResponse {
            pending_login,
            last_sign_in,
            ..Default::default()
        }));
    };
    Ok(Json(StatusResponse {
        connected: true,
        account_id: auth.account_id,
        plan: auth.plan,
        needs_relogin: auth.refresh_failed,
        pending_login,
        last_sign_in,
        models: db::managed_model_ids(&state.pool, MANAGED_BY).await?,
    }))
}

async fn start(
    State(state): State<AppState>,
    CurrentUser(_user): CurrentUser,
) -> Result<Json<Value>, ApiError> {
    // Native must bind loopback, or the unauthenticated callback port is
    // exposed; in a guest, loopback is unreachable from the host's browser.
    let loopback = is_loopback_host(&state.config.api.host);
    if state.config.selfhost.native && !loopback {
        return Err(ApiError::conflict(
            "callback_exposed",
            "native Saturn must bind the API to loopback to use ChatGPT sign-in",
        ));
    }
    if loopback && !state.config.selfhost.native {
        return Err(ApiError::conflict(
            "callback_unreachable",
            "the API is bound to loopback, so the OpenAI callback cannot reach it — \
             bind 0.0.0.0 to use ChatGPT sign-in",
        ));
    }
    let pkce = oauth_common::new_pkce();
    let csrf = oauth_common::random_token();
    let url = codex_oauth::authorize_url(&state.codex_login.endpoints, &pkce.challenge, &csrf);

    state
        .codex_login
        .put(PendingLogin::new(csrf.clone(), pkce.verifier));

    if state.codex_login.claim_listener() {
        if let Err(e) = spawn_callback_listener(state.clone()).await {
            state.codex_login.release_listener();
            state.codex_login.clear_if_state(&csrf);
            return Err(ApiError::conflict(
                "callback_port_unavailable",
                format!(
                    "could not bind the OpenAI-mandated callback port {REDIRECT_PORT}: {e}. \
                     Free it (a running `codex login` holds it) and try again."
                ),
            ));
        }
    }
    Ok(Json(json!({ "authorize_url": url })))
}

async fn logout(
    State(state): State<AppState>,
    CurrentUser(_user): CurrentUser,
) -> Result<StatusCode, ApiError> {
    sign_out(&state).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The route's sign-out, callable while a callback is mid-exchange.
pub async fn logout_for_test(state: &AppState) {
    sign_out(state).await.expect("sign-out");
}

async fn sign_out(state: &AppState) -> Result<(), sqlx::Error> {
    // Before the delete, so a callback mid-exchange cannot store afterwards.
    state.codex_login.begin_sign_out();
    db::delete_codex_login(&state.pool, MANAGED_BY).await?;
    oauth_common::publish_models(state, true).await
}

/// Binds the callback listener on the one port OpenAI's registration accepts.
async fn spawn_callback_listener(state: AppState) -> std::io::Result<()> {
    // In a guest, the API host is where the launcher's forward lands.
    let addr = format!("{}:{REDIRECT_PORT}", state.config.api.host);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!("codex oauth callback listening on http://{addr}{REDIRECT_PATH}");

    tokio::spawn(async move {
        let mut listener = listener;
        loop {
            let app = callback_router(state.clone());
            // Polled: a second `start` extends the deadline, and a completed
            // login closes this unauthenticated route at once.
            let shutdown = {
                let login = state.codex_login.clone();
                async move {
                    while login.has_live_pending() {
                        tokio::time::sleep(LISTENER_POLL).await;
                    }
                    login.clear_if_expired();
                }
            };
            // Bounded: a half-open connection must not hold the slot forever.
            let serve = axum::serve(listener, app).with_graceful_shutdown(shutdown);
            match tokio::time::timeout(LISTENER_DRAIN_MAX, serve).await {
                Ok(Err(e)) => tracing::warn!(error = %e, "codex oauth callback listener stopped"),
                Err(_) => tracing::warn!("codex oauth callback listener drain timed out"),
                Ok(Ok(())) => {}
            }
            // Release only once the socket is gone; a login that arrived
            // during the drain is served by the next iteration.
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
    // Held for the whole request, or the listener shuts down mid-exchange.
    let _in_flight = InFlightGuard::new(&app.codex_login);
    // Unauthenticated: only a matching `state` may consume a pending login.
    if let Some(error) = params.error {
        match params.state.as_deref() {
            Some(s) if app.codex_login.decline(s) => {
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

/// Consumes the login `state_param` names, exchanges `code` and stores it.
async fn complete_login(
    app: &AppState,
    code: &str,
    state_param: &str,
) -> Result<Completion, CompleteError> {
    // Keeps `pending_login` true once the slot is consumed.
    let _in_flight = InFlightGuard::new(&app.codex_login);
    let Some((pending, logout_epoch)) = app.codex_login.take_matching(state_param) else {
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
    let origin = Origin::SignIn { logout_epoch };
    match persist_and_sync(app, &tokens, &refresh_token, None, origin).await {
        Ok(true) => {
            app.codex_login
                .complete(&pending.state, account_claims(&tokens));
            Ok(Completion::SignedIn)
        }
        Ok(false) => Ok(Completion::SignedOutMeanwhile),
        Err(e) => {
            tracing::warn!(error = %e, "codex credential persist failed");
            Err(CompleteError::Persist(e))
        }
    }
}

/// Whether `state_param` was spent by the sign-in whose credential still works,
/// once its exchange has ended. For authenticated callers only: the callback
/// page must not tell this apart.
async fn already_signed_in(app: &AppState, state_param: &str) -> Result<bool, sqlx::Error> {
    let login = &app.codex_login;
    let exchanged = async {
        while login.is_exchanging(state_param) {
            tokio::time::sleep(EXCHANGE_POLL).await;
        }
    };
    let _ = tokio::time::timeout(LEASE_PATIENCE, exchanged).await;
    let account = login.spent(state_param, |spent| {
        spent.signed_in.as_ref().map(|to| to.account_id.clone())
    });
    let Some(account_id) = account.flatten() else {
        return Ok(false);
    };
    // Another canvas may have replaced it, or the issuer refused it since.
    let auth = db::get_codex_auth(&app.pool).await?;
    Ok(auth.is_some_and(|auth| !auth.refresh_failed && auth.account_id == account_id))
}

#[derive(Deserialize)]
struct CompleteRequest {
    redirect_url: String,
}

/// Finishes a sign-in whose `localhost:1455` redirect landed on the browser's
/// own machine: the user pastes the address that tab ended up on.
async fn complete(
    State(state): State<AppState>,
    CurrentUser(_user): CurrentUser,
    Json(body): Json<CompleteRequest>,
) -> Result<Json<Value>, ApiError> {
    let invalid = |message: &str| ApiError::bad_request("invalid_redirect_url", message);
    let params = parse_redirect(&body.redirect_url).map_err(invalid)?;
    if let Some(error) = params.error {
        if let Some(s) = params.state.as_deref() {
            state.codex_login.decline(s);
        }
        return Err(ApiError::bad_request(
            "sign_in_declined",
            format!("OpenAI declined the sign-in: {error}"),
        ));
    }
    let (Some(code), Some(state_param)) = (params.code, params.state) else {
        return Err(invalid("that address carries no sign-in code"));
    };
    let gateway = |code: &str, message: &str| ApiError::new(StatusCode::BAD_GATEWAY, code, message);
    match complete_login(&state, &code, &state_param).await {
        Ok(Completion::SignedIn) => Ok(Json(json!({ "connected": true }))),
        Ok(Completion::SignedOutMeanwhile) => Err(ApiError::conflict(
            "signed_out",
            "you signed out while this was completing — sign in again",
        )),
        // The redirect can reach the listener before the user pastes it.
        Err(CompleteError::Stale) if already_signed_in(&state, &state_param).await? => {
            Ok(Json(json!({ "connected": true })))
        }
        Err(CompleteError::Stale) => Err(ApiError::conflict(
            "stale_login",
            "that sign-in link is stale — start the sign-in again",
        )),
        Err(CompleteError::Exchange) => Err(gateway(
            "exchange_failed",
            "OpenAI rejected the code — start the sign-in again",
        )),
        Err(CompleteError::NoRefreshToken) => Err(gateway(
            "no_refresh_token",
            "OpenAI returned no refresh token — start the sign-in again",
        )),
        Err(CompleteError::Persist(db::SaveLoginError::CatalogCollisionExhausted)) => {
            Err(ApiError::conflict(
                "catalog_collision",
                "every model in this account's catalog is already provided by another provider; nothing was saved",
            ))
        }
        Err(CompleteError::Persist(db::SaveLoginError::Sqlx(e))) => Err(e.into()),
    }
}

/// Params of a pasted redirect: the full address, or its query with or
/// without the leading `?`.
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

/// What a token set came from, with the marker proving it is still current.
#[derive(Clone, Copy)]
enum Origin<'a> {
    /// May create the managed provider; void after a later sign-out.
    SignIn { logout_epoch: usize },
    /// Void once a newer login replaced this credential generation.
    Refresh { generation: &'a str },
}

/// Stores credential and catalog in one transaction; `Ok(false)` means the
/// login was signed out or replaced meanwhile and nothing was written.
/// `account` is the one known before `tokens`, which may name none.
async fn persist_and_sync(
    app: &AppState,
    tokens: &codex_oauth::TokenSet,
    refresh_token: &str,
    account: Option<&str>,
    origin: Origin<'_>,
) -> Result<bool, db::SaveLoginError> {
    let fetched = codex_oauth::fetch_models(&app.codex_login.endpoints, tokens, account).await;
    let previous = db::managed_model_ids(&app.pool, MANAGED_BY).await?;
    // Fallback slugs only seed a first login: a stored catalog keeps its pins.
    let models = match origin {
        Origin::SignIn { .. } if previous.is_empty() => {
            Some(fetched.unwrap_or_else(codex_oauth::fallback_models))
        }
        _ => fetched,
    };
    persist_selected(app, tokens, refresh_token, origin, models, &previous)
        .await
        .map(|result| result.applied)
}

#[derive(Default)]
struct PersistResult {
    applied: bool,
    changed: bool,
    models: Vec<String>,
    last_success_at: i64,
}

async fn persist_selected(
    app: &AppState,
    tokens: &codex_oauth::TokenSet,
    refresh_token: &str,
    origin: Origin<'_>,
    models: Option<Vec<String>>,
    previous: &[String],
) -> Result<PersistResult, db::SaveLoginError> {
    let claims = account_claims(tokens);
    let expires_at = chrono::Utc::now()
        .timestamp()
        .saturating_add(tokens.expires_in);
    let models = models.map(|models| filter_reserved_models(app, models));
    let models = models.filter(|models| !models.is_empty());

    // Checked after the catalog fetch so a logout during it still counts.
    let (seed_catalog, expect_generation) = match origin {
        Origin::SignIn { logout_epoch } => {
            if logout_epoch != app.codex_login.logout_epoch() {
                tracing::warn!("codex sign-in completed after a logout — discarding it");
                return Ok(PersistResult::default());
            }
            (true, None)
        }
        Origin::Refresh { generation } => (false, Some(generation)),
    };

    let saved = db::save_managed_provider_login(
        &app.pool,
        &app.credential_key,
        MANAGED_BY,
        DISPLAY_NAME,
        codex_oauth::BASE_URL,
        WIRE_PROTOCOL,
        &tokens.access_token,
        // Passed even when unchanged: only the transaction can see collisions.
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
        return Ok(PersistResult::default());
    }

    let current = db::managed_model_ids(&app.pool, MANAGED_BY).await?;
    let changed = !same_model_ids(previous, &current);
    oauth_common::publish_models(app, changed).await?;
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

fn account_claims(tokens: &codex_oauth::TokenSet) -> codex_oauth::AccountClaims {
    let id_token = tokens.id_token.as_deref();
    id_token
        .map(codex_oauth::parse_account_claims)
        .unwrap_or_default()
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
) -> Result<Json<RefreshModelsResponse>, ApiError> {
    let in_progress = || {
        ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "refresh_in_progress",
            "a Codex model refresh is already in progress",
        )
    };
    let relogin = || {
        ApiError::conflict(
            "relogin_required",
            "reconnect Codex before refreshing models",
        )
    };
    let catalog_failed = || {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "catalog_refresh_failed",
            "Codex models could not be refreshed; the previous list was kept",
        )
    };
    let Ok(_guard) = state.codex_login.model_refresh.try_lock() else {
        return Err(in_progress());
    };
    // Held to the end: this path may spend the refresh token too.
    let _lease = db::user_store::acquire_refresh_lease(&state.pool, "codex")
        .await?
        .ok_or_else(in_progress)?;
    let auth = match db::get_codex_auth(&state.pool).await? {
        Some(auth) if !auth.refresh_failed => auth,
        Some(_) => return Err(relogin()),
        None => {
            return Err(ApiError::conflict(
                "not_connected",
                "connect Codex before refreshing models",
            ))
        }
    };
    let before = db::managed_model_ids(&state.pool, MANAGED_BY).await?;
    let (refresh_token, generation) =
        db::get_codex_refresh_state(&state.pool, &state.credential_key)
            .await?
            .ok_or_else(relogin)?;

    let tokens = if should_attempt_refresh(&auth, chrono::Utc::now().timestamp()) {
        codex_oauth::refresh_tokens(&state.codex_login.endpoints, &refresh_token)
            .await
            .map_err(|_| {
                ApiError::new(
                    StatusCode::BAD_GATEWAY,
                    "token_refresh_failed",
                    "Codex authentication could not be refreshed; try again",
                )
            })?
    } else {
        let access_token =
            db::get_managed_provider_access_token(&state.pool, &state.credential_key, MANAGED_BY)
                .await?
                .ok_or_else(relogin)?;
        codex_oauth::TokenSet {
            access_token,
            refresh_token: None,
            id_token: None,
            expires_in: auth
                .expires_at
                .saturating_sub(chrono::Utc::now().timestamp()),
        }
    };
    let account = auth.account_id.as_deref();
    let models = codex_oauth::fetch_models(&state.codex_login.endpoints, &tokens, account)
        .await
        .ok_or_else(catalog_failed)?;
    let models = filter_reserved_models(&state, models);
    if models.is_empty() {
        return Err(catalog_failed());
    }
    let next_refresh = tokens.refresh_token.clone().unwrap_or(refresh_token);
    let result = match persist_selected(
        &state,
        &tokens,
        &next_refresh,
        Origin::Refresh {
            generation: &generation,
        },
        Some(models),
        &before,
    )
    .await
    {
        Ok(result) if result.applied => result,
        Ok(_) => {
            return Err(ApiError::conflict(
                "login_changed",
                "the Codex login changed during refresh; try again",
            ))
        }
        Err(db::SaveLoginError::CatalogCollisionExhausted) => {
            return Err(ApiError::conflict(
                "catalog_collision",
                "every refreshed Codex model is already provided by another provider; the previous list was kept",
            ))
        }
        Err(db::SaveLoginError::Sqlx(e)) => return Err(e.into()),
    };
    let before_set: std::collections::HashSet<_> = before.iter().cloned().collect();
    let after_set: std::collections::HashSet<_> = result.models.iter().cloned().collect();
    let mut added: Vec<_> = after_set.difference(&before_set).cloned().collect();
    let mut removed: Vec<_> = before_set.difference(&after_set).cloned().collect();
    added.sort();
    removed.sort();
    Ok(Json(RefreshModelsResponse {
        changed: result.changed,
        count: after_set.len(),
        added,
        removed,
        last_success_at: result.last_success_at,
    }))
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

/// Renews the access token before it lapses.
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
    let refresh = refresh_leased(state, None);
    oauth_common::with_refresh_lease(&state.pool, "codex", Duration::ZERO, refresh).await
}

/// Renews the stored token before its expiry if Codex refused it. Turns that
/// were refused together share one attempt, whatever comes of it.
pub(crate) async fn renew_refused(state: &AppState, refused: &str) -> Result<(), sqlx::Error> {
    let Ok(_renewal) = state.codex_login.renewal.try_lock() else {
        drop(state.codex_login.renewal.lock().await);
        return Ok(());
    };
    let refresh = refresh_leased(state, Some(refused));
    oauth_common::with_refresh_lease(&state.pool, "codex", LEASE_PATIENCE, refresh)
        .await
        .map(drop)
}

/// Renews a token that is about to expire or is the `refused` one.
async fn refresh_leased(state: &AppState, refused: Option<&str>) -> Result<bool, sqlx::Error> {
    let Some(auth) = db::get_codex_auth(&state.pool).await? else {
        return Ok(false);
    };
    let due = match refused {
        Some(refused) => {
            let (pool, key) = (&state.pool, &state.credential_key);
            let stored = db::get_managed_provider_access_token(pool, key, MANAGED_BY).await?;
            !auth.refresh_failed && stored.as_deref() == Some(refused)
        }
        None => should_attempt_refresh(&auth, chrono::Utc::now().timestamp()),
    };
    if !due {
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
            let origin = Origin::Refresh {
                generation: &generation,
            };
            let account = auth.account_id.as_deref();
            match persist_and_sync(state, &tokens, &next_refresh, account, origin).await {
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
        Err(e) if is_credential_rejection(&e) => {
            tracing::warn!(error = %e, "codex token rejected — re-login required");
            if db::mark_codex_refresh_failed_for(&state.pool, &generation).await? {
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

/// Whether a bind host is loopback; other hostnames are assumed routable.
fn is_loopback_host(host: &str) -> bool {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    // Parsed: 127.0.0.2 and 0:0:0:0:0:0:0:1 are loopback too.
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => host == "localhost",
    }
}

/// Whether the issuer refused the credential itself. Latching disables
/// auto-refresh until a re-login, so throttling (403/408/429) must not count.
fn is_credential_rejection(err: &codex_oauth::CodexError) -> bool {
    matches!(
        err,
        codex_oauth::CodexError::Status { status, .. } if matches!(status, 400 | 401)
    )
}

/// Inside the skew window (or expired) and not flagged for re-login.
fn should_attempt_refresh(auth: &db::CodexAuth, now: i64) -> bool {
    !auth.refresh_failed && auth.expires_at - now <= REFRESH_SKEW_SECS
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

        for input in [
            "   ",
            "not a redirect",
            "http://localhost:1455/auth/callback",
        ] {
            assert!(parse_redirect(input).is_err(), "{input:?}");
        }
    }

    fn pending(state: &str) -> PendingLogin {
        PendingLogin {
            state: state.to_string(),
            verifier: "verifier".to_string(),
            started: Instant::now(),
        }
    }

    fn expired(state: &str) -> PendingLogin {
        PendingLogin {
            started: Instant::now() - LOGIN_TTL - Duration::from_secs(1),
            ..pending(state)
        }
    }

    #[test]
    fn only_the_latest_live_login_is_taken_once_by_its_exact_state() {
        let login = CodexLoginState::default();
        login.put(pending("expected"));
        assert!(login.take_matching("wrong").is_none());
        assert!(login.take_matching("expected").is_some());
        assert!(login.take_matching("expected").is_none(), "replayed");

        login.put(expired("st"));
        assert!(login.take_matching("st").is_none(), "expired");

        login.put(pending("first"));
        login.put(pending("second"));
        assert!(login.take_matching("first").is_none(), "superseded");
        assert!(login.take_matching("second").is_some());
    }

    fn signed_in(login: &CodexLoginState, state: &str) -> bool {
        login.spent(state, |spent| spent.signed_in.is_some()) == Some(true)
    }

    #[test]
    fn a_completed_login_is_remembered_only_until_it_expires() {
        let login = CodexLoginState::default();
        login.put(pending("done"));
        login.take_matching("done").unwrap();
        assert!(!signed_in(&login, "done"), "taken, not signed in");
        login.complete("done", Default::default());
        assert!(signed_in(&login, "done"));
        assert!(!signed_in(&login, "other"));

        login.lock().spent.as_mut().unwrap().at = Instant::now() - LOGIN_TTL;
        assert!(!signed_in(&login, "done"), "expired");
    }

    #[test]
    fn a_login_that_a_sign_out_or_a_new_start_overtook_is_not_remembered() {
        let login = CodexLoginState::default();
        for overtake in [
            CodexLoginState::begin_sign_out,
            |login: &CodexLoginState| login.put(pending("newer")),
        ] {
            login.put(pending("st"));
            login.take_matching("st").unwrap();
            overtake(&login);
            login.complete("st", Default::default());
            assert!(!signed_in(&login, "st"));
        }
    }

    #[test]
    fn a_spent_login_is_exchanging_until_its_request_ends_or_signs_in() {
        let login = CodexLoginState::default();
        login.put(pending("st"));
        let guard = InFlightGuard::new(&login);
        assert!(!login.is_exchanging("st"), "not taken yet");
        login.take_matching("st").unwrap();
        assert!(login.is_exchanging("st"));
        assert!(!login.is_exchanging("forged"));
        login.complete("st", Default::default());
        assert!(!login.is_exchanging("st"), "signed in");

        login.put(pending("failed"));
        login.take_matching("failed").unwrap();
        drop(guard);
        assert!(!login.is_exchanging("failed"), "its request is gone");
    }

    #[test]
    fn the_last_outcome_is_told_for_ten_minutes_after_the_exchange() {
        let login = CodexLoginState::default();
        assert_eq!(login.progress(), (false, None));
        login.put(pending("st"));
        assert_eq!(login.progress(), (true, None));
        let guard = InFlightGuard::new(&login);
        login.take_matching("st").unwrap();
        assert_eq!(login.progress(), (true, None), "still exchanging");
        drop(guard);
        assert_eq!(login.progress(), (false, Some(SignInOutcome::Failed)));
        login.complete("st", Default::default());
        assert_eq!(login.progress(), (false, Some(SignInOutcome::Succeeded)));

        let age = |age| login.lock().spent.as_mut().unwrap().at = Instant::now() - age;
        age(LOGIN_TTL - Duration::from_secs(60));
        assert_eq!(login.progress(), (false, Some(SignInOutcome::Succeeded)));
        age(LOGIN_TTL);
        assert_eq!(login.progress(), (false, None), "too old to tell");
        assert_eq!(LOGIN_TTL.as_secs(), 600);

        login.put(pending("denied"));
        assert!(login.decline("denied"));
        assert_eq!(login.progress(), (false, Some(SignInOutcome::Declined)));
    }

    #[test]
    fn an_older_exchange_that_ends_late_signs_in_only_its_own_login() {
        let login = CodexLoginState::default();
        for state in ["older", "newer"] {
            login.put(pending(state));
            login.take_matching(state).unwrap();
        }
        login.complete("older", Default::default());
        assert!(!signed_in(&login, "newer") && !signed_in(&login, "older"));
        assert_eq!(login.progress(), (false, Some(SignInOutcome::Failed)));
        login.complete("newer", Default::default());
        assert!(signed_in(&login, "newer"));
    }

    #[test]
    fn a_second_start_keeps_the_listener_alive_past_the_first_deadline() {
        let login = CodexLoginState::default();
        login.put(expired("first"));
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
        login.put(expired("stale"));
        login.clear_if_expired();
        assert!(!login.has_live_pending());
    }

    #[test]
    fn consuming_a_login_ends_the_listener_wait() {
        let login = CodexLoginState::default();
        login.put(pending("st"));
        assert!(login.has_live_pending());
        login.take_matching("st").unwrap();
        assert!(!login.has_live_pending());
    }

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
    fn teardown_reads_in_flight_under_the_slot_lock() {
        let login = CodexLoginState::default();
        assert!(login.claim_listener());
        login.put(pending("st"));
        let mut slots = login.lock();
        let (running, started) = std::sync::mpsc::channel();
        let teardown = std::thread::spawn({
            let login = login.clone();
            move || {
                running.send(()).unwrap();
                login.release_listener_if_idle()
            }
        });
        started.recv().unwrap();
        // Lets the thread block on the lock, past any earlier in-flight read.
        std::thread::sleep(Duration::from_millis(50));
        let _guard = InFlightGuard::new(&login);
        slots.pending = None;
        drop(slots);
        assert!(!teardown.join().unwrap());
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

    #[test]
    fn refresh_is_attempted_only_for_a_healthy_credential_inside_the_skew_window() {
        let now = 1_000_000;
        for (expires_at, refresh_failed, attempt) in [
            (0, true, false),
            (0, false, true),
            (now - 1, false, true),
            (now + REFRESH_SKEW_SECS, false, true),
            (now + REFRESH_SKEW_SECS + 1, false, false),
        ] {
            let auth = db::CodexAuth {
                account_id: None,
                plan: None,
                expires_at,
                refresh_failed,
                updated_at: 0,
            };
            assert_eq!(
                should_attempt_refresh(&auth, now),
                attempt,
                "expires_at={expires_at} refresh_failed={refresh_failed}"
            );
        }
    }

    #[test]
    fn done_page_escapes_a_provider_supplied_error() {
        let escaped = html_escape("<script>alert('x')</script>");
        assert!(!escaped.contains("<script>"));
        assert!(escaped.contains("&lt;script&gt;"));
    }
}
