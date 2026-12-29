//! The callback handler driven end to end against a stand-in issuer: the one
//! path that spans PKCE consumption, token exchange, catalog fetch and the
//! credential write.

#[path = "support/codex.rs"]
mod codex;
mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use codex::*;
use common::{exec, wait_until, Api, Reply, WAIT_DEADLINE};
use saturn::api::auth_codex::{self, CodexLoginState};
use saturn::api::AppState;
use saturn::codex_oauth::Endpoints;
use saturn::db;
use saturn::events::SystemEvent;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::time::Duration;
use tower::ServiceExt;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

/// How long a held hop stalls: well past the action a test lands inside it.
const HOLD: Duration = Duration::from_millis(600);
const COMPLETE: &str = "/api/v1/auth/codex/complete";
const STATUS: &str = "/api/v1/auth/codex/status";
const REFRESH_MODELS: &str = "/api/v1/auth/codex/refresh-models";
const GPT55: &str = "openai_resp::gpt-5.5";

/// The issuer's token response; `refresh_token: None` sends `null`.
fn token(refresh_token: Option<&str>) -> ResponseTemplate {
    // `alg.payload.sig`; only the payload is read.
    let claims = json!({"https://api.openai.com/auth": {
        "chatgpt_account_id": "acct-fake",
        "chatgpt_plan_type": "pro"
    }});
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap());
    ResponseTemplate::new(200).set_body_json(json!({
        "access_token": "at-fresh",
        "refresh_token": refresh_token,
        "id_token": format!("h.{payload}.s"),
        "expires_in": 3600
    }))
}

/// The catalog response; `None` makes the fetch fail.
fn catalog(models: Option<&[&str]>) -> ResponseTemplate {
    match models {
        Some(slugs) => {
            let models: Vec<Value> = slugs.iter().map(|s| json!({ "slug": s })).collect();
            ResponseTemplate::new(200).set_body_json(json!({ "models": models }))
        }
        None => ResponseTemplate::new(500),
    }
}

/// A stand-in issuer and the app state whose OAuth flow points at it.
struct Rig {
    issuer: MockServer,
    /// The port-1455 callback listener the browser would hit.
    listener: Router,
    state: AppState,
}

impl Rig {
    async fn new(models: Option<&[&str]>) -> Self {
        Self::serving(token(Some("rt-fresh")), vec![catalog(models)]).await
    }

    /// POSTs get `token`; GETs get `catalogs` in order, the last one repeating.
    async fn serving(token: ResponseTemplate, mut catalogs: Vec<ResponseTemplate>) -> Self {
        let issuer = MockServer::start().await;
        let last = catalogs.pop().expect("at least one catalog");
        Mock::given(method("POST"))
            .respond_with(token)
            .mount(&issuer)
            .await;
        for catalog in catalogs {
            let once = Mock::given(method("GET")).respond_with(catalog);
            once.up_to_n_times(1).mount(&issuer).await;
        }
        Mock::given(method("GET"))
            .respond_with(last)
            .mount(&issuer)
            .await;
        let uri = issuer.uri();
        Self::against(issuer, &uri).await
    }

    /// The token hop stalls for [`HOLD`] so the exchange stays in flight.
    async fn slow_token() -> Self {
        let token = token(Some("rt-fresh")).set_delay(HOLD);
        Self::serving(token, vec![catalog(Some(&["gpt-5.5"]))]).await
    }

    async fn against(issuer: MockServer, url: &str) -> Self {
        let mut cfg = saturn::config::Config::default();
        cfg.selfhost.codex_oauth = true;
        let (_app, mut state) = common::test_app_with_config_and_state(cfg).await;
        state.codex_login = CodexLoginState::with_endpoints(Endpoints {
            base_url: format!("{url}/backend/"),
            issuer: url.to_string(),
        });
        let listener = auth_codex::callback_router(state.clone());
        Self {
            issuer,
            listener,
            state,
        }
    }

    fn pool(&self) -> &SqlitePool {
        &self.state.pool
    }

    /// Parks a pending login; returns its state nonce.
    fn begin(&self) -> String {
        self.state.codex_login.begin_login_for_test().0
    }

    async fn callback(&self, code: &str, state: &str) -> String {
        callback(self.listener.clone(), code, state).await
    }

    /// The main API router over this state, signed in: unlike the port-1455
    /// listener, the pasted-redirect route is authed.
    async fn api(&self) -> Api {
        let app = saturn::api::router(self.state.clone());
        Api::login(&app, "remote-user").await
    }

    /// Waits until a `verb` request (token POST, catalog GET) hit the issuer.
    async fn reached(&self, verb: &str) {
        let issuer = &self.issuer;
        wait_until(verb, WAIT_DEADLINE, move || async move {
            let requests = issuer.received_requests().await.unwrap();
            requests.iter().any(|r| r.method.as_str() == verb)
        })
        .await;
    }

    /// How many catalog GETs reached the issuer.
    async fn gets(&self) -> usize {
        self.count("GET").await
    }

    async fn count(&self, verb: &str) -> usize {
        let requests = self.issuer.received_requests().await.unwrap();
        requests
            .iter()
            .filter(|r| r.method.as_str() == verb)
            .count()
    }

    /// The account that each catalog GET named.
    async fn catalog_accounts(&self) -> Vec<String> {
        let requests = self.issuer.received_requests().await.unwrap();
        let gets = requests.iter().filter(|r| r.method.as_str() == "GET");
        gets.map(|r| r.headers["chatgpt-account-id"].to_str().unwrap().into())
            .collect()
    }

    async fn seed(&self, models: &[&str]) -> String {
        seed_connected(self.pool(), models).await
    }

    async fn model_names(&self) -> Vec<String> {
        let mut names = db::all_custom_model_names(self.pool()).await.unwrap();
        names.sort_unstable();
        names
    }

    /// Moves the stored token inside the renewal window.
    async fn expire(&self) {
        let sql = "UPDATE codex_auth SET expires_at = 0 WHERE id = 1";
        exec(self.pool(), sql, &[]).await;
    }

    async fn refresh_if_due(&self) -> bool {
        auth_codex::refresh_if_due(&self.state).await.unwrap()
    }
}

