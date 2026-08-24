//! Per-agent skill attachments (the loadout): DB semantics + REST surface.
//!
//! Tool-side attach/detach shares these DB ops; the scout-only guard logic is
//! unit-tested next to `detach_skill`'s `scout_detach_conflict`.

use axum::http::{Method, StatusCode};
use saturn::config::Config;
use saturn::db::{self, AttachedBy};
use tempfile::TempDir;
use tower::ServiceExt;

use crate::common::{body_json, json_req, make_test_cookie, test_app_with_config, test_pool};

fn skill(name: &str, desc: &str) -> db::Skill {
    db::Skill {
        name: name.into(),
        description: desc.into(),
        when_to_use: Some("When testing.".into()),
        argument_hint: None,
        allowed_tools_json: None,
        source_dir: name.into(),
        disable_model_invocation: false,
        user_invocable: true,
        model: None,
        effort: None,
        created_by_agent_id: None,
        created_at: 1,
        updated_at: 1,
        last_used_at: None,
    }
}

async fn seed_agent(pool: &db::SqlitePool, title: &str) -> db::Agent {
    db::create_agent(pool, title, None, None, None, None, None, None, false)
        .await
        .unwrap()
}

#[tokio::test]
async fn attach_is_idempotent_and_preserves_the_original_row() {
    let pool = test_pool().await;
    db::upsert_skill(&pool, &skill("s", "d")).await.unwrap();
    let a = seed_agent(&pool, "a").await;

    assert!(db::attach_skill(&pool, &a.id, "s", AttachedBy::Scout, 100)
        .await
        .unwrap());
    db::bump_skill_usage(&pool, &a.id, "s", 150).await.unwrap();

    // Re-attach (different actor, later time) must not reset provenance/usage.
    assert!(!db::attach_skill(&pool, &a.id, "s", AttachedBy::User, 200)
        .await
        .unwrap());
    let meta = db::get_skill_attachment(&pool, &a.id, "s")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(meta.attached_by, "scout");
    assert_eq!(meta.attached_at, 100);
    assert_eq!(meta.use_count, 1);
    assert_eq!(meta.last_used_at, Some(150));

    assert!(db::detach_skill(&pool, &a.id, "s").await.unwrap());
    assert!(!db::detach_skill(&pool, &a.id, "s").await.unwrap());
    assert!(db::get_skill_attachment(&pool, &a.id, "s")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn list_attached_skills_is_per_agent_and_joined() {
    let pool = test_pool().await;
    db::upsert_skill(&pool, &skill("beta", "second"))
        .await
        .unwrap();
    db::upsert_skill(&pool, &skill("alpha", "first"))
        .await
        .unwrap();
    let a = seed_agent(&pool, "a").await;
    let b = seed_agent(&pool, "b").await;

    db::attach_skill(&pool, &a.id, "beta", AttachedBy::SelfAttached, 10)
        .await
        .unwrap();
    db::attach_skill(&pool, &a.id, "alpha", AttachedBy::User, 20)
        .await
        .unwrap();
    db::attach_skill(&pool, &b.id, "beta", AttachedBy::Scout, 30)
        .await
        .unwrap();

    let list = db::list_attached_skills(&pool, &a.id).await.unwrap();
    assert_eq!(
        list.len(),
        2,
        "b's attachment must not leak into a's loadout"
    );
    // Alphabetical by skill name; skill fields joined in.
    assert_eq!(list[0].skill.name, "alpha");
    assert_eq!(list[0].skill.description, "first");
    assert_eq!(list[0].attached_by, AttachedBy::User);
    assert_eq!(list[1].skill.name, "beta");
    assert_eq!(list[1].attached_by, AttachedBy::SelfAttached);
    assert_eq!(list[1].use_count, 0);
    assert_eq!(list[1].attachment_last_used_at, None);
}

#[tokio::test]
async fn bump_hits_attachment_when_attached_and_global_always() {
    let pool = test_pool().await;
    db::upsert_skill(&pool, &skill("s", "d")).await.unwrap();
    let attached = seed_agent(&pool, "attached").await;
    let stranger = seed_agent(&pool, "stranger").await;
    db::attach_skill(&pool, &attached.id, "s", AttachedBy::SelfAttached, 1)
        .await
        .unwrap();

    // Unattached caller: global signal only, no attachment row appears.
    db::bump_skill_usage(&pool, &stranger.id, "s", 500)
        .await
        .unwrap();
    assert_eq!(
        db::get_skill(&pool, "s")
            .await
            .unwrap()
            .unwrap()
            .last_used_at,
        Some(500)
    );
    assert!(db::get_skill_attachment(&pool, &stranger.id, "s")
        .await
        .unwrap()
        .is_none());

    // Attached caller: both signals move.
    db::bump_skill_usage(&pool, &attached.id, "s", 600)
        .await
        .unwrap();
    let meta = db::get_skill_attachment(&pool, &attached.id, "s")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(meta.use_count, 1);
    assert_eq!(meta.last_used_at, Some(600));
    assert_eq!(
        db::get_skill(&pool, "s")
            .await
            .unwrap()
            .unwrap()
            .last_used_at,
        Some(600)
    );
}

#[tokio::test]
async fn skill_delete_cascades_attachments_and_upsert_preserves_usage() {
    let pool = test_pool().await;
    db::upsert_skill(&pool, &skill("s", "d")).await.unwrap();
    let a = seed_agent(&pool, "a").await;
    db::attach_skill(&pool, &a.id, "s", AttachedBy::Scout, 1)
        .await
        .unwrap();
    db::bump_skill_usage(&pool, &a.id, "s", 50).await.unwrap();

    // Reindex-style upsert must not clobber the canvas-wide usage signal.
    db::upsert_skill(&pool, &skill("s", "d2")).await.unwrap();
    assert_eq!(
        db::get_skill(&pool, "s")
            .await
            .unwrap()
            .unwrap()
            .last_used_at,
        Some(50)
    );

    db::delete_skill(&pool, "s").await.unwrap();
    assert!(
        db::get_skill_attachment(&pool, &a.id, "s")
            .await
            .unwrap()
            .is_none(),
        "deleting the skill row must cascade its attachments"
    );
}

fn config_with_skills(dir: &std::path::Path) -> Config {
    let mut cfg = Config::default();
    cfg.session.secret =
        Some("test_secret_test_secret_test_secret_test_secret_test_secret_0000".into());
    cfg.credentials.key =
        Some("test_cred_key_test_cred_key_test_cred_key_test_cred_key_00000000".into());
    cfg.skills.enabled = true;
    cfg.skills.dir = dir.display().to_string();
    cfg
}

async fn history_texts(pool: &db::SqlitePool, agent_id: &str) -> Vec<String> {
    db::get_history_entries(pool, agent_id, 100, 0, db::HistoryOrder::Asc)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.to_string())
        .collect()
}

#[tokio::test]
async fn rest_attach_list_detach_flow_with_notices() {
    let tmp = TempDir::new().unwrap();
    let (app, pool) = test_app_with_config(config_with_skills(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();
    db::upsert_skill(&pool, &skill("release-notes", "Notes."))
        .await
        .unwrap();
    let a = seed_agent(&pool, "worker").await;

    // Attach → 201, row is user-owned.
    let resp = app
        .clone()
        .oneshot(json_req(
            Method::POST,
            &format!("/api/v1/agents/{}/skills/release-notes", a.id),
            &cookie,
            &serde_json::json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let meta = db::get_skill_attachment(&pool, &a.id, "release-notes")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(meta.attached_by, "user");

    // Re-attach → 200 already_attached.
    let resp = app
        .clone()
        .oneshot(json_req(
            Method::POST,
            &format!("/api/v1/agents/{}/skills/release-notes", a.id),
            &cookie,
            &serde_json::json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await["status"], "already_attached");

    // List reflects it with attachment metadata.
    let resp = app
        .clone()
        .oneshot(json_req(
            Method::GET,
            &format!("/api/v1/agents/{}/skills", a.id),
            &cookie,
            &serde_json::json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["skills"][0]["name"], "release-notes");
    assert_eq!(body["skills"][0]["attached_by"], "user");
    assert_eq!(body["skills"][0]["use_count"], 0);

    // Detach → 200; second detach → 404.
    let resp = app
        .clone()
        .oneshot(json_req(
            Method::DELETE,
            &format!("/api/v1/agents/{}/skills/release-notes", a.id),
            &cookie,
            &serde_json::json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = app
        .clone()
        .oneshot(json_req(
            Method::DELETE,
            &format!("/api/v1/agents/{}/skills/release-notes", a.id),
            &cookie,
            &serde_json::json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Both operations informed the agent via system-notice history rows.
    let texts = history_texts(&pool, &a.id).await;
    assert!(
        texts.iter().any(|t| t.contains("attached the skill")),
        "attach must append a notice; got {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.contains("removed the skill")),
        "detach must append a notice; got {texts:?}"
    );
}

#[tokio::test]
async fn rest_attach_rejects_missing_skill_and_missing_agent() {
    let tmp = TempDir::new().unwrap();
    let (app, pool) = test_app_with_config(config_with_skills(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();
    let a = seed_agent(&pool, "worker").await;

    let resp = app
        .clone()
        .oneshot(json_req(
            Method::POST,
            &format!("/api/v1/agents/{}/skills/ghost", a.id),
            &cookie,
            &serde_json::json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    db::upsert_skill(&pool, &skill("s", "d")).await.unwrap();
    let resp = app
        .clone()
        .oneshot(json_req(
            Method::POST,
            "/api/v1/agents/nope/skills/s",
            &cookie,
            &serde_json::json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn put_agent_skill_scout_model_tiers_ids_and_clearing() {
    let tmp = TempDir::new().unwrap();
    let (app, pool) = test_app_with_config(config_with_skills(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();
    let a = seed_agent(&pool, "worker").await;

    // Tier keyword: valid here (scout resolver maps it), unlike agents.model.
    let resp = app
        .clone()
        .oneshot(json_req(
            Method::PUT,
            &format!("/api/v1/agents/{}", a.id),
            &cookie,
            &serde_json::json!({"skill_scout_model": "powerful"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await["skill_scout_model"], "powerful");

    // Concrete registry id passes model validation.
    let resp = app
        .clone()
        .oneshot(json_req(
            Method::PUT,
            &format!("/api/v1/agents/{}", a.id),
            &cookie,
            &serde_json::json!({"skill_scout_model": "claude-haiku-4-5"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Typos reject without clobbering the stored value.
    let resp = app
        .clone()
        .oneshot(json_req(
            Method::PUT,
            &format!("/api/v1/agents/{}", a.id),
            &cookie,
            &serde_json::json!({"skill_scout_model": "totally-bogus"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        db::get_agent(&pool, &a.id)
            .await
            .unwrap()
            .unwrap()
            .skill_scout_model
            .as_deref(),
        Some("claude-haiku-4-5")
    );

    // Explicit null clears back to the canvas default; omission is unchanged.
    let resp = app
        .clone()
        .oneshot(json_req(
            Method::PUT,
            &format!("/api/v1/agents/{}", a.id),
            &cookie,
            &serde_json::json!({"skill_scout_model": null}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(body_json(resp).await["skill_scout_model"].is_null());
    let resp = app
        .clone()
        .oneshot(json_req(
            Method::PUT,
            &format!("/api/v1/agents/{}", a.id),
            &cookie,
            &serde_json::json!({"title": "worker2"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        body_json(resp).await["skill_scout_model"].is_null(),
        "omitting the field must leave it unchanged"
    );
}

#[tokio::test]
async fn put_agent_skill_scout_reasoning_effort_set_reject_clear() {
    let tmp = TempDir::new().unwrap();
    let (app, pool) = test_app_with_config(config_with_skills(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();
    let a = seed_agent(&pool, "worker").await;

    let resp = app
        .clone()
        .oneshot(json_req(
            Method::PUT,
            &format!("/api/v1/agents/{}", a.id),
            &cookie,
            &serde_json::json!({"skill_scout_reasoning_effort": "low"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await["skill_scout_reasoning_effort"], "low");

    // Invalid effort rejects without clobbering the stored value.
    let resp = app
        .clone()
        .oneshot(json_req(
            Method::PUT,
            &format!("/api/v1/agents/{}", a.id),
            &cookie,
            &serde_json::json!({"skill_scout_reasoning_effort": "turbo"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    // A PUT can carry both effort fields — the 400 must name the right one.
    let err = body_json(resp).await;
    assert_eq!(err["code"], "invalid_reasoning_effort");
    assert!(
        err["error"]
            .as_str()
            .unwrap_or_default()
            .contains("skill_scout_reasoning_effort"),
        "rejection must name the offending field: {err}"
    );
    assert_eq!(
        db::get_agent(&pool, &a.id)
            .await
            .unwrap()
            .unwrap()
            .skill_scout_reasoning_effort
            .as_deref(),
        Some("low")
    );

    // Explicit null clears back to inheriting the agent's effort.
    let resp = app
        .clone()
        .oneshot(json_req(
            Method::PUT,
            &format!("/api/v1/agents/{}", a.id),
            &cookie,
            &serde_json::json!({"skill_scout_reasoning_effort": null}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(body_json(resp).await["skill_scout_reasoning_effort"].is_null());
}
