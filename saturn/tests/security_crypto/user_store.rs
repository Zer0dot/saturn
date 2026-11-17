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

#[tokio::test]
async fn canvases_are_created_and_listed_through_any_runtime() {
    let host = host().await;
    let ada = crate::common::make_test_cookie(&host.a.0, "ada")
        .await
        .unwrap();
    let bob = crate::common::make_test_cookie(&host.b.0, "bob")
        .await
        .unwrap();
    let create = |app: &Router, cookie: &str, name: &str| {
        app.clone().oneshot(crate::common::json_req(
            Method::POST,
            "/api/v1/canvases",
            cookie,
            &json!({ "name": name }),
        ))
    };
    let list = |app: Router, cookie: String| async move {
        let response = app
            .oneshot(crate::common::get_req("/api/v1/canvases", &cookie))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        crate::common::body_json(response).await
    };

    let response = create(&host.a.0, &ada, "  Research ").await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let created = crate::common::body_json(response).await;
    let id = created["id"].as_str().unwrap().to_string();
    assert_eq!(
        created,
        json!({ "id": id, "name": "Research", "path": format!("/c/{id}") })
    );

    // The other runtime serves the same registry, filtered per caller.
    let seen = list(host.b.0.clone(), ada.clone()).await;
    assert_eq!(seen.as_array().unwrap().len(), 2);
    assert_eq!(seen[0]["id"], "default");
    assert_eq!(seen[0]["path"], "");
    assert_eq!(seen[0]["role"], serde_json::Value::Null);
    assert_eq!(seen[1]["id"], id.as_str());
    assert_eq!(seen[1]["path"], format!("/c/{id}"));
    assert_eq!(seen[1]["role"], "owner");
    assert!(seen[1]["created_at"].is_i64());
    let seen = list(host.a.0.clone(), bob.clone()).await;
    assert_eq!(seen.as_array().unwrap().len(), 1);
    assert_eq!(seen[0]["id"], "default");

    for name in ["", "   ", &"x".repeat(65)] {
        let response = create(&host.a.0, &ada, name).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    // Creating needs a canvas the caller may enter. Bob has the open
    // default canvas; with that closed he has none, while Ada still owns one.
    for (access, expected) in [
        ("members", StatusCode::FORBIDDEN),
        ("open", StatusCode::CREATED),
    ] {
        sqlx::query("UPDATE us.canvases SET access = ? WHERE id = 'default'")
            .bind(access)
            .execute(&host.b.1.pool)
            .await
            .unwrap();
        let response = create(&host.b.0, &bob, "Mine").await.unwrap();
        assert_eq!(response.status(), expected);
        if expected == StatusCode::FORBIDDEN {
            assert_eq!(
                crate::common::body_json(response).await["code"],
                "not_canvas_member"
            );
        }
    }

    // Fill the host: the next create is refused and registers nothing.
    let count = || async {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM us.canvases")
            .fetch_one(&host.a.1.pool)
            .await
            .unwrap()
    };
    while count().await < saturn::db::MAX_CANVASES {
        let response = create(&host.a.0, &ada, "Filler").await.unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
    }
    let response = create(&host.a.0, &ada, "One too many").await.unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        crate::common::body_json(response).await["code"],
        "canvas_limit"
    );
    assert_eq!(count().await, saturn::db::MAX_CANVASES);
}