/// Hits the callback route; the page is always a readable 200.
async fn callback(listener: Router, code: &str, state: &str) -> String {
    visit(listener, &format!("code={code}&state={state}")).await
}

async fn visit(listener: Router, query: &str) -> String {
    let uri = format!("/auth/callback?{query}");
    let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let response = listener.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK, "always a readable page");
    let page = axum::body::to_bytes(response.into_body(), usize::MAX).await;
    String::from_utf8(page.unwrap().to_vec()).unwrap()
}

/// The rows a completed login writes, so the refresh path can renew them.
async fn seed_connected(pool: &SqlitePool, models: &[&str]) -> String {
    Login::sign_in("at-stale", "rt-stale", models)
        .seed(pool)
        .await
}

async fn refresh_token(pool: &SqlitePool) -> Option<String> {
    let key = common::test_credential_key();
    let state = db::get_codex_refresh_state(pool, &key).await.unwrap();
    state.map(|(token, _generation)| token)
}

async fn generation(pool: &SqlitePool) -> String {
    let key = common::test_credential_key();
    let state = db::get_codex_refresh_state(pool, &key).await.unwrap();
    state.expect("a stored login").1
}

/// Every dispatchable custom model and its resolved key.
async fn dispatch(pool: &SqlitePool) -> Vec<(String, Option<String>)> {
    let key = common::test_credential_key();
    let overrides = db::list_custom_model_overrides(pool, &key, true)
        .await
        .unwrap();
    overrides
        .into_iter()
        .map(|(name, model)| (name, model.resolved_key))
        .collect()
}

async fn complete(api: &Api, redirect_url: &str) -> Reply {
    api.post(COMPLETE, json!({ "redirect_url": redirect_url }))
        .await
}

async fn refresh_models(api: &Api) -> Reply {
    api.call(Method::POST, REFRESH_MODELS, None).await
}

fn redirect(code: &str, state: &str) -> String {
    format!("http://localhost:1455/auth/callback?code={code}&state={state}")
}

/// Live overrides and tiers as a running runtime holds them after a login.
async fn publish_and_load_tiers(state: &AppState) {
    publish_custom_models(state).await;
    let models = state.models_overrides.read().unwrap().clone();
    let tiers = db::get_tier_settings(&state.pool, &state.config, &Vec::new(), &models)
        .await
        .unwrap();
    *state.tiers.write().unwrap() = tiers;
}

/// Every surface a refused catalog write must leave untouched.
#[derive(Debug, PartialEq)]
struct Stored {
    catalog: Vec<CatalogRow>,
    credential: CredentialRow,
    dispatch: Vec<(String, Option<String>)>,
    agent_pins: Vec<(Option<String>, Option<String>)>,
    skill_pins: Vec<Option<String>>,
    tier: Option<String>,
}

#[derive(Debug, PartialEq, sqlx::FromRow)]
struct CatalogRow {
    id: String,
    provider_id: String,
    model_id: String,
    display_label: String,
    tier_hint: Option<String>,
    created_at: i64,
}

#[derive(Debug, PartialEq, sqlx::FromRow)]
struct CredentialRow {
    encrypted_key: Vec<u8>,
    encrypted_refresh: Vec<u8>,
    generation: String,
    updated_at: i64,
    expires_at: i64,
    refresh_failed: bool,
    account_id: Option<String>,
    plan: Option<String>,
}

async fn stored(pool: &SqlitePool, provider_id: &str) -> Stored {
    let catalog = sqlx::query_as(
        "SELECT id, provider_id, model_id, display_label, tier_hint, created_at \
         FROM custom_models WHERE provider_id = ? ORDER BY rowid",
    );
    let credential = sqlx::query_as(
        "SELECT p.encrypted_key, c.encrypted_refresh, c.generation, c.updated_at, \
         c.expires_at, c.refresh_failed, c.account_id, c.plan \
         FROM custom_providers p CROSS JOIN codex_auth c WHERE p.id = ? AND c.id = 1",
    );
    let agent_pins = "SELECT model, skill_scout_model FROM agents ORDER BY id";
    let skill_pins = "SELECT model FROM skills ORDER BY name";
    Stored {
        catalog: catalog.bind(provider_id).fetch_all(pool).await.unwrap(),
        credential: credential.bind(provider_id).fetch_one(pool).await.unwrap(),
        dispatch: dispatch(pool).await,
        agent_pins: sqlx::query_as(agent_pins).fetch_all(pool).await.unwrap(),
        skill_pins: sqlx::query_scalar(skill_pins)
            .fetch_all(pool)
            .await
            .unwrap(),
        tier: setting(pool, "tier_powerful").await,
    }
}

/// Pins `model` on a new agent (model and skill scout), a skill and the
/// powerful tier.
async fn pin_everywhere(pool: &SqlitePool, model: &str) {
    let agent = pinned_agent(pool, "Pinned", model).await;
    let sql = "UPDATE agents SET skill_scout_model = ? WHERE id = ?";
    exec(pool, sql, &[model, &agent]).await;
    pin_skill(pool, model).await;
    set_setting(pool, "tier_powerful", model).await;
}

#[tokio::test]
async fn a_completed_callback_stores_the_credential_and_its_catalog() {
    let rig = Rig::new(Some(&["gpt-5.6-sol", "gpt-5.5"])).await;
    rig.callback("the-code", &rig.begin()).await;

    let auth = codex_auth(rig.pool())
        .await
        .expect("callback must store the credential");
    assert_eq!(auth.account_id.as_deref(), Some("acct-fake"));
    assert_eq!(auth.plan.as_deref(), Some("pro"));
    assert!(!auth.refresh_failed);

    let key = common::test_credential_key();
    let overrides = db::list_custom_model_overrides(rig.pool(), &key, true)
        .await
        .unwrap();
    let mut names: Vec<&str> = overrides.iter().map(|(n, _)| n.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["openai_resp::gpt-5.5", "openai_resp::gpt-5.6-sol"]);
    assert_eq!(
        overrides[0].1.resolved_key.as_deref(),
        Some("at-fresh"),
        "dispatch must use the freshly minted access token"
    );
    // Pins the wiring, not the constant: a subscription token sent to
    // api.openai.com is rejected there and billable everywhere else.
    assert_eq!(
        overrides[0].1.endpoint.as_deref(),
        Some(CHATGPT_ENDPOINT),
        "a login must point dispatch at the ChatGPT backend"
    );
}

