//! Tests for `POST /agents/{id}/restore` — terminated persistent agent → idle.
//!
//! Restore flips `terminated` → `idle`, keeps id + history, re-admits to the
//! dispatcher. Ephemeral forks are never revivable, non-terminated agents can't
//! restore, and a name now held by a live agent receives a free numbered suffix.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use genai::chat::ChatMessage;
use http_body_util::BodyExt;
use saturn::config::Config;
use saturn::db::{self, AgentStatus, HistoryOrder};
use saturn::events::SystemEvent;
use tower::ServiceExt;

fn restore_req(agent_id: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(format!("/api/v1/agents/{}/restore", agent_id))
        .header("cookie", cookie)
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn restore_revives_terminated_agent_to_idle() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "phoenix", None).await;
    db::force_terminate_agent(&pool, &agent.id).await.unwrap();

    let resp = app
        .clone()
        .oneshot(restore_req(&agent.id, &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["restored"], true);

    let row = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert_eq!(row.status, AgentStatus::Idle, "restore must flip to idle");
    assert_eq!(row.id, agent.id, "id is preserved across restore");
}

#[tokio::test]
async fn restore_makes_agent_immortal() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "revenant", None).await;
    sqlx::query("UPDATE agents SET idle_timeout_secs = 1 WHERE id = ?")
        .bind(&agent.id)
        .execute(&pool)
        .await
        .unwrap();
    db::force_terminate_agent(&pool, &agent.id).await.unwrap();

    let resp = app
        .clone()
        .oneshot(restore_req(&agent.id, &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let row = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert_eq!(
        row.idle_timeout_secs,
        Some(0),
        "restore clears the idle timeout so the agent isn't auto-reaped again"
    );
}

#[tokio::test]
async fn restored_idle_agent_is_not_re_terminated() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "lazarus", None).await;
    sqlx::query("UPDATE agents SET idle_timeout_secs = 1 WHERE id = ?")
        .bind(&agent.id)
        .execute(&pool)
        .await
        .unwrap();
    db::force_terminate_agent(&pool, &agent.id).await.unwrap();
    app.clone()
        .oneshot(restore_req(&agent.id, &cookie))
        .await
        .unwrap();

    // "Later": the restored agent has sat idle well past its old timeout.
    sqlx::query("UPDATE agents SET last_activity = 0 WHERE id = ?")
        .bind(&agent.id)
        .execute(&pool)
        .await
        .unwrap();

    let due = db::list_agents_for_termination(&pool, 300).await.unwrap();
    assert!(
        !due.iter().any(|a| a.id == agent.id),
        "a manually-restored agent must not be auto-terminated again"
    );
}

#[tokio::test]
async fn restore_preserves_history() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "rememberer", None).await;
    db::append_history_message(
        &pool,
        &agent.id,
        &ChatMessage::user("a message from a past life"),
        None,
        Some("user"),
    )
    .await
    .unwrap();
    db::force_terminate_agent(&pool, &agent.id).await.unwrap();

    let resp = app
        .clone()
        .oneshot(restore_req(&agent.id, &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let history = db::get_history_entries(&pool, &agent.id, 100, 0, HistoryOrder::Asc)
        .await
        .unwrap();
    assert_eq!(
        history.len(),
        1,
        "conversation history survives a terminate + restore round-trip"
    );
}

#[tokio::test]
async fn restore_rejects_non_terminated_agent() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "alive", None).await;

    let resp = app
        .clone()
        .oneshot(restore_req(&agent.id, &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let body: serde_json::Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["code"], "not_terminated");
}

