//! Behavioral tests for the per-agent `model` field's alias-resolver contract.
//!
//! Locks the spec at `(private notes)`:
//! - `POST /agents` + `PUT /agents/{id}` accept the same model-value space as
//!   `POST /settings/tier-models` (built-in aliases, namespaced genai names,
//!   operator `[models.*]` entries).
//! - Typos rejected synchronously with 400 `unknown_model`.
//! - Stored alias is preserved verbatim — resolution happens at dispatch time
//!   so operator `[models.*]` edits propagate without DB surgery.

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

// ---------------------------------------------------------------------------
// POST /agents
// ---------------------------------------------------------------------------

#[tokio::test]
async fn post_agent_accepts_builtin_alias_kimi() {
    let (app, _pool, cookie) = test_app_authed().await;
    let resp = post_agent(
        &app,
        &cookie,
        serde_json::json!({"title": "kimi-alias-test", "model": "kimi"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;
    // Stored verbatim — resolve-at-dispatch contract. Locking this means
    // the dispatcher MUST run `Config::resolve_model` on the way out.
    assert_eq!(body["model"], "kimi");
}

#[tokio::test]
async fn post_agent_accepts_bare_builtin_alias_haiku() {
    let (app, _pool, cookie) = test_app_authed().await;
    let resp = post_agent(
        &app,
        &cookie,
        serde_json::json!({"title": "haiku-alias-test", "model": "haiku"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;
    assert_eq!(body["model"], "haiku");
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
async fn post_agent_accepts_pinned_concrete_version() {
    // Headline of the versioned catalog: an agent can pin a bare concrete
    // version (here the OLD opus) — which previously 400'd as `unknown_model`
    // because a bare `claude-*` id is neither a tier-alias keyword nor
    // namespaced. Stored verbatim so it never drifts when `opus` floats.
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

// ---------------------------------------------------------------------------
// PUT /agents/{id}
// ---------------------------------------------------------------------------

#[tokio::test]
async fn put_agent_accepts_builtin_alias_kimi() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "rename-target", None).await;
    let resp = put_agent(
        &app,
        &cookie,
        &agent.id,
        serde_json::json!({"model": "kimi"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["model"], "kimi");
}

#[tokio::test]
async fn put_agent_rejects_unknown_alias_and_preserves_existing() {
    let (app, pool, cookie) = test_app_authed().await;
    // Create with a known-good model, then try to update with garbage.
    let create = post_agent(
        &app,
        &cookie,
        serde_json::json!({"title": "stable-model", "model": "kimi"}),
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
    assert_eq!(fetched.model.as_deref(), Some("kimi"));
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
    // Re-pin an existing agent to a bare concrete version (here the NEW opus).
    // Covers the agent-update half of the versioned-catalog headline.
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