/// A catalog outage must not leave a fresh sign-in with zero usable models.
#[tokio::test]
async fn a_sign_in_whose_catalog_fetch_fails_falls_back_to_static_slugs() {
    let rig = Rig::new(None).await;
    rig.callback("the-code", &rig.begin()).await;

    assert!(
        !dispatch(rig.pool()).await.is_empty(),
        "a failed catalog fetch must still seed dispatchable models"
    );
    assert!(codex_auth(rig.pool()).await.is_some());
}

/// Re-authentication is an update, not a fresh catalog seed. A catalog
/// outage during that flow must keep the selected default through live state,
/// restart resolution, and the model inherited by a subsequently spawned agent.
#[tokio::test]
async fn reauthentication_catalog_failure_preserves_the_selected_default_model() {
    let rig = Rig::new(None).await;
    let selected = "openai_resp::gpt-selected";
    rig.seed(&["gpt-selected", "gpt-other"]).await;
    set_setting(rig.pool(), db::TIER_KEY_POWERFUL, selected).await;
    set_setting(rig.pool(), db::TIER_KEY_DEFAULT, "powerful").await;
    publish_and_load_tiers(&rig.state).await;

    rig.callback("new-code", &rig.begin()).await;

    let powerful = setting(rig.pool(), db::TIER_KEY_POWERFUL).await;
    assert_eq!(powerful.as_deref(), Some(selected));
    assert_eq!(
        rig.state.tiers.read().unwrap().default_model,
        selected,
        "live dispatch must retain the selected default"
    );

    let state = &rig.state;
    let (restart_models, _) =
        db::settle_model_overrides(&state.pool, &state.credential_key, &state.config)
            .await
            .unwrap();
    let restarted = db::get_tier_settings(&state.pool, &state.config, &Vec::new(), &restart_models)
        .await
        .unwrap();
    assert_eq!(
        restarted.default_model, selected,
        "persisted settings must survive a settings reload"
    );

    let agent = common::create_test_agent(&state.pool, "After re-auth", None).await;
    let inherited = saturn::dispatcher::resolve_agent_model(
        agent.model.as_deref(),
        &state.config,
        &restarted.default_model,
    );
    assert_eq!(
        inherited, selected,
        "an unpinned new agent must inherit the preserved default"
    );
}

/// A successful catalog replacement can genuinely remove the selected model.
/// The fallback is authoritative and must be announced so Settings cannot keep
/// displaying the stale selection while dispatch uses the configured default.
#[tokio::test]
async fn unavailable_selected_model_emits_its_deterministic_fallback() {
    let rig = Rig::new(Some(&["gpt-new"])).await;
    let state = &rig.state;
    rig.seed(&["gpt-selected"]).await;
    set_setting(
        &state.pool,
        db::TIER_KEY_POWERFUL,
        "openai_resp::gpt-selected",
    )
    .await;
    state.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "sk-anthropic".into(),
    );
    publish_and_load_tiers(state).await;
    let mut events = state.events.subscribe();

    rig.callback("new-code", &rig.begin()).await;

    assert_eq!(
        state.tiers.read().unwrap().powerful_alias,
        state.config.tiers.powerful,
        "the configured tier model is the first deterministic fallback"
    );
    assert_eq!(
        setting(&state.pool, db::TIER_KEY_POWERFUL).await,
        None,
        "the stale selection must not remain persisted"
    );
    let notice = common::drain(&mut events)
        .into_iter()
        .find_map(|event| match event {
            SystemEvent::SettingsTierModelsUpdated {
                tier,
                model,
                set_by_user_id,
                ..
            } if tier == "powerful" => Some((model, set_by_user_id)),
            _ => None,
        });
    assert_eq!(
        notice,
        Some((Some(state.config.tiers.powerful.clone()), "system".into())),
        "the client must visibly reconcile to the actual fallback"
    );
}

/// The pending login is single-use: a replayed callback must not mint a
/// second credential off the same state nonce.
#[tokio::test]
async fn a_replayed_callback_stores_nothing() {
    let rig = Rig::new(Some(&["gpt-5.5"])).await;
    let csrf = rig.begin();

    rig.callback("the-code", &csrf).await;
    db::delete_codex_login(rig.pool(), "codex").await.unwrap();
    rig.callback("the-code", &csrf).await;

    assert!(
        codex_auth(rig.pool()).await.is_none(),
        "a consumed state nonce must not re-authenticate"
    );
}

/// An unmatched state must not consume or cancel the live login.
#[tokio::test]
async fn a_wrong_state_leaves_the_pending_login_intact() {
    let rig = Rig::new(Some(&["gpt-5.5"])).await;
    let csrf = rig.begin();

    rig.callback("the-code", "not-the-state").await;
    assert!(codex_auth(rig.pool()).await.is_none());

    rig.callback("the-code", &csrf).await;
    assert!(codex_auth(rig.pool()).await.is_some());
}

/// The pending slot is consumed at the top of the handler, so only the
/// in-flight guard keeps the listener (and port 1455) alive for the rest of
/// the exchange. Without it the listener tears down mid-callback.
#[tokio::test]
async fn the_listener_stays_busy_for_the_whole_exchange() {
    let rig = Rig::slow_token().await;
    let csrf = rig.begin();

    let listener = rig.listener.clone();
    let call = tokio::spawn(async move { callback(listener, "c", &csrf).await });
    rig.reached("POST").await;

    assert!(
        rig.state.codex_login.listener_is_busy_for_test(),
        "an in-flight exchange must keep the listener up"
    );
    call.await.unwrap();
    assert!(!rig.state.codex_login.listener_is_busy_for_test());
}

