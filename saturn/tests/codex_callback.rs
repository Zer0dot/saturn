//! The callback handler driven end to end against a stand-in issuer: the one
//! path that spans PKCE consumption, token exchange, catalog fetch and the
//! credential write.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{test_app_with_config_and_state, test_credential_key};
use saturn::api::auth_codex::CodexLoginState;
use saturn::codex_oauth::Endpoints;
use std::io::{Read, Write};
use std::sync::mpsc;
use tower::ServiceExt;

/// Serves `POST /oauth/token` and `GET models?...` for one login. `models`
/// of `None` makes the catalog fetch fail, exercising the fallback.
fn spawn_fake_issuer(models: Option<&'static [&'static str]>) -> String {
    spawn_fake_issuer_with_delay(models, std::time::Duration::ZERO).0
}

/// `token_delay` stalls the token response, holding the callback handler
/// mid-exchange long enough to observe the listener state.
fn spawn_fake_issuer_with_delay(
    models: Option<&'static [&'static str]>,
    token_delay: std::time::Duration,
) -> (String, mpsc::Receiver<String>) {
    spawn_fake_issuer_with_delays(models, token_delay, std::time::Duration::ZERO)
}

fn spawn_fake_issuer_with_delays(
    models: Option<&'static [&'static str]>,
    token_delay: std::time::Duration,
    catalog_delay: std::time::Duration,
) -> (String, mpsc::Receiver<String>) {
    spawn_fake_issuer_full(models, token_delay, catalog_delay, Some("rt-fresh"))
}

/// Same, but stalls the *catalog* response instead — the second network hop,
/// which a guard placed before it would leave unprotected.
fn spawn_fake_issuer_full(
    models: Option<&'static [&'static str]>,
    token_delay: std::time::Duration,
    catalog_delay: std::time::Duration,
    refresh_token: Option<&'static str>,
) -> (String, mpsc::Receiver<String>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        // Enough connections to serve a replayed login too, so a replay is
        // rejected by the state check rather than by a closed port.
        for stream in listener.incoming().take(6) {
            let Ok(mut sock) = stream else { continue };
            sock.set_read_timeout(Some(std::time::Duration::from_millis(500)))
                .ok();
            let mut buf = [0u8; 8192];
            let n = sock.read(&mut buf).unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).to_string();
            if head.starts_with("POST") {
                let form = head.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
                let _ = tx.send(form.to_string());
                std::thread::sleep(token_delay);
            } else {
                std::thread::sleep(catalog_delay);
            }

            let body = if head.starts_with("POST") {
                // `alg.payload.sig`; only the payload is read.
                let claims = serde_json::json!({
                    "https://api.openai.com/auth": {
                        "chatgpt_account_id": "acct-fake",
                        "chatgpt_plan_type": "pro"
                    }
                });
                let payload = base64_url(&serde_json::to_vec(&claims).unwrap());
                serde_json::json!({
                    "access_token": "at-fresh",
                    "refresh_token": refresh_token,
                    "id_token": format!("h.{payload}.s"),
                    "expires_in": 3600
                })
                .to_string()
            } else {
                match models {
                    Some(list) => serde_json::json!({
                        "models": list.iter().map(|s| serde_json::json!({"slug": s}))
                            .collect::<Vec<_>>()
                    })
                    .to_string(),
                    None => String::new(),
                }
            };
            let status = if head.starts_with("GET") && models.is_none() {
                "500 Internal Server Error"
            } else {
                "200 OK"
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).ok();
            let _ = sock.shutdown(std::net::Shutdown::Write);
        }
    });
    (format!("http://127.0.0.1:{port}"), rx)
}

fn base64_url(bytes: &[u8]) -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Build an app whose OAuth flow points at `issuer`, and hand back the router
/// that serves the callback route the browser would hit on port 1455.
async fn callback_app(
    models: Option<&'static [&'static str]>,
) -> (axum::Router, saturn::api::AppState) {
    app_against(spawn_fake_issuer(models)).await
}

/// Same, plus the token requests the flow sent.
async fn callback_app_recording(
    models: Option<&'static [&'static str]>,
) -> (axum::Router, saturn::api::AppState, mpsc::Receiver<String>) {
    let (issuer, requests) = spawn_fake_issuer_with_delay(models, std::time::Duration::ZERO);
    let (app, state) = app_against(issuer).await;
    (app, state, requests)
}

/// Same, but the token endpoint stalls so the exchange stays in flight.
async fn callback_app_slow(
    models: Option<&'static [&'static str]>,
) -> (axum::Router, saturn::api::AppState) {
    app_against(spawn_fake_issuer_with_delay(models, std::time::Duration::from_millis(600)).0).await
}

async fn app_against(issuer: String) -> (axum::Router, saturn::api::AppState) {
    let mut cfg = saturn::config::Config::default();
    cfg.selfhost.codex_oauth = true;
    let (_app, mut state) = test_app_with_config_and_state(cfg).await;
    state.codex_login = CodexLoginState::with_endpoints(Endpoints {
        base_url: format!("{issuer}/backend/"),
        issuer,
    });
    (
        saturn::api::auth_codex::callback_router(state.clone()),
        state,
    )
}

/// Rows a completed login would have written, so the refresh path has
/// something to renew.
async fn seed_connected(pool: &sqlx::SqlitePool, models: &[&str]) -> String {
    let owned: Vec<String> = models.iter().map(|m| m.to_string()).collect();
    saturn::db::save_managed_provider_login(
        pool,
        &test_credential_key(),
        "codex",
        "Codex",
        "https://chatgpt.com/backend-api/codex/",
        "openai_resp",
        "at-stale",
        Some(&owned),
        true,
        saturn::db::CodexRefresh {
            token: "rt-stale",
            account_id: Some("acct-1"),
            plan: Some("plus"),
            expires_at: chrono::Utc::now().timestamp() + 3600,
            expect_generation: None,
        },
    )
    .await
    .unwrap()
    .expect("a fresh sign-in always creates the row")
}

