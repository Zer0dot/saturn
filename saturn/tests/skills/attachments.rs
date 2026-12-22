//! Per-agent skill attachments (the loadout): DB semantics, user-pin vs
//! agent-detach races, and the REST surface.

use crate::common::{create_test_agent, scalar, test_pool};
use crate::support::{rest, row};
use axum::http::StatusCode;
use saturn::db::{self, AttachedBy};
use serde_json::json;
use sqlx::SqlitePool;

/// Pool with skill `s` indexed and one agent; returns the agent id.
async fn fixture() -> (SqlitePool, String) {
    let pool = test_pool().await;
    db::upsert_skill(&pool, &row("s", "d")).await.unwrap();
    let agent = create_test_agent(&pool, "a", None).await;
    (pool, agent.id)
}

/// `(attached_by, attached_at, use_count, last_used_at)` of `agent`'s `s`.
async fn meta(pool: &SqlitePool, agent: &str) -> Option<(String, i64, i64, Option<i64>)> {
    let meta = db::get_skill_attachment(pool, agent, "s").await.unwrap();
    meta.map(|m| (m.attached_by, m.attached_at, m.use_count, m.last_used_at))
}

async fn last_used(pool: &SqlitePool) -> Option<i64> {
    db::get_skill(pool, "s")
        .await
        .unwrap()
        .unwrap()
        .last_used_at
}

#[tokio::test]
async fn user_promotion_pins_without_resetting_usage_and_blocks_agent_detach() {
    for (origin, label) in [
        (AttachedBy::Scout, "scout"),
        (AttachedBy::SelfAttached, "self"),
    ] {
        let (pool, a) = fixture().await;
        assert!(db::attach_skill(&pool, &a, "s", origin, 10).await.unwrap());
        db::bump_skill_usage(&pool, &a, "s", 20).await.unwrap();
        assert_eq!(meta(&pool, &a).await.unwrap().0, label);

        let pinned = Some(("user".to_string(), 30, 1, Some(20)));
        let promoted = db::attach_skill(&pool, &a, "s", AttachedBy::User, 30).await;
        assert!(promoted.unwrap(), "{label}");
        let deleted = db::detach_skill_unless_user(&pool, &a, "s").await;
        assert!(!deleted.unwrap(), "{label}: agent detach must spare a pin");
        assert_eq!(meta(&pool, &a).await, pinned, "{label}");
        for by in [
            AttachedBy::User,
            AttachedBy::Scout,
            AttachedBy::SelfAttached,
        ] {
            let reattached = db::attach_skill(&pool, &a, "s", by, 40).await;
            assert!(!reattached.unwrap(), "{label}: re-attach is a no-op");
        }
        assert_eq!(meta(&pool, &a).await, pinned, "{label}");

        assert!(db::detach_skill(&pool, &a, "s").await.unwrap());
        assert!(!db::detach_skill(&pool, &a, "s").await.unwrap());
        assert_eq!(meta(&pool, &a).await, None, "{label}");
    }
}

#[tokio::test]
async fn agent_delete_before_user_attach_recreates_a_user_pin() {
    let (pool, a) = fixture().await;
    db::attach_skill(&pool, &a, "s", AttachedBy::Scout, 10)
        .await
        .unwrap();
    assert!(db::detach_skill_unless_user(&pool, &a, "s").await.unwrap());
    assert!(db::attach_skill(&pool, &a, "s", AttachedBy::User, 30)
        .await
        .unwrap());
    assert_eq!(meta(&pool, &a).await, Some(("user".into(), 30, 0, None)));
    assert!(!db::detach_skill_unless_user(&pool, &a, "s").await.unwrap());
}

#[tokio::test]
async fn competing_user_promotion_and_agent_delete_always_leave_a_user_pin() {
    let (pool, a) = fixture().await;
    db::attach_skill(&pool, &a, "s", AttachedBy::SelfAttached, 10)
        .await
        .unwrap();
    let (promoted, deleted) = tokio::join!(
        db::attach_skill(&pool, &a, "s", AttachedBy::User, 30),
        db::detach_skill_unless_user(&pool, &a, "s"),
    );
    assert!(promoted.unwrap());
    deleted.unwrap();
    let pinned = meta(&pool, &a).await.unwrap();
    assert_eq!((pinned.0.as_str(), pinned.1), ("user", 30));
}

#[tokio::test]
async fn list_attached_skills_is_per_agent_and_joined() {
    let pool = test_pool().await;
    db::upsert_skill(&pool, &row("beta", "second"))
        .await
        .unwrap();
    db::upsert_skill(&pool, &row("alpha", "first"))
        .await
        .unwrap();
    let a = create_test_agent(&pool, "a", None).await;
    let b = create_test_agent(&pool, "b", None).await;
    for (agent, skill, by, at) in [
        (&a, "beta", AttachedBy::SelfAttached, 10),
        (&a, "alpha", AttachedBy::User, 20),
        (&b, "beta", AttachedBy::Scout, 30),
    ] {
        db::attach_skill(&pool, &agent.id, skill, by, at)
            .await
            .unwrap();
    }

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
    let (pool, attached) = fixture().await;
    let stranger = create_test_agent(&pool, "stranger", None).await.id;
    db::attach_skill(&pool, &attached, "s", AttachedBy::SelfAttached, 1)
        .await
        .unwrap();

    db::bump_skill_usage(&pool, &stranger, "s", 500)
        .await
        .unwrap();
    assert_eq!(last_used(&pool).await, Some(500));
    assert_eq!(meta(&pool, &stranger).await, None, "no row for a stranger");

    db::bump_skill_usage(&pool, &attached, "s", 600)
        .await
        .unwrap();
    let usage = meta(&pool, &attached).await.unwrap();
    assert_eq!((usage.2, usage.3), (1, Some(600)));
    assert_eq!(last_used(&pool).await, Some(600));
}