/// Pins the token request itself. Without this the fake accepts anything, so
/// a PKCE downgrade (dropped `code_verifier`) or a wrong grant_type would
/// pass every other test here and fail only against the real issuer.
#[tokio::test]
async fn the_code_exchange_sends_a_pkce_authorization_code_grant() {
    use sha2::{Digest, Sha256};
    let rig = Rig::new(Some(&["gpt-5.5"])).await;
    let (csrf, challenge) = rig.state.codex_login.begin_login_for_test();

    rig.callback("the-code", &csrf).await;

    let requests = rig.issuer.received_requests().await.unwrap();
    let token_request = requests
        .iter()
        .find(|r| r.method.as_str() == "POST")
        .expect("the exchange must reach the token endpoint");
    let form = String::from_utf8_lossy(&token_request.body);
    let fields: std::collections::HashMap<&str, &str> =
        form.split('&').filter_map(|p| p.split_once('=')).collect();
    assert_eq!(fields.get("grant_type"), Some(&"authorization_code"));
    assert_eq!(fields.get("code"), Some(&"the-code"));
    assert_eq!(
        fields.get("client_id"),
        Some(&saturn::codex_oauth::CLIENT_ID)
    );
    // The verifier must be the one whose challenge went to the authorize URL;
    // any other value is a PKCE downgrade the issuer would reject.
    let sent = fields.get("code_verifier").expect("verifier must be sent");
    assert_eq!(
        URL_SAFE_NO_PAD.encode(Sha256::digest(sent.as_bytes())),
        challenge,
        "verifier does not hash to the challenge the consent URL carried"
    );
    assert_eq!(
        fields.get("redirect_uri").copied(),
        Some("http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback"),
        "must echo the registered redirect verbatim"
    );
}

/// The refresh loop against a stand-in issuer: nothing is due until the token
/// is inside the renewal window; then it is renewed in place, the rotated
/// refresh token is stored, and the catalog is left alone.
#[tokio::test]
async fn a_due_credential_is_refreshed_in_place() {
    let rig = Rig::new(Some(&["gpt-5.5"])).await;
    rig.seed(&["gpt-5.5"]).await;
    let healthy = codex_auth(rig.pool()).await.unwrap();
    assert!(
        !rig.refresh_if_due().await,
        "a healthy credential is not due"
    );
    assert_eq!(
        codex_auth(rig.pool()).await.unwrap().expires_at,
        healthy.expires_at
    );

    rig.expire().await;
    assert!(rig.refresh_if_due().await, "an expired credential is due");

    let auth = codex_auth(rig.pool()).await.unwrap();
    assert!(auth.expires_at > 0, "expiry must move forward");
    assert!(!auth.refresh_failed);
    assert_eq!(
        refresh_token(rig.pool()).await.as_deref(),
        Some("rt-fresh"),
        "a rotated refresh token replaces the stored one"
    );
    assert_eq!(rig.model_names().await, [GPT55]);
    assert_eq!(
        dispatch(rig.pool()).await[0].1.as_deref(),
        Some("at-fresh"),
        "dispatch must pick up the renewed access token"
    );
}

/// Whoever fetches the catalog names the account its token belongs to; where
/// the issuer does not repeat it, that is the stored one.
#[tokio::test]
async fn the_catalog_is_fetched_for_the_account_of_the_token() {
    let renewed = json!({"access_token": "at-fresh", "expires_in": 3600});
    let renewed = ResponseTemplate::new(200).set_body_json(renewed);
    let rig = Rig::serving(renewed, vec![catalog(Some(&["gpt-5.5"]))]).await;
    rig.seed(&["gpt-5.5"]).await;
    refresh_models(&rig.api().await).await.ok();
    rig.expire().await;
    assert!(rig.refresh_if_due().await);
    assert_eq!(rig.catalog_accounts().await, ["acct-1"; 2]);

    let rig = Rig::new(Some(&["gpt-5.5"])).await;
    rig.seed(&["gpt-5.5"]).await;
    rig.callback("the-code", &rig.begin()).await;
    assert_eq!(rig.catalog_accounts().await, ["acct-fake"]);
}

/// A catalog blip on the refresh tick must leave the stored models alone —
/// rewriting them to an empty set would unpin every agent, tier and skill.
#[tokio::test]
async fn a_refresh_whose_catalog_fetch_fails_keeps_the_stored_models() {
    let rig = Rig::new(None).await;
    rig.seed(&["gpt-5.5", "gpt-5.6-sol"]).await;
    set_setting(rig.pool(), "tier_powerful", GPT55).await;
    rig.expire().await;

    assert!(
        rig.refresh_if_due().await,
        "the token still renewed; only the catalog failed"
    );
    assert_eq!(
        rig.model_names().await,
        [GPT55, "openai_resp::gpt-5.6-sol"],
        "a failed catalog fetch must not delete the catalog"
    );
    assert_eq!(
        setting(rig.pool(), "tier_powerful").await.as_deref(),
        Some(GPT55),
        "and must not unpin what the catalog still backs"
    );
}

/// A refresh can stall in the catalog fetch long enough for the user to log
/// out and sign back in as someone else. The stale write must be discarded,
/// or `/status` reports account B while dispatch spends account A's token.
#[tokio::test]
async fn a_refresh_superseded_by_a_re_login_is_discarded() {
    let pool = common::test_pool().await;
    seed_connected(&pool, &["gpt-5.5"]).await;
    let stale_generation = generation(&pool).await;
    // The re-login the in-flight refresh doesn't know about.
    seed_connected(&pool, &["gpt-5.5"]).await;

    let stale = Login {
        expires_in: 9999,
        expect_generation: Some(&stale_generation),
        ..Login::refresh("at-from-account-a", "rt-from-account-a", None)
    };
    let saved = stale.save(&pool).await.unwrap();

    assert!(
        saved.is_none(),
        "a superseded refresh must not report a save"
    );
    assert_eq!(
        refresh_token(&pool).await.as_deref(),
        Some("rt-stale"),
        "the re-login's refresh token must survive the stale write"
    );
    assert_eq!(
        dispatch(&pool).await[0].1.as_deref(),
        Some("at-stale"),
        "dispatch must keep the account the user is actually signed in as"
    );
}

