//! Per-agent `model` contract: `POST /agents` + `PUT /agents/{id}` accept the
//! same model-value space as `POST /settings/tier-models` (built-in ids,
//! namespaced genai names, operator `[models.*]`); typos reject synchronously
//! with 400 `unknown_model`; the stored value is verbatim — resolution
//! happens at dispatch time so `[models.*]` edits propagate without DB surgery.

use crate::common::{agent_row, create_test_agent, test_app_authed, Api};
use axum::http::StatusCode;
use serde_json::{json, Value};
use sqlx::SqlitePool;

#[tokio::test]
async fn post_agent_stores_valid_models_verbatim() {
    let (app, _pool, cookie) = test_app_authed().await;
    let api = Api::new(&app, &cookie);
    for (index, model) in [
        json!("kimi-k3"),
        json!("claude-haiku-4-5"),
        json!("openai::gpt-4o"),
        json!("deepseek-v4-flash"),
        json!("deepseek::deepseek-v4-flash"),
        json!("claude-opus-4-7"),
        Value::Null,
    ]
    .into_iter()
    .enumerate()
    {
        let body = json!({"title": format!("model-{index}"), "model": model});
        let reply = api.post("/api/v1/agents", body).await;
        assert_eq!(reply.status, StatusCode::CREATED, "{model}: {}", reply.text);
        assert_eq!(reply.body["model"], model, "{model} stored verbatim");
    }
}

/// Removed floating aliases must 400, not store-and-misroute (bare `kimi`
/// would reach genai as an Ollama model).
#[tokio::test]
async fn post_agent_rejects_unknown_models_without_a_row() {
    let (app, pool, cookie) = test_app_authed().await;
    let api = Api::new(&app, &cookie);
    for model in ["kimi", "haiku", "sonnet", "opus", "totally-fake", ""] {
        let body = json!({"title": format!("bad-{model}"), "model": model});
        let reply = api.post("/api/v1/agents", body).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{model:?}");
        assert_eq!(reply.body["code"], "unknown_model", "{model:?}");
    }
    let agents = saturn::db::list_agents(&pool, None, false).await.unwrap();
    assert!(
        agents.is_empty(),
        "rejected create must not leave a row behind"
    );
}

#[tokio::test]
async fn put_agent_stores_valid_models_verbatim() {
    let (app, pool, cookie) = test_app_authed().await;
    let api = Api::new(&app, &cookie);
    let agent = create_test_agent(&pool, "pin-put-target", None).await;
    let uri = format!("/api/v1/agents/{}", agent.id);
    for model in ["kimi-k3", "openai::gpt-4o", "claude-opus-4-8"] {
        let reply = api.put(&uri, json!({ "model": model })).await;
        assert_eq!(reply.status, StatusCode::OK, "{model}: {}", reply.text);
        assert_eq!(reply.body["model"], model, "{model} stored verbatim");
    }
}

async fn stored(pool: &SqlitePool, id: &str, field: &str) -> Option<String> {
    let row = agent_row(pool, id).await;
    match field {
        "model" => row.model,
        "reasoning_effort" => row.reasoning_effort,
        _ => unreachable!("{field}"),
    }
}

/// PUT is tri-state per field: null clears the override, an omitted field
/// keeps it, an invalid value rejects and keeps it.
#[tokio::test]
async fn put_agent_field_is_tri_state() {
    let (app, pool, cookie) = test_app_authed().await;
    let api = Api::new(&app, &cookie);
    for (field, valid, invalid, code, names_field) in [
        (
            "model",
            &["kimi-k3"][..],
            &["totally-fake", ""][..],
            "unknown_model",
            false,
        ),
        (
            "reasoning_effort",
            &["high", "low", "medium"][..],
            &["turbo"][..],
            "invalid_reasoning_effort",
            true,
        ),
    ] {
        let agent = create_test_agent(&pool, &format!("{field}-target"), None).await;
        let uri = format!("/api/v1/agents/{}", agent.id);
        for value in valid {
            api.put(&uri, json!({ field: value })).await.ok();
            assert_eq!(
                stored(&pool, &agent.id, field).await.as_deref(),
                Some(*value),
                "{field} = {value} set"
            );
        }
        let current = *valid.last().unwrap();

        for value in invalid {
            let err = api.put(&uri, json!({ field: value })).await;
            assert_eq!(err.status, StatusCode::BAD_REQUEST, "{field} = {value:?}");
            assert_eq!(err.body["code"], code, "{field} = {value:?}");
            if names_field {
                // The shared error names its field, never the scout variant.
                let msg = err.body["error"].as_str().unwrap_or_default();
                assert!(msg.contains(&format!("`{field}`")), "{msg}");
                assert!(!msg.contains("skill_scout"), "{msg}");
            }
            let kept = stored(&pool, &agent.id, field).await;
            assert_eq!(kept.as_deref(), Some(current), "{field} = {value:?}");
        }

        let rename = json!({"title": format!("{field}-renamed")});
        api.put(&uri, rename).await.ok();
        let kept = stored(&pool, &agent.id, field).await;
        assert_eq!(kept.as_deref(), Some(current), "{field} omitted");

        let body = api.put(&uri, json!({ field: null })).await.ok();
        assert!(body[field].is_null(), "{field} null in the reply");
        assert_eq!(
            stored(&pool, &agent.id, field).await,
            None,
            "{field} null clears"
        );
    }
}
