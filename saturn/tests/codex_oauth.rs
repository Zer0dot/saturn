mod common;

use axum::http::{Method, StatusCode};
use common::{
    body_json, get_req, json_req, make_test_cookie, req, test_app_authed, test_app_with_config,
    test_credential_key,
};
use saturn::config::Config;
use tower::ServiceExt;

/// Config with the self-host sign-in turned on.
fn selfhost_config() -> Config {
    let mut cfg = Config::default();
    cfg.selfhost.codex_oauth = true;
    cfg
}

async fn selfhost_app() -> (axum::Router, sqlx::SqlitePool, String) {
    let (app, pool) = test_app_with_config(selfhost_config()).await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    (app, pool, cookie)
}

/// The hosted tenant must never expose a per-user subscription login; the
/// absent route is also how the client feature-detects.
#[tokio::test]
async fn codex_routes_are_absent_without_the_selfhost_flag() {
    let (app, _pool, cookie) = test_app_authed().await;
    for (method, uri) in [
        (Method::GET, "/api/v1/auth/codex/status"),
        (Method::POST, "/api/v1/auth/codex/start"),
        (Method::POST, "/api/v1/auth/codex/logout"),
    ] {
        let resp = app
            .clone()
            .oneshot(req(method.clone(), uri, &cookie))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{method} {uri}");
    }
}

