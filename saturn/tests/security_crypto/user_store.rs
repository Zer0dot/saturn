//! Two canvas runtimes over one host-level user store.

use crate::common::{exec, scalar, Api, Reply};
use crate::support::Store;
use axum::http::StatusCode;
use axum::Router;
use saturn::api::AppState;
use saturn::provider_keys::ProviderName;
use serde_json::json;

const KEYS: &str = "/api/v1/provider-keys";
const CANVASES: &str = "/api/v1/canvases";

async fn two_canvases() -> (Store, (Router, AppState), (Router, AppState)) {
    let store = Store::new();
    let a = store.runtime("a").await;
    let b = store.runtime("b").await;
    (store, a, b)
}

#[tokio::test]
async fn login_on_one_canvas_is_valid_on_another() {
    let (_store, a, b) = two_canvases().await;
    let on_a = Api::login(&a.0, "ada").await;
    let on_b = Api::new(&b.0, &on_a.cookie);
    let me_a = on_a.get("/api/v1/me").await.ok();
    let me_b = on_b.get("/api/v1/me").await.ok();
    assert_eq!(me_a["id"], me_b["id"]);
}

#[tokio::test]
async fn provider_key_set_on_one_canvas_serves_the_other_at_once() {
    let (_store, a, b) = two_canvases().await;
    let on_a = Api::login(&a.0, "ada").await;
    let on_b = Api::new(&b.0, &on_a.cookie);
    // B has answered once, so a boot-only load would now be stale.
    assert_eq!(on_b.get(KEYS).await.ok()["groq"], false);

    let body = json!({"provider": "groq", "value": "gsk-shared"});
    on_a.post(KEYS, body).await.is(StatusCode::NO_CONTENT);
    assert_eq!(on_b.get(KEYS).await.ok()["groq"], true);
    // The dispatcher resolves from the same in-memory keys, refreshed the
    // same way before each tick.
    b.1.user_store.refresh().await;
    let keys = &b.1.provider_keys;
    let groq = keys
        .read()
        .unwrap()
        .get(ProviderName::Groq)
        .map(str::to_owned);
    assert_eq!(groq.as_deref(), Some("gsk-shared"));

    let reply = on_a.delete("/api/v1/provider-keys/groq").await;
    reply.is(StatusCode::NO_CONTENT);
    assert_eq!(on_b.get(KEYS).await.ok()["groq"], false);
}

#[tokio::test]
async fn skill_name_taken_on_another_canvas_is_a_conflict_and_writes_nothing() {
    let (store, a, b) = two_canvases().await;
    let on_a = Api::login(&a.0, "ada").await;
    let on_b = Api::new(&b.0, &on_a.cookie);
    let skill = |body: &str| json!({"name": "deploy", "description": "Ship it", "body": body});

    let reply = on_a.post("/api/v1/skills", skill("from canvas a")).await;
    reply.is(StatusCode::CREATED);
    let file = store.dir.path().join("skills/deploy/SKILL.md");
    let before = std::fs::read_to_string(&file).unwrap();
    assert!(before.contains("from canvas a"));

    let refused = on_b.post("/api/v1/skills", skill("from canvas b")).await;
    let body = refused.is(StatusCode::CONFLICT).to_string();
    assert!(body.contains("skill name already exists"), "{body}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), before);

    let sql = "SELECT created_by_canvas FROM skills WHERE name = 'deploy'";
    let owner: Option<String> = scalar(&b.1.pool, sql, &[]).await;
    assert_eq!(owner.as_deref(), Some("a"));
}

async fn create(api: &Api, name: &str) -> Reply {
    api.post(CANVASES, json!({ "name": name })).await
}

#[tokio::test]
async fn canvases_are_created_and_listed_through_any_runtime() {
    let (_store, a, b) = two_canvases().await;
    let ada = Api::login(&a.0, "ada").await;
    let bob = Api::login(&b.0, "bob").await;

    let created = create(&ada, "  Research ").await.is(StatusCode::CREATED);
    let id = created["id"].as_str().unwrap().to_string();
    assert_eq!(
        created,
        json!({ "id": id, "name": "Research", "path": format!("/c/{id}") })
    );

    // The other runtime serves the same registry, filtered per caller.
    let seen = Api::new(&b.0, &ada.cookie).get(CANVASES).await.ok();
    assert_eq!(seen.as_array().unwrap().len(), 2);
    assert_eq!(seen[0]["id"], "default");
    assert_eq!(seen[0]["path"], "");
    assert_eq!(seen[0]["role"], json!(null));
    assert_eq!(seen[1]["id"], id.as_str());
    assert_eq!(seen[1]["path"], format!("/c/{id}"));
    assert_eq!(seen[1]["role"], "owner");
    assert!(seen[1]["created_at"].is_i64());
    let seen = Api::new(&a.0, &bob.cookie).get(CANVASES).await.ok();
    assert_eq!(seen.as_array().unwrap().len(), 1);
    assert_eq!(seen[0]["id"], "default");

    for name in ["", "   ", &"x".repeat(65)] {
        create(&ada, name).await.is(StatusCode::BAD_REQUEST);
    }

    // Creating needs a canvas the caller may enter. Bob has the open
    // default canvas; with that closed he has none, while Ada still owns one.
    let sql = "UPDATE us.canvases SET access = ? WHERE id = 'default'";
    exec(&b.1.pool, sql, &["members"]).await;
    let reply = create(&bob, "Mine").await;
    reply.code(StatusCode::FORBIDDEN, "not_canvas_member");
    exec(&b.1.pool, sql, &["open"]).await;
    create(&bob, "Mine").await.is(StatusCode::CREATED);

    // Fill the host: the next create is refused and registers nothing.
    let count = || scalar::<i64>(&a.1.pool, "SELECT COUNT(*) FROM us.canvases", &[]);
    while count().await < saturn::db::MAX_CANVASES {
        create(&ada, "Filler").await.is(StatusCode::CREATED);
    }
    let reply = create(&ada, "One too many").await;
    reply.code(StatusCode::CONFLICT, "canvas_limit");
    assert_eq!(count().await, saturn::db::MAX_CANVASES);
}