/// The rejection path must be generation-scoped too. A refresh that started
/// on account A and is rejected must not latch the row a re-login has since
/// replaced — `should_attempt_refresh` would never retry B, and B's token
/// dies silently an hour later.
#[tokio::test]
async fn a_rejection_does_not_latch_a_row_a_re_login_replaced() {
    let pool = common::test_pool().await;
    seed_connected(&pool, &["gpt-5.5"]).await;
    let stale_generation = generation(&pool).await;
    seed_connected(&pool, &["gpt-5.5"]).await;

    db::mark_codex_refresh_failed_for(&pool, &stale_generation)
        .await
        .unwrap();

    let auth = codex_auth(&pool).await.unwrap();
    assert!(
        !auth.refresh_failed,
        "the superseding sign-in must not inherit the old credential's rejection"
    );
}

/// When the background refresh loop authoritatively latches needs-relogin it
/// must announce the invalidation, so a mounted Settings fails closed instead
/// of discovering it as a 409 on the next Refresh click. The catalog is not
/// touched by a rejection.
#[tokio::test]
async fn a_rejected_background_refresh_latches_and_announces_the_invalidation() {
    let rejection = ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"}));
    let rig = Rig::serving(rejection, vec![catalog(Some(&["gpt-other"]))]).await;
    rig.seed(&["gpt-5.5"]).await;
    rig.expire().await;
    let mut events = rig.state.events.subscribe();

    assert!(
        !rig.refresh_if_due().await,
        "a rejection is not a successful refresh"
    );
    assert!(
        codex_auth(rig.pool()).await.unwrap().refresh_failed,
        "the rejection must latch"
    );
    assert!(
        matches!(
            events.try_recv(),
            Ok(SystemEvent::CodexAuthInvalidated { .. })
        ),
        "clients must be told the moment the invalidation is authoritative"
    );
    assert_eq!(
        rig.model_names().await,
        [GPT55],
        "a rejection never rewrites the catalog"
    );
    assert_eq!(rig.gets().await, 0, "a rejection never fetches the catalog");
}

/// Even when fetched == stored before the transaction, the successful catalog
/// must reach in-transaction collision filtering. Full exhaustion aborts the
/// token/catalog write and emits no success/model event; the due loop retries
/// later.
#[tokio::test]
async fn background_same_set_collision_aborts_without_rotating_credentials() {
    let rig = Rig::new(Some(&["gpt-5.5"])).await;
    let provider_id = rig.seed(&["gpt-5.5"]).await;
    rig.expire().await;
    let theirs = user_provider(rig.pool(), "openai_resp", "sk-test").await;
    user_model(rig.pool(), &theirs, "gpt-5.5", "gpt-5.5").await;
    let before = stored(rig.pool(), &provider_id).await;
    let mut events = rig.state.events.subscribe();

    assert!(
        !rig.refresh_if_due().await,
        "collision exhaustion is not refresh success"
    );
    assert_eq!(
        stored(rig.pool(), &provider_id).await,
        before,
        "credentials and catalog rolled back"
    );
    assert!(events.try_recv().is_err(), "no models.updated on abort");
}

/// The whole exchange — token POST *and* catalog fetch — is network I/O, so a
/// sign-out can land at any point in it. The credential the user just
/// discarded must not come back. The token hop pins where the epoch is
/// captured: a snapshot taken after the exchange would compare equal.
#[tokio::test]
async fn a_sign_out_during_either_exchange_hop_discards_the_credential() {
    let models = Some(&["gpt-5.5"][..]);
    let none = Duration::ZERO;
    for (hop, token_delay, catalog_delay) in [("POST", HOLD, none), ("GET", none, HOLD)] {
        let tokens = token(Some("rt-fresh")).set_delay(token_delay);
        let rig = Rig::serving(tokens, vec![catalog(models).set_delay(catalog_delay)]).await;
        let csrf = rig.begin();

        let listener = rig.listener.clone();
        let call = tokio::spawn(async move { callback(listener, "the-code", &csrf).await });
        rig.reached(hop).await;
        auth_codex::logout_for_test(&rig.state).await;

        call.await.unwrap();
        assert!(
            codex_auth(rig.pool()).await.is_none(),
            "{hop}: a signed-out credential must not be resurrected by the in-flight callback"
        );
        let providers = db::list_custom_providers_with_key_status(rig.pool())
            .await
            .unwrap();
        assert!(providers.is_empty(), "{hop}: nor its provider row");
    }
}

/// The other half: a callback that *arrives* while a sign-out is still doing
/// its DB work. Taking the pending login and reading the epoch must be one
/// step, or the callback pairs a live login with the epoch being retired.
#[tokio::test]
async fn a_callback_arriving_during_a_sign_out_is_refused() {
    let rig = Rig::new(Some(&["gpt-5.5"])).await;
    rig.seed(&["gpt-5.5"]).await;
    let csrf = rig.begin();

    auth_codex::logout_for_test(&rig.state).await;
    rig.callback("the-code", &csrf).await;

    assert!(
        codex_auth(rig.pool()).await.is_none(),
        "the sign-out cleared the pending login — the callback must not revive it"
    );
}

/// A browser on another machine lands on its own localhost:1455; pasting that
/// address back must complete the very same exchange, and exchange only once.
#[tokio::test]
async fn a_pasted_redirect_completes_the_sign_in_once() {
    let rig = Rig::new(Some(&["gpt-5.5"])).await;
    let api = rig.api().await;
    let url = redirect("the-code", &rig.begin());

    complete(&api, &url).await.ok();
    let auth = codex_auth(rig.pool())
        .await
        .expect("the pasted redirect must store the credential");
    assert_eq!(auth.account_id.as_deref(), Some("acct-fake"));
    assert_eq!(
        dispatch(rig.pool()).await.len(),
        1,
        "the catalog is published like a callback login"
    );

    complete(&api, &url).await.ok();
    assert_eq!(rig.count("POST").await, 1, "the code is spent only once");
}

