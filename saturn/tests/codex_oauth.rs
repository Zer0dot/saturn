#[path = "support/codex.rs"]
mod codex;
mod common;

use axum::http::{Method, StatusCode};
use codex::*;
use common::{agent_row, exec, scalar, test_app_with_config, test_app_with_config_and_state, Api};
use genai::resolver::AuthData;
use saturn::config::{Config, ModelOverridesMap};
use saturn::db;
use saturn::model_discovery::DiscoveredModel;
use saturn::provider_keys::ProviderName;
use serde_json::json;
use sqlx::SqlitePool;

const STATUS: &str = "/api/v1/auth/codex/status";
const LOGOUT: &str = "/api/v1/auth/codex/logout";
const START: &str = "/api/v1/auth/codex/start";
const GPT55: &str = "openai_resp::gpt-5.5";

fn config(sign_in: bool) -> Config {
    let mut cfg = Config::default();
    cfg.selfhost.codex_oauth = sign_in;
    cfg
}

async fn app_with(cfg: Config) -> (Api, SqlitePool) {
    let (app, pool) = test_app_with_config(cfg).await;
    (Api::login(&app, "test_user").await, pool)
}

async fn selfhost_app() -> (Api, SqlitePool) {
    app_with(config(true)).await
}

async fn seed_connected(pool: &SqlitePool, models: &[&str]) -> String {
    Login::sign_in("access-token", "refresh-token", models)
        .seed(pool)
        .await
}

/// A refresh-loop save; `None` when the row is gone.
async fn seed_refresh(pool: &SqlitePool, models: Option<&[&str]>) -> Option<String> {
    let login = Login::refresh("access-token", "refresh-token", models);
    login.save(pool).await.unwrap()
}

async fn model_ids(pool: &SqlitePool, provider_id: &str) -> Vec<String> {
    let models = db::list_custom_models(pool, provider_id).await.unwrap();
    models.into_iter().map(|m| m.model_id).collect()
}

async fn overrides(
    pool: &SqlitePool,
    include_codex: bool,
) -> Vec<(String, saturn::config::ModelOverride)> {
    let key = common::test_credential_key();
    db::list_custom_model_overrides(pool, &key, include_codex)
        .await
        .unwrap()
}

async fn logout(api: &Api) {
    api.call(Method::POST, LOGOUT, None)
        .await
        .is(StatusCode::NO_CONTENT);
}