#[tokio::test]
async fn skill_delete_cascades_attachments_and_upsert_preserves_usage() {
    let (pool, a) = fixture().await;
    db::attach_skill(&pool, &a, "s", AttachedBy::Scout, 1)
        .await
        .unwrap();
    db::bump_skill_usage(&pool, &a, "s", 50).await.unwrap();

    // Reindex-style upsert must not clobber the canvas-wide usage signal.
    db::upsert_skill(&pool, &row("s", "d2")).await.unwrap();
    assert_eq!(last_used(&pool).await, Some(50));

    db::delete_skill(&pool, "s").await.unwrap();
    assert_eq!(
        meta(&pool, &a).await,
        None,
        "deleting the skill row must cascade its attachments"
    );
}

#[tokio::test]
async fn rest_attach_list_detach_flow_with_notices() {
    let (_dir, api, pool) = rest(|_| {}).await;
    db::upsert_skill(&pool, &row("release-notes", "Notes."))
        .await
        .unwrap();
    let a = create_test_agent(&pool, "worker", None).await;
    let uri = format!("/api/v1/agents/{}/skills/release-notes", a.id);

    api.post(&uri, json!({})).await.is(StatusCode::CREATED);
    let attached = db::get_skill_attachment(&pool, &a.id, "release-notes").await;
    assert_eq!(attached.unwrap().unwrap().attached_by, "user");
    let again = api.post(&uri, json!({})).await.ok();
    assert_eq!(again["status"], "already_attached");

    let list = api.get(&format!("/api/v1/agents/{}/skills", a.id)).await;
    let first = &list.ok()["skills"][0];
    assert_eq!(first["name"], "release-notes");
    assert_eq!(first["attached_by"], "user");
    assert_eq!(first["use_count"], 0);

    api.delete(&uri).await.ok();
    api.delete(&uri).await.is(StatusCode::NOT_FOUND);

    let texts: Vec<String> = db::get_history_entries(&pool, &a.id, 100, 0, db::HistoryOrder::Asc)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.to_string())
        .collect();
    for notice in ["attached the skill", "removed the skill"] {
        assert!(
            texts.iter().any(|t| t.contains(notice)),
            "missing notice {notice:?}; got {texts:?}"
        );
    }
}

#[tokio::test]
async fn rest_attach_rejects_missing_skill_and_missing_agent() {
    let (_dir, api, pool) = rest(|_| {}).await;
    let a = create_test_agent(&pool, "worker", None).await;
    let ghost = format!("/api/v1/agents/{}/skills/ghost", a.id);
    api.post(&ghost, json!({})).await.is(StatusCode::NOT_FOUND);

    db::upsert_skill(&pool, &row("s", "d")).await.unwrap();
    let uri = "/api/v1/agents/nope/skills/s";
    api.post(uri, json!({})).await.is(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn put_agent_skill_scout_model_and_effort_set_reject_and_clear() {
    let (_dir, api, pool) = rest(|_| {}).await;
    let a = create_test_agent(&pool, "worker", None).await;
    let uri = format!("/api/v1/agents/{}", a.id);
    for (field, body, status, code, stored, why) in [
        (
            "skill_scout_model",
            json!({"skill_scout_model": "powerful"}),
            StatusCode::OK,
            None,
            Some("powerful"),
            "a tier keyword is valid here, unlike agents.model",
        ),
        (
            "skill_scout_model",
            json!({"skill_scout_model": "claude-haiku-4-5"}),
            StatusCode::OK,
            None,
            Some("claude-haiku-4-5"),
            "a concrete registry id passes model validation",
        ),
        (
            "skill_scout_model",
            json!({"skill_scout_model": "totally-bogus"}),
            StatusCode::BAD_REQUEST,
            None,
            Some("claude-haiku-4-5"),
            "a typo rejects without clobbering the stored value",
        ),
        (
            "skill_scout_model",
            json!({"skill_scout_model": null}),
            StatusCode::OK,
            None,
            None,
            "explicit null clears back to the canvas default",
        ),
        (
            "skill_scout_model",
            json!({"title": "worker2"}),
            StatusCode::OK,
            None,
            None,
            "omitting the field must leave it unchanged",
        ),
        (
            "skill_scout_reasoning_effort",
            json!({"skill_scout_reasoning_effort": "low"}),
            StatusCode::OK,
            None,
            Some("low"),
            "a valid effort is stored",
        ),
        (
            "skill_scout_reasoning_effort",
            json!({"skill_scout_reasoning_effort": "turbo"}),
            StatusCode::BAD_REQUEST,
            Some("invalid_reasoning_effort"),
            Some("low"),
            "an invalid effort rejects without clobbering the stored value",
        ),
        (
            "skill_scout_reasoning_effort",
            json!({"skill_scout_reasoning_effort": null}),
            StatusCode::OK,
            None,
            None,
            "explicit null clears back to inheriting the agent's effort",
        ),
    ] {
        let reply = api.put(&uri, body).await;
        assert_eq!(reply.status, status, "{why}: {}", reply.text);
        if status == StatusCode::OK {
            assert_eq!(reply.body[field], json!(stored), "{why}");
        }
        if let Some(code) = code {
            // A PUT can carry both effort fields; the 400 must name this one.
            let error = reply.body["error"].as_str().unwrap_or_default();
            assert_eq!(reply.body["code"], code, "{why}");
            assert!(error.contains(field), "{why}: {}", reply.body);
        }
        let sql = format!("SELECT {field} FROM agents WHERE id = ?");
        let saved: Option<String> = scalar(&pool, &sql, &[&a.id]).await;
        assert_eq!(saved.as_deref(), stored, "{why}");
    }
}