/// The redirect reached the listener by itself and the user still pastes the
/// address: that sign-in worked, for a first account, the same one again, or
/// another one.
#[tokio::test]
async fn pasting_the_address_of_a_finished_sign_in_reports_it_connected() {
    let rig = Rig::new(Some(&["gpt-5.5"])).await;
    let api = rig.api().await;
    for before in [None, Some("acct-fake"), Some("acct-1")] {
        if let Some(account) = before {
            let mut login = Login::sign_in("at-stale", "rt-stale", &["gpt-5.5"]);
            login.account = Some(account);
            login.seed(rig.pool()).await;
        }
        let csrf = rig.begin();
        let during = api.get(STATUS).await.ok();
        assert_eq!(during["connected"], before.is_some(), "{before:?}");
        assert_eq!(during["pending_login"], true, "{before:?}");

        let spent = rig.count("POST").await;
        rig.callback("the-code", &csrf).await;
        let after = api.get(STATUS).await.ok();
        assert_eq!(after["pending_login"], false, "{before:?}");
        assert_eq!(after["connected"], true, "{before:?}");
        assert_eq!(after["account_id"], "acct-fake", "{before:?}");
        assert_eq!(after["last_sign_in"], "succeeded", "{before:?}");

        let reply = complete(&api, &redirect("the-code", &csrf)).await.ok();
        assert_eq!(reply["connected"], true, "{before:?}");
        assert_eq!(rig.count("POST").await, spent + 1, "{before:?}");
        let stored = refresh_token(rig.pool()).await;
        assert_eq!(stored.as_deref(), Some("rt-fresh"), "{before:?}");
        let key = dispatch(rig.pool()).await.remove(0).1;
        assert_eq!(key.as_deref(), Some("at-fresh"), "{before:?}");
    }
}

/// The address is pasted while the redirect's own exchange still runs: the
/// reply waits for its outcome, while the callback page answers as ever.
#[tokio::test]
async fn an_address_pasted_during_its_own_exchange_gets_that_outcome() {
    for (refresh_token, connected) in [(Some("rt-fresh"), true), (None, false)] {
        let tokens = token(refresh_token).set_delay(HOLD);
        let rig = Rig::serving(tokens, vec![catalog(Some(&["gpt-5.5"]))]).await;
        let api = rig.api().await;
        let csrf = rig.begin();
        let (listener, nonce) = (rig.listener.clone(), csrf.clone());
        let redirected = tokio::spawn(async move { callback(listener, "the-code", &nonce).await });
        rig.reached("POST").await;

        let replayed = rig.callback("the-code", &csrf).await;
        assert_eq!(replayed, rig.callback("the-code", "forged").await);
        assert!(!redirected.is_finished(), "the page must not wait");

        let reply = complete(&api, &redirect("the-code", &csrf)).await;
        if connected {
            assert_eq!(reply.ok()["connected"], true);
        } else {
            reply.code(StatusCode::CONFLICT, "stale_login");
        }
        assert_eq!(rig.count("POST").await, 1);
        redirected.await.unwrap();
    }
}

/// Only the address of the sign-in that just worked, and only while its
/// credential does, is more than a stale link.
#[tokio::test]
async fn a_used_address_is_stale_once_its_sign_in_no_longer_stands() {
    let rig = Rig::new(Some(&["gpt-5.5"])).await;
    let api = rig.api().await;
    let sign_in = async || {
        let csrf = rig.begin();
        rig.callback("the-code", &csrf).await;
        redirect("the-code", &csrf)
    };
    let stale = async |url: &str, why: &str| {
        let reply = complete(&api, url).await;
        assert_eq!(reply.status, StatusCode::CONFLICT, "{why}");
        assert_eq!(reply.body["code"], "stale_login", "{why}");
    };

    let url = sign_in().await;
    stale(&redirect("the-code", "forged"), "forged state").await;
    complete(&api, &url).await.ok();

    let sql = "UPDATE codex_auth SET refresh_failed = 1 WHERE id = 1";
    exec(rig.pool(), sql, &[]).await;
    stale(&url, "the issuer refused the credential since").await;

    let url = sign_in().await;
    db::delete_codex_login(rig.pool(), "codex").await.unwrap();
    stale(&url, "another canvas signed out").await;
    seed_connected(rig.pool(), &["gpt-5.5"]).await;
    stale(&url, "another canvas signed in as someone else").await;

    let url = sign_in().await;
    auth_codex::logout_for_test(&rig.state).await;
    stale(&url, "signed out").await;
    seed_connected(rig.pool(), &["gpt-5.5"]).await;
    stale(&url, "signed out, then in as someone else").await;

    let url = sign_in().await;
    rig.begin();
    stale(&url, "a newer sign-in started").await;
}

/// A failed exchange spends the login too, over a credential that still works.
#[tokio::test]
async fn an_address_whose_exchange_failed_stays_stale() {
    let rig = Rig::serving(token(None), vec![catalog(Some(&["gpt-5.5"]))]).await;
    rig.seed(&["gpt-5.5"]).await;
    let api = rig.api().await;
    let csrf = rig.begin();

    rig.callback("the-code", &csrf).await;
    complete(&api, &redirect("the-code", &csrf))
        .await
        .code(StatusCode::CONFLICT, "stale_login");
}

/// How a sign-in ended is told apart from the credential that is stored, to
/// signed-in callers only.
#[tokio::test]
async fn status_reports_how_the_last_sign_in_ended_over_a_working_credential() {
    let rig = Rig::serving(token(None), vec![catalog(Some(&["gpt-5.5"]))]).await;
    rig.seed(&["gpt-5.5"]).await;
    let api = rig.api().await;
    let ended = async || {
        let status = api.get(STATUS).await.ok();
        assert_eq!(status["connected"], true);
        assert_eq!(status["needs_relogin"], false);
        status["last_sign_in"].clone()
    };
    assert_eq!(ended().await, Value::Null, "none was started");

    let csrf = rig.begin();
    assert_eq!(ended().await, Value::Null, "still pending");
    let declined = |state: &str| format!("error=access_denied&state={state}");
    let forged = visit(rig.listener.clone(), &declined("forged")).await;
    assert_eq!(ended().await, Value::Null, "a forged decline ends nothing");
    visit(rig.listener.clone(), &declined(&csrf)).await;
    assert_eq!(ended().await, "declined");
    let replayed = visit(rig.listener.clone(), &declined(&csrf)).await;
    assert_eq!(replayed, forged, "the page keeps the outcome to itself");

    rig.callback("the-code", &rig.begin()).await;
    assert_eq!(ended().await, "failed", "no refresh token came back");
    complete(&api, &declined(&rig.begin()))
        .await
        .code(StatusCode::BAD_REQUEST, "sign_in_declined");
    assert_eq!(ended().await, "declined", "pasted");
    rig.begin();
    assert_eq!(ended().await, Value::Null, "a newer sign-in started");

    let anon = Api::anon(&api.app);
    anon.get(STATUS).await.is(StatusCode::UNAUTHORIZED);
    auth_codex::logout_for_test(&rig.state).await;
    let after = api.get(STATUS).await.ok();
    assert_eq!(after.get("last_sign_in"), None, "signed out");
}