/// The hosted tenant must never expose a per-user subscription login; the
/// absent route is also how the client feature-detects.
#[tokio::test]
async fn codex_routes_are_absent_without_the_selfhost_flag() {
    let (api, _) = Api::authed().await;
    for (method, uri) in [
        (Method::GET, STATUS),
        (Method::POST, START),
        (Method::POST, LOGOUT),
    ] {
        api.call(method, uri, None).await.is(StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn status_reports_the_stored_account_models_and_relogin_flag() {
    let (api, pool) = selfhost_app().await;
    let body = api.get(STATUS).await.ok();
    assert_eq!(body["connected"], false);
    assert_eq!(body["needs_relogin"], false);
    assert_eq!(body["models"], json!([]));

    seed_connected(&pool, &["gpt-5.5", "gpt-5.4"]).await;
    let body = api.get(STATUS).await.ok();
    assert_eq!(body["connected"], true);
    assert_eq!(body["plan"], "plus");
    assert_eq!(body["account_id"], "acct-1");
    assert_eq!(body["models"], json!(["gpt-5.5", "gpt-5.4"]));

    let sql = "UPDATE codex_auth SET refresh_failed = 1 WHERE id = 1";
    exec(&pool, sql, &[]).await;
    let body = api.get(STATUS).await.ok();
    assert_eq!(body["connected"], true);
    assert_eq!(
        body["needs_relogin"], true,
        "a refresh failure must surface as a re-login prompt"
    );
}

/// Removing the provider must unpin everything that named its models. A
/// surviving `openai_resp::<slug>` pin resolves to the OpenAI BYOK slot and
/// silently bills the user's own key at api.openai.com.
#[tokio::test]
async fn logout_drops_the_credential_its_models_and_every_pin_naming_them() {
    let (api, pool) = selfhost_app().await;
    seed_connected(&pool, &["gpt-5.5"]).await;
    let pinned = pinned_agent(&pool, "Pinned", GPT55).await;
    let sql = "UPDATE agents SET skill_scout_model = ?, tool_scout_model = ?, \
               approval_scout_model = ? WHERE id = ?";
    exec(&pool, sql, &[GPT55, GPT55, GPT55, &pinned]).await;
    let other = pinned_agent(&pool, "Other", "claude-opus-4-8").await;
    let keys = [
        "tier_powerful",
        "skill_scout_model",
        "tool_scout_model",
        "approval_scout_model",
    ];
    for key in keys {
        set_setting(&pool, key, GPT55).await;
    }
    pin_skill(&pool, GPT55).await;
    settle(&pool).await;

    logout(&api).await;

    assert!(codex_auth(&pool).await.is_none());
    let providers = db::list_custom_providers_with_key_status(&pool)
        .await
        .unwrap();
    assert!(
        providers.is_empty(),
        "logout must remove the managed provider row too"
    );
    let served = overrides(&pool, true).await;
    assert!(served.is_empty(), "its models must stop dispatching");
    assert_refused(&settle(&pool).await.0, GPT55);
    let agent = agent_row(&pool, &pinned).await;
    assert_eq!(
        agent.model, None,
        "agent must fall back to the default tier"
    );
    assert_eq!(agent.skill_scout_model, None);
    assert_eq!(agent.tool_scout_model, None);
    assert_eq!(agent.approval_scout_model, None);
    let approval_scout = db::approval_scout_model(&pool).await.unwrap();
    assert_eq!(approval_scout.as_deref(), Some("cheap"));
    for key in keys {
        assert_eq!(setting(&pool, key).await, None, "{key}");
    }
    assert_eq!(
        agent_model(&pool, &other).await.as_deref(),
        Some("claude-opus-4-8"),
        "an unrelated pin is left alone"
    );
    let sql = "SELECT model FROM skills WHERE name = 'pinned-skill'";
    let skill: Option<String> = scalar(&pool, sql, &[]).await;
    assert_eq!(skill, None, "a skill pin must be cleared with the rest");
}

/// The refresh loop rotates this row's key; a user edit through the ordinary
/// custom-provider API would be silently overwritten.
#[tokio::test]
async fn the_managed_provider_rejects_user_edits() {
    let (api, pool) = selfhost_app().await;
    let id = seed_connected(&pool, &["gpt-5.5"]).await;
    let model = db::list_custom_models(&pool, &id).await.unwrap()[0]
        .id
        .clone();
    let provider = format!("/api/v1/custom-providers/{id}");
    let edit = json!({
        "display_name": "hijacked",
        "base_url": "https://evil.example.com/v1/",
        "wire_protocol": "openai"
    });
    api.put(&provider, edit).await.is(StatusCode::CONFLICT);
    api.delete(&provider).await.is(StatusCode::CONFLICT);
    let add_model = json!({ "model_id": "gpt-9", "display_label": "gpt-9" });
    let models = format!("{provider}/models");
    api.post(&models, add_model).await.is(StatusCode::CONFLICT);
    let remove_model = format!("/api/v1/custom-models/{model}");
    api.delete(&remove_model).await.is(StatusCode::CONFLICT);
}

/// The client hides the managed row from the BYOK provider list on this
/// field alone; without it the row shows up as user-editable.
#[tokio::test]
async fn the_provider_list_marks_the_managed_row() {
    let (api, pool) = selfhost_app().await;
    seed_connected(&pool, &["gpt-5.5"]).await;
    user_provider(&pool, "openai", "sk-test").await;

    let body = api.get("/api/v1/custom-providers").await.ok();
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
    let (api, pool) = selfhost_app().await;
    let id = provider(&pool, "my gateway", GATEWAY_URL, "openai", Some("sk-mine")).await;

    // `openai::kimi-k2.6` is a built-in genai name (Moonshot-routed).
    let body = json!({ "model_id": "kimi-k2.6", "display_label": "mine" });
    let uri = format!("/api/v1/custom-providers/{id}/models");
    api.post(&uri, body)
        .await
        .code(StatusCode::CONFLICT, "genai_name_reserved");
    assert!(
        model_ids(&pool, &id).await.is_empty(),
        "the colliding model must not be stored"
    );
}

/// Same hazard by the back door: renaming the wire protocol re-mints every
/// model this provider offers, and one of them can land on a built-in.
#[tokio::test]
async fn a_wire_protocol_rename_onto_a_builtin_name_is_rejected() {
    let (api, pool) = selfhost_app().await;
    let id = provider(
        &pool,
        "my gateway",
        GATEWAY_URL,
        "anthropic",
        Some("sk-mine"),
    )
    .await;
    user_model(&pool, &id, "kimi-k2.6", "mine").await;

    let edit = json!({
        "display_name": "my gateway",
        "base_url": GATEWAY_URL,
        "wire_protocol": "openai"
    });
    api.put(&format!("/api/v1/custom-providers/{id}"), edit)
        .await
        .code(StatusCode::CONFLICT, "genai_name_reserved");
}

/// A row already holding a reserved name must stay editable, or its key can
/// never be rotated and its metadata never corrected. Only a rename onto a
/// reserved name is refused.
#[tokio::test]
async fn a_metadata_edit_of_a_legacy_colliding_row_is_allowed() {
    let (api, pool) = selfhost_app().await;
    let id = provider(&pool, "Kimi Mirror", GATEWAY_URL, "openai", Some("sk-mine")).await;
    // A legacy row: `openai::kimi-k2.6` is a built-in.
    user_model(&pool, &id, "kimi-k2.6", "mine").await;

    let edit = json!({
        "display_name": "Kimi Mirror renamed",
        "base_url": GATEWAY_URL,
        "wire_protocol": "openai"
    });
    api.put(&format!("/api/v1/custom-providers/{id}"), edit)
        .await
        .is(StatusCode::NO_CONTENT);
}

/// A user-registered provider must stay editable — the guard keys on the
/// owner tag, not on custom providers in general.
#[tokio::test]
async fn an_unmanaged_provider_is_still_editable() {
    let (api, pool) = selfhost_app().await;
    let id = user_provider(&pool, "openai", "sk-test").await;

    // Delete, not update: it shares the guard but skips base-URL validation,
    // which would need live DNS.
    api.delete(&format!("/api/v1/custom-providers/{id}"))
        .await
        .is(StatusCode::NO_CONTENT);
}

/// Re-login replaces the catalog wholesale: a slug the account lost must stop
/// dispatching rather than linger and 400 at turn time.
#[tokio::test]
async fn re_upsert_replaces_the_model_catalog() {
    let pool = common::test_pool().await;
    seed_connected(&pool, &["gpt-5.5", "old-model"]).await;
    let provider_id = seed_connected(&pool, &["gpt-5.5"]).await;

    assert_eq!(model_ids(&pool, &provider_id).await, ["gpt-5.5"]);
    let providers = db::list_custom_providers_with_key_status(&pool)
        .await
        .unwrap();
    assert_eq!(providers.len(), 1, "upsert must not fork a second row");
}

/// Models route through the `openai_resp` adapter at the ChatGPT endpoint,
/// with the access token as the resolved key — never the BYOK slot, which
/// would bill the user's own OpenAI account instead of their subscription.
#[tokio::test]
async fn managed_models_dispatch_through_the_chatgpt_endpoint() {
    let pool = common::test_pool().await;
    seed_connected(&pool, &["gpt-5.5"]).await;

    let overrides = overrides(&pool, true).await;
    let (name, ovr) = overrides
        .iter()
        .find(|(n, _)| n.ends_with("gpt-5.5"))
        .expect("managed model must reach the override map");
    assert_eq!(name, GPT55);
    assert_eq!(ovr.endpoint.as_deref(), Some(CHATGPT_ENDPOINT));
    assert_eq!(ovr.resolved_key.as_deref(), Some("access-token"));
}

/// A refresh keeps the stored catalog (rewriting it from a failed fetch would
/// delete models agents are pinned to) and, carrying no id_token, the plan.
#[tokio::test]
async fn a_refresh_save_keeps_the_stored_catalog_and_identity() {
    let pool = common::test_pool().await;
    let id = seed_connected(&pool, &["gpt-5.5", "gpt-5.4"]).await;

    seed_refresh(&pool, None).await;

    assert_eq!(model_ids(&pool, &id).await, ["gpt-5.5", "gpt-5.4"]);
    let auth = codex_auth(&pool).await.unwrap();
    assert_eq!(auth.account_id.as_deref(), Some("acct-1"));
    assert_eq!(auth.plan.as_deref(), Some("plus"));
}

/// An id_token may lack the account claims; the first account's id must not
/// describe the second one's token.
#[tokio::test]
async fn a_second_sign_in_never_inherits_the_first_account() {
    let pool = common::test_pool().await;
    let dispatch = async || {
        let entry = overrides(&pool, true).await.remove(0).1;
        (entry.resolved_key.unwrap(), entry.account_id)
    };
    seed_connected(&pool, &["gpt-5.5"]).await;
    seed_refresh(&pool, None).await;
    let first = ("access-token".into(), Some("acct-1".into()));
    assert_eq!(dispatch().await, first);

    let mut second = Login::sign_in("second-token", "second-refresh", &["gpt-5.5"]);
    (second.account, second.plan) = (None, None);
    second.seed(&pool).await;
    assert_eq!(dispatch().await, ("second-token".into(), None));
    let auth = codex_auth(&pool).await.unwrap();
    assert_eq!((auth.account_id, auth.plan), (None, None));
}

/// Collision filtering that empties a non-empty refreshed catalog must abort
/// the whole transaction with a typed error — the stored catalog, pins, and
/// credential survive untouched.
#[tokio::test]
async fn a_fully_colliding_catalog_aborts_without_touching_the_stored_login() {
    let pool = common::test_pool().await;
    // Fetched == stored before the transaction must still reach filtering.
    let id = seed_connected(&pool, &["gpt-5.5"]).await;
    set_setting(&pool, "tier_powerful", GPT55).await;
    // A user provider claims the sole refreshed slug under the same wire.
    let theirs = user_provider(&pool, "openai_resp", "sk-test").await;
    user_model(&pool, &theirs, "gpt-5.5", "gpt-5.5").await;

    let login = Login::refresh("at-rotated", "rt-rotated", Some(&["gpt-5.5"]));
    let err = login.save(&pool).await.unwrap_err();
    assert!(
        matches!(err, db::SaveLoginError::CatalogCollisionExhausted),
        "{err}"
    );

    assert_eq!(
        model_ids(&pool, &id).await,
        ["gpt-5.5"],
        "catalog untouched"
    );
    assert_eq!(
        setting(&pool, "tier_powerful").await.as_deref(),
        Some(GPT55),
        "tier pin untouched"
    );
    let key = common::test_credential_key();
    let access = db::get_managed_provider_access_token(&pool, &key, "codex")
        .await
        .unwrap();
    assert_eq!(
        access.as_deref(),
        Some("access-token"),
        "the abort must roll the credential write back too"
    );
    let (token, _) = db::get_codex_refresh_state(&pool, &key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(token, "refresh-token", "refresh credential rolled back");
}

/// The partial case must not overcorrect: unclaimed slugs still replace, and
/// the colliding ones keep their first-registration-wins skip.
#[tokio::test]
async fn a_partially_colliding_catalog_replaces_with_the_unclaimed_remainder() {
    let pool = common::test_pool().await;
    let id = seed_connected(&pool, &["gpt-5.5", "gpt-5.6"]).await;
    let theirs = user_provider(&pool, "openai_resp", "sk-test").await;
    user_model(&pool, &theirs, "gpt-5.5", "gpt-5.5").await;

    let login = Login::refresh("at-rotated", "rt-rotated", Some(&["gpt-5.5", "gpt-5.6"]));
    assert!(login.save(&pool).await.unwrap().is_some());
    assert_eq!(
        model_ids(&pool, &id).await,
        ["gpt-5.6"],
        "only the colliding slug is skipped"
    );
}

/// Re-login clears a prior refresh failure so the UI stops prompting.
#[tokio::test]
async fn a_fresh_login_clears_the_relogin_flag() {
    let pool = common::test_pool().await;
    seed_connected(&pool, &["gpt-5.5"]).await;
    let sql = "UPDATE codex_auth SET refresh_failed = 1 WHERE id = 1";
    exec(&pool, sql, &[]).await;

    seed_connected(&pool, &["gpt-5.5"]).await;

    assert!(!codex_auth(&pool).await.unwrap().refresh_failed);
}

/// An unreadable blob (restored snapshot, rotated key) is unrecoverable, so it
/// must prompt a re-login rather than read as a transient miss.
#[tokio::test]
async fn an_undecryptable_refresh_token_flags_a_relogin() {
    let pool = common::test_pool().await;
    seed_connected(&pool, &["gpt-5.5"]).await;
    sqlx::query("UPDATE codex_auth SET encrypted_refresh = ? WHERE id = 1")
        .bind(vec![0u8; 40])
        .execute(&pool)
        .await
        .unwrap();

    let key = common::test_credential_key();
    let token = db::get_codex_refresh_state(&pool, &key).await.unwrap();

    assert!(token.is_none());
    assert!(
        codex_auth(&pool).await.unwrap().refresh_failed,
        "must not read as connected & healthy"
    );
}

/// The withholding flag has to reach both the live override map and the
/// catalog: a dead token must not dispatch, nor be advertised, with the
/// sign-in off.
#[tokio::test]
async fn the_sign_in_flag_decides_dispatch_and_the_advertised_catalog() {
    for (enabled, dispatches) in [(true, true), (false, false)] {
        let (app, state) = test_app_with_config_and_state(config(enabled)).await;
        let api = Api::login(&app, "test_user").await;
        let provider_id = seed_connected(&state.pool, &["gpt-5.5"]).await;
        let listed = api.get("/api/v1/models").await.ok();
        assert_eq!(
            listed.to_string().contains("gpt-5.5"),
            dispatches,
            "sign-in enabled={enabled}"
        );

        // Any custom-provider mutation rebuilds and swaps the live map; use a
        // user row so the managed guard doesn't reject it.
        let mine = user_provider(&state.pool, "openai", "sk-test").await;
        api.delete(&format!("/api/v1/custom-providers/{mine}"))
            .await;

        let live = state.models_overrides.read().unwrap();
        let entry = live
            .get(GPT55)
            .expect("withheld or not, the name stays in the map");
        assert_eq!(
            entry.resolved_key.is_some() && !entry.deny,
            dispatches,
            "sign-in enabled={enabled} must decide whether {provider_id} dispatches"
        );
    }
}

/// With its sign-in disabled the logout route is gone, so the managed row
/// must be deletable (taking the refresh credential, or the loop keeps
/// spending it) while edits stay refused.
#[tokio::test]
async fn a_managed_row_with_its_sign_in_disabled_is_deletable_but_not_editable() {
    let (api, pool) = app_with(Config::default()).await;
    let id = seed_connected(&pool, &["gpt-5.5"]).await;
    let provider = format!("/api/v1/custom-providers/{id}");

    let add_model = json!({ "model_id": "gpt-9", "display_label": "gpt-9" });
    api.post(&format!("{provider}/models"), add_model)
        .await
        .is(StatusCode::CONFLICT);
    api.delete(&provider).await.is(StatusCode::NO_CONTENT);
    assert!(
        codex_auth(&pool).await.is_none(),
        "the refresh half must not outlive its provider row"
    );
}

/// A refresh whose provider row vanished must not re-create it, and must drop
/// the orphaned credential rather than spend it every tick.
#[tokio::test]
async fn a_refresh_after_logout_does_not_resurrect_the_credential() {
    let pool = common::test_pool().await;
    seed_connected(&pool, &["gpt-5.5"]).await;
    // Provider row gone, credential still stored — the orphan state.
    db::delete_managed_provider(&pool, "codex").await.unwrap();
    assert!(codex_auth(&pool).await.is_some());

    let saved = seed_refresh(&pool, Some(&["gpt-5.5"])).await;

    assert!(saved.is_none(), "update-only save must not insert a row");
    let providers = db::list_custom_providers_with_key_status(&pool)
        .await
        .unwrap();
    assert!(providers.is_empty());
    assert!(
        codex_auth(&pool).await.is_none(),
        "the orphaned credential must be dropped, not left to be refreshed"
    );
}

/// The VM's callback arrives through the launcher's forward, so a loopback
/// API can never receive it; natively the browser lands on the host's
/// loopback, and a non-loopback bind would publish the callback port.
#[tokio::test]
async fn start_checks_the_api_bind_against_where_the_callback_lands() {
    for (host, native, refused_with) in [
        ("127.0.0.1", false, Some("callback_unreachable")),
        ("127.0.0.1", true, None),
        ("0.0.0.0", true, Some("callback_exposed")),
    ] {
        let mut cfg = config(true);
        cfg.api.host = host.to_string();
        cfg.selfhost.native = native;
        let (api, _) = app_with(cfg).await;

        let reply = api.call(Method::POST, START, None).await;
        let row = format!("host={host} native={native}: {}", reply.text);
        match refused_with {
            Some(code) => {
                assert_eq!(reply.status, StatusCode::CONFLICT, "{row}");
                assert_eq!(reply.body["code"], code, "{row}");
            }
            None => assert_ne!(reply.body["code"], "callback_unreachable", "{row}"),
        }
    }
}

/// A refresh whose catalog lost a slug must unpin it — the model row goes
/// away, so the pin would name something with no override entry. A slug the
/// catalog keeps must survive the replace.
#[tokio::test]
async fn a_shrinking_catalog_unpins_only_the_slugs_it_drops() {
    let pool = common::test_pool().await;
    seed_connected(&pool, &["gpt-5.5", "gpt-5.4"]).await;
    let dropped = pinned_agent(&pool, "Dropped", "openai_resp::gpt-5.4").await;
    let kept = pinned_agent(&pool, "Kept", GPT55).await;
    set_setting(&pool, "tier_cheap", "openai_resp::gpt-5.4").await;

    // The account lost gpt-5.4; the refresh carries the shrunken catalog.
    seed_refresh(&pool, Some(&["gpt-5.5"])).await.unwrap();

    assert_eq!(
        agent_model(&pool, &dropped).await,
        None,
        "a dropped slug must not stay pinned"
    );
    assert_eq!(setting(&pool, "tier_cheap").await, None);
    assert_eq!(agent_model(&pool, &kept).await.as_deref(), Some(GPT55));
}

/// Removing a single model unpins agents too — same orphan, narrower path —
/// but a second layer pinned to it keeps its pin; the gate refuses it.
#[tokio::test]
async fn removing_one_model_unpins_agents_but_not_the_second_layer() {
    let pool = common::test_pool().await;
    let provider_id = seed_connected(&pool, &["gpt-5.5"]).await;
    let models = db::list_custom_models(&pool, &provider_id).await.unwrap();
    let agent = pinned_agent(&pool, "Pinned", GPT55).await;
    let layer = r#"{"enabled":true,"model":"openai_resp::gpt-5.5"}"#;
    set_setting(&pool, saturn::approval::SECOND_LAYER_KEY, layer).await;

    db::delete_custom_model(&pool, &models[0].id).await.unwrap();

    assert_eq!(agent_model(&pool, &agent).await, None);
    let layer = saturn::approval::load_second_layer(&pool).await.unwrap();
    assert!(layer.enabled);
    let gone = saturn::approval::SecondLayerModel::Model(GPT55.into());
    assert_eq!(layer.model, gone);
}

async fn settle(pool: &SqlitePool) -> (ModelOverridesMap, db::SettledPins) {
    db::settle_model_overrides(pool, &common::test_credential_key(), &config(true))
        .await
        .unwrap()
}

#[track_caller]
fn assert_refused(overrides: &ModelOverridesMap, name: &str) {
    let entry = &overrides[name];
    assert!(entry.deny && entry.retired, "{name}");
    assert_eq!(entry.resolved_key, None, "{name}");
}

const AGENT_PINS: [&str; 4] = [
    "model",
    "skill_scout_model",
    "tool_scout_model",
    "approval_scout_model",
];
const SETTING_PINS: [&str; 6] = [
    "tier_cheap",
    "tier_normal",
    "tier_powerful",
    "skill_scout_model",
    "tool_scout_model",
    "approval_scout_model",
];

/// Everything a model name can be pinned to on one canvas, the skill last.
async fn pins(pool: &SqlitePool, agent: &str) -> Vec<Option<String>> {
    let mut pins = Vec::new();
    for column in AGENT_PINS {
        let sql = format!("SELECT {column} FROM agents WHERE id = ?");
        pins.push(scalar(pool, &sql, &[agent]).await);
    }
    for key in SETTING_PINS {
        pins.push(setting(pool, key).await);
    }
    pins.push(Some(judge(pool).await));
    let skill = "SELECT model FROM skills WHERE name = 'pinned-skill'";
    pins.push(scalar(pool, skill, &[]).await);
    pins
}

/// The model the second approval judge is pinned to.
async fn judge(pool: &SqlitePool) -> String {
    let layer = saturn::approval::load_second_layer(pool).await.unwrap();
    layer.model.as_str().to_string()
}

async fn pin_judge(pool: &SqlitePool, model: &str) {
    let layer = json!({"enabled": true, "model": model}).to_string();
    set_setting(pool, saturn::approval::SECOND_LAYER_KEY, &layer).await;
}

async fn pin_all(pool: &SqlitePool, model: &str) -> String {
    let title = uuid::Uuid::new_v4().to_string();
    let agent = pinned_agent(pool, &title, model).await;
    for column in AGENT_PINS {
        let sql = format!("UPDATE agents SET {column} = ? WHERE id = ?");
        exec(pool, &sql, &[model, &agent]).await;
    }
    for key in SETTING_PINS {
        set_setting(pool, key, model).await;
    }
    pin_judge(pool, model).await;
    exec(pool, "DELETE FROM skills", &[]).await;
    pin_skill(pool, model).await;
    agent
}

/// The skill keeps its model: no dispatch reads it, and canvases share it.
#[tokio::test]
async fn a_sign_in_moves_api_key_pins_to_the_keys_own_name_once() {
    for (slug, own_name) in [("gpt-5.5", "gpt-5.5"), ("gpt-4o", "openai::gpt-4o")] {
        let pool = common::test_pool().await;
        settle(&pool).await;
        let codex = format!("openai_resp::{slug}");
        let agent = pin_all(&pool, &codex).await;
        let images = saturn::media_capabilities::Modalities {
            image: Some(true),
            ..Default::default()
        };
        db::set_modality_override(&pool, &codex, images)
            .await
            .unwrap();
        seed_connected(&pool, &[slug]).await;

        let (overrides, settled) = settle(&pool).await;
        assert!(settled.changed && settled.judge_repinned);
        assert!(settled.rerouted.contains(&codex));
        assert!(settled.repinned.contains_key(&agent));
        assert!(settled.released.is_empty());
        assert_eq!(
            overrides[&codex].resolved_key.as_deref(),
            Some("access-token")
        );
        let mut expected = vec![Some(own_name.to_string()); 11];
        expected.push(Some(codex.clone()));
        assert_eq!(pins(&pool, &agent).await, expected);
        let modalities = db::get_modality_overrides(&pool).await.unwrap();
        assert_eq!(modalities, [(own_name.to_string(), images)].into());

        // From here on the same name means the subscription.
        let chosen = pin_all(&pool, &codex).await;
        seed_refresh(&pool, Some(&[slug, "gpt-6"])).await;
        let (_, settled) = settle(&pool).await;
        assert!(settled.changed && !settled.judge_repinned);
        assert_eq!(settled.rerouted, ["openai_resp::gpt-6".into()].into());
        assert_eq!(pins(&pool, &chosen).await, vec![Some(codex.clone()); 12]);
        assert!(!settle(&pool).await.1.changed);
    }
}

/// Two providers can each serve a model called `gpt-4o`; the pin follows
/// neither of them.
#[tokio::test]
async fn a_moved_pin_never_lands_on_a_gateway() {
    let pool = common::test_pool().await;
    let gateway = user_provider(&pool, "openai", "sk-gateway").await;
    user_model(&pool, &gateway, "gpt-4o", "Gateway").await;
    settle(&pool).await;
    let agent = pinned_agent(&pool, "Pinned", "openai_resp::gpt-4o").await;
    pin_judge(&pool, "openai_resp::gpt-4o").await;
    seed_connected(&pool, &["gpt-4o"]).await;
    assert!(settle(&pool).await.1.judge_repinned);
    assert_eq!(agent_model(&pool, &agent).await, None);
    assert_eq!(judge(&pool).await, "removed::openai_resp::gpt-4o");
}

/// An operator entry keeps its own name and key, whoever registers it too.
#[tokio::test]
async fn a_provider_cannot_claim_a_name_the_operator_configured() {
    let pool = common::test_pool().await;
    let mut config = config(true);
    let entry = json!({"adapter": "openai_resp", "model_name": "gpt-5.5"});
    let entry = serde_json::from_value(entry).unwrap();
    config.models.insert("mine".into(), entry);
    let key = common::test_credential_key();
    db::settle_model_overrides(&pool, &key, &config)
        .await
        .unwrap();
    let agent = pinned_agent(&pool, "Pinned", GPT55).await;
    seed_connected(&pool, &["gpt-5.5"]).await;

    let settled = db::settle_model_overrides(&pool, &key, &config).await;
    assert!(settled.unwrap().1.rerouted.is_empty());
    assert_eq!(agent_model(&pool, &agent).await.as_deref(), Some(GPT55));
}

/// Nothing recorded who owned the names before, so today's owner keeps them.
#[tokio::test]
async fn a_first_load_leaves_pins_alone() {
    let pool = common::test_pool().await;
    seed_connected(&pool, &["gpt-5.5"]).await;
    let agent = pinned_agent(&pool, "Pinned", GPT55).await;
    let (_, settled) = settle(&pool).await;
    assert!(!settled.changed && settled.rerouted.is_empty());
    assert_eq!(agent_model(&pool, &agent).await.as_deref(), Some(GPT55));
}

/// A name the API key's own catalog or a built-in also uses must keep working
/// once a provider that shared it is gone; any other would bill the key. The
/// approval judge keeps a name only while it still means the same account.
#[tokio::test]
async fn only_names_the_api_key_does_not_list_are_refused_after_a_removal() {
    for (wire, model, refused, judge_keeps) in [
        ("openai_resp", "gpt-5.5", true, true),
        ("openai", "vendor-2", true, true),
        ("openai", "gpt-4o", false, false),
        ("openai", "chat-latest", false, false),
        ("openai", "kimi-k2.6", false, true),
        ("gemini", "gemini-3-pro", false, false),
    ] {
        let pool = common::test_pool().await;
        let listed = DiscoveredModel {
            id: "openai::chat-latest".into(),
            provider: ProviderName::OpenAI,
            display_name: "chat-latest".into(),
            max_input_tokens: None,
            max_output_tokens: None,
            supports_thinking: None,
        };
        db::set_discovered_models(&pool, &vec![listed])
            .await
            .unwrap();
        let builtin = settle(&pool).await.0;
        let id = user_provider(&pool, wire, "sk-vendor").await;
        user_model(&pool, &id, model, model).await;
        settle(&pool).await;
        let name = format!("{wire}::{model}");
        pin_judge(&pool, &name).await;
        db::delete_provider_with_credential(&pool, &id)
            .await
            .unwrap();

        let route = |models: &ModelOverridesMap| {
            let entry = models.get(&name);
            entry.map(|o| (o.deny, o.resolved_key.clone(), o.byok_provider))
        };
        for _ in 0..2 {
            let (overrides, _) = settle(&pool).await;
            if refused {
                assert_refused(&overrides, &name);
            } else {
                assert_eq!(route(&overrides), route(&builtin), "{name}");
            }
        }
        let removed = format!("removed::{name}");
        let kept = if judge_keeps { &name } else { &removed };
        assert_eq!(&judge(&pool).await, kept);
        if refused {
            let heir = provider(&pool, "heir", EXAMPLE_URL, wire, Some("sk-heir")).await;
            user_model(&pool, &heir, model, model).await;
            assert!(settle(&pool).await.1.judge_repinned);
            assert_eq!(judge(&pool).await, removed);
        }
    }
}

/// Changing the wire protocol renames every genai_name the provider offers;
/// the old names must not stay pinned.
#[tokio::test]
async fn changing_the_wire_protocol_unpins_the_old_names() {
    let pool = common::test_pool().await;
    let id = user_provider(&pool, "openai", "sk-test").await;
    user_model(&pool, &id, "m1", "M1").await;
    let agent = pinned_agent(&pool, "Pinned", "openai::m1").await;

    let key = common::test_credential_key();
    db::update_custom_provider(&pool, &key, &id, "mine", EXAMPLE_URL, "openai_resp", None)
        .await
        .unwrap();

    assert_eq!(
        agent_model(&pool, &agent).await,
        None,
        "the renamed slug must not stay pinned"
    );
}

/// Unpinning deletes the tier setting, but dispatch resolves against the
/// in-memory snapshot — heal must reload it even when it changes nothing,
/// or every agent keeps routing at the removed model.
#[tokio::test]
async fn logout_refreshes_the_live_tier_snapshot() {
    let (_app, state) = test_app_with_config_and_state(config(true)).await;
    seed_connected(&state.pool, &["gpt-5.5"]).await;
    set_setting(&state.pool, "tier_powerful", GPT55).await;
    // Without the published model the pin would not validate or load.
    publish_custom_models(&state).await;
    saturn::api::heal_broken_tiers(&state).await;
    assert_eq!(
        state.tiers.read().unwrap().powerful,
        GPT55,
        "precondition: the snapshot holds the pin"
    );

    db::delete_codex_login(&state.pool, "codex").await.unwrap();
    saturn::api::heal_broken_tiers(&state).await;

    assert_ne!(
        state.tiers.read().unwrap().powerful,
        GPT55,
        "a removed model must not survive in the live tier snapshot"
    );
}

/// A tier- or default-routed turn has no `agents.model` pin, so logout must
/// find it by the model the turn resolved; the name never reverts to BYOK.
#[tokio::test]
async fn logout_stops_tier_routed_turns_and_refuses_the_name() {
    let (app, state) = test_app_with_config_and_state(config(true)).await;
    let api = Api::login(&app, "test_user").await;
    seed_connected(&state.pool, &["gpt-5.5"]).await;
    publish_custom_models(&state).await;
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
    saturn::interrupt::register_turn_model(&state.interrupt_map, &routed.id, GPT55);
    saturn::interrupt::register_turn_model(&state.interrupt_map, &other.id, "openai::gpt-5");
    let client =
        saturn::config::build_client(state.models_overrides.clone(), state.provider_keys.clone());

    for _ in 0..2 {
        logout(&api).await;
        let target = client.resolve_service_target(GPT55).await.unwrap();
        assert!(
            matches!(target.auth, AuthData::None),
            "a signed-out Codex name must not spend the BYOK key"
        );
        assert_refused(&state.models_overrides.read().unwrap(), GPT55);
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
    let (app, state) = test_app_with_config_and_state(config(true)).await;
    let api = Api::login(&app, "test_user").await;
    seed_connected(&state.pool, &["gpt-5.5"]).await;
    publish_custom_models(&state).await;

    let agent = json!({"title": "codex-agent", "model": GPT55});
    let created = api.post("/api/v1/agents", agent).await;
    assert_eq!(created.is(StatusCode::CREATED)["model"], GPT55);
    api.post("/api/v1/settings/tier-models", json!({"powerful": GPT55}))
        .await
        .is(StatusCode::NO_CONTENT);
}

/// Only namespaced pins can be unbacked. A bare id passes through to genai
/// verbatim, so clearing it would break a working pin — including any
/// discovered-only Anthropic id on a boot where the list came back empty.
#[test]
fn stale_pins_are_only_unresolved_namespaced_ids() {
    let pins = [
        "claude-opus-4-8",
        "some-unknown-bare-id",
        "openai_resp::gone",
        "openai::kimi-k3",
    ];
    let pins = pins.map(String::from).to_vec();

    let stale = db::stale_namespaced_pins(pins, |m| m == "openai::kimi-k3");

    assert_eq!(stale, vec!["openai_resp::gone"]);
    let resolved = vec![GPT55.to_string()];
    assert!(db::stale_namespaced_pins(resolved, |_| true).is_empty());
}

#[tokio::test]
async fn distinct_pins_covers_all_agent_model_slots() {
    let pool = common::test_pool().await;
    let agent = pinned_agent(&pool, "Pinned", "openai_resp::a").await;
    let sql = "UPDATE agents SET skill_scout_model = ?, tool_scout_model = ?, \
               approval_scout_model = ? WHERE id = ?";
    let slots = ["openai_resp::b", "openai_resp::c", "openai_resp::d"];
    exec(&pool, sql, &[slots[0], slots[1], slots[2], &agent]).await;

    let mut pins = db::distinct_agent_model_pins(&pool).await.unwrap();
    pins.sort();

    assert_eq!(
        pins,
        [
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
    let pool = common::test_pool().await;
    let id = seed_connected(&pool, &["gpt-5.5"]).await;
    corrupt_key(&pool, &id).await;

    let overrides = overrides(&pool, true).await;
    let registered = db::all_custom_model_names(&pool).await.unwrap();

    assert_eq!(overrides.len(), 1);
    assert_eq!(overrides[0].0, GPT55);
    assert!(overrides[0].1.deny);
    assert!(overrides[0].1.resolved_key.is_none());
    assert_eq!(
        registered,
        vec![GPT55],
        "the model still exists, so its pin must not be healed away"
    );
}

/// Two providers minting the same `<wire>::<model>` makes the override map's
/// winner an ordering accident — and against the managed row, the loser's
/// traffic bills the wrong account. The same model id under another wire
/// protocol is a different genai name, so it is still allowed.
#[tokio::test]
async fn a_user_model_cannot_shadow_a_managed_one() {
    let (api, pool) = selfhost_app().await;
    seed_connected(&pool, &["gpt-5.5"]).await;
    for (wire, label, status, code) in [
        (
            "openai_resp",
            "shadow",
            StatusCode::CONFLICT,
            Some("genai_name_taken"),
        ),
        ("openai", "mine", StatusCode::CREATED, None),
    ] {
        let mine = user_provider(&pool, wire, "sk-test").await;
        let body = json!({"model_id": "gpt-5.5", "display_label": label});
        let reply = api
            .post(&format!("/api/v1/custom-providers/{mine}/models"), body)
            .await;
        assert_eq!(reply.status, status, "{wire}: {}", reply.text);
        if let Some(code) = code {
            assert_eq!(reply.body["code"], code, "{wire}");
        }
    }
}

/// With the sign-in disabled nothing refreshes the token, so its models are
/// withheld from dispatch. That is only safe because an entry-less
/// `<ns>::<model>` is denied a key outright — withholding without the deny
/// falls through to the OpenAI BYOK slot and bills the user's own account.
#[tokio::test]
async fn withheld_managed_models_are_denied_not_billed_to_byok() {
    let pool = common::test_pool().await;
    seed_connected(&pool, &["gpt-5.5"]).await;

    let on = overrides(&pool, true).await;
    let off = overrides(&pool, false).await;
    assert_eq!(on.len(), 1, "enabled: the model dispatches");
    assert!(on[0].1.resolved_key.is_some() && !on[0].1.deny);
    assert_eq!(
        off.len(),
        1,
        "disabled: still named, so it cannot fall through"
    );
    assert!(off[0].1.deny, "disabled: and explicitly denied");

    // Withheld with an OpenAI key present is the misbilling shape.
    let mut map = saturn::config::ModelOverridesMap::default();
    saturn::config::overlay_custom_models(&mut map, off);
    let keys = std::sync::Arc::new(std::sync::RwLock::new(
        saturn::provider_keys::ProviderKeys::empty(),
    ));
    keys.write()
        .unwrap()
        .set(ProviderName::OpenAI, "sk-user".into());

    let auth = saturn::config::resolve_byok_auth(
        &map,
        &keys,
        GPT55,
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
    let pool = common::test_pool().await;
    let id = user_provider(&pool, "openai", "sk-test").await;
    user_model(&pool, &id, "m1", "M1").await;

    let off = overrides(&pool, false).await;

    assert_eq!(off.len(), 1, "only OAuth-owned rows are withheld");
}

/// The third collision door: a user squats the slug *before* signing in. The
/// override map keeps one winner by row order, so seeding it anyway would
/// dispatch the ChatGPT model on the user's own OpenAI key.
#[tokio::test]
async fn a_sign_in_does_not_seed_a_slug_a_user_already_owns() {
    let pool = common::test_pool().await;
    let mine = user_provider(&pool, "openai_resp", "sk-user").await;
    user_model(&pool, &mine, "gpt-5.5", "mine").await;

    seed_connected(&pool, &["gpt-5.5", "gpt-5.4"]).await;

    let overrides = overrides(&pool, true).await;
    let clashing: Vec<_> = overrides.iter().filter(|(n, _)| n == GPT55).collect();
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
    let (api, pool) = selfhost_app().await;
    seed_connected(&pool, &["gpt-5.5"]).await;
    let mine = user_provider(&pool, "openai", "sk-test").await;
    user_model(&pool, &mine, "gpt-5.5", "mine").await;

    let edit = json!({
        "display_name": "mine",
        "base_url": EXAMPLE_URL,
        "wire_protocol": "openai_resp"
    });
    api.put(&format!("/api/v1/custom-providers/{mine}"), edit)
        .await
        .code(StatusCode::CONFLICT, "genai_name_taken");
}

/// Rows that collided before the guards existed must stay editable: the check
/// keys on a *change* of protocol, so a metadata-only edit (rotating a key,
/// renaming) can't be locked out by a collision it doesn't create. Driven at
/// the DB layer — the PUT route's base-URL check would need live DNS.
#[tokio::test]
async fn only_a_protocol_change_can_collide() {
    let pool = common::test_pool().await;
    let mut ids = Vec::new();
    // Two providers already minting `openai::gpt-4o`, as a legacy DB would.
    for name in ["first", "second"] {
        let id = provider(&pool, name, EXAMPLE_URL, "openai", Some("sk-test")).await;
        user_model(&pool, &id, "gpt-4o", name).await;
        ids.push(id);
    }

    let collides = db::wire_protocol_change_collides(&pool, &ids[1], "openai").await;
    assert!(
        !collides.unwrap(),
        "an unchanged protocol mints nothing new, so it cannot collide"
    );

    // Moving onto a protocol another provider already mints under does.
    user_model(&pool, &ids[0], "shared", "s").await;
    user_model(&pool, &ids[1], "shared", "s").await;
    let key = common::test_credential_key();
    db::update_custom_provider(&pool, &key, &ids[0], "first", EXAMPLE_URL, "gemini", None)
        .await
        .unwrap();
    let collides = db::wire_protocol_change_collides(&pool, &ids[1], "gemini").await;
    assert!(
        collides.unwrap(),
        "moving onto another provider's protocol re-mints a taken name"
    );
}

/// Tier heal re-points a tier off a model that cannot dispatch, but never off
/// one whose credential is only transiently unreadable: re-pointing would
/// discard the user's choice and never give it back.
#[tokio::test]
async fn tier_heal_repoints_broken_models_but_not_transiently_absent_ones() {
    struct User {
        name: &'static str,
        base_url: &'static str,
        key: Option<&'static str>,
        model_id: &'static str,
    }
    struct Case {
        why: &'static str,
        sign_in: bool,
        /// `None` seeds the managed Codex row.
        user: Option<User>,
        corrupt_key: bool,
        pin: &'static str,
        healed: bool,
    }
    let vendor = |key| User {
        name: "Some Vendor",
        base_url: "https://vendor.example",
        key,
        model_id: "glm-5.1",
    };
    for case in [
        Case {
            why: "a busy port 1455 clears the sign-in flag: a withheld model cannot come back",
            sign_in: false,
            user: None,
            corrupt_key: false,
            pin: GPT55,
            healed: true,
        },
        Case {
            why: "with the sign-in on, a key that stopped decrypting is transient",
            sign_in: true,
            user: None,
            corrupt_key: true,
            pin: GPT55,
            healed: false,
        },
        Case {
            why: "a keyless model is broken, not withheld",
            sign_in: false,
            user: Some(vendor(None)),
            corrupt_key: false,
            pin: "openai::glm-5.1",
            healed: true,
        },
        Case {
            why: "a wrong credentials key still leaves the credential there",
            sign_in: false,
            user: Some(vendor(Some("sk-vendor"))),
            corrupt_key: true,
            pin: "openai::glm-5.1",
            healed: false,
        },
        Case {
            why: "a reserved name has a key but the built-in owns the slot",
            sign_in: false,
            user: Some(User {
                name: "Kimi Mirror",
                base_url: GATEWAY_URL,
                key: Some("sk-mine"),
                model_id: "kimi-k2.6",
            }),
            corrupt_key: false,
            pin: "openai::kimi-k2.6",
            healed: true,
        },
    ] {
        let (_app, state) = test_app_with_config_and_state(config(case.sign_in)).await;
        let pool = &state.pool;
        let provider_id = match case.user {
            None => seed_connected(pool, &["gpt-5.5"]).await,
            Some(user) => {
                let id = provider(pool, user.name, user.base_url, "openai", user.key).await;
                user_model(pool, &id, user.model_id, user.name).await;
                id
            }
        };
        if case.corrupt_key {
            corrupt_key(pool, &provider_id).await;
        }
        set_setting(pool, "tier_powerful", case.pin).await;
        // Something dispatchable must exist, or heal would no-op regardless.
        state
            .provider_keys
            .write()
            .unwrap()
            .set(ProviderName::Anthropic, "sk-a".into());

        saturn::api::heal_broken_tiers(&state).await;

        let stored = setting(pool, "tier_powerful").await;
        assert_eq!(
            stored.as_deref() != Some(case.pin),
            case.healed,
            "{}",
            case.why
        );
        if case.healed {
            let live = state.tiers.read().unwrap().powerful_alias.clone();
            assert_ne!(live, case.pin, "live snapshot must follow: {}", case.why);
        }
    }
}