#[tokio::test]
async fn restore_rejects_missing_agent() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = app
        .clone()
        .oneshot(restore_req("no-such-id", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn restore_rejects_ephemeral_fork() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let parent = crate::common::create_test_agent(&pool, "parent", None).await;
    let fork = db::create_ephemeral_agent(
        &pool, "parent", None, None, None, None, None, None, &parent.id, None,
    )
    .await
    .unwrap();
    db::force_terminate_agent(&pool, &fork.id).await.unwrap();

    let resp = app
        .clone()
        .oneshot(restore_req(&fork.id, &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let body: serde_json::Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["code"], "not_revivable");
}

#[tokio::test]
async fn restore_renames_collision_without_mixing_replacement_history() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let dead = crate::common::create_test_agent(&pool, "bob", None).await;
    db::append_history_message(
        &pool,
        &dead.id,
        &ChatMessage::user("old history"),
        None,
        None,
    )
    .await
    .unwrap();
    let response = app
        .clone()
        .oneshot(crate::common::req(
            Method::POST,
            &format!("/api/v1/agents/{}/terminate", dead.id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = app
        .clone()
        .oneshot(crate::common::json_req(
            Method::POST,
            "/api/v1/agents",
            &cookie,
            &serde_json::json!({"title":"bob"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let replacement = crate::common::body_json(response).await;
    let replacement_id = replacement["id"].as_str().unwrap();
    assert_ne!(replacement_id, dead.id);
    db::append_history_message(
        &pool,
        replacement_id,
        &ChatMessage::user("new history"),
        None,
        None,
    )
    .await
    .unwrap();

    let response = app
        .clone()
        .oneshot(restore_req(&dead.id, &cookie))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let restored = db::get_agent(&pool, &dead.id).await.unwrap().unwrap();
    assert_eq!(restored.title, "bob (1)");
    assert_eq!(restored.status, AgentStatus::Idle);
    assert_eq!(
        db::get_agent(&pool, replacement_id)
            .await
            .unwrap()
            .unwrap()
            .title,
        "bob"
    );
    let old = db::get_history_entries(&pool, &dead.id, 100, 0, HistoryOrder::Asc)
        .await
        .unwrap();
    let new = db::get_history_entries(&pool, replacement_id, 100, 0, HistoryOrder::Asc)
        .await
        .unwrap();
    assert_eq!(old.len(), 1);
    assert_eq!(new.len(), 1);
    assert!(serde_json::to_string(&old).unwrap().contains("old history"));
    assert!(!serde_json::to_string(&old).unwrap().contains("new history"));
    assert!(serde_json::to_string(&new).unwrap().contains("new history"));
    assert!(!serde_json::to_string(&new).unwrap().contains("old history"));
}

#[tokio::test]
async fn restore_skips_occupied_numbered_suffix_and_emits_committed_title() {
    let (app, pool, events) = crate::common::test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "operator")
        .await
        .unwrap();
    let dead = crate::common::create_test_agent(&pool, "bob", None).await;
    db::force_terminate_agent(&pool, &dead.id).await.unwrap();
    let replacement = crate::common::create_test_agent(&pool, "Bob", None).await;
    let suffix = crate::common::create_test_agent(&pool, "BOB (1)", None).await;
    let mut receiver = events.subscribe();
    let response = app
        .clone()
        .oneshot(restore_req(&dead.id, &cookie))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        db::get_agent(&pool, &dead.id).await.unwrap().unwrap().title,
        "bob (2)"
    );
    assert_eq!(
        db::get_agent(&pool, &replacement.id)
            .await
            .unwrap()
            .unwrap()
            .title,
        "Bob"
    );
    assert_eq!(
        db::get_agent(&pool, &suffix.id)
            .await
            .unwrap()
            .unwrap()
            .title,
        "BOB (1)"
    );
    let mut restored = false;
    while let Ok(event) = receiver.try_recv() {
        if let SystemEvent::AgentRestored { id, title, .. } = event {
            assert_eq!(id, dead.id);
            assert_eq!(title, "bob (2)");
            restored = true;
        }
    }
    assert!(restored);
}

#[tokio::test]
async fn restore_emits_agent_restored_event() {
    let (app, pool, events) = crate::common::test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();
    let agent = crate::common::create_test_agent(&pool, "comeback", Some("scout")).await;
    db::update_agent(
        &pool,
        &agent.id,
        &db::UpdateAgentFields {
            title: None,
            role: None,
            idle_timeout_secs: None,
            system_prompt: None,
            model: None,
            reasoning_effort: None,
            skill_scout_model: None,
            skill_scout_reasoning_effort: None,
            tool_scout_model: None,
            tool_scout_reasoning_effort: None,
            approval_scout_model: None,
            approval_scout_reasoning_effort: None,
            avatar_path: Some(Some("data/uploads/face.png".into())),
            avatar_source_path: None,
            avatar_transform: None,
        },
    )
    .await
    .unwrap();
    db::force_terminate_agent(&pool, &agent.id).await.unwrap();

    let mut rx = events.subscribe();

    let resp = app
        .clone()
        .oneshot(restore_req(&agent.id, &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let evt = rx.try_recv().expect("an event must be emitted on restore");
    match evt {
        SystemEvent::AgentRestored {
            id,
            title,
            role,
            avatar_path,
        } => {
            assert_eq!(id, agent.id);
            assert_eq!(title, "comeback");
            assert_eq!(role.as_deref(), Some("scout"));
            // Fresh clients re-add the node from this event alone.
            assert_eq!(avatar_path.as_deref(), Some("data/uploads/face.png"));
        }
        other => panic!("expected AgentRestored, got {other:?}"),
    }

    // Paired AgentStatusChanged{idle} follows for liveness-only consumers.
    let evt = rx
        .try_recv()
        .expect("a status_changed event must follow AgentRestored");
    match evt {
        SystemEvent::AgentStatusChanged { id, status } => {
            assert_eq!(id, agent.id);
            assert_eq!(status, "idle");
        }
        other => panic!("expected AgentStatusChanged, got {other:?}"),
    }
}

#[tokio::test]
async fn restore_resets_last_activity() {
    // Must bump last_activity or it hits idle-timeout auto-terminate immediately.
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "rip-van-winkle", None).await;
    db::force_terminate_agent(&pool, &agent.id).await.unwrap();
    sqlx::query("UPDATE agents SET last_activity = 0 WHERE id = ?")
        .bind(&agent.id)
        .execute(&pool)
        .await
        .unwrap();

    // Lower bound captured pre-call: tighter than `> 0`, which any write passes.
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    let resp = app
        .clone()
        .oneshot(restore_req(&agent.id, &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let row = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert!(
        row.last_activity >= before,
        "restore must bump last_activity to ~now (>= {before}), got {}",
        row.last_activity
    );
}

#[tokio::test]
async fn restore_drains_unprocessed_inbox() {
    // Leftover inbox rows would re-dispatch it: list_ready_agents keys off them.
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "backlogged", None).await;
    crate::common::create_test_message(&pool, &agent.id, "queued before death").await;
    crate::common::create_test_message(&pool, &agent.id, "also queued").await;
    db::force_terminate_agent(&pool, &agent.id).await.unwrap();
    assert_eq!(
        db::get_agent_inbox(&pool, &agent.id, false)
            .await
            .unwrap()
            .len(),
        2,
        "precondition: two messages queued before restore"
    );

    let resp = app
        .clone()
        .oneshot(restore_req(&agent.id, &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let inbox = db::get_agent_inbox(&pool, &agent.id, false).await.unwrap();
    assert!(
        inbox.is_empty(),
        "restore must drain the pre-death inbox, found {} message(s)",
        inbox.len()
    );
    let ready = db::list_ready_agents(&pool).await.unwrap();
    assert!(
        !ready.iter().any(|r| r.agent.id == agent.id),
        "a restored agent with a drained inbox must not be dispatch-ready"
    );
}

#[tokio::test]
async fn restore_rejects_when_agent_cap_reached() {
    // Restore re-admits a persistent agent, so a filled cap makes it 429 like spawn.
    let mut cfg = Config::default();
    cfg.limits.enabled = true;
    cfg.limits.max_persistent_agents = 1;
    let (app, pool) = crate::common::test_app_with_config(cfg).await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();

    // Live agent fills the cap; terminated agents don't count toward it.
    crate::common::create_test_agent(&pool, "incumbent", None).await;
    let dead = crate::common::create_test_agent(&pool, "challenger", None).await;
    db::force_terminate_agent(&pool, &dead.id).await.unwrap();

    let resp = app
        .clone()
        .oneshot(restore_req(&dead.id, &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    let body: serde_json::Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["code"], "agent_cap_reached");

    let row = db::get_agent(&pool, &dead.id).await.unwrap().unwrap();
    assert_eq!(row.status, AgentStatus::Terminated);
}

#[tokio::test]
async fn restore_clears_leftover_private_files_before_reopening_workspace() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut cfg = crate::common::test_config();
    cfg.workspace.enabled = true;
    cfg.workspace.root = tmp.path().display().to_string();
    let (app, pool) = crate::common::test_app_with_config(cfg).await;
    let cookie = crate::common::make_test_cookie(&app, "workspace_restore")
        .await
        .unwrap();
    let agent = crate::common::create_test_agent(&pool, "private-restore", None).await;
    let dir = tmp.path().join("agents").join(&agent.id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("private-before-death"), "old secret").unwrap();
    db::force_terminate_agent(&pool, &agent.id).await.unwrap();

    let resp = app
        .clone()
        .oneshot(restore_req(&agent.id, &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(!dir.join("private-before-death").exists());
    assert!(dir.is_dir());
    std::fs::write(dir.join("new-session"), "usable").unwrap();
    assert_eq!(
        db::get_agent(&pool, &agent.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        AgentStatus::Idle
    );
}

#[cfg(unix)]
#[tokio::test]
async fn restore_refuses_stale_symlink_instead_of_exposing_external_data() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut cfg = crate::common::test_config();
    cfg.workspace.enabled = true;
    cfg.workspace.root = tmp.path().display().to_string();
    let (app, pool) = crate::common::test_app_with_config(cfg).await;
    let cookie = crate::common::make_test_cookie(&app, "symlink_restore")
        .await
        .unwrap();
    let agent = crate::common::create_test_agent(&pool, "symlink-restore", None).await;
    let dir = tmp.path().join("agents").join(&agent.id);
    let outside = tmp.path().join("other-data");
    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("retained"), "safe").unwrap();
    std::os::unix::fs::symlink(&outside, &dir).unwrap();
    db::force_terminate_agent(&pool, &agent.id).await.unwrap();

    let resp = app
        .clone()
        .oneshot(restore_req(&agent.id, &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        db::get_agent(&pool, &agent.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        AgentStatus::Terminated
    );
    assert!(outside.join("retained").exists());
}