/// Anyone can reach the listener: it must not tell a used nonce from a forged
/// one.
#[tokio::test]
async fn the_callback_page_does_not_reveal_a_finished_sign_in() {
    let rig = Rig::new(Some(&["gpt-5.5"])).await;
    let csrf = rig.begin();
    let signed_in = rig.callback("the-code", &csrf).await;

    let forged = rig.callback("the-code", "forged").await;
    assert_ne!(signed_in, forged);
    assert_eq!(rig.callback("the-code", &csrf).await, forged);
}

#[tokio::test]
async fn a_pasted_redirect_needs_a_session_and_a_usable_address() {
    let rig = Rig::new(Some(&["gpt-5.5"])).await;
    let api = rig.api().await;
    let csrf = rig.begin();
    let busy = || rig.state.codex_login.listener_is_busy_for_test();

    let anon = Api::anon(&api.app);
    complete(&anon, "code=x&state=y")
        .await
        .is(StatusCode::UNAUTHORIZED);

    // Garbage is rejected without touching the pending login.
    complete(&api, "not a redirect")
        .await
        .is(StatusCode::BAD_REQUEST);
    assert!(busy());

    // A wrong state is stale and leaves the real login intact.
    complete(&api, &redirect("c", "not-it"))
        .await
        .is(StatusCode::CONFLICT);
    assert!(busy());

    // A declined consent consumes the login and stores nothing.
    let declined = format!("http://localhost:1455/auth/callback?error=access_denied&state={csrf}");
    complete(&api, &declined).await.is(StatusCode::BAD_REQUEST);
    assert!(codex_auth(rig.pool()).await.is_none());
    assert!(!busy());
}

/// The client offers the paste box for as long as a login is parked, and
/// stops polling once it is gone — both read `pending_login`.
#[tokio::test]
async fn status_reports_a_pending_login_until_it_is_consumed() {
    let rig = Rig::new(Some(&["gpt-5.5"])).await;
    let api = rig.api().await;

    assert_eq!(api.get(STATUS).await.ok()["pending_login"], false);

    let csrf = rig.begin();
    let during = api.get(STATUS).await.ok();
    assert_eq!(during["pending_login"], true);
    assert_eq!(during["connected"], false);

    complete(&api, &redirect("the-code", &csrf)).await;
    let after = api.get(STATUS).await.ok();
    assert_eq!(after["pending_login"], false);
    assert_eq!(after["connected"], true);
}

/// A failed exchange is a 502 that stores nothing: the issuer is unreachable,
/// or it answers without a refresh token.
#[tokio::test]
async fn a_pasted_redirect_reports_a_failed_exchange_as_502() {
    // `None`: nothing listens on port 1, so the exchange itself fails.
    for (code, token) in [
        ("exchange_failed", None),
        ("no_refresh_token", Some(token(None))),
    ] {
        let rig = match token {
            Some(token) => Rig::serving(token, vec![catalog(Some(&["gpt-5.5"]))]).await,
            None => Rig::against(MockServer::start().await, "http://127.0.0.1:1").await,
        };
        let api = rig.api().await;

        let reply = complete(&api, &redirect("c", &rig.begin())).await;
        assert_eq!(reply.status, StatusCode::BAD_GATEWAY, "{code}");
        assert_eq!(reply.body["code"], code);
        assert!(codex_auth(rig.pool()).await.is_none(), "{code}");
    }
}

/// A sign-out landing while the pasted exchange is mid-flight must win:
/// 409 `signed_out`, and no credential resurrected.
#[tokio::test]
async fn a_pasted_redirect_loses_to_a_concurrent_sign_out() {
    let rig = Rig::slow_token().await;
    let api = rig.api().await;
    let url = redirect("c", &rig.begin());

    let paste = api.clone();
    let call = tokio::spawn(async move { complete(&paste, &url).await });
    rig.reached("POST").await;
    auth_codex::logout_for_test(&rig.state).await;

    call.await.unwrap().code(StatusCode::CONFLICT, "signed_out");
    assert!(codex_auth(rig.pool()).await.is_none());
}

/// The paste route consumes the login before the exchange; status must keep
/// reporting it pending for that whole round-trip, or the client's poll
/// declares the sign-in dead while it is succeeding.
#[tokio::test]
async fn status_stays_pending_while_a_pasted_exchange_is_in_flight() {
    let rig = Rig::slow_token().await;
    let api = rig.api().await;
    let url = redirect("c", &rig.begin());

    let paste = api.clone();
    let call = tokio::spawn(async move { complete(&paste, &url).await });
    rig.reached("POST").await;
    assert_eq!(
        api.get(STATUS).await.ok()["pending_login"],
        true,
        "in-flight exchange still pending"
    );

    call.await.unwrap().ok();
    let after = api.get(STATUS).await.ok();
    assert_eq!(after["pending_login"], false);
    assert_eq!(after["connected"], true);
}

#[tokio::test]
async fn manual_refresh_replaces_a_changed_catalog_and_reports_safe_delta() {
    let rig = Rig::new(Some(&["gpt-new", "gpt-keep"])).await;
    rig.seed(&["gpt-old", "gpt-keep"]).await;
    rig.expire().await;
    let mut events = rig.state.events.subscribe();
    let api = rig.api().await;

    let body = refresh_models(&api).await.ok();
    assert_eq!(body["changed"], true);
    assert_eq!(body["count"], 2);
    assert_eq!(body["added"], json!(["gpt-new"]));
    assert_eq!(body["removed"], json!(["gpt-old"]));
    assert!(body["last_success_at"].as_i64().unwrap() > 0);

    assert_eq!(
        rig.model_names().await,
        ["openai_resp::gpt-keep", "openai_resp::gpt-new"]
    );
    assert!(matches!(
        events.try_recv(),
        Ok(SystemEvent::ModelsUpdated { .. })
    ));
    assert_eq!(refresh_token(rig.pool()).await.as_deref(), Some("rt-fresh"));
}

