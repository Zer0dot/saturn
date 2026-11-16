//! Two canvas runtimes over one host-level user store.

use axum::http::{Method, StatusCode};
use axum::Router;
use saturn::api::AppState;
use saturn::provider_keys::ProviderName;
use serde_json::json;
use tower::ServiceExt;

struct Host {
    _dir: tempfile::TempDir,
    skills: std::path::PathBuf,
    a: (Router, AppState),
    b: (Router, AppState),
}

async fn host() -> Host {
    let dir = tempfile::tempdir().unwrap();
    let skills = dir.path().join("skills");
    let store = dir.path().join("user.db");
    let mut config = crate::common::test_config();
    config.skills.dir = skills.display().to_string();
    let a = crate::common::test_app_on_user_store(config.clone(), dir.path(), &store, "a").await;
    let b = crate::common::test_app_on_user_store(config, dir.path(), &store, "b").await;
    Host {
        _dir: dir,
        skills,
        a,
        b,
    }
}

#[tokio::test]
async fn login_on_one_canvas_is_valid_on_another() {
    let host = host().await;
    let cookie = crate::common::make_test_cookie(&host.a.0, "ada")
        .await
        .unwrap();
    let mut ids = Vec::new();
    for app in [&host.a.0, &host.b.0] {
        let response = app
            .clone()
            .oneshot(crate::common::get_req("/api/v1/me", &cookie))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        ids.push(crate::common::body_json(response).await["id"].clone());
    }
    assert_eq!(ids[0], ids[1]);
}

#[tokio::test]
async fn provider_key_set_on_one_canvas_serves_the_other_at_once() {
    let host = host().await;
    let cookie = crate::common::make_test_cookie(&host.a.0, "ada")
        .await
        .unwrap();
    let summary = |app: Router, cookie: String| async move {
        let response = app
            .oneshot(crate::common::get_req("/api/v1/provider-keys", &cookie))
            .await
            .unwrap();
        crate::common::body_json(response).await
    };
    // B has answered once, so a boot-only load would now be stale.
    assert_eq!(
        summary(host.b.0.clone(), cookie.clone()).await["groq"],
        false
    );

    let response = host
        .a
        .0
        .clone()
        .oneshot(crate::common::json_req(
            Method::POST,
            "/api/v1/provider-keys",
            &cookie,
            &json!({"provider": "groq", "value": "gsk-shared"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    assert_eq!(
        summary(host.b.0.clone(), cookie.clone()).await["groq"],
        true
    );
    // The dispatcher resolves from the same in-memory keys, refreshed the
    // same way before each tick.
    host.b.1.user_store.refresh().await;
    assert_eq!(
        host.b
            .1
            .provider_keys
            .read()
            .unwrap()
            .get(ProviderName::Groq),
        Some("gsk-shared")
    );

    let response = host
        .a
        .0
        .clone()
        .oneshot(crate::common::req(
            Method::DELETE,
            "/api/v1/provider-keys/groq",
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(summary(host.b.0.clone(), cookie).await["groq"], false);
}

#[tokio::test]
async fn skill_name_taken_on_another_canvas_is_a_conflict_and_writes_nothing() {
    let host = host().await;
    let cookie = crate::common::make_test_cookie(&host.a.0, "ada")
        .await
        .unwrap();
    let create = |app: Router, body: &'static str| {
        let cookie = cookie.clone();
        async move {
            app.oneshot(crate::common::json_req(
                Method::POST,
                "/api/v1/skills",
                &cookie,
                &json!({"name": "deploy", "description": "Ship it", "body": body}),
            ))
            .await
            .unwrap()
        }
    };
    let created = create(host.a.0.clone(), "from canvas a").await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let file = host.skills.join("deploy").join("SKILL.md");
    let before = std::fs::read_to_string(&file).unwrap();
    assert!(before.contains("from canvas a"));

    let refused = create(host.b.0.clone(), "from canvas b").await;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    let body = crate::common::body_json(refused).await.to_string();
    assert!(body.contains("skill name already exists"), "{body}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), before);

    let owner: Option<String> =
        sqlx::query_scalar("SELECT created_by_canvas FROM skills WHERE name = 'deploy'")
            .fetch_one(&host.b.1.pool)
            .await
            .unwrap();
    assert_eq!(owner.as_deref(), Some("a"));
}