#[tokio::test]
async fn status_reports_disconnected_before_any_login() {
    let (app, _pool, cookie) = selfhost_app().await;
    let resp = app
        .oneshot(get_req("/api/v1/auth/codex/status", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["connected"], false);
    assert_eq!(body["needs_relogin"], false);
    assert_eq!(body["models"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn status_reports_the_stored_account_and_models() {
    let (app, pool, cookie) = selfhost_app().await;
    seed_connected(&pool, &["gpt-5.5", "gpt-5.4"]).await;

    let resp = app
        .oneshot(get_req("/api/v1/auth/codex/status", &cookie))
        .await
        .unwrap();
    let body = body_json(resp).await;
    assert_eq!(body["connected"], true);
    assert_eq!(body["plan"], "plus");
    assert_eq!(body["account_id"], "acct-1");
    let models: Vec<&str> = body["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m.as_str().unwrap())
        .collect();
    assert_eq!(models, vec!["gpt-5.5", "gpt-5.4"]);
}

/// A refresh failure must surface as a re-login prompt, not a silent stall.
#[tokio::test]
async fn status_flags_a_failed_refresh_for_relogin() {
    let (app, pool, cookie) = selfhost_app().await;
    seed_connected(&pool, &["gpt-5.5"]).await;
    sqlx::query("UPDATE codex_auth SET refresh_failed = 1 WHERE id = 1")
        .execute(&pool)
        .await
        .unwrap();

    let resp = app
        .oneshot(get_req("/api/v1/auth/codex/status", &cookie))
        .await
        .unwrap();
    let body = body_json(resp).await;
    assert_eq!(body["connected"], true);
    assert_eq!(body["needs_relogin"], true);
}

#[tokio::test]
async fn logout_drops_the_credential_and_its_models() {
    let (app, pool, cookie) = selfhost_app().await;
    seed_connected(&pool, &["gpt-5.5"]).await;

    let resp = app
        .clone()
        .oneshot(req(Method::POST, "/api/v1/auth/codex/logout", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    assert!(saturn::db::get_codex_auth(&pool).await.unwrap().is_none());
    let providers = saturn::db::list_custom_providers_with_key_status(&pool)
        .await
        .unwrap();
    assert!(
        providers.is_empty(),
        "logout must remove the managed provider row too"
    );
    let overrides = saturn::db::list_custom_model_overrides(&pool, &test_credential_key(), true)
        .await
        .unwrap();
    assert!(overrides.is_empty(), "its models must stop dispatching");
}

/// The refresh loop rotates this row's key; a user edit through the ordinary
/// custom-provider API would be silently overwritten.
#[tokio::test]
async fn the_managed_provider_rejects_user_edits() {
    let (app, pool, cookie) = selfhost_app().await;
    let provider_id = seed_connected(&pool, &["gpt-5.5"]).await;

    let update = json_req(
        Method::PUT,
        &format!("/api/v1/custom-providers/{provider_id}"),
        &cookie,
        &serde_json::json!({
            "display_name": "hijacked",
            "base_url": "https://evil.example.com/v1/",
            "wire_protocol": "openai"
        }),
    );
    let resp = app.clone().oneshot(update).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);

    let delete = req(
        Method::DELETE,
        &format!("/api/v1/custom-providers/{provider_id}"),
        &cookie,
    );
    let resp = app.clone().oneshot(delete).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);

    let add_model = json_req(
        Method::POST,
        &format!("/api/v1/custom-providers/{provider_id}/models"),
        &cookie,
        &serde_json::json!({ "model_id": "gpt-9", "display_label": "gpt-9" }),
    );
    let resp = app.clone().oneshot(add_model).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn removing_a_managed_model_is_rejected() {
    let (app, pool, cookie) = selfhost_app().await;
    let provider_id = seed_connected(&pool, &["gpt-5.5"]).await;
    let models = saturn::db::list_custom_models(&pool, &provider_id)
        .await
        .unwrap();

    let resp = app
        .oneshot(req(
            Method::DELETE,
            &format!("/api/v1/custom-models/{}", models[0].id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

/// The client hides the managed row from the BYOK provider list on this
/// field alone; without it the row shows up as user-editable.
#[tokio::test]
async fn the_provider_list_marks_the_managed_row() {
    let (app, pool, cookie) = selfhost_app().await;
    seed_connected(&pool, &["gpt-5.5"]).await;
    saturn::db::insert_custom_provider(
        &pool,
        &test_credential_key(),
        "mine",
        "https://api.example.com/v1/",
        "openai",
        Some("sk-test"),
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(get_req("/api/v1/custom-providers", &cookie))
        .await
        .unwrap();
    let body = body_json(resp).await;
    let rows = body["providers"].as_array().unwrap();
    let tags: Vec<Option<&str>> = rows.iter().map(|p| p["managed_by"].as_str()).collect();
    assert!(
        tags.contains(&Some("codex")) && tags.contains(&None),
        "the managed row must be tagged and the user's row must not be: {tags:?}"
    );
}

/// A built-in keeps the override slot, so a custom row minting its name never
/// dispatches — it silently spends the built-in's BYOK key against the
/// built-in's endpoint, and the user's own gateway is never called.
#[tokio::test]
async fn a_model_colliding_with_a_builtin_name_is_rejected() {
    let (app, pool, cookie) = selfhost_app().await;
    let id = saturn::db::insert_custom_provider(
        &pool,
        &test_credential_key(),
        "my gateway",
        "https://1.1.1.1/v1/",
        "openai",
        Some("sk-mine"),
    )
    .await
    .unwrap();

    // `openai::kimi-k2.6` is a built-in genai name (Moonshot-routed).
    let resp = app
        .clone()
        .oneshot(json_req(
            Method::POST,
            &format!("/api/v1/custom-providers/{id}/models"),
            &cookie,
            &serde_json::json!({ "model_id": "kimi-k2.6", "display_label": "mine" }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert_eq!(body_json(resp).await["code"], "genai_name_reserved");

    assert!(
        saturn::db::list_custom_models(&pool, &id)
            .await
            .unwrap()
            .is_empty(),
        "the colliding model must not be stored"
    );
}

/// Same hazard by the back door: renaming the wire protocol re-mints every
/// model this provider offers, and one of them can land on a built-in.
#[tokio::test]
async fn a_wire_protocol_rename_onto_a_builtin_name_is_rejected() {
    let (app, pool, cookie) = selfhost_app().await;
    let id = saturn::db::insert_custom_provider(
        &pool,
        &test_credential_key(),
        "my gateway",
        "https://1.1.1.1/v1/",
        "anthropic",
        Some("sk-mine"),
    )
    .await
    .unwrap();
    saturn::db::insert_custom_model(&pool, &id, "kimi-k2.6", "mine", None)
        .await
        .unwrap();

    let resp = app
        .oneshot(json_req(
            Method::PUT,
            &format!("/api/v1/custom-providers/{id}"),
            &cookie,
            &serde_json::json!({
                "display_name": "my gateway",
                "base_url": "https://1.1.1.1/v1/",
                "wire_protocol": "openai"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert_eq!(body_json(resp).await["code"], "genai_name_reserved");
}

/// A row already holding a reserved name must stay editable, or its key can
/// never be rotated and its metadata never corrected. Only a rename onto a
/// reserved name is refused.
#[tokio::test]
async fn a_metadata_edit_of_a_legacy_colliding_row_is_allowed() {
    let (app, pool, cookie) = selfhost_app().await;
    let id = saturn::db::insert_custom_provider(
        &pool,
        &test_credential_key(),
        "Kimi Mirror",
        "https://1.1.1.1/v1/",
        "openai",
        Some("sk-mine"),
    )
    .await
    .unwrap();
    // Registered before the guard existed: `openai::kimi-k2.6` is a built-in.
    saturn::db::insert_custom_model(&pool, &id, "kimi-k2.6", "mine", None)
        .await
        .unwrap();

    let resp = app
        .oneshot(json_req(
            Method::PUT,
            &format!("/api/v1/custom-providers/{id}"),
            &cookie,
            &serde_json::json!({
                "display_name": "Kimi Mirror renamed",
                "base_url": "https://1.1.1.1/v1/",
                "wire_protocol": "openai"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
}

/// A user-registered provider must stay editable — the guard keys on the
/// owner tag, not on custom providers in general.
#[tokio::test]
async fn an_unmanaged_provider_is_still_editable() {
    let (app, pool, cookie) = selfhost_app().await;
    let id = saturn::db::insert_custom_provider(
        &pool,
        &test_credential_key(),
        "mine",
        "https://api.example.com/v1/",
        "openai",
        Some("sk-test"),
    )
    .await
    .unwrap();

    // Delete, not update: it shares the guard but skips base-URL validation,
    // which would need live DNS.
    let resp = app
        .oneshot(req(
            Method::DELETE,
            &format!("/api/v1/custom-providers/{id}"),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
}

/// Re-login replaces the catalog wholesale: a slug the account lost must stop
/// dispatching rather than linger and 400 at turn time.
#[tokio::test]
async fn re_upsert_replaces_the_model_catalog() {
    let (_app, pool) = test_app_with_config(selfhost_config()).await;
    seed_connected(&pool, &["gpt-5.5", "old-model"]).await;
    let provider_id = seed_connected(&pool, &["gpt-5.5"]).await;

    let models = saturn::db::list_custom_models(&pool, &provider_id)
        .await
        .unwrap();
    let ids: Vec<&str> = models.iter().map(|m| m.model_id.as_str()).collect();
    assert_eq!(ids, vec!["gpt-5.5"]);
    let providers = saturn::db::list_custom_providers_with_key_status(&pool)
        .await
        .unwrap();
    assert_eq!(providers.len(), 1, "upsert must not fork a second row");
}

/// Models route through the `openai_resp` adapter at the ChatGPT endpoint,
/// with the access token as the resolved key.
#[tokio::test]
async fn managed_models_dispatch_through_the_chatgpt_endpoint() {
    let (_app, pool) = test_app_with_config(selfhost_config()).await;
    seed_connected(&pool, &["gpt-5.5"]).await;

    let overrides = saturn::db::list_custom_model_overrides(&pool, &test_credential_key(), true)
        .await
        .unwrap();
    let (name, ovr) = overrides
        .iter()
        .find(|(n, _)| n.ends_with("gpt-5.5"))
        .expect("managed model must reach the override map");
    assert_eq!(name, "openai_resp::gpt-5.5");
    assert_eq!(
        ovr.endpoint.as_deref(),
        Some("https://chatgpt.com/backend-api/codex/")
    );
    assert_eq!(ovr.resolved_key.as_deref(), Some("access-token"));
}

/// Insert the rows a completed login would write. Returns the provider id.
async fn seed_connected(pool: &sqlx::SqlitePool, models: &[&str]) -> String {
    seed_login(pool, Some(models), true, Some("acct-1"), Some("plus"))
        .await
        .expect("a fresh sign-in always creates the row")
}

/// What the refresh loop does: never creates, and carries the catalog it just
/// fetched. Returns `None` when the row is gone.
async fn seed_refresh(pool: &sqlx::SqlitePool, models: Option<&[&str]>) -> Option<String> {
    seed_login(pool, models, false, None, None).await
}

/// Lower-level seed: `models: None` mirrors a refresh that kept the catalog,
/// and `None` identity mirrors a refresh response with no id_token.
async fn seed_login(
    pool: &sqlx::SqlitePool,
    models: Option<&[&str]>,
    create_if_missing: bool,
    account_id: Option<&str>,
    plan: Option<&str>,
) -> Option<String> {
    let owned: Option<Vec<String>> =
        models.map(|m| m.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    saturn::db::save_managed_provider_login(
        pool,
        &test_credential_key(),
        "codex",
        "Codex",
        "https://chatgpt.com/backend-api/codex/",
        "openai_resp",
        "access-token",
        owned.as_deref(),
        create_if_missing,
        saturn::db::CodexRefresh {
            token: "refresh-token",
            account_id,
            plan,
            expires_at: chrono::Utc::now().timestamp() + 3600,
            expect_generation: None,
        },
    )
    .await
    .unwrap()
}

/// A refresh keeps the stored catalog: rewriting it from a failed fetch would
/// delete models agents are pinned to.
#[tokio::test]
async fn a_catalog_less_save_leaves_the_models_alone() {
    let (_app, pool) = test_app_with_config(selfhost_config()).await;
    let id = seed_connected(&pool, &["gpt-5.5", "gpt-5.4"]).await;

    seed_refresh(&pool, None).await;

    let models = saturn::db::list_custom_models(&pool, &id).await.unwrap();
    let ids: Vec<&str> = models.iter().map(|m| m.model_id.as_str()).collect();
    assert_eq!(ids, vec!["gpt-5.5", "gpt-5.4"]);
}

/// SAT227-BE-002, db level: collision filtering that empties a non-empty
/// refreshed catalog must abort the whole transaction with a typed error —
/// the stored catalog, pins, and credential survive untouched.
#[tokio::test]
async fn a_fully_colliding_catalog_aborts_without_touching_the_stored_login() {
    let (_app, pool) = test_app_with_config(selfhost_config()).await;
    // Fetched == stored before the transaction: this exact shape used to be
    // collapsed to `None` by the caller, bypassing collision filtering.
    let id = seed_connected(&pool, &["gpt-5.5"]).await;
    saturn::db::set_setting(&pool, "tier_powerful", "openai_resp::gpt-5.5")
        .await
        .unwrap();
    // A user provider claims the sole refreshed slug under the same wire.
    let theirs = saturn::db::insert_custom_provider(
        &pool,
        &test_credential_key(),
        "mine",
        "https://api.example.com/v1/",
        "openai_resp",
        Some("sk-test"),
    )
    .await
    .unwrap();
    saturn::db::insert_custom_model(&pool, &theirs, "gpt-5.5", "gpt-5.5", None)
        .await
        .unwrap();

    let err = saturn::db::save_managed_provider_login(
        &pool,
        &test_credential_key(),
        "codex",
        "Codex",
        "https://chatgpt.com/backend-api/codex/",
        "openai_resp",
        "at-rotated",
        Some(&["gpt-5.5".to_string()]),
        false,
        saturn::db::CodexRefresh {
            token: "rt-rotated",
            account_id: None,
            plan: None,
            expires_at: chrono::Utc::now().timestamp() + 3600,
            expect_generation: None,
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, saturn::db::SaveLoginError::CatalogCollisionExhausted),
        "{err}"
    );

    let models = saturn::db::list_custom_models(&pool, &id).await.unwrap();
    let ids: Vec<&str> = models.iter().map(|m| m.model_id.as_str()).collect();
    assert_eq!(ids, vec!["gpt-5.5"], "catalog untouched");
    assert_eq!(
        saturn::db::get_setting(&pool, "tier_powerful")
            .await
            .unwrap()
            .as_deref(),
        Some("openai_resp::gpt-5.5"),
        "tier pin untouched"
    );
    assert_eq!(
        saturn::db::get_managed_provider_access_token(&pool, &test_credential_key(), "codex")
            .await
            .unwrap()
            .as_deref(),
        Some("access-token"),
        "the abort must roll the credential write back too"
    );
    let (token, _) = saturn::db::get_codex_refresh_state(&pool, &test_credential_key())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(token, "refresh-token", "refresh credential rolled back");
}

/// The partial case must not overcorrect: unclaimed slugs still replace, and
/// the colliding ones keep their first-registration-wins skip.
#[tokio::test]
async fn a_partially_colliding_catalog_replaces_with_the_unclaimed_remainder() {
    let (_app, pool) = test_app_with_config(selfhost_config()).await;
    // Also pre-transaction same-set: filtering in the transaction is what
    // changes this to only the unclaimed remainder.
    let id = seed_connected(&pool, &["gpt-5.5", "gpt-5.6"]).await;
    let theirs = saturn::db::insert_custom_provider(
        &pool,
        &test_credential_key(),
        "mine",
        "https://api.example.com/v1/",
        "openai_resp",
        Some("sk-test"),
    )
    .await
    .unwrap();
    saturn::db::insert_custom_model(&pool, &theirs, "gpt-5.5", "gpt-5.5", None)
        .await
        .unwrap();

    let saved = saturn::db::save_managed_provider_login(
        &pool,
        &test_credential_key(),
        "codex",
        "Codex",
        "https://chatgpt.com/backend-api/codex/",
        "openai_resp",
        "at-rotated",
        Some(&["gpt-5.5".to_string(), "gpt-5.6".to_string()]),
        false,
        saturn::db::CodexRefresh {
            token: "rt-rotated",
            account_id: None,
            plan: None,
            expires_at: chrono::Utc::now().timestamp() + 3600,
            expect_generation: None,
        },
    )
    .await
    .unwrap();
    assert!(saved.is_some());
    let models = saturn::db::list_custom_models(&pool, &id).await.unwrap();
    let ids: Vec<&str> = models.iter().map(|m| m.model_id.as_str()).collect();
    assert_eq!(ids, vec!["gpt-5.6"], "only the colliding slug is skipped");
}

/// Refresh responses carry no id_token; the stored plan must survive one.
#[tokio::test]
async fn a_refresh_without_an_id_token_keeps_the_stored_identity() {
    let (_app, pool) = test_app_with_config(selfhost_config()).await;
    seed_connected(&pool, &["gpt-5.5"]).await;

    seed_refresh(&pool, None).await;

    let auth = saturn::db::get_codex_auth(&pool).await.unwrap().unwrap();
    assert_eq!(auth.account_id.as_deref(), Some("acct-1"));
    assert_eq!(auth.plan.as_deref(), Some("plus"));
}

/// Re-login clears a prior refresh failure so the UI stops prompting.
#[tokio::test]
async fn a_fresh_login_clears_the_relogin_flag() {
    let (_app, pool) = test_app_with_config(selfhost_config()).await;
    seed_connected(&pool, &["gpt-5.5"]).await;
    sqlx::query("UPDATE codex_auth SET refresh_failed = 1 WHERE id = 1")
        .execute(&pool)
        .await
        .unwrap();

    seed_connected(&pool, &["gpt-5.5"]).await;

    let auth = saturn::db::get_codex_auth(&pool).await.unwrap().unwrap();
    assert!(!auth.refresh_failed);
}

/// An unreadable blob (restored snapshot, rotated key) is unrecoverable, so it
/// must prompt a re-login rather than read as a transient miss.
#[tokio::test]
async fn an_undecryptable_refresh_token_flags_a_relogin() {
    let (_app, pool) = test_app_with_config(selfhost_config()).await;
    seed_connected(&pool, &["gpt-5.5"]).await;
    sqlx::query("UPDATE codex_auth SET encrypted_refresh = ? WHERE id = 1")
        .bind(vec![0u8; 40])
        .execute(&pool)
        .await
        .unwrap();

    let token = saturn::db::get_codex_refresh_state(&pool, &test_credential_key())
        .await
        .unwrap();

    assert!(token.is_none());
    let auth = saturn::db::get_codex_auth(&pool).await.unwrap().unwrap();
    assert!(auth.refresh_failed, "must not read as connected & healthy");
}

/// With the sign-in live the model carries its own endpoint and key — it must
/// never resolve to the adapter's BYOK slot, which would bill the user's own
/// OpenAI account instead of their subscription.
#[tokio::test]
async fn a_live_managed_model_dispatches_on_its_own_credential() {
    let (_app, pool) = test_app_with_config(selfhost_config()).await;
    seed_connected(&pool, &["gpt-5.5"]).await;

    let overrides = saturn::db::list_custom_model_overrides(&pool, &test_credential_key(), true)
        .await
        .unwrap();

    let (_, ovr) = overrides
        .iter()
        .find(|(n, _)| n == "openai_resp::gpt-5.5")
        .expect("a live managed model must be dispatchable");
    assert_eq!(
        ovr.endpoint.as_deref(),
        Some("https://chatgpt.com/backend-api/codex/"),
        "must not resolve to the OpenAI BYOK endpoint"
    );
    assert!(
        ovr.resolved_key.is_some(),
        "must not fall back to a BYOK key"
    );
}

/// The withholding flag has to actually reach the loader: hardcoding it would
/// leave a dead token dispatching for an hour with the sign-in off.
#[tokio::test]
async fn the_live_override_map_honours_the_sign_in_flag() {
    for (enabled, dispatches) in [(true, true), (false, false)] {
        let mut cfg = Config::default();
        cfg.selfhost.codex_oauth = enabled;
        let (app, state) = common::test_app_with_config_and_state(cfg).await;
        let cookie = make_test_cookie(&app, "test_user").await.unwrap();
        let provider_id = seed_connected(&state.pool, &["gpt-5.5"]).await;
        // Any custom-provider mutation rebuilds and swaps the live map; use a
        // user row so the managed guard doesn't reject it.
        let mine = saturn::db::insert_custom_provider(
            &state.pool,
            &state.credential_key,
            "mine",
            "https://api.example.com/v1/",
            "openai",
            Some("sk-test"),
        )
        .await
        .unwrap();
        app.oneshot(req(
            Method::DELETE,
            &format!("/api/v1/custom-providers/{mine}"),
            &cookie,
        ))
        .await
        .unwrap();

        let live = state.models_overrides.read().unwrap();
        let entry = live
            .get("openai_resp::gpt-5.5")
            .expect("withheld or not, the name stays in the map");
        assert_eq!(
            entry.resolved_key.is_some() && !entry.deny,
            dispatches,
            "sign-in enabled={enabled} must decide whether {provider_id} dispatches"
        );
    }
}

/// Guarding a row whose owning flow is switched off would leave it deletable
/// only by DB surgery: its logout route no longer exists. Deleting it must
/// take the refresh credential too, or the loop keeps spending it.
#[tokio::test]
async fn a_managed_row_is_deletable_once_its_sign_in_is_disabled() {
    let (app, pool) = test_app_with_config(Config::default()).await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let id = seed_connected(&pool, &["gpt-5.5"]).await;

    let resp = app
        .oneshot(req(
            Method::DELETE,
            &format!("/api/v1/custom-providers/{id}"),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert!(
        saturn::db::get_codex_auth(&pool).await.unwrap().is_none(),
        "the refresh half must not outlive its provider row"
    );
}

/// Edits stay refused whatever the flow's state — only the delete escape
/// hatch opens. Without the access split this would pass with the row wide
/// open to a silently-clobbered edit.
#[tokio::test]
async fn editing_a_managed_row_is_refused_even_with_its_sign_in_disabled() {
    let (app, pool) = test_app_with_config(Config::default()).await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let id = seed_connected(&pool, &["gpt-5.5"]).await;

    let resp = app
        .oneshot(json_req(
            Method::POST,
            &format!("/api/v1/custom-providers/{id}/models"),
            &cookie,
            &serde_json::json!({ "model_id": "gpt-9", "display_label": "gpt-9" }),
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

/// A refresh whose provider row vanished must not re-create it, and must drop
/// the orphaned credential rather than spend it every tick.
#[tokio::test]
async fn a_refresh_after_logout_does_not_resurrect_the_credential() {
    let (_app, pool) = test_app_with_config(selfhost_config()).await;
    seed_connected(&pool, &["gpt-5.5"]).await;
    // Provider row gone, credential still stored — the orphan state.
    saturn::db::delete_managed_provider(&pool, "codex")
        .await
        .unwrap();
    assert!(saturn::db::get_codex_auth(&pool).await.unwrap().is_some());

    let saved = seed_refresh(&pool, Some(&["gpt-5.5"])).await;

    assert!(saved.is_none(), "update-only save must not insert a row");
    assert!(saturn::db::list_custom_providers_with_key_status(&pool)
        .await
        .unwrap()
        .is_empty());
    assert!(
        saturn::db::get_codex_auth(&pool).await.unwrap().is_none(),
        "the orphaned credential must be dropped, not left to be refreshed"
    );
}

/// The callback resolves on the host and arrives through the launcher's
/// forward; a loopback-bound API can never receive it, so say so up front
/// instead of leaving the browser on a dead tab.
#[tokio::test]
async fn start_refuses_when_the_api_is_bound_to_loopback() {
    let mut cfg = selfhost_config();
    cfg.api.host = "127.0.0.1".to_string();
    let (app, _pool) = test_app_with_config(cfg).await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();

    let resp = app
        .oneshot(req(Method::POST, "/api/v1/auth/codex/start", &cookie))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "callback_unreachable");
}

/// Removing the provider must unpin everything that named its models. A
/// surviving `openai_resp::<slug>` pin resolves to the OpenAI BYOK slot and
/// silently bills the user's own key at api.openai.com.
#[tokio::test]
async fn logout_unpins_agents_and_tiers_from_its_models() {
    let (app, pool, cookie) = selfhost_app().await;
    seed_connected(&pool, &["gpt-5.5"]).await;
    let agent = common::create_test_agent(&pool, "Pinned", None).await;
    sqlx::query("UPDATE agents SET model = ?, skill_scout_model = ?, tool_scout_model = ?, approval_scout_model = ? WHERE id = ?")
        .bind("openai_resp::gpt-5.5")
        .bind("openai_resp::gpt-5.5")
        .bind("openai_resp::gpt-5.5")
        .bind("openai_resp::gpt-5.5")
        .bind(&agent.id)
        .execute(&pool)
        .await
        .unwrap();
    let keys = [
        "tier_powerful",
        "skill_scout_model",
        "tool_scout_model",
        "approval_scout_model",
    ];
    for key in keys {
        saturn::db::set_setting(&pool, key, "openai_resp::gpt-5.5")
            .await
            .unwrap();
    }

    let resp = app
        .oneshot(req(Method::POST, "/api/v1/auth/codex/logout", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let agent = saturn::db::get_agent(&pool, &agent.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        agent.model, None,
        "agent must fall back to the default tier"
    );
    assert_eq!(agent.skill_scout_model, None);
    assert_eq!(agent.tool_scout_model, None);
    assert_eq!(agent.approval_scout_model, None);
    assert_eq!(
        saturn::db::approval_scout_model(&pool)
            .await
            .unwrap()
            .as_deref(),
        Some("cheap")
    );
    for key in keys {
        assert_eq!(
            saturn::db::get_setting(&pool, key).await.unwrap(),
            None,
            "{key}"
        );
    }
}

/// The unpin keys on the removed provider's own models — an unrelated pin is
/// left alone.
#[tokio::test]
async fn logout_leaves_unrelated_pins_alone() {
    let (app, pool, cookie) = selfhost_app().await;
    seed_connected(&pool, &["gpt-5.5"]).await;
    let agent = common::create_test_agent(&pool, "Other", None).await;
    sqlx::query("UPDATE agents SET model = ? WHERE id = ?")
        .bind("claude-opus-4-8")
        .bind(&agent.id)
        .execute(&pool)
        .await
        .unwrap();

    app.oneshot(req(Method::POST, "/api/v1/auth/codex/logout", &cookie))
        .await
        .unwrap();

    let model: Option<String> = sqlx::query_scalar("SELECT model FROM agents WHERE id = ?")
        .bind(&agent.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(model.as_deref(), Some("claude-opus-4-8"));
}

/// A refresh whose catalog lost a slug must unpin it — the model row goes
/// away, so the pin would name something with no override entry.
#[tokio::test]
async fn a_shrinking_catalog_unpins_the_slugs_it_drops() {
    let (_app, pool) = test_app_with_config(selfhost_config()).await;
    seed_connected(&pool, &["gpt-5.5", "gpt-5.4"]).await;
    let agent = common::create_test_agent(&pool, "Pinned", None).await;
    sqlx::query("UPDATE agents SET model = ? WHERE id = ?")
        .bind("openai_resp::gpt-5.4")
        .bind(&agent.id)
        .execute(&pool)
        .await
        .unwrap();
    saturn::db::set_setting(&pool, "tier_cheap", "openai_resp::gpt-5.4")
        .await
        .unwrap();

    // The account lost gpt-5.4; the refresh carries the shrunken catalog.
    seed_refresh(&pool, Some(&["gpt-5.5"])).await.unwrap();

    let model: Option<String> = sqlx::query_scalar("SELECT model FROM agents WHERE id = ?")
        .bind(&agent.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(model, None, "a dropped slug must not stay pinned");
    assert_eq!(
        saturn::db::get_setting(&pool, "tier_cheap").await.unwrap(),
        None
    );
}

/// A slug the catalog keeps must survive the replace.
#[tokio::test]
async fn a_surviving_slug_keeps_its_pin_across_a_refresh() {
    let (_app, pool) = test_app_with_config(selfhost_config()).await;
    seed_connected(&pool, &["gpt-5.5", "gpt-5.4"]).await;
    let agent = common::create_test_agent(&pool, "Pinned", None).await;
    sqlx::query("UPDATE agents SET model = ? WHERE id = ?")
        .bind("openai_resp::gpt-5.5")
        .bind(&agent.id)
        .execute(&pool)
        .await
        .unwrap();

    seed_refresh(&pool, Some(&["gpt-5.5"])).await.unwrap();

    let model: Option<String> = sqlx::query_scalar("SELECT model FROM agents WHERE id = ?")
        .bind(&agent.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(model.as_deref(), Some("openai_resp::gpt-5.5"));
}

/// Removing a single model unpins it too — same orphan, narrower path.
#[tokio::test]
async fn removing_one_model_unpins_it() {
    let (_app, pool) = test_app_with_config(selfhost_config()).await;
    let provider_id = seed_connected(&pool, &["gpt-5.5"]).await;
    let models = saturn::db::list_custom_models(&pool, &provider_id)
        .await
        .unwrap();
    let agent = common::create_test_agent(&pool, "Pinned", None).await;
    sqlx::query("UPDATE agents SET model = ? WHERE id = ?")
        .bind("openai_resp::gpt-5.5")
        .bind(&agent.id)
        .execute(&pool)
        .await
        .unwrap();

    saturn::db::delete_custom_model(&pool, &models[0].id)
        .await
        .unwrap();

    let model: Option<String> = sqlx::query_scalar("SELECT model FROM agents WHERE id = ?")
        .bind(&agent.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(model, None);
}

/// A second layer pinned to a removed model keeps its pin; the gate refuses it.
#[tokio::test]
async fn removing_a_model_keeps_a_second_layer_pinned_to_it() {
    let (_app, pool) = test_app_with_config(selfhost_config()).await;
    let provider_id = seed_connected(&pool, &["gpt-5.5"]).await;
    let models = saturn::db::list_custom_models(&pool, &provider_id)
        .await
        .unwrap();
    let key = saturn::approval::SECOND_LAYER_KEY;
    let pinned = r#"{"enabled":true,"model":"openai_resp::gpt-5.5"}"#;
    saturn::db::set_setting(&pool, key, pinned).await.unwrap();
    saturn::db::delete_custom_model(&pool, &models[0].id)
        .await
        .unwrap();
    let layer = saturn::approval::load_second_layer(&pool).await.unwrap();
    assert!(layer.enabled);
    let gone = saturn::approval::SecondLayerModel::Model("openai_resp::gpt-5.5".into());
    assert_eq!(layer.model, gone);
}

/// Changing the wire protocol renames every genai_name the provider offers;
/// the old names must not stay pinned.
#[tokio::test]
async fn changing_the_wire_protocol_unpins_the_old_names() {
    let (_app, pool) = test_app_with_config(selfhost_config()).await;
    let key = test_credential_key();
    let id = saturn::db::insert_custom_provider(
        &pool,
        &key,
        "mine",
        "https://api.example.com/v1/",
        "openai",
        Some("sk-test"),
    )
    .await
    .unwrap();
    saturn::db::insert_custom_model(&pool, &id, "m1", "M1", None)
        .await
        .unwrap();
    let agent = common::create_test_agent(&pool, "Pinned", None).await;
    sqlx::query("UPDATE agents SET model = ? WHERE id = ?")
        .bind("openai::m1")
        .bind(&agent.id)
        .execute(&pool)
        .await
        .unwrap();

    saturn::db::update_custom_provider(
        &pool,
        &key,
        &id,
        "mine",
        "https://api.example.com/v1/",
        "openai_resp",
        None,
    )
    .await
    .unwrap();

    let model: Option<String> = sqlx::query_scalar("SELECT model FROM agents WHERE id = ?")
        .bind(&agent.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(model, None, "the renamed slug must not stay pinned");
}

/// Unpinning deletes the tier setting, but dispatch resolves against the
/// in-memory snapshot — heal must reload it even when it changes nothing,
/// or every agent keeps routing at the removed model.
#[tokio::test]
async fn logout_refreshes_the_live_tier_snapshot() {
    let (_app, state) = common::test_app_with_config_and_state(selfhost_config()).await;
    seed_connected(&state.pool, &["gpt-5.5"]).await;
    saturn::db::set_setting(&state.pool, "tier_powerful", "openai_resp::gpt-5.5")
        .await
        .unwrap();
    // A login publishes its models into the override map; without that the
    // pin would not validate and the tier would never load it.
    let custom = saturn::db::list_custom_model_overrides(&state.pool, &state.credential_key, true)
        .await
        .unwrap();
    saturn::config::overlay_custom_models(&mut state.models_overrides.write().unwrap(), custom);
    saturn::api::heal_broken_tiers(&state).await;
    assert_eq!(
        state.tiers.read().unwrap().powerful,
        "openai_resp::gpt-5.5",
        "precondition: the snapshot holds the pin"
    );

    saturn::db::delete_codex_login(&state.pool, "codex")
        .await
        .unwrap();
    saturn::api::heal_broken_tiers(&state).await;

    assert_ne!(
        state.tiers.read().unwrap().powerful,
        "openai_resp::gpt-5.5",
        "a removed model must not survive in the live tier snapshot"
    );
}

/// A tier- or default-routed turn has no `agents.model` pin, so logout must
/// find it by the model the turn resolved; the name then reverts to BYOK.
#[tokio::test]
async fn logout_stops_tier_routed_turns_and_restores_byok_key() {
    use saturn::provider_keys::ProviderName;
    let (app, state) = common::test_app_with_config_and_state(selfhost_config()).await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    seed_connected(&state.pool, &["gpt-5.5"]).await;
    let custom = saturn::db::list_custom_model_overrides(&state.pool, &state.credential_key, true)
        .await
        .unwrap();
    saturn::config::overlay_custom_models(&mut state.models_overrides.write().unwrap(), custom);
    state
        .provider_keys
        .write()
        .unwrap()
        .set(ProviderName::OpenAI, "byok-private".into());
    let routed = common::create_test_agent(&state.pool, "Tier routed", None).await;
    let other = common::create_test_agent(&state.pool, "Other", None).await;
    let (tx, rx) = tokio::sync::watch::channel(None);
    let (other_tx, other_rx) = tokio::sync::watch::channel(None);
    {
        let mut map = state.interrupt_map.lock().unwrap();
        map.insert(routed.id.clone(), tx.into());
        map.insert(other.id.clone(), other_tx.into());
    }
    saturn::interrupt::register_turn_model(
        &state.interrupt_map,
        &routed.id,
        "openai_resp::gpt-5.5",
    );
    saturn::interrupt::register_turn_model(&state.interrupt_map, &other.id, "openai::gpt-5");
    let client =
        saturn::config::build_client(state.models_overrides.clone(), state.provider_keys.clone());

    for _ in 0..2 {
        let response = app
            .clone()
            .oneshot(req(Method::POST, "/api/v1/auth/codex/logout", &cookie))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            client
                .resolve_service_target("openai_resp::gpt-5.5")
                .await
                .unwrap()
                .auth
                .single_key_value()
                .ok(),
            Some("byok-private".to_string()),
            "a signed-out Codex name falls back to the BYOK key"
        );
    }
    assert_eq!(
        *rx.borrow(),
        Some(saturn::interrupt::InterruptCause::OperatorStop)
    );
    assert_eq!(*other_rx.borrow(), None);
}

/// The other half of the backed-name rule: a model a signed-in provider
/// actually offers must be pinnable to an agent and to a tier. Rejecting it
/// would make the whole sign-in useless.
#[tokio::test]
async fn a_live_custom_model_is_pinnable_to_an_agent_and_a_tier() {
    let (app, state) = common::test_app_with_config_and_state(selfhost_config()).await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    seed_connected(&state.pool, &["gpt-5.5"]).await;
    // A login publishes its models into the live override map.
    let custom = saturn::db::list_custom_model_overrides(&state.pool, &state.credential_key, true)
        .await
        .unwrap();
    saturn::config::overlay_custom_models(&mut state.models_overrides.write().unwrap(), custom);

    let resp = app
        .clone()
        .oneshot(json_req(
            Method::POST,
            "/api/v1/agents",
            &cookie,
            &serde_json::json!({"title": "codex-agent", "model": "openai_resp::gpt-5.5"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    assert_eq!(body_json(resp).await["model"], "openai_resp::gpt-5.5");

    let resp = app
        .oneshot(json_req(
            Method::POST,
            "/api/v1/settings/tier-models",
            &cookie,
            &serde_json::json!({"powerful": "openai_resp::gpt-5.5"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
}

/// Only namespaced pins can be unbacked. A bare id passes through to genai
/// verbatim, so clearing it would break a working pin — including any
/// discovered-only Anthropic id on a boot where the list came back empty.
#[test]
fn stale_pins_never_touch_bare_ids() {
    let pins = vec![
        "claude-opus-4-8".to_string(),
        "some-unknown-bare-id".to_string(),
        "openai_resp::gone".to_string(),
        "openai::kimi-k3".to_string(),
    ];

    let stale = saturn::db::stale_namespaced_pins(pins, |m| m == "openai::kimi-k3");

    assert_eq!(stale, vec!["openai_resp::gone"]);
}

#[test]
fn stale_pins_are_empty_when_everything_resolves() {
    let pins = vec!["openai_resp::gpt-5.5".to_string()];
    assert!(saturn::db::stale_namespaced_pins(pins, |_| true).is_empty());
}

#[tokio::test]
async fn distinct_pins_covers_all_agent_model_slots() {
    let (_app, pool) = test_app_with_config(selfhost_config()).await;
    let agent = common::create_test_agent(&pool, "Pinned", None).await;
    sqlx::query("UPDATE agents SET model = ?, skill_scout_model = ?, tool_scout_model = ?, approval_scout_model = ? WHERE id = ?")
        .bind("openai_resp::a")
        .bind("openai_resp::b")
        .bind("openai_resp::c")
        .bind("openai_resp::d")
        .bind(&agent.id)
        .execute(&pool)
        .await
        .unwrap();

    let mut pins = saturn::db::distinct_agent_model_pins(&pool).await.unwrap();
    pins.sort();

    assert_eq!(
        pins,
        vec![
            "openai_resp::a",
            "openai_resp::b",
            "openai_resp::c",
            "openai_resp::d"
        ]
    );
}

/// The boot heal asks this whether a pin still names something. It must read
/// the DB, not the decrypted override map — a rotated credential key makes
/// every model unreadable for one boot, and clearing pins on that basis is
/// unrecoverable.
#[tokio::test]
async fn model_existence_survives_an_unreadable_key() {
    let (_app, pool) = test_app_with_config(selfhost_config()).await;
    seed_connected(&pool, &["gpt-5.5"]).await;
    // Corrupt the stored key the way a rotated SATURN_CREDENTIALS__KEY would.
    sqlx::query("UPDATE custom_providers SET encrypted_key = ? WHERE managed_by = 'codex'")
        .bind(vec![0u8; 40])
        .execute(&pool)
        .await
        .unwrap();

    let overrides = saturn::db::list_custom_model_overrides(&pool, &test_credential_key(), true)
        .await
        .unwrap();
    let registered = saturn::db::all_custom_model_names(&pool).await.unwrap();

    assert_eq!(overrides.len(), 1);
    assert_eq!(overrides[0].0, "openai_resp::gpt-5.5");
    assert!(overrides[0].1.deny);
    assert!(overrides[0].1.resolved_key.is_none());
    assert_eq!(
        registered,
        vec!["openai_resp::gpt-5.5"],
        "the model still exists, so its pin must not be healed away"
    );
}

/// Two providers minting the same `<wire>::<model>` makes the override map's
/// winner an ordering accident — and against the managed row, the loser's
/// traffic bills the wrong account.
#[tokio::test]
async fn a_user_model_cannot_shadow_a_managed_one() {
    let (app, pool, cookie) = selfhost_app().await;
    seed_connected(&pool, &["gpt-5.5"]).await;
    let mine = saturn::db::insert_custom_provider(
        &pool,
        &test_credential_key(),
        "mine",
        "https://api.example.com/v1/",
        "openai_resp",
        Some("sk-test"),
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(json_req(
            Method::POST,
            &format!("/api/v1/custom-providers/{mine}/models"),
            &cookie,
            &serde_json::json!({"model_id": "gpt-5.5", "display_label": "shadow"}),
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert_eq!(body_json(resp).await["code"], "genai_name_taken");
}

/// The same model id under a different wire protocol is a different genai
/// name, so it must still be allowed.
#[tokio::test]
async fn the_same_model_id_under_another_wire_protocol_is_fine() {
    let (app, pool, cookie) = selfhost_app().await;
    seed_connected(&pool, &["gpt-5.5"]).await;
    let mine = saturn::db::insert_custom_provider(
        &pool,
        &test_credential_key(),
        "mine",
        "https://api.example.com/v1/",
        "openai",
        Some("sk-test"),
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(json_req(
            Method::POST,
            &format!("/api/v1/custom-providers/{mine}/models"),
            &cookie,
            &serde_json::json!({"model_id": "gpt-5.5", "display_label": "mine"}),
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CREATED);
}

/// Skills pin models too; a removed provider must not leave one naming a
/// model with no override entry.
#[tokio::test]
async fn logout_unpins_skills_as_well_as_agents() {
    let (app, pool, cookie) = selfhost_app().await;
    seed_connected(&pool, &["gpt-5.5"]).await;
    sqlx::query(
        "INSERT INTO skills (name, description, source_dir, model, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 0, 0)",
    )
    .bind("pinned-skill")
    .bind("desc")
    .bind("pinned-skill")
    .bind("openai_resp::gpt-5.5")
    .execute(&pool)
    .await
    .unwrap();

    let resp = app
        .oneshot(req(Method::POST, "/api/v1/auth/codex/logout", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let model: Option<String> =
        sqlx::query_scalar("SELECT model FROM skills WHERE name = 'pinned-skill'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(model, None, "a skill pin must be cleared with the rest");
}

/// With the sign-in disabled nothing refreshes the token, so its models are
/// withheld from dispatch. That is only safe because an entry-less
/// `<ns>::<model>` is denied a key outright — withholding without the deny
/// falls through to the OpenAI BYOK slot and bills the user's own account.
#[tokio::test]
async fn withheld_managed_models_are_denied_not_billed_to_byok() {
    let (_app, pool) = test_app_with_config(selfhost_config()).await;
    seed_connected(&pool, &["gpt-5.5"]).await;
    let key = test_credential_key();

    let on = saturn::db::list_custom_model_overrides(&pool, &key, true)
        .await
        .unwrap();
    let off = saturn::db::list_custom_model_overrides(&pool, &key, false)
        .await
        .unwrap();
    assert_eq!(on.len(), 1, "enabled: the model dispatches");
    assert!(on[0].1.resolved_key.is_some() && !on[0].1.deny);
    assert_eq!(
        off.len(),
        1,
        "disabled: still named, so it cannot fall through"
    );
    assert!(off[0].1.deny, "disabled: and explicitly denied");

    // Withheld + an OpenAI key present is exactly the pass-8 misbilling shape.
    let mut map = saturn::config::ModelOverridesMap::default();
    saturn::config::overlay_custom_models(&mut map, off);
    let keys = std::sync::Arc::new(std::sync::RwLock::new(
        saturn::provider_keys::ProviderKeys::empty(),
    ));
    keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::OpenAI,
        "sk-user".into(),
    );

    let auth = saturn::config::resolve_byok_auth(
        &map,
        &keys,
        "openai_resp::gpt-5.5",
        genai::adapter::AdapterKind::OpenAIResp,
    );

    assert!(
        matches!(auth, Some(genai::resolver::AuthData::None)),
        "a withheld model must fail loudly, never spend the user's OpenAI key"
    );
}

/// A user-registered provider is unaffected by the sign-in's state.
#[tokio::test]
async fn withholding_spares_user_registered_providers() {
    let (_app, pool) = test_app_with_config(selfhost_config()).await;
    let key = test_credential_key();
    let id = saturn::db::insert_custom_provider(
        &pool,
        &key,
        "mine",
        "https://api.example.com/v1/",
        "openai",
        Some("sk-test"),
    )
    .await
    .unwrap();
    saturn::db::insert_custom_model(&pool, &id, "m1", "M1", None)
        .await
        .unwrap();

    let off = saturn::db::list_custom_model_overrides(&pool, &key, false)
        .await
        .unwrap();

    assert_eq!(off.len(), 1, "only OAuth-owned rows are withheld");
}

/// The third collision door: a user squats the slug *before* signing in. The
/// override map keeps one winner by row order, so seeding it anyway would
/// dispatch the ChatGPT model on the user's own OpenAI key.
#[tokio::test]
async fn a_sign_in_does_not_seed_a_slug_a_user_already_owns() {
    let (_app, pool) = test_app_with_config(selfhost_config()).await;
    let key = test_credential_key();
    let mine = saturn::db::insert_custom_provider(
        &pool,
        &key,
        "mine",
        "https://api.example.com/v1/",
        "openai_resp",
        Some("sk-user"),
    )
    .await
    .unwrap();
    saturn::db::insert_custom_model(&pool, &mine, "gpt-5.5", "mine", None)
        .await
        .unwrap();

    seed_connected(&pool, &["gpt-5.5", "gpt-5.4"]).await;

    let overrides = saturn::db::list_custom_model_overrides(&pool, &key, true)
        .await
        .unwrap();
    let clashing: Vec<_> = overrides
        .iter()
        .filter(|(n, _)| n == "openai_resp::gpt-5.5")
        .collect();
    assert_eq!(clashing.len(), 1, "exactly one provider may mint a name");
    assert_eq!(
        clashing[0].1.resolved_key.as_deref(),
        Some("sk-user"),
        "the pre-existing registration keeps the name"
    );
    assert!(
        overrides.iter().any(|(n, _)| n == "openai_resp::gpt-5.4"),
        "the non-colliding slug must still be seeded"
    );
}

/// Renaming a provider's wire protocol re-mints every genai name it offers.
#[tokio::test]
async fn renaming_the_wire_protocol_into_a_collision_is_refused() {
    let (app, pool, cookie) = selfhost_app().await;
    seed_connected(&pool, &["gpt-5.5"]).await;
    let mine = saturn::db::insert_custom_provider(
        &pool,
        &test_credential_key(),
        "mine",
        "https://api.example.com/v1/",
        "openai",
        Some("sk-test"),
    )
    .await
    .unwrap();
    saturn::db::insert_custom_model(&pool, &mine, "gpt-5.5", "mine", None)
        .await
        .unwrap();

    let resp = app
        .oneshot(json_req(
            Method::PUT,
            &format!("/api/v1/custom-providers/{mine}"),
            &cookie,
            &serde_json::json!({
                "display_name": "mine",
                "base_url": "https://api.example.com/v1/",
                "wire_protocol": "openai_resp"
            }),
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert_eq!(body_json(resp).await["code"], "genai_name_taken");
}

/// The catalog must not advertise a model dispatch withholds.
#[tokio::test]
async fn get_models_hides_managed_models_while_the_sign_in_is_off() {
    for (enabled, expected) in [(true, true), (false, false)] {
        let mut cfg = Config::default();
        cfg.selfhost.codex_oauth = enabled;
        let (app, pool) = test_app_with_config(cfg).await;
        let cookie = make_test_cookie(&app, "test_user").await.unwrap();
        seed_connected(&pool, &["gpt-5.5"]).await;

        let resp = app
            .oneshot(get_req("/api/v1/models", &cookie))
            .await
            .unwrap();
        let body = body_json(resp).await;
        let listed = body.to_string().contains("gpt-5.5");

        assert_eq!(listed, expected, "sign-in enabled={enabled}");
    }
}

/// Rows that collided before the guards existed must stay editable: the check
/// keys on a *change* of protocol, so a metadata-only edit (rotating a key,
/// renaming) can't be locked out by a collision it doesn't create. Driven at
/// the DB layer — the PUT route's base-URL check would need live DNS.
#[tokio::test]
async fn only_a_protocol_change_can_collide() {
    let (_app, pool) = test_app_with_config(selfhost_config()).await;
    let key = test_credential_key();
    let mut ids = Vec::new();
    // Two providers already minting `openai::gpt-4o`, as a pre-guard DB would.
    for name in ["first", "second"] {
        let id = saturn::db::insert_custom_provider(
            &pool,
            &key,
            name,
            "https://api.example.com/v1/",
            "openai",
            Some("sk-test"),
        )
        .await
        .unwrap();
        saturn::db::insert_custom_model(&pool, &id, "gpt-4o", name, None)
            .await
            .unwrap();
        ids.push(id);
    }

    assert!(
        !saturn::db::wire_protocol_change_collides(&pool, &ids[1], "openai")
            .await
            .unwrap(),
        "an unchanged protocol mints nothing new, so it cannot collide"
    );

    // Moving onto a protocol another provider already mints under does.
    saturn::db::insert_custom_model(&pool, &ids[0], "shared", "s", None)
        .await
        .unwrap();
    saturn::db::insert_custom_model(&pool, &ids[1], "shared", "s", None)
        .await
        .unwrap();
    saturn::db::update_custom_provider(
        &pool,
        &key,
        &ids[0],
        "first",
        "https://api.example.com/v1/",
        "gemini",
        None,
    )
    .await
    .unwrap();
    assert!(
        saturn::db::wire_protocol_change_collides(&pool, &ids[1], "gemini")
            .await
            .unwrap(),
        "moving onto another provider's protocol re-mints a taken name"
    );
}

/// A busy port 1455 clears the sign-in flag on its own, so a tier can find
/// itself on a model that cannot come back this boot. Keeping the pin would
/// halt every default-tier agent with the sign-in panel gone and no way back.
#[tokio::test]
async fn a_withheld_model_gets_healed_out_of_its_tier() {
    let (_app, state) = common::test_app_with_config_and_state(Config::default()).await;
    seed_connected(&state.pool, &["gpt-5.5"]).await;
    saturn::db::set_setting(&state.pool, "tier_powerful", "openai_resp::gpt-5.5")
        .await
        .unwrap();
    // Something dispatchable must exist, or heal would no-op regardless.
    state.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "sk-a".into(),
    );

    saturn::api::heal_broken_tiers(&state).await;

    assert_ne!(
        saturn::db::get_setting(&state.pool, "tier_powerful")
            .await
            .unwrap()
            .as_deref(),
        Some("openai_resp::gpt-5.5"),
        "the sign-in is off — agents must not be stranded on a withheld model"
    );
    assert_ne!(
        state.tiers.read().unwrap().powerful_alias,
        "openai_resp::gpt-5.5",
        "the live snapshot must follow, or dispatch keeps failing until restart"
    );
}

/// With the sign-in on, absence from the map is transient — here a key that
/// stopped decrypting, which restoring `SATURN_CREDENTIALS__KEY` undoes.
/// Re-pointing would discard the user's choice and never give it back.
#[tokio::test]
async fn a_managed_model_keeps_its_tier_while_the_sign_in_is_on() {
    let (_app, state) = common::test_app_with_config_and_state(selfhost_config()).await;
    let provider = seed_connected(&state.pool, &["gpt-5.5"]).await;
    // What a rotated key looks like from here: a blob that will not decrypt,
    // so the model drops out of the override map while the row stays.
    sqlx::query("UPDATE custom_providers SET encrypted_key = ? WHERE id = ?")
        .bind(vec![0u8; 40])
        .bind(&provider)
        .execute(&state.pool)
        .await
        .unwrap();
    saturn::db::set_setting(&state.pool, "tier_powerful", "openai_resp::gpt-5.5")
        .await
        .unwrap();
    state.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "sk-a".into(),
    );

    saturn::api::heal_broken_tiers(&state).await;

    assert_eq!(
        saturn::db::get_setting(&state.pool, "tier_powerful")
            .await
            .unwrap()
            .as_deref(),
        Some("openai_resp::gpt-5.5"),
        "the sign-in is live — the pin must survive a transient absence"
    );
}

/// The veto covers models that still hold a credential. A keyless row holds
/// none and is genuinely broken, so its tier must still heal — otherwise
/// every default-tier agent strands on a model that will never dispatch.
#[tokio::test]
async fn a_keyless_unmanaged_model_still_gets_healed_out_of_its_tier() {
    let (_app, state) = common::test_app_with_config_and_state(Config::default()).await;
    let provider = saturn::db::insert_custom_provider(
        &state.pool,
        &test_credential_key(),
        "Some Vendor",
        "https://vendor.example",
        "openai",
        None,
    )
    .await
    .unwrap();
    saturn::db::insert_custom_model(&state.pool, &provider, "glm-5.1", "GLM 5.1", None)
        .await
        .unwrap();
    saturn::db::set_setting(&state.pool, "tier_powerful", "openai::glm-5.1")
        .await
        .unwrap();
    state.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "sk-a".into(),
    );

    saturn::api::heal_broken_tiers(&state).await;

    assert_ne!(
        saturn::db::get_setting(&state.pool, "tier_powerful")
            .await
            .unwrap()
            .as_deref(),
        Some("openai::glm-5.1"),
        "a keyless model is broken, not withheld — heal must re-point it"
    );
}

/// A wrong `SATURN_CREDENTIALS__KEY` makes every custom row fail to decrypt,
/// so it vanishes from the override map. Healing off it would persist a tier
/// rewrite that restoring the key does not undo.
#[tokio::test]
async fn an_undecryptable_model_does_not_get_healed_out_of_its_tier() {
    let (_app, state) = common::test_app_with_config_and_state(Config::default()).await;
    let provider = saturn::db::insert_custom_provider(
        &state.pool,
        &test_credential_key(),
        "Some Vendor",
        "https://vendor.example",
        "openai",
        Some("sk-vendor"),
    )
    .await
    .unwrap();
    saturn::db::insert_custom_model(&state.pool, &provider, "glm-5.1", "GLM 5.1", None)
        .await
        .unwrap();
    // What a rotated key looks like from here: a blob that will not decrypt.
    sqlx::query("UPDATE custom_providers SET encrypted_key = ? WHERE id = ?")
        .bind(vec![0u8; 40])
        .bind(&provider)
        .execute(&state.pool)
        .await
        .unwrap();
    saturn::db::set_setting(&state.pool, "tier_powerful", "openai::glm-5.1")
        .await
        .unwrap();
    state.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "sk-a".into(),
    );

    saturn::api::heal_broken_tiers(&state).await;

    assert_eq!(
        saturn::db::get_setting(&state.pool, "tier_powerful")
            .await
            .unwrap()
            .as_deref(),
        Some("openai::glm-5.1"),
        "the credential is still there — the pin must survive a bad key"
    );
}

/// A reserved name has a key but will never dispatch — the built-in owns the
/// override slot. Vetoing its tier as "withheld" would strand every
/// default-tier agent with no way back.
#[tokio::test]
async fn a_tier_on_a_reserved_name_still_heals() {
    let (_app, state) = common::test_app_with_config_and_state(Config::default()).await;
    let provider = saturn::db::insert_custom_provider(
        &state.pool,
        &test_credential_key(),
        "Kimi Mirror",
        "https://1.1.1.1/v1/",
        "openai",
        Some("sk-mine"),
    )
    .await
    .unwrap();
    // Pre-guard row: `openai::kimi-k2.6` collides with the built-in.
    saturn::db::insert_custom_model(&state.pool, &provider, "kimi-k2.6", "mine", None)
        .await
        .unwrap();
    saturn::db::set_setting(&state.pool, "tier_powerful", "openai::kimi-k2.6")
        .await
        .unwrap();
    state.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "sk-a".into(),
    );

    saturn::api::heal_broken_tiers(&state).await;

    assert_ne!(
        saturn::db::get_setting(&state.pool, "tier_powerful")
            .await
            .unwrap()
            .as_deref(),
        Some("openai::kimi-k2.6"),
        "a reserved name never dispatches — the tier must be re-pointed"
    );
}

/// Native Saturn runs on the host, so a loopback API is where the browser's
/// callback lands; only the guest case is unreachable.
#[tokio::test]
async fn start_allows_a_loopback_api_in_native_mode() {
    let mut cfg = selfhost_config();
    cfg.api.host = "127.0.0.1".to_string();
    cfg.selfhost.native = true;
    let (app, _pool) = test_app_with_config(cfg).await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();

    let resp = app
        .oneshot(req(Method::POST, "/api/v1/auth/codex/start", &cookie))
        .await
        .unwrap();

    let body = body_json(resp).await;
    assert_ne!(body["code"], "callback_unreachable", "{body}");
}

/// Natively the callback listener binds the API host on the real machine, so
/// a non-loopback bind would publish the callback port to the network.
#[tokio::test]
async fn start_refuses_a_non_loopback_api_in_native_mode() {
    let mut cfg = selfhost_config();
    cfg.api.host = "0.0.0.0".to_string();
    cfg.selfhost.native = true;
    let (app, _pool) = test_app_with_config(cfg).await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();

    let resp = app
        .oneshot(req(Method::POST, "/api/v1/auth/codex/start", &cookie))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert_eq!(body_json(resp).await["code"], "callback_exposed");
}