#[tokio::test]
async fn manual_refresh_treats_reordering_as_a_no_op_without_an_event() {
    let rig = Rig::new(Some(&["gpt-second", "gpt-first"])).await;
    rig.seed(&["gpt-first", "gpt-second"]).await;
    let mut events = rig.state.events.subscribe();
    let api = rig.api().await;

    let body = refresh_models(&api).await.ok();
    assert_eq!(body["changed"], false);
    assert_eq!(body["count"], 2);
    assert_eq!(body["added"], json!([]));
    assert_eq!(body["removed"], json!([]));
    assert!(
        events.try_recv().is_err(),
        "a reorder is not a model change"
    );
    assert_eq!(
        refresh_token(rig.pool()).await.as_deref(),
        Some("rt-stale"),
        "a healthy access token must not be rotated"
    );
}

#[tokio::test]
async fn manual_refresh_failure_preserves_catalog_token_and_last_success() {
    let rig = Rig::new(None).await;
    let provider_id = rig.seed(&["gpt-keep"]).await;
    rig.expire().await;
    let before = stored(rig.pool(), &provider_id).await;
    let api = rig.api().await;

    refresh_models(&api).await.is(StatusCode::BAD_GATEWAY);

    assert_eq!(stored(rig.pool(), &provider_id).await, before);
}

#[tokio::test]
async fn concurrent_manual_refresh_is_rate_limited_before_a_second_fetch() {
    let slow_catalog = catalog(Some(&["gpt-new"])).set_delay(HOLD);
    let rig = Rig::serving(token(Some("rt-fresh")), vec![slow_catalog]).await;
    rig.seed(&["gpt-old"]).await;
    let api = rig.api().await;

    let first = api.clone();
    let first = tokio::spawn(async move { refresh_models(&first).await });
    rig.reached("GET").await;

    refresh_models(&api).await.is(StatusCode::TOO_MANY_REQUESTS);
    first.await.unwrap().ok();
    assert_eq!(rig.gets().await, 1, "the limited refresh never fetched");
}

#[tokio::test]
async fn manual_refresh_is_absent_when_disabled_and_requires_auth_when_enabled() {
    let (disabled, _pool) = common::test_app().await;
    refresh_models(&Api::anon(&disabled))
        .await
        .is(StatusCode::NOT_FOUND);

    let rig = Rig::new(Some(&["gpt-new"])).await;
    let enabled = rig.api().await;
    refresh_models(&Api::anon(&enabled.app))
        .await
        .is(StatusCode::UNAUTHORIZED);
}

/// A manual refresh whose fetched catalog is fully claimed by a user provider
/// under the same wire protocol aborts with a safe 409 — stored catalog,
/// credential, and every pin survive, and no `models.updated` fires.
#[tokio::test]
async fn colliding_catalog_aborts_manual_refresh_and_preserves_last_known_good() {
    let rig = Rig::new(Some(&["gpt-5.5"])).await;
    // Fetched == stored before BEGIN IMMEDIATE must still reach filtering.
    let provider_id = rig.seed(&["gpt-5.5"]).await;
    pin_everywhere(rig.pool(), GPT55).await;
    let theirs = user_provider(rig.pool(), "openai_resp", "sk-test").await;
    user_model(rig.pool(), &theirs, "gpt-5.5", "gpt-5.5").await;
    let before = stored(rig.pool(), &provider_id).await;
    let mut events = rig.state.events.subscribe();
    let api = rig.api().await;
    let models_before = api.get("/api/v1/models").await.ok();

    refresh_models(&api)
        .await
        .code(StatusCode::CONFLICT, "catalog_collision");

    assert_eq!(stored(rig.pool(), &provider_id).await, before);
    assert!(
        events.try_recv().is_err(),
        "no models.updated on an aborted refresh"
    );
    let models_after = api.get("/api/v1/models").await.ok();
    assert_eq!(models_after, models_before, "GET /models unchanged");
}

#[tokio::test]
async fn invalid_manual_catalogs_preserve_every_last_known_good_surface() {
    let invalid: [&[&str]; 5] = [&[""], &["   "], &[" gpt-new"], &["gpt-new "], &["gpt::new"]];
    let mut catalogs: Vec<_> = invalid.iter().map(|slugs| catalog(Some(slugs))).collect();
    catalogs.push(catalog(Some(&["gpt-valid"])));
    let rig = Rig::serving(token(Some("rt-fresh")), catalogs).await;
    let provider_id = rig.seed(&["gpt-keep"]).await;
    pin_everywhere(rig.pool(), "openai_resp::gpt-keep").await;
    let api = rig.api().await;
    let mut events = rig.state.events.subscribe();
    let before = stored(rig.pool(), &provider_id).await;
    let models_before = api.get("/api/v1/models").await.ok();

    for slugs in invalid {
        let reply = refresh_models(&api).await;
        assert_eq!(reply.status, StatusCode::BAD_GATEWAY, "{slugs:?}");
        assert_eq!(reply.body["code"], "catalog_refresh_failed", "{slugs:?}");
        assert_eq!(
            reply.body["error"], "Codex models could not be refreshed; the previous list was kept",
            "{slugs:?}"
        );
        let after = stored(rig.pool(), &provider_id).await;
        assert_eq!(after, before, "stored state changed for {slugs:?}");
        assert!(events.try_recv().is_err(), "event emitted for {slugs:?}");
        let models_after = api.get("/api/v1/models").await.ok();
        assert_eq!(
            models_after, models_before,
            "GET /models changed for {slugs:?}"
        );
    }

    let valid = refresh_models(&api).await.ok();
    assert_eq!(valid["changed"], true);
    assert!(matches!(
        events.try_recv(),
        Ok(SystemEvent::ModelsUpdated { .. })
    ));
    assert_eq!(rig.model_names().await, ["openai_resp::gpt-valid"]);
}