fn callback_req(code: &str, state: &str) -> Request<Body> {
    Request::builder()
        .uri(format!("/auth/callback?code={code}&state={state}"))
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn a_completed_callback_stores_the_credential_and_its_catalog() {
    let (app, state) = callback_app(Some(&["gpt-5.6-sol", "gpt-5.5"])).await;
    let (csrf, _challenge) = state.codex_login.begin_login_for_test();

    let resp = app.oneshot(callback_req("the-code", &csrf)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let auth = saturn::db::get_codex_auth(&state.pool)
        .await
        .unwrap()
        .expect("callback must store the credential");
    assert_eq!(auth.account_id.as_deref(), Some("acct-fake"));
    assert_eq!(auth.plan.as_deref(), Some("pro"));
    assert!(!auth.refresh_failed);

    let overrides =
        saturn::db::list_custom_model_overrides(&state.pool, &test_credential_key(), true)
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
        Some("https://chatgpt.com/backend-api/codex/"),
        "a login must point dispatch at the ChatGPT backend"
    );
}

/// A catalog outage must not leave a fresh sign-in with zero usable models.
#[tokio::test]
async fn a_sign_in_whose_catalog_fetch_fails_falls_back_to_static_slugs() {
    let (app, state) = callback_app(None).await;
    let (csrf, _challenge) = state.codex_login.begin_login_for_test();

    let resp = app.oneshot(callback_req("the-code", &csrf)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let overrides =
        saturn::db::list_custom_model_overrides(&state.pool, &test_credential_key(), true)
            .await
            .unwrap();
    assert!(
        !overrides.is_empty(),
        "a failed catalog fetch must still seed dispatchable models"
    );
    assert!(saturn::db::get_codex_auth(&state.pool)
        .await
        .unwrap()
        .is_some());
}

/// Re-authentication is an update, not a fresh catalog seed. A catalog
/// outage during that flow must keep the selected default through live state,
/// restart resolution, and the model inherited by a subsequently spawned agent.
#[tokio::test]
async fn reauthentication_catalog_failure_preserves_the_selected_default_model() {
    let (app, state) = callback_app(None).await;
    seed_connected(&state.pool, &["gpt-selected", "gpt-other"]).await;
    saturn::db::set_setting(
        &state.pool,
        saturn::db::TIER_KEY_POWERFUL,
        "openai_resp::gpt-selected",
    )
    .await
    .unwrap();
    saturn::db::set_setting(&state.pool, saturn::db::TIER_KEY_DEFAULT, "powerful")
        .await
        .unwrap();
    sync_custom_models_and_tiers(&state).await;
    let (csrf, _) = state.codex_login.begin_login_for_test();

    let resp = app.oneshot(callback_req("new-code", &csrf)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    assert_eq!(
        saturn::db::get_setting(&state.pool, saturn::db::TIER_KEY_POWERFUL)
            .await
            .unwrap()
            .as_deref(),
        Some("openai_resp::gpt-selected")
    );
    assert_eq!(
        state.tiers.read().unwrap().default_model,
        "openai_resp::gpt-selected",
        "live dispatch must retain the selected default"
    );

    let custom = saturn::db::list_custom_model_overrides(&state.pool, &state.credential_key, true)
        .await
        .unwrap();
    let mut restart_models = saturn::config::build_models_overrides(&state.config.merged_models());
    saturn::config::overlay_custom_models(&mut restart_models, custom);
    let restarted =
        saturn::db::get_tier_settings(&state.pool, &state.config, &Vec::new(), &restart_models)
            .await
            .unwrap();
    assert_eq!(
        restarted.default_model, "openai_resp::gpt-selected",
        "persisted settings must survive a settings reload"
    );

    let agent = common::create_test_agent(&state.pool, "After re-auth", None).await;
    assert_eq!(
        saturn::dispatcher::resolve_agent_model(
            agent.model.as_deref(),
            &state.config,
            &restarted.default_model,
        ),
        "openai_resp::gpt-selected",
        "an unpinned new agent must inherit the preserved default"
    );
}

/// A successful catalog replacement can genuinely remove the selected model.
/// The fallback is authoritative and must be announced so Settings cannot keep
/// displaying the stale selection while dispatch uses the configured default.
#[tokio::test]
async fn unavailable_selected_model_emits_its_deterministic_fallback() {
    let (app, state) = callback_app(Some(&["gpt-new"])).await;
    seed_connected(&state.pool, &["gpt-selected"]).await;
    saturn::db::set_setting(
        &state.pool,
        saturn::db::TIER_KEY_POWERFUL,
        "openai_resp::gpt-selected",
    )
    .await
    .unwrap();
    state.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "sk-anthropic".into(),
    );
    sync_custom_models_and_tiers(&state).await;
    let mut events = state.events.subscribe();
    let (csrf, _) = state.codex_login.begin_login_for_test();

    let resp = app.oneshot(callback_req("new-code", &csrf)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    assert_eq!(
        state.tiers.read().unwrap().powerful_alias,
        state.config.tiers.powerful,
        "the configured tier model is the first deterministic fallback"
    );
    assert_eq!(
        saturn::db::get_setting(&state.pool, saturn::db::TIER_KEY_POWERFUL)
            .await
            .unwrap(),
        None,
        "the stale selection must not remain persisted"
    );
    let notice = std::iter::from_fn(|| events.try_recv().ok()).find_map(|event| match event {
        saturn::events::SystemEvent::SettingsTierModelsUpdated {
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

async fn sync_custom_models_and_tiers(state: &saturn::api::AppState) {
    let custom = saturn::db::list_custom_model_overrides(&state.pool, &state.credential_key, true)
        .await
        .unwrap();
    saturn::config::overlay_custom_models(&mut state.models_overrides.write().unwrap(), custom);
    let models = state.models_overrides.read().unwrap().clone();
    let tiers = saturn::db::get_tier_settings(&state.pool, &state.config, &Vec::new(), &models)
        .await
        .unwrap();
    *state.tiers.write().unwrap() = tiers;
}

/// The pending login is single-use: a replayed callback must not mint a
/// second credential off the same state nonce.
#[tokio::test]
async fn a_replayed_callback_stores_nothing() {
    let (app, state) = callback_app(Some(&["gpt-5.5"])).await;
    let (csrf, _challenge) = state.codex_login.begin_login_for_test();

    let first = app
        .clone()
        .oneshot(callback_req("the-code", &csrf))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    saturn::db::delete_codex_login(&state.pool, "codex")
        .await
        .unwrap();

    let replay = app.oneshot(callback_req("the-code", &csrf)).await.unwrap();

    assert_eq!(replay.status(), StatusCode::OK, "always a readable page");
    assert!(
        saturn::db::get_codex_auth(&state.pool)
            .await
            .unwrap()
            .is_none(),
        "a consumed state nonce must not re-authenticate"
    );
}

/// An unmatched state must not consume or cancel the live login.
#[tokio::test]
async fn a_wrong_state_leaves_the_pending_login_intact() {
    let (app, state) = callback_app(Some(&["gpt-5.5"])).await;
    let (csrf, _challenge) = state.codex_login.begin_login_for_test();

    let resp = app
        .clone()
        .oneshot(callback_req("the-code", "not-the-state"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(saturn::db::get_codex_auth(&state.pool)
        .await
        .unwrap()
        .is_none());

    // The real callback still works afterwards.
    let good = app.oneshot(callback_req("the-code", &csrf)).await.unwrap();
    assert_eq!(good.status(), StatusCode::OK);
    assert!(saturn::db::get_codex_auth(&state.pool)
        .await
        .unwrap()
        .is_some());
}

/// The pending slot is consumed at the top of the handler, so only the
/// in-flight guard keeps the listener (and port 1455) alive for the rest of
/// the exchange. Without it the listener tears down mid-callback.
#[tokio::test]
async fn the_listener_stays_busy_for_the_whole_exchange() {
    let (app, state) = callback_app_slow(Some(&["gpt-5.5"])).await;
    let (csrf, _challenge) = state.codex_login.begin_login_for_test();

    let call = tokio::spawn(async move { app.oneshot(callback_req("c", &csrf)).await.unwrap() });
    // The handler has taken the pending slot but is still awaiting the token
    // endpoint; the fake issuer holds the response well past this point.
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    assert!(
        state.codex_login.listener_is_busy_for_test(),
        "an in-flight exchange must keep the listener up"
    );

    assert_eq!(call.await.unwrap().status(), StatusCode::OK);
    assert!(!state.codex_login.listener_is_busy_for_test());
}

/// Pins the token request itself. Without this the fake accepts anything, so
/// a PKCE downgrade (dropped `code_verifier`) or a wrong grant_type would
/// pass every other test here and fail only against the real issuer.
#[tokio::test]
async fn the_code_exchange_sends_a_pkce_authorization_code_grant() {
    let (app, state, requests) = callback_app_recording(Some(&["gpt-5.5"])).await;
    let (csrf, challenge) = state.codex_login.begin_login_for_test();

    app.oneshot(callback_req("the-code", &csrf)).await.unwrap();

    let form = requests
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("the exchange must reach the token endpoint");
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
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    use sha2::{Digest, Sha256};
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

/// The refresh loop against a stand-in issuer: a due credential is renewed in
/// place, the rotated refresh token is stored, and the catalog is left alone.
#[tokio::test]
async fn a_due_credential_is_refreshed_in_place() {
    let (_app, state) = app_against(spawn_fake_issuer(Some(&["gpt-5.5"]))).await;
    seed_connected(&state.pool, &["gpt-5.5"]).await;
    sqlx::query("UPDATE codex_auth SET expires_at = 0 WHERE id = 1")
        .execute(&state.pool)
        .await
        .unwrap();

    let refreshed = saturn::api::auth_codex::refresh_if_due(&state)
        .await
        .unwrap();

    assert!(refreshed, "an expired credential is due");
    let auth = saturn::db::get_codex_auth(&state.pool)
        .await
        .unwrap()
        .unwrap();
    assert!(auth.expires_at > 0, "expiry must move forward");
    assert!(!auth.refresh_failed);
    assert_eq!(
        saturn::db::get_codex_refresh_state(&state.pool, &state.credential_key)
            .await
            .unwrap()
            .map(|(t, _)| t)
            .as_deref(),
        Some("rt-fresh"),
        "a rotated refresh token replaces the stored one"
    );
    let models = saturn::db::all_custom_model_names(&state.pool)
        .await
        .unwrap();
    assert_eq!(models, vec!["openai_resp::gpt-5.5"]);
    let overrides =
        saturn::db::list_custom_model_overrides(&state.pool, &state.credential_key, true)
            .await
            .unwrap();
    assert_eq!(
        overrides[0].1.resolved_key.as_deref(),
        Some("at-fresh"),
        "dispatch must pick up the renewed access token"
    );
}

/// A catalog blip on the refresh tick must leave the stored models alone —
/// rewriting them to an empty set would unpin every agent, tier and skill.
#[tokio::test]
async fn a_refresh_whose_catalog_fetch_fails_keeps_the_stored_models() {
    let (_app, state) = app_against(spawn_fake_issuer(None)).await;
    seed_connected(&state.pool, &["gpt-5.5", "gpt-5.6-sol"]).await;
    saturn::db::set_setting(&state.pool, "tier_powerful", "openai_resp::gpt-5.5")
        .await
        .unwrap();
    sqlx::query("UPDATE codex_auth SET expires_at = 0 WHERE id = 1")
        .execute(&state.pool)
        .await
        .unwrap();

    let refreshed = saturn::api::auth_codex::refresh_if_due(&state)
        .await
        .unwrap();

    assert!(
        refreshed,
        "the token still renewed; only the catalog failed"
    );
    let mut models = saturn::db::all_custom_model_names(&state.pool)
        .await
        .unwrap();
    models.sort_unstable();
    assert_eq!(
        models,
        vec!["openai_resp::gpt-5.5", "openai_resp::gpt-5.6-sol"],
        "a failed catalog fetch must not delete the catalog"
    );
    assert_eq!(
        saturn::db::get_setting(&state.pool, "tier_powerful")
            .await
            .unwrap()
            .as_deref(),
        Some("openai_resp::gpt-5.5"),
        "and must not unpin what the catalog still backs"
    );
}

/// A refresh can stall in the catalog fetch long enough for the user to log
/// out and sign back in as someone else. The stale write must be discarded,
/// or `/status` reports account B while dispatch spends account A's token.
#[tokio::test]
async fn a_refresh_superseded_by_a_re_login_is_discarded() {
    let (_app, state) = app_against(spawn_fake_issuer(Some(&["gpt-5.5"]))).await;
    seed_connected(&state.pool, &["gpt-5.5"]).await;
    let (_, stale_generation) =
        saturn::db::get_codex_refresh_state(&state.pool, &state.credential_key)
            .await
            .unwrap()
            .unwrap();
    // The re-login the in-flight refresh doesn't know about.
    seed_connected(&state.pool, &["gpt-5.5"]).await;

    let saved = saturn::db::save_managed_provider_login(
        &state.pool,
        &state.credential_key,
        "codex",
        "Codex",
        "https://chatgpt.com/backend-api/codex/",
        "openai_resp",
        "at-from-account-a",
        None,
        false,
        saturn::db::CodexRefresh {
            token: "rt-from-account-a",
            account_id: None,
            plan: None,
            expires_at: chrono::Utc::now().timestamp() + 9999,
            expect_generation: Some(&stale_generation),
        },
    )
    .await
    .unwrap();

    assert!(
        saved.is_none(),
        "a superseded refresh must not report a save"
    );
    assert_eq!(
        saturn::db::get_codex_refresh_state(&state.pool, &state.credential_key)
            .await
            .unwrap()
            .map(|(t, _)| t)
            .as_deref(),
        Some("rt-stale"),
        "the re-login's refresh token must survive the stale write"
    );
    let overrides =
        saturn::db::list_custom_model_overrides(&state.pool, &state.credential_key, true)
            .await
            .unwrap();
    assert_eq!(
        overrides[0].1.resolved_key.as_deref(),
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
    let (_app, state) = app_against(spawn_fake_issuer(Some(&["gpt-5.5"]))).await;
    seed_connected(&state.pool, &["gpt-5.5"]).await;
    let (_, stale_generation) =
        saturn::db::get_codex_refresh_state(&state.pool, &state.credential_key)
            .await
            .unwrap()
            .unwrap();
    seed_connected(&state.pool, &["gpt-5.5"]).await;

    saturn::db::mark_codex_refresh_failed_for(&state.pool, &stale_generation)
        .await
        .unwrap();

    let auth = saturn::db::get_codex_auth(&state.pool)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !auth.refresh_failed,
        "the superseding sign-in must not inherit the old credential's rejection"
    );
}

/// The token endpoint rejects every refresh with a 400.
fn spawn_token_rejecting_issuer() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().take(2) {
            let Ok(mut sock) = stream else { continue };
            sock.set_read_timeout(Some(std::time::Duration::from_millis(500)))
                .ok();
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf);
            let body = "{\"error\":\"invalid_grant\"}";
            let response = format!(
                "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(response.as_bytes()).ok();
            let _ = sock.shutdown(std::net::Shutdown::Write);
        }
    });
    format!("http://127.0.0.1:{port}")
}

/// SAT227-UI-001, backend half: when the background refresh loop
/// authoritatively latches needs-relogin it must announce the invalidation,
/// so a mounted Settings fails closed instead of discovering it as a 409 on
/// the next Refresh click. The catalog is not touched by a rejection.
#[tokio::test]
async fn a_rejected_background_refresh_latches_and_announces_the_invalidation() {
    let (_app, state) = app_against(spawn_token_rejecting_issuer()).await;
    seed_connected(&state.pool, &["gpt-5.5"]).await;
    sqlx::query("UPDATE codex_auth SET expires_at = 0 WHERE id = 1")
        .execute(&state.pool)
        .await
        .unwrap();
    let mut events = state.events.subscribe();

    let refreshed = saturn::api::auth_codex::refresh_if_due(&state)
        .await
        .unwrap();

    assert!(!refreshed, "a rejection is not a successful refresh");
    let auth = saturn::db::get_codex_auth(&state.pool)
        .await
        .unwrap()
        .unwrap();
    assert!(auth.refresh_failed, "the rejection must latch");
    assert!(
        matches!(
            events.try_recv(),
            Ok(saturn::events::SystemEvent::CodexAuthInvalidated { .. })
        ),
        "clients must be told the moment the invalidation is authoritative"
    );
    assert_eq!(
        saturn::db::all_custom_model_names(&state.pool)
            .await
            .unwrap(),
        vec!["openai_resp::gpt-5.5"],
        "a rejection never rewrites the catalog"
    );
}

/// SAT227-BE-003 background path: even when fetched == stored before the
/// transaction, the successful catalog must reach in-transaction collision
/// filtering. Full exhaustion aborts the token/catalog write and emits no
/// success/model event; the due loop retries later.
#[tokio::test]
async fn background_same_set_collision_aborts_without_rotating_credentials() {
    let (_app, state) = app_against(spawn_fake_issuer(Some(&["gpt-5.5"]))).await;
    let provider_id = seed_connected(&state.pool, &["gpt-5.5"]).await;
    sqlx::query("UPDATE codex_auth SET expires_at = 0 WHERE id = 1")
        .execute(&state.pool)
        .await
        .unwrap();
    let theirs = saturn::db::insert_custom_provider(
        &state.pool,
        &state.credential_key,
        "mine",
        "https://api.example.com/v1/",
        "openai_resp",
        Some("sk-test"),
    )
    .await
    .unwrap();
    saturn::db::insert_custom_model(&state.pool, &theirs, "gpt-5.5", "gpt-5.5", None)
        .await
        .unwrap();
    let credential_before: (Vec<u8>, Vec<u8>, String, i64) = sqlx::query_as(
        "SELECT p.encrypted_key, c.encrypted_refresh, c.generation, c.updated_at \
         FROM custom_providers p CROSS JOIN codex_auth c WHERE p.id = ? AND c.id = 1",
    )
    .bind(&provider_id)
    .fetch_one(&state.pool)
    .await
    .unwrap();
    let mut events = state.events.subscribe();

    let refreshed = saturn::api::auth_codex::refresh_if_due(&state)
        .await
        .unwrap();

    assert!(!refreshed, "collision exhaustion is not refresh success");
    let credential_after: (Vec<u8>, Vec<u8>, String, i64) = sqlx::query_as(
        "SELECT p.encrypted_key, c.encrypted_refresh, c.generation, c.updated_at \
         FROM custom_providers p CROSS JOIN codex_auth c WHERE p.id = ? AND c.id = 1",
    )
    .bind(&provider_id)
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(
        credential_after, credential_before,
        "credentials rolled back"
    );
    assert_eq!(
        saturn::db::list_custom_models(&state.pool, &provider_id)
            .await
            .unwrap()
            .iter()
            .map(|m| m.model_id.as_str())
            .collect::<Vec<_>>(),
        vec!["gpt-5.5"]
    );
    assert!(events.try_recv().is_err(), "no models.updated on abort");
}

/// The whole exchange — token POST *and* catalog fetch — is network I/O, so a
/// sign-out can land at any point in it. The credential the user just
/// discarded must not come back.
#[tokio::test]
async fn a_sign_out_during_the_callback_discards_the_credential() {
    // Stall the CATALOG hop, not the token hop: a guard placed before the
    // catalog fetch would pass this test while leaving that span unguarded.
    let (app, state) = app_against(
        spawn_fake_issuer_with_delays(
            Some(&["gpt-5.5"]),
            std::time::Duration::ZERO,
            std::time::Duration::from_millis(600),
        )
        .0,
    )
    .await;
    let (csrf, _challenge) = state.codex_login.begin_login_for_test();

    let callback = tokio::spawn({
        let app = app.clone();
        let csrf = csrf.clone();
        async move { app.oneshot(callback_req("the-code", &csrf)).await.unwrap() }
    });
    // Land the logout while the stalled issuer holds the callback mid-flight.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    saturn::api::auth_codex::logout_for_test(&state).await;

    assert_eq!(callback.await.unwrap().status(), StatusCode::OK);
    assert!(
        saturn::db::get_codex_auth(&state.pool)
            .await
            .unwrap()
            .is_none(),
        "a signed-out credential must not be resurrected by the in-flight callback"
    );
    let providers = saturn::db::list_custom_providers_with_key_status(&state.pool)
        .await
        .unwrap();
    assert!(providers.is_empty(), "nor its provider row");
}

/// The other half: a callback that *arrives* while a sign-out is still doing
/// its DB work. Taking the pending login and reading the epoch must be one
/// step, or the callback pairs a live login with the epoch being retired.
#[tokio::test]
async fn a_callback_arriving_during_a_sign_out_is_refused() {
    let (app, state) = callback_app(Some(&["gpt-5.5"])).await;
    seed_connected(&state.pool, &["gpt-5.5"]).await;
    let (csrf, _challenge) = state.codex_login.begin_login_for_test();

    saturn::api::auth_codex::logout_for_test(&state).await;
    let resp = app.oneshot(callback_req("the-code", &csrf)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    assert!(
        saturn::db::get_codex_auth(&state.pool)
            .await
            .unwrap()
            .is_none(),
        "the sign-out cleared the pending login — the callback must not revive it"
    );
}

/// A logout landing during the token exchange, not the catalog fetch. Pins
/// where the epoch is *captured*; a snapshot taken after the exchange would
/// read the already-bumped value and compare equal.
#[tokio::test]
async fn a_sign_out_during_the_token_exchange_discards_the_credential() {
    let (app, state) = callback_app_slow(Some(&["gpt-5.5"])).await;
    let (csrf, _challenge) = state.codex_login.begin_login_for_test();

    let callback = tokio::spawn({
        let app = app.clone();
        let csrf = csrf.clone();
        async move { app.oneshot(callback_req("the-code", &csrf)).await.unwrap() }
    });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    saturn::api::auth_codex::logout_for_test(&state).await;

    assert_eq!(callback.await.unwrap().status(), StatusCode::OK);
    assert!(
        saturn::db::get_codex_auth(&state.pool)
            .await
            .unwrap()
            .is_none(),
        "a credential discarded mid-exchange must not be written"
    );
}

/// Nothing is due until the token is inside the renewal window.
#[tokio::test]
async fn a_healthy_credential_is_left_alone() {
    let (_app, state) = app_against(spawn_fake_issuer(Some(&["gpt-5.5"]))).await;
    seed_connected(&state.pool, &["gpt-5.5"]).await;
    let before = saturn::db::get_codex_auth(&state.pool)
        .await
        .unwrap()
        .unwrap();

    let refreshed = saturn::api::auth_codex::refresh_if_due(&state)
        .await
        .unwrap();

    assert!(!refreshed);
    let after = saturn::db::get_codex_auth(&state.pool)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.expires_at, before.expires_at);
}

/// The main API router over the same fake-issuer state, plus a session: the
/// pasted-redirect route is authed, unlike the port-1455 listener.
async fn api_app(state: &saturn::api::AppState) -> (axum::Router, String) {
    let app = saturn::api::router(state.clone());
    let cookie = common::make_test_cookie(&app, "remote-user").await.unwrap();
    (app, cookie)
}

fn complete_req(cookie: &str, redirect_url: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/api/v1/auth/codex/complete")
        .header("Cookie", cookie)
        .header("Host", "localhost")
        .header("Origin", common::TEST_ORIGIN)
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({ "redirect_url": redirect_url }).to_string(),
        ))
        .unwrap()
}

/// A browser on another machine lands on its own localhost:1455; pasting that
/// address back must complete the very same exchange, and only once.
#[tokio::test]
async fn a_pasted_redirect_completes_the_sign_in_once() {
    let (_listener, state) = callback_app(Some(&["gpt-5.5"])).await;
    let (app, cookie) = api_app(&state).await;
    let (csrf, _challenge) = state.codex_login.begin_login_for_test();
    let url = format!("http://localhost:1455/auth/callback?code=the-code&state={csrf}");

    let resp = app
        .clone()
        .oneshot(complete_req(&cookie, &url))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let auth = saturn::db::get_codex_auth(&state.pool)
        .await
        .unwrap()
        .expect("the pasted redirect must store the credential");
    assert_eq!(auth.account_id.as_deref(), Some("acct-fake"));
    let overrides =
        saturn::db::list_custom_model_overrides(&state.pool, &test_credential_key(), true)
            .await
            .unwrap();
    assert_eq!(
        overrides.len(),
        1,
        "the catalog is published like a callback login"
    );

    let replay = app.oneshot(complete_req(&cookie, &url)).await.unwrap();
    assert_eq!(replay.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn a_pasted_redirect_needs_a_session_and_a_usable_address() {
    let (_listener, state) = callback_app(Some(&["gpt-5.5"])).await;
    let (app, cookie) = api_app(&state).await;
    let (csrf, _challenge) = state.codex_login.begin_login_for_test();

    let anon = Request::builder()
        .method("POST")
        .uri("/api/v1/auth/codex/complete")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"redirect_url":"code=x&state=y"}"#))
        .unwrap();
    assert_eq!(
        app.clone().oneshot(anon).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    // Garbage is rejected without touching the pending login.
    let bad = app
        .clone()
        .oneshot(complete_req(&cookie, "not a redirect"))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    assert!(state.codex_login.listener_is_busy_for_test());

    // A wrong state is stale and leaves the real login intact.
    let wrong = app
        .clone()
        .oneshot(complete_req(
            &cookie,
            "http://localhost:1455/auth/callback?code=c&state=not-it",
        ))
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::CONFLICT);
    assert!(state.codex_login.listener_is_busy_for_test());

    // A declined consent consumes the login and stores nothing.
    let declined = app
        .oneshot(complete_req(
            &cookie,
            &format!("http://localhost:1455/auth/callback?error=access_denied&state={csrf}"),
        ))
        .await
        .unwrap();
    assert_eq!(declined.status(), StatusCode::BAD_REQUEST);
    assert!(saturn::db::get_codex_auth(&state.pool)
        .await
        .unwrap()
        .is_none());
    assert!(!state.codex_login.listener_is_busy_for_test());
}

fn status_req(cookie: &str) -> Request<Body> {
    Request::builder()
        .uri("/api/v1/auth/codex/status")
        .header("Cookie", cookie)
        .header("Host", "localhost")
        .header("Origin", common::TEST_ORIGIN)
        .body(Body::empty())
        .unwrap()
}

/// The client offers the paste box for as long as a login is parked, and
/// stops polling once it is gone — both read `pending_login`.
#[tokio::test]
async fn status_reports_a_pending_login_until_it_is_consumed() {
    let (_listener, state) = callback_app(Some(&["gpt-5.5"])).await;
    let (app, cookie) = api_app(&state).await;

    let before = common::body_json(app.clone().oneshot(status_req(&cookie)).await.unwrap()).await;
    assert_eq!(before["pending_login"], false);

    let (csrf, _challenge) = state.codex_login.begin_login_for_test();
    let during = common::body_json(app.clone().oneshot(status_req(&cookie)).await.unwrap()).await;
    assert_eq!(during["pending_login"], true);
    assert_eq!(during["connected"], false);

    let url = format!("http://localhost:1455/auth/callback?code=the-code&state={csrf}");
    app.clone()
        .oneshot(complete_req(&cookie, &url))
        .await
        .unwrap();
    let after = common::body_json(app.oneshot(status_req(&cookie)).await.unwrap()).await;
    assert_eq!(after["pending_login"], false);
    assert_eq!(after["connected"], true);
}

#[tokio::test]
async fn a_pasted_redirect_reports_an_issuer_refusal_as_502() {
    // Nothing listens on port 1: the exchange itself fails.
    let (_listener, state) = app_against("http://127.0.0.1:1".to_string()).await;
    let (app, cookie) = api_app(&state).await;
    let (csrf, _challenge) = state.codex_login.begin_login_for_test();
    let url = format!("http://localhost:1455/auth/callback?code=c&state={csrf}");

    let resp = app.oneshot(complete_req(&cookie, &url)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(common::body_json(resp).await["code"], "exchange_failed");
    assert!(saturn::db::get_codex_auth(&state.pool)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn a_pasted_redirect_without_a_refresh_token_is_502_and_stores_nothing() {
    let issuer = spawn_fake_issuer_full(
        Some(&["gpt-5.5"]),
        std::time::Duration::ZERO,
        std::time::Duration::ZERO,
        None,
    )
    .0;
    let (_listener, state) = app_against(issuer).await;
    let (app, cookie) = api_app(&state).await;
    let (csrf, _challenge) = state.codex_login.begin_login_for_test();
    let url = format!("http://localhost:1455/auth/callback?code=c&state={csrf}");

    let resp = app.oneshot(complete_req(&cookie, &url)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(common::body_json(resp).await["code"], "no_refresh_token");
    assert!(saturn::db::get_codex_auth(&state.pool)
        .await
        .unwrap()
        .is_none());
}

/// A sign-out landing while the pasted exchange is mid-flight must win:
/// 409 `signed_out`, and no credential resurrected.
#[tokio::test]
async fn a_pasted_redirect_loses_to_a_concurrent_sign_out() {
    let (_listener, state) = callback_app_slow(Some(&["gpt-5.5"])).await;
    let (app, cookie) = api_app(&state).await;
    let (csrf, _challenge) = state.codex_login.begin_login_for_test();
    let url = format!("http://localhost:1455/auth/callback?code=c&state={csrf}");

    let complete = tokio::spawn({
        let app = app.clone();
        let cookie = cookie.clone();
        async move { app.oneshot(complete_req(&cookie, &url)).await.unwrap() }
    });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    saturn::api::auth_codex::logout_for_test(&state).await;

    let resp = complete.await.unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert_eq!(common::body_json(resp).await["code"], "signed_out");
    assert!(saturn::db::get_codex_auth(&state.pool)
        .await
        .unwrap()
        .is_none());
}

/// The paste route consumes the login before the exchange; status must keep
/// reporting it pending for that whole round-trip, or the client's poll
/// declares the sign-in dead while it is succeeding.
#[tokio::test]
async fn status_stays_pending_while_a_pasted_exchange_is_in_flight() {
    let (_listener, state) = callback_app_slow(Some(&["gpt-5.5"])).await;
    let (app, cookie) = api_app(&state).await;
    let (csrf, _challenge) = state.codex_login.begin_login_for_test();
    let url = format!("http://localhost:1455/auth/callback?code=c&state={csrf}");

    let complete = tokio::spawn({
        let app = app.clone();
        let cookie = cookie.clone();
        async move { app.oneshot(complete_req(&cookie, &url)).await.unwrap() }
    });
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let mid = common::body_json(app.clone().oneshot(status_req(&cookie)).await.unwrap()).await;
    assert_eq!(
        mid["pending_login"], true,
        "in-flight exchange still pending"
    );

    assert_eq!(complete.await.unwrap().status(), StatusCode::OK);
    let after = common::body_json(app.oneshot(status_req(&cookie)).await.unwrap()).await;
    assert_eq!(after["pending_login"], false);
    assert_eq!(after["connected"], true);
}

fn refresh_models_req(cookie: Option<&str>) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri("/api/v1/auth/codex/refresh-models")
        .header("Host", "localhost")
        .header("Origin", common::TEST_ORIGIN);
    if let Some(cookie) = cookie {
        request = request.header("Cookie", cookie);
    }
    request.body(Body::empty()).unwrap()
}

#[tokio::test]
async fn manual_refresh_replaces_a_changed_catalog_and_reports_safe_delta() {
    let (_listener, state) = app_against(spawn_fake_issuer(Some(&["gpt-new", "gpt-keep"]))).await;
    seed_connected(&state.pool, &["gpt-old", "gpt-keep"]).await;
    sqlx::query("UPDATE codex_auth SET expires_at = 0 WHERE id = 1")
        .execute(&state.pool)
        .await
        .unwrap();
    let mut events = state.events.subscribe();
    let (app, cookie) = api_app(&state).await;

    let response = app
        .oneshot(refresh_models_req(Some(&cookie)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = common::body_json(response).await;
    assert_eq!(body["changed"], true);
    assert_eq!(body["count"], 2);
    assert_eq!(body["added"], serde_json::json!(["gpt-new"]));
    assert_eq!(body["removed"], serde_json::json!(["gpt-old"]));
    assert!(body["last_success_at"].as_i64().unwrap() > 0);

    let mut models = saturn::db::all_custom_model_names(&state.pool)
        .await
        .unwrap();
    models.sort();
    assert_eq!(
        models,
        vec!["openai_resp::gpt-keep", "openai_resp::gpt-new"]
    );
    assert!(matches!(
        events.try_recv(),
        Ok(saturn::events::SystemEvent::ModelsUpdated { .. })
    ));
    assert_eq!(
        saturn::db::get_codex_refresh_state(&state.pool, &state.credential_key)
            .await
            .unwrap()
            .map(|(token, _)| token)
            .as_deref(),
        Some("rt-fresh")
    );
}

#[tokio::test]
async fn manual_refresh_treats_reordering_as_a_no_op_without_an_event() {
    let (_listener, state) =
        app_against(spawn_fake_issuer(Some(&["gpt-second", "gpt-first"]))).await;
    seed_connected(&state.pool, &["gpt-first", "gpt-second"]).await;
    let mut events = state.events.subscribe();
    let (app, cookie) = api_app(&state).await;

    let response = app
        .oneshot(refresh_models_req(Some(&cookie)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = common::body_json(response).await;
    assert_eq!(body["changed"], false);
    assert_eq!(body["count"], 2);
    assert_eq!(body["added"], serde_json::json!([]));
    assert_eq!(body["removed"], serde_json::json!([]));
    assert!(
        events.try_recv().is_err(),
        "a reorder is not a model change"
    );
    assert_eq!(
        saturn::db::get_codex_refresh_state(&state.pool, &state.credential_key)
            .await
            .unwrap()
            .map(|(token, _)| token)
            .as_deref(),
        Some("rt-stale"),
        "a healthy access token must not be rotated"
    );
}

#[tokio::test]
async fn manual_refresh_failure_preserves_catalog_token_and_last_success() {
    let (_listener, state) = app_against(spawn_fake_issuer(None)).await;
    seed_connected(&state.pool, &["gpt-keep"]).await;
    sqlx::query("UPDATE codex_auth SET expires_at = 0 WHERE id = 1")
        .execute(&state.pool)
        .await
        .unwrap();
    let refresh_before = saturn::db::get_codex_refresh_state(&state.pool, &state.credential_key)
        .await
        .unwrap();
    let auth_before = saturn::db::get_codex_auth(&state.pool)
        .await
        .unwrap()
        .unwrap();
    let overrides_before =
        saturn::db::list_custom_model_overrides(&state.pool, &state.credential_key, true)
            .await
            .unwrap();
    let (app, cookie) = api_app(&state).await;

    let response = app
        .oneshot(refresh_models_req(Some(&cookie)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);

    let auth_after = saturn::db::get_codex_auth(&state.pool)
        .await
        .unwrap()
        .unwrap();
    let overrides_after =
        saturn::db::list_custom_model_overrides(&state.pool, &state.credential_key, true)
            .await
            .unwrap();
    assert_eq!(auth_after.updated_at, auth_before.updated_at);
    assert_eq!(auth_after.expires_at, auth_before.expires_at);
    assert_eq!(
        saturn::db::get_codex_refresh_state(&state.pool, &state.credential_key)
            .await
            .unwrap(),
        refresh_before
    );
    assert_eq!(overrides_after[0].0, overrides_before[0].0);
    assert_eq!(
        overrides_after[0].1.resolved_key,
        overrides_before[0].1.resolved_key
    );
}

#[tokio::test]
async fn concurrent_manual_refresh_is_rate_limited_before_a_second_fetch() {
    let (issuer, _requests) = spawn_fake_issuer_with_delays(
        Some(&["gpt-new"]),
        std::time::Duration::ZERO,
        std::time::Duration::from_millis(600),
    );
    let (_listener, state) = app_against(issuer).await;
    seed_connected(&state.pool, &["gpt-old"]).await;
    let (app, cookie) = api_app(&state).await;

    let first = tokio::spawn({
        let app = app.clone();
        let cookie = cookie.clone();
        async move {
            app.oneshot(refresh_models_req(Some(&cookie)))
                .await
                .unwrap()
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let second = app
        .oneshot(refresh_models_req(Some(&cookie)))
        .await
        .unwrap();

    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(first.await.unwrap().status(), StatusCode::OK);
}

#[tokio::test]
async fn manual_refresh_is_absent_when_disabled_and_requires_auth_when_enabled() {
    let (disabled, _pool) = common::test_app().await;
    assert_eq!(
        disabled
            .oneshot(refresh_models_req(None))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    let (_listener, state) = callback_app(Some(&["gpt-new"])).await;
    let (enabled, _cookie) = api_app(&state).await;
    assert_eq!(
        enabled
            .oneshot(refresh_models_req(None))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
}

/// SAT227-BE-002, route level: a manual refresh whose fetched catalog is
/// fully claimed by a user provider under the same wire protocol aborts with
/// a safe 409 — stored catalog, credential, and every pin survive, and no
/// `models.updated` fires.
#[tokio::test]
async fn colliding_catalog_aborts_manual_refresh_and_preserves_last_known_good() {
    let (_listener, state) = app_against(spawn_fake_issuer(Some(&["gpt-5.5"]))).await;
    // Fetched == stored before BEGIN IMMEDIATE. This is the bypass shape:
    // callers must still pass the successful catalog into collision filtering.
    let provider_id = seed_connected(&state.pool, &["gpt-5.5"]).await;
    let agent = common::create_test_agent(&state.pool, "Pinned", None).await;
    sqlx::query("UPDATE agents SET model = ?, skill_scout_model = ? WHERE id = ?")
        .bind("openai_resp::gpt-5.5")
        .bind("openai_resp::gpt-5.5")
        .bind(&agent.id)
        .execute(&state.pool)
        .await
        .unwrap();
    saturn::db::set_setting(&state.pool, "tier_powerful", "openai_resp::gpt-5.5")
        .await
        .unwrap();
    // A user provider claims the sole fetched slug under the same wire.
    let theirs = saturn::db::insert_custom_provider(
        &state.pool,
        &state.credential_key,
        "mine",
        "https://api.example.com/v1/",
        "openai_resp",
        Some("sk-test"),
    )
    .await
    .unwrap();
    saturn::db::insert_custom_model(&state.pool, &theirs, "gpt-5.5", "gpt-5.5", None)
        .await
        .unwrap();

    let auth_before = saturn::db::get_codex_auth(&state.pool)
        .await
        .unwrap()
        .unwrap();
    let mut events = state.events.subscribe();
    let (app, cookie) = api_app(&state).await;
    let models_before =
        common::body_json(app.clone().oneshot(get_models_req(&cookie)).await.unwrap()).await;

    let response = app
        .clone()
        .oneshot(refresh_models_req(Some(&cookie)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let error = common::body_json(response).await;
    assert_eq!(error["code"], "catalog_collision");

    let models = saturn::db::list_custom_models(&state.pool, &provider_id)
        .await
        .unwrap();
    let ids: Vec<&str> = models.iter().map(|m| m.model_id.as_str()).collect();
    assert_eq!(ids, vec!["gpt-5.5"], "catalog preserved");
    let pins: (Option<String>, Option<String>) =
        sqlx::query_as("SELECT model, skill_scout_model FROM agents WHERE id = ?")
            .bind(&agent.id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(
        pins,
        (
            Some("openai_resp::gpt-5.5".to_string()),
            Some("openai_resp::gpt-5.5".to_string())
        ),
        "agent pins preserved"
    );
    assert_eq!(
        saturn::db::get_setting(&state.pool, "tier_powerful")
            .await
            .unwrap()
            .as_deref(),
        Some("openai_resp::gpt-5.5"),
        "tier pin preserved"
    );
    let auth_after = saturn::db::get_codex_auth(&state.pool)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(auth_after.updated_at, auth_before.updated_at);
    assert_eq!(auth_after.expires_at, auth_before.expires_at);
    assert!(!auth_after.refresh_failed);
    assert!(
        events.try_recv().is_err(),
        "no models.updated on an aborted refresh"
    );
    let models_after =
        common::body_json(app.clone().oneshot(get_models_req(&cookie)).await.unwrap()).await;
    assert_eq!(models_after, models_before, "GET /models unchanged");
}

fn spawn_fake_catalog_sequence(catalogs: Vec<&'static [&'static str]>) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for (stream, models) in listener.incoming().zip(catalogs) {
            let Ok(mut sock) = stream else { continue };
            sock.set_read_timeout(Some(std::time::Duration::from_millis(500)))
                .ok();
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf);
            let body = serde_json::json!({
                "models": models
                    .iter()
                    .map(|slug| serde_json::json!({ "slug": slug }))
                    .collect::<Vec<_>>()
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(response.as_bytes()).ok();
            let _ = sock.shutdown(std::net::Shutdown::Write);
        }
    });
    format!("http://127.0.0.1:{port}")
}

fn get_models_req(cookie: &str) -> Request<Body> {
    Request::builder()
        .uri("/api/v1/models")
        .header("Cookie", cookie)
        .header("Host", "localhost")
        .header("Origin", common::TEST_ORIGIN)
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn invalid_manual_catalogs_preserve_every_last_known_good_surface() {
    let invalid: Vec<&'static [&'static str]> =
        vec![&[""], &["   "], &[" gpt-new"], &["gpt-new "], &["gpt::new"]];
    let mut catalogs = invalid.clone();
    catalogs.push(&["gpt-valid"]);
    let (_listener, state) = app_against(spawn_fake_catalog_sequence(catalogs)).await;
    let provider_id = seed_connected(&state.pool, &["gpt-keep"]).await;
    let agent = common::create_test_agent(&state.pool, "Pinned", None).await;
    sqlx::query("UPDATE agents SET model = ?, skill_scout_model = ? WHERE id = ?")
        .bind("openai_resp::gpt-keep")
        .bind("openai_resp::gpt-keep")
        .bind(&agent.id)
        .execute(&state.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO skills (name, description, source_dir, model, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 0, 0)",
    )
    .bind("pinned-skill")
    .bind("desc")
    .bind("pinned-skill")
    .bind("openai_resp::gpt-keep")
    .execute(&state.pool)
    .await
    .unwrap();
    saturn::db::set_setting(&state.pool, "tier_powerful", "openai_resp::gpt-keep")
        .await
        .unwrap();
    let (app, cookie) = api_app(&state).await;
    let mut events = state.events.subscribe();

    let catalog_before: Vec<(String, String, String, String, Option<String>, i64)> =
        sqlx::query_as(
            "SELECT id, provider_id, model_id, display_label, tier_hint, created_at \
             FROM custom_models WHERE provider_id = ? ORDER BY rowid",
        )
        .bind(&provider_id)
        .fetch_all(&state.pool)
        .await
        .unwrap();
    let credential_before: (Vec<u8>, Vec<u8>, String) = sqlx::query_as(
        "SELECT p.encrypted_key, c.encrypted_refresh, c.generation \
         FROM custom_providers p CROSS JOIN codex_auth c WHERE p.id = ? AND c.id = 1",
    )
    .bind(&provider_id)
    .fetch_one(&state.pool)
    .await
    .unwrap();
    let auth_before = saturn::db::get_codex_auth(&state.pool)
        .await
        .unwrap()
        .unwrap();
    let models_before =
        common::body_json(app.clone().oneshot(get_models_req(&cookie)).await.unwrap()).await;

    for slugs in invalid {
        let response = app
            .clone()
            .oneshot(refresh_models_req(Some(&cookie)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "{slugs:?}");
        let error = common::body_json(response).await;
        assert_eq!(error["code"], "catalog_refresh_failed", "{slugs:?}");
        assert_eq!(
            error["error"], "Codex models could not be refreshed; the previous list was kept",
            "{slugs:?}"
        );

        let catalog_after: Vec<(String, String, String, String, Option<String>, i64)> =
            sqlx::query_as(
                "SELECT id, provider_id, model_id, display_label, tier_hint, created_at \
                 FROM custom_models WHERE provider_id = ? ORDER BY rowid",
            )
            .bind(&provider_id)
            .fetch_all(&state.pool)
            .await
            .unwrap();
        assert_eq!(
            catalog_after, catalog_before,
            "catalog changed for {slugs:?}"
        );
        let credential_after: (Vec<u8>, Vec<u8>, String) = sqlx::query_as(
            "SELECT p.encrypted_key, c.encrypted_refresh, c.generation \
             FROM custom_providers p CROSS JOIN codex_auth c WHERE p.id = ? AND c.id = 1",
        )
        .bind(&provider_id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!(
            credential_after, credential_before,
            "credential changed for {slugs:?}"
        );
        let auth_after = saturn::db::get_codex_auth(&state.pool)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(auth_after.expires_at, auth_before.expires_at);
        assert_eq!(auth_after.updated_at, auth_before.updated_at);
        assert_eq!(auth_after.refresh_failed, auth_before.refresh_failed);
        assert_eq!(auth_after.account_id, auth_before.account_id);
        assert_eq!(auth_after.plan, auth_before.plan);

        let pins: (Option<String>, Option<String>) =
            sqlx::query_as("SELECT model, skill_scout_model FROM agents WHERE id = ?")
                .bind(&agent.id)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(
            pins,
            (
                Some("openai_resp::gpt-keep".to_string()),
                Some("openai_resp::gpt-keep".to_string())
            )
        );
        let skill: Option<String> =
            sqlx::query_scalar("SELECT model FROM skills WHERE name = 'pinned-skill'")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(skill.as_deref(), Some("openai_resp::gpt-keep"));
        assert_eq!(
            saturn::db::get_setting(&state.pool, "tier_powerful")
                .await
                .unwrap()
                .as_deref(),
            Some("openai_resp::gpt-keep")
        );
        assert!(events.try_recv().is_err(), "event emitted for {slugs:?}");
        let models_after =
            common::body_json(app.clone().oneshot(get_models_req(&cookie)).await.unwrap()).await;
        assert_eq!(
            models_after, models_before,
            "GET /models changed for {slugs:?}"
        );
    }

    let valid = app
        .oneshot(refresh_models_req(Some(&cookie)))
        .await
        .unwrap();
    assert_eq!(valid.status(), StatusCode::OK);
    assert_eq!(common::body_json(valid).await["changed"], true);
    assert!(matches!(
        events.try_recv(),
        Ok(saturn::events::SystemEvent::ModelsUpdated { .. })
    ));
    assert_eq!(
        saturn::db::all_custom_model_names(&state.pool)
            .await
            .unwrap(),
        vec!["openai_resp::gpt-valid"]
    );
}
