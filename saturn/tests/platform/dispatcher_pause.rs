//! Dispatcher pause flag: pause/resume flip the shared flag and emit SSE
//! (idempotent: repeat calls don't re-emit), status reports it, and the
//! dispatcher loop's top-of-tick gate observes it.

use axum::http::{Method, StatusCode};
use saturn::db::{self, AgentStatus};
use saturn::events::SystemEvent;
use serde_json::json;
use std::time::Duration;
use tokio::sync::broadcast;

use crate::common::{
    agent_row, create_test_agent, create_test_message, drain, exec, llm_requests, mock_llm,
    openai_chat_sse, scalar, test_app, test_config, test_executor, wait_until, Api, WAIT_DEADLINE,
};
use crate::support::{app_as, attached_integration, dispatcher_deps};

const PAUSE: &str = "/api/v1/dispatcher/pause";
const RESUME: &str = "/api/v1/dispatcher/resume";
const STATUS: &str = "/api/v1/dispatcher/status";

/// `(kind, paused_since)` of every pause/resume event queued on `rx`.
fn control_events(rx: &mut broadcast::Receiver<SystemEvent>) -> Vec<(&'static str, Option<i64>)> {
    let mut events = Vec::new();
    for event in drain(rx) {
        match event {
            SystemEvent::DispatcherPaused { paused_since } => {
                events.push(("paused", Some(paused_since)))
            }
            SystemEvent::DispatcherResumed {} => events.push(("resumed", None)),
            _ => {}
        }
    }
    events
}

/// Walks the pause state machine. Every step asserts the response, and that
/// exactly the expected SSE (none on a no-op flip) was emitted.
#[tokio::test]
async fn pause_resume_status_state_machine_emits_once_per_real_flip() {
    let (app, _pool, events) = crate::common::test_app_with_events().await;
    let api = Api::login(&app, "test_user").await;
    let mut rx = events.subscribe();

    for (method, uri, paused, emits, why) in [
        (Method::GET, STATUS, false, None, "initial status"),
        (
            Method::POST,
            RESUME,
            false,
            None,
            "resume without pause is a no-op",
        ),
        (Method::POST, PAUSE, true, Some("paused"), "first pause"),
        (Method::GET, STATUS, true, None, "status while paused"),
        (
            Method::POST,
            PAUSE,
            true,
            None,
            "second pause is idempotent",
        ),
        (
            Method::POST,
            RESUME,
            false,
            Some("resumed"),
            "resume after pause",
        ),
        (Method::GET, STATUS, false, None, "status after resume"),
        (
            Method::POST,
            PAUSE,
            true,
            Some("paused"),
            "pause after resume re-emits",
        ),
    ] {
        let body = api.call(method, uri, None).await.ok();
        assert_eq!(body["paused"], paused, "{why}");
        let since = body["paused_since"].as_i64();
        if paused {
            let since = since.unwrap_or_else(|| panic!("{why}: paused_since is a number"));
            let now = chrono::Utc::now().timestamp();
            assert!((now - since).abs() < 5, "{why}: paused_since within 5s");
        } else {
            assert!(body["paused_since"].is_null(), "{why}: paused_since null");
        }
        let expected: Vec<_> = emits.map(|kind| (kind, since)).into_iter().collect();
        assert_eq!(control_events(&mut rx), expected, "{why}");
    }
}

/// A paused loop neither fires due schedules nor dispatches queued work;
/// resuming does both.
#[tokio::test]
async fn paused_dispatcher_dispatches_nothing_until_resumed() {
    const MODEL: &str = "openai::gpt-4o";
    let (api, state) = app_as(test_config(), "test_user").await;
    api.call(Method::POST, PAUSE, None).await.ok();
    let pool = &state.pool;
    let agent = create_test_agent(pool, "victim", None).await;
    exec(
        pool,
        "UPDATE agents SET model = ? WHERE id = ?",
        &[MODEL, &agent.id],
    )
    .await;
    let message = create_test_message(pool, &agent.id, "queued work").await;
    let config = json!({"oneshot":true,"message":"due","ephemeral":false});
    let schedule = attached_integration(pool, &agent.id, "schedule", "due", config).await;
    let due = chrono::Utc::now().timestamp() - 1;
    db::set_integration_next_fire_at(pool, &schedule.id, due)
        .await
        .unwrap();
    let fired = || async {
        let sql = "SELECT COUNT(*) FROM messages WHERE to_agent = ? AND payload LIKE ?";
        scalar::<i64>(pool, sql, &[&agent.id, "[trigger:schedule:%"]).await
    };
    let server = mock_llm(vec![openai_chat_sse("done", &[]); 2]).await;
    let ctx = test_executor(&state, MODEL, &format!("{}/", server.uri()));
    let mut config = (*state.config).clone();
    config.dispatcher.poll_interval_ms = 10;
    config.skills.enabled = false;
    let deps = dispatcher_deps(&state, &ctx, config);
    let dispatcher = tokio::spawn(saturn::dispatcher::run_dispatcher(deps));

    // Negative wait: ~30 poll intervals in which a paused loop must stay idle.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        llm_requests(&server).await.is_empty(),
        "paused: no turn ran"
    );
    assert_eq!(agent_row(pool, &agent.id).await.status, AgentStatus::Idle);
    let queued = db::get_message(pool, &message.id).await.unwrap();
    assert!(!queued.unwrap().processed, "paused: message stays queued");
    assert_eq!(fired().await, 0, "paused: due schedule does not fire");

    api.call(Method::POST, RESUME, None).await.ok();
    wait_until(
        "resumed loop fires the schedule and dispatches the queued turn",
        WAIT_DEADLINE,
        || async {
            let delivered = db::get_message(pool, &message.id).await.unwrap();
            let idle = agent_row(pool, &agent.id).await.status == AgentStatus::Idle;
            delivered.unwrap().processed && idle && fired().await == 1
        },
    )
    .await;
    assert_eq!(
        llm_requests(&server).await.len(),
        2,
        "schedule turn + queued turn"
    );
    // Abort only after DB assertions: cancelling an in-flight query on this
    // single-connection :memory: pool can discard the database connection.
    dispatcher.abort();
    let _ = dispatcher.await;
}

/// Dispatcher control is never mounted public.
#[tokio::test]
async fn pause_endpoints_require_auth() {
    let (app, _pool) = test_app().await;
    let anon = Api::anon(&app);
    for (method, uri) in [
        (Method::POST, PAUSE),
        (Method::POST, RESUME),
        (Method::GET, STATUS),
    ] {
        let status = anon.call(method, uri, None).await.status;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri} must require auth");
    }
}
