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

/// Same, but stalls the *catalog* response instead — the second network hop,
/// which a guard placed before it would leave unprotected.
fn spawn_fake_issuer_with_delays(
    models: Option<&'static [&'static str]>,
    token_delay: std::time::Duration,
    catalog_delay: std::time::Duration,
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
                    "refresh_token": "rt-fresh",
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
