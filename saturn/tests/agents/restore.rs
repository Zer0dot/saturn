//! Tests for `POST /agents/{id}/restore` — bringing a terminated persistent
//! agent back to `idle`.
//!
//! Restore is the inverse of terminate at the row level: it flips
//! `terminated` → `idle`, keeps the agent's id + full conversation history, and
//! re-admits it to the dispatcher. Ephemeral forks are never revivable, a
//! non-terminated agent can't be restored, and a name now held by a live agent
//! blocks the restore (the active-title unique index would otherwise reject the
//! flip).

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
async fn restore_rejects_name_collision_with_live_agent() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    // Terminate "dupe", then spawn a fresh live agent that reclaims the name.
    let dead = crate::common::create_test_agent(&pool, "dupe", None).await;
    db::force_terminate_agent(&pool, &dead.id).await.unwrap();
    crate::common::create_test_agent(&pool, "dupe", None).await;

    let resp = app
        .clone()
        .oneshot(restore_req(&dead.id, &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let body: serde_json::Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["code"], "name_collision");

    // The dead agent is left terminated — a failed restore must not flip it.
    let row = db::get_agent(&pool, &dead.id).await.unwrap().unwrap();
    assert_eq!(row.status, AgentStatus::Terminated);
}

#[tokio::test]
async fn restore_emits_agent_restored_event() {
    let (app, pool, events) = crate::common::test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();
    let agent = crate::common::create_test_agent(&pool, "comeback", Some("scout")).await;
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
        SystemEvent::AgentRestored { id, title, role } => {
            assert_eq!(id, agent.id);
            assert_eq!(title, "comeback");
            assert_eq!(role.as_deref(), Some("scout"));
        }
        other => panic!("expected AgentRestored, got {other:?}"),
    }

    // Paired AgentStatusChanged{idle} follows so liveness-only consumers see the
    // terminated→idle flip (mirrors retry/terminate).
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
    // The restore must bump `last_activity` to now so a long-dead agent doesn't
    // auto-terminate on the dispatcher's first idle-timeout tick. Force the row
    // to an ancient timestamp post-terminate, then assert restore moved it
    // forward.
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "rip-van-winkle", None).await;
    db::force_terminate_agent(&pool, &agent.id).await.unwrap();
    sqlx::query("UPDATE agents SET last_activity = 0 WHERE id = ?")
        .bind(&agent.id)
        .execute(&pool)
        .await
        .unwrap();

    // Lower bound captured just before the call: restore's `now()` must be at or
    // after this, so a tighter assertion than `> 0` (which any nonzero write
    // would pass).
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
    // A restored agent must wake clean: messages queued when it died are
    // drained on restore so the dispatcher doesn't immediately re-run it on a
    // stale backlog. `list_ready_agents` keys off unprocessed inbox rows, so an
    // empty inbox means no auto-dispatch.
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "backlogged", None).await;
    crate::common::create_test_message(&pool, &agent.id, "queued before death").await;
    crate::common::create_test_message(&pool, &agent.id, "also queued").await;
    db::force_terminate_agent(&pool, &agent.id).await.unwrap();
    // Guard against vacuity: the backlog must actually exist before restore.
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
    // And the agent is idle but not queued for dispatch.
    let ready = db::list_ready_agents(&pool).await.unwrap();
    assert!(
        !ready.iter().any(|a| a.id == agent.id),
        "a restored agent with a drained inbox must not be dispatch-ready"
    );
}

#[tokio::test]
async fn restore_rejects_when_agent_cap_reached() {
    // Restoring re-admits a persistent agent, so it's subject to the cap just
    // like a fresh spawn. With the cap at 1 and one live agent already filling
    // it, restoring a terminated agent must 429.
    let mut cfg = Config::default();
    cfg.limits.enabled = true;
    cfg.limits.max_persistent_agents = 1;
    let (app, pool) = crate::common::test_app_with_config(cfg).await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();

    // One live agent fills the cap; a second is created + terminated (terminated
    // agents don't count toward the cap).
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

    // The failed restore left the agent terminated.
    let row = db::get_agent(&pool, &dead.id).await.unwrap().unwrap();
    assert_eq!(row.status, AgentStatus::Terminated);
}
