//! Behavioral tests locking the per-agent `model` alias-resolver contract:
//! `POST /agents` + `PUT /agents/{id}` accept the same model-value space as
//! `POST /settings/tier-models` (aliases, namespaced genai names, operator
//! `[models.*]`); typos reject synchronously with 400 `unknown_model`;
//! the stored value is verbatim — resolution happens at dispatch time so
//! `[models.*]` edits propagate without DB surgery.

use crate::common::*;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use tower::ServiceExt;

async fn post_agent(
    app: &axum::Router,
    cookie: &str,
    body: serde_json::Value,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .header("Cookie", cookie)
                .method(Method::POST)
                .uri("/api/v1/agents")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn put_agent(
    app: &axum::Router,
    cookie: &str,
    id: &str,
    body: serde_json::Value,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .header("Cookie", cookie)
                .method(Method::PUT)
                .uri(format!("/api/v1/agents/{}", id))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn post_agent_accepts_builtin_id_kimi_k3() {
    let (app, _pool, cookie) = test_app_authed().await;
    let resp = post_agent(
        &app,
        &cookie,
        serde_json::json!({"title": "kimi-id-test", "model": "kimi-k3"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;
    // Stored verbatim — dispatcher must resolve via `Config::resolve_model`.
    assert_eq!(body["model"], "kimi-k3");
}

#[tokio::test]
async fn post_agent_accepts_bare_builtin_id_haiku() {
    let (app, _pool, cookie) = test_app_authed().await;
    let resp = post_agent(
        &app,
        &cookie,
        serde_json::json!({"title": "haiku-id-test", "model": "claude-haiku-4-5"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;
    assert_eq!(body["model"], "claude-haiku-4-5");
}

#[tokio::test]
async fn post_agent_accepts_namespaced_genai_name() {
    let (app, _pool, cookie) = test_app_authed().await;
    let resp = post_agent(
        &app,
        &cookie,
        serde_json::json!({"title": "raw-genai-test", "model": "openai::gpt-4o"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;
    assert_eq!(body["model"], "openai::gpt-4o");
}

#[tokio::test]
async fn post_agent_keeps_legacy_deepseek_flash_pins() {
    let (app, _pool, cookie) = test_app_authed().await;
    for (index, model) in ["deepseek-v4-flash", "deepseek::deepseek-v4-flash"]
        .into_iter()
        .enumerate()
    {
        let resp = post_agent(
            &app,
            &cookie,
            serde_json::json!({"title": format!("legacy-flash-{index}"), "model": model}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED, "pin `{model}`");
        let body = body_json(resp).await;
        assert_eq!(body["model"], model);
    }
}

#[tokio::test]
async fn post_agent_rejects_removed_floating_aliases() {
    // The alias system is gone — `kimi`/`opus`-style ids must 400, not
    // store-and-misroute (bare `kimi` would reach genai as an Ollama model).
    let (app, _pool, cookie) = test_app_authed().await;
    for alias in ["kimi", "haiku", "sonnet", "opus"] {
        let resp = post_agent(
            &app,
            &cookie,
            serde_json::json!({"title": format!("alias-{alias}"), "model": alias}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "alias `{alias}`");
        let body = body_json(resp).await;
        assert_eq!(body["code"], "unknown_model");
    }
}

#[tokio::test]
async fn post_agent_accepts_pinned_concrete_version() {
    // Pinned concrete versions validate and store verbatim, immune to alias drift.
    let (app, _pool, cookie) = test_app_authed().await;
    let resp = post_agent(
        &app,
        &cookie,
        serde_json::json!({"title": "pinned-version-test", "model": "claude-opus-4-7"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;
    assert_eq!(body["model"], "claude-opus-4-7");
}

#[tokio::test]
async fn post_agent_rejects_unknown_alias() {
    let (app, pool, cookie) = test_app_authed().await;
    let resp = post_agent(
        &app,
        &cookie,
        serde_json::json!({"title": "typo-test", "model": "totally-fake"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "unknown_model");
    // No partial write — DB has zero agents.
    let agents = saturn::db::list_agents(&pool, None, false).await.unwrap();
    assert!(
        agents.is_empty(),
        "rejected create must not leave a row behind"
    );
}

#[tokio::test]
async fn post_agent_rejects_empty_model_string() {
    let (app, _pool, cookie) = test_app_authed().await;
    let resp = post_agent(
        &app,
        &cookie,
        serde_json::json!({"title": "empty-model-test", "model": ""}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "unknown_model");
}

#[tokio::test]
async fn post_agent_accepts_null_model() {
    // `model: null` means "use tier default" — must pass validation.
    let (app, _pool, cookie) = test_app_authed().await;
    let resp = post_agent(
        &app,
        &cookie,
        serde_json::json!({"title": "null-model-test", "model": serde_json::Value::Null}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;
    assert!(body["model"].is_null());
}

#[tokio::test]
async fn put_agent_accepts_builtin_id_kimi_k3() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "rename-target", None).await;
    let resp = put_agent(
        &app,
        &cookie,
        &agent.id,
        serde_json::json!({"model": "kimi-k3"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["model"], "kimi-k3");
}

#[tokio::test]
async fn put_agent_rejects_unknown_model_and_preserves_existing() {
    let (app, pool, cookie) = test_app_authed().await;
    let create = post_agent(
        &app,
        &cookie,
        serde_json::json!({"title": "stable-model", "model": "kimi-k3"}),
    )
    .await;
    assert_eq!(create.status(), StatusCode::CREATED);
    let agent_id = body_json(create).await["id"].as_str().unwrap().to_string();

    let resp = put_agent(
        &app,
        &cookie,
        &agent_id,
        serde_json::json!({"model": "totally-fake"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "unknown_model");

    // Previous model unchanged in DB.
    let fetched = saturn::db::get_agent(&pool, &agent_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched.model.as_deref(), Some("kimi-k3"));
}

#[tokio::test]
async fn put_agent_rejects_empty_model_string() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "empty-put-target", None).await;
    let resp = put_agent(&app, &cookie, &agent.id, serde_json::json!({"model": ""})).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "unknown_model");
}

#[tokio::test]
async fn put_agent_null_model_clears_override() {
    // Regression: `model: null` used to collapse to "absent" and keep the old
    // override, so the picker's Default choice silently reverted on refetch.
    let (app, pool, cookie) = test_app_authed().await;
    let create = post_agent(
        &app,
        &cookie,
        serde_json::json!({"title": "null-clear-target", "model": "kimi-k3"}),
    )
    .await;
    assert_eq!(create.status(), StatusCode::CREATED);
    let agent_id = body_json(create).await["id"].as_str().unwrap().to_string();

    let resp = put_agent(
        &app,
        &cookie,
        &agent_id,
        serde_json::json!({"model": serde_json::Value::Null}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(body_json(resp).await["model"].is_null());

    let fetched = saturn::db::get_agent(&pool, &agent_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched.model, None);
}

#[tokio::test]
async fn put_agent_omitted_model_stays_unchanged() {
    let (app, pool, cookie) = test_app_authed().await;
    let create = post_agent(
        &app,
        &cookie,
        serde_json::json!({"title": "omit-keep-target", "model": "kimi-k3"}),
    )
    .await;
    assert_eq!(create.status(), StatusCode::CREATED);
    let agent_id = body_json(create).await["id"].as_str().unwrap().to_string();

    let resp = put_agent(
        &app,
        &cookie,
        &agent_id,
        serde_json::json!({"title": "omit-keep-renamed"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    let fetched = saturn::db::get_agent(&pool, &agent_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched.model.as_deref(), Some("kimi-k3"));
}

#[tokio::test]
async fn put_agent_null_reasoning_effort_clears_override() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "effort-clear-target", None).await;
    let set = put_agent(
        &app,
        &cookie,
        &agent.id,
        serde_json::json!({"reasoning_effort": "high"}),
    )
    .await;
    assert_eq!(set.status(), StatusCode::OK);
    let stored = saturn::db::get_agent(&pool, &agent.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.reasoning_effort.as_deref(), Some("high"));

    let resp = put_agent(
        &app,
        &cookie,
        &agent.id,
        serde_json::json!({"reasoning_effort": serde_json::Value::Null}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    let fetched = saturn::db::get_agent(&pool, &agent.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched.reasoning_effort, None);
}

#[tokio::test]
async fn put_agent_rejects_invalid_reasoning_effort_and_preserves_existing() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "effort-reject-target", None).await;
    let set = put_agent(
        &app,
        &cookie,
        &agent.id,
        serde_json::json!({"reasoning_effort": "medium"}),
    )
    .await;
    assert_eq!(set.status(), StatusCode::OK);

    let resp = put_agent(
        &app,
        &cookie,
        &agent.id,
        serde_json::json!({"reasoning_effort": "turbo"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let err = body_json(resp).await;
    assert_eq!(err["code"], "invalid_reasoning_effort");
    // The shared error is parameterized by field — the plain-field rejection
    // must not name the scout variant.
    let msg = err["error"].as_str().unwrap_or_default();
    assert!(msg.contains("`reasoning_effort`"), "{msg}");
    assert!(!msg.contains("skill_scout"), "{msg}");

    let fetched = saturn::db::get_agent(&pool, &agent.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched.reasoning_effort.as_deref(), Some("medium"));
}

#[tokio::test]
async fn put_agent_omitted_reasoning_effort_stays_unchanged() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "effort-keep-target", None).await;
    let set = put_agent(
        &app,
        &cookie,
        &agent.id,
        serde_json::json!({"reasoning_effort": "low"}),
    )
    .await;
    assert_eq!(set.status(), StatusCode::OK);

    let resp = put_agent(
        &app,
        &cookie,
        &agent.id,
        serde_json::json!({"title": "effort-keep-renamed"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    let fetched = saturn::db::get_agent(&pool, &agent.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched.reasoning_effort.as_deref(), Some("low"));
}

#[tokio::test]
async fn put_agent_accepts_namespaced_genai_name() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "namespaced-put-target", None).await;
    let resp = put_agent(
        &app,
        &cookie,
        &agent.id,
        serde_json::json!({"model": "openai::gpt-4o"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["model"], "openai::gpt-4o");
}

#[tokio::test]
async fn put_agent_accepts_pinned_concrete_version() {
    // Re-pin an existing agent to a bare concrete version (new opus).
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "pin-put-target", None).await;
    let resp = put_agent(
        &app,
        &cookie,
        &agent.id,
        serde_json::json!({"model": "claude-opus-4-8"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["model"], "claude-opus-4-8");
}
