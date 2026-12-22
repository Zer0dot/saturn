//! Tool approvals: an in-memory prompt only the selected viewer sees and
//! decides, with a strict body schema, one winner, and close events.

use crate::common::{
    advance_clock, create_test_agent, get_req, test_app_with_config_and_state, test_config, Api,
    Reply, TEST_ORIGIN,
};
use axum::body::{Body, BodyDataStream};
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use futures::StreamExt;
use saturn::api::{router, AppState};
use saturn::approval_requests::{request, Decision, RequestError};
use saturn::db::{self, Agent};
use saturn::events::SystemEvent;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio::time::{timeout, Instant};
use tower::ServiceExt;

const PREVIEW: &str = "Allow one call? Redacted operation preview.";
const DEADLINE: Duration = Duration::from_secs(10);
const ALLOW: &str = r#"{"decision":"allow_once"}"#;
const DENY: &str = r#"{"decision":"deny"}"#;

async fn stream(api: &Api) -> BodyDataStream {
    let res = api
        .app
        .clone()
        .oneshot(get_req("/api/v1/events", &api.cookie))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    res.into_body().into_data_stream()
}

async fn next_event(stream: &mut BodyDataStream) -> Value {
    timeout(DEADLINE, async {
        loop {
            let bytes = stream.next().await.unwrap().unwrap();
            let text = std::str::from_utf8(&bytes).unwrap();
            if let Some(data) = text.lines().find_map(|line| line.strip_prefix("data: ")) {
                return serde_json::from_str(data).unwrap();
            }
        }
    })
    .await
    .expect("SSE data event")
}

async fn pending(api: &Api) -> Value {
    let reply = api.get("/api/v1/callbacks/pending").await;
    assert_eq!(reply.header("cache-control"), "no-store");
    reply.ok()
}

/// Posts `body` verbatim, so malformed JSON reaches the handler as sent.
async fn click(api: &Api, agent: &str, id: &str, body: &str) -> Reply {
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/v1/agents/{agent}/tool-approvals/{id}"))
        .header("host", "localhost")
        .header("origin", TEST_ORIGIN)
        .header("cookie", &api.cookie)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    api.send(request).await
}

async fn human(app: &Router, state: &AppState, name: &str) -> (Api, String) {
    let api = Api::login(app, name).await;
    let user = db::get_user_by_name(&state.pool, name)
        .await
        .unwrap()
        .unwrap();
    (api, user.id)
}

fn begin_request(
    state: &AppState,
    agent: &Agent,
    user_id: &str,
) -> JoinHandle<Result<Decision, RequestError>> {
    let (pool, events, agent, user_id) = (
        state.pool.clone(),
        state.events.clone(),
        agent.clone(),
        user_id.to_owned(),
    );
    tokio::spawn(async move {
        request(
            &pool,
            &events,
            &agent,
            &user_id,
            PREVIEW.to_owned(),
            Instant::now() + Duration::from_secs(60),
        )
        .await
    })
}

fn marker(state: &AppState) {
    state
        .events
        .send(SystemEvent::AgentUpdated {
            id: "marker".into(),
            title: "marker".into(),
        })
        .unwrap();
}

#[tokio::test]
async fn approval_is_selected_viewer_only_strict_and_consumed_once() {
    let (app, state) = test_app_with_config_and_state(test_config()).await;
    let agent = create_test_agent(&state.pool, "Requester", None).await;
    let other_agent = create_test_agent(&state.pool, "Other agent", None).await;
    let (selected, user_id) = human(&app, &state, "Selected").await;
    let (other, _) = human(&app, &state, "Other human").await;
    let login_only = Api::new(&app, selected.cookie.split(';').next().unwrap());
    let mut selected_sse = stream(&selected).await;
    let mut other_sse = stream(&other).await;
    let waiter = begin_request(&state, &agent, &user_id);

    let ask = next_event(&mut selected_sse).await;
    assert_eq!(ask["type"], "agent_ask_user");
    assert_eq!(ask["purpose"], "tool_approval");
    assert_eq!(ask["question"], PREVIEW);
    assert_eq!(ask["options"], json!([]));
    assert_eq!(ask["target_user"], user_id);
    let id = ask["callback_id"].as_str().unwrap();
    marker(&state);
    assert_eq!(next_event(&mut other_sse).await["id"], "marker");
    assert_eq!(next_event(&mut selected_sse).await["id"], "marker");

    let requests = pending(&selected).await;
    assert_eq!(requests[0]["id"], id);
    assert_eq!(
        requests[0]["asker"],
        json!({"id": agent.id, "kind": "agent"})
    );
    assert_eq!(requests[0]["target_user_id"], user_id);
    assert_eq!(requests[0]["purpose"], "tool_approval");
    assert_eq!(requests[0]["question"], PREVIEW);
    assert_eq!(requests[0]["options"], json!([]));
    assert_eq!(pending(&other).await, json!([]));
    assert!(db::get_callback(&state.pool, id).await.unwrap().is_none());

    click(&login_only, &agent.id, id, ALLOW)
        .await
        .is(StatusCode::FORBIDDEN);
    click(&other, &agent.id, id, ALLOW)
        .await
        .is(StatusCode::NOT_FOUND);
    click(&selected, &other_agent.id, id, ALLOW)
        .await
        .is(StatusCode::NOT_FOUND);
    for malformed in [
        r#""approve""#,
        r#"["allow_once"]"#,
        r#"{}"#,
        r#"{"decision":"always"}"#,
        r#"{"decision":{"allow_once":null}}"#,
        r#"{"decision":"allow_once","payload":"replace"}"#,
        r#"{"decision":"allow_once","decision":"deny"}"#,
    ] {
        let reply = click(&selected, &agent.id, id, malformed).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{malformed}");
    }
    let inbox = format!("/api/v1/agents/{}/inbox", agent.id);
    let ordinary = json!({"callback_id": id, "payload": "allow_once"});
    selected
        .post(&inbox, ordinary)
        .await
        .is(StatusCode::NOT_FOUND);
    assert!(!waiter.is_finished());

    let (allow_res, deny_res) = tokio::join!(
        click(&selected, &agent.id, id, ALLOW),
        click(&selected, &agent.id, id, DENY),
    );
    let result = timeout(DEADLINE, waiter).await.unwrap().unwrap().unwrap();
    let (winner, loser) = match result {
        Decision::AllowOnce => (allow_res, deny_res),
        Decision::Deny => (deny_res, allow_res),
    };
    assert_eq!(winner.ok(), json!({}));
    loser.is(StatusCode::NOT_FOUND);
    click(&selected, &agent.id, id, ALLOW)
        .await
        .is(StatusCode::NOT_FOUND);
    assert_eq!(pending(&selected).await, json!([]));
    let close = next_event(&mut selected_sse).await;
    assert_eq!(
        close,
        json!({"type": "callback_fulfilled", "id": id, "options": [], "response": ""})
    );
    marker(&state);
    assert_eq!(next_event(&mut other_sse).await["id"], "marker");
}

#[tokio::test]
async fn abandoned_approval_closes_and_a_restarted_runtime_cannot_see_or_decide_it() {
    let (app, state) = test_app_with_config_and_state(test_config()).await;
    let agent = create_test_agent(&state.pool, "Requester", None).await;
    let (selected, user_id) = human(&app, &state, "Selected").await;
    let mut sse = stream(&selected).await;
    let waiter = begin_request(&state, &agent, &user_id);
    let ask = next_event(&mut sse).await;
    let id = ask["callback_id"].as_str().unwrap();
    let mut restarted = state.clone();
    restarted.events = tokio::sync::broadcast::channel(16).0;
    let restarted = Api::new(&router(restarted), &selected.cookie);

    assert_eq!(pending(&restarted).await, json!([]));
    click(&restarted, &agent.id, id, DENY)
        .await
        .is(StatusCode::NOT_FOUND);
    assert!(!waiter.is_finished());
    assert_eq!(pending(&selected).await[0]["id"], id);

    waiter.abort();
    assert!(waiter.await.unwrap_err().is_cancelled());
    assert_eq!(
        next_event(&mut sse).await,
        json!({"type": "callback_failed", "id": id, "reason": "tool_approval_cancelled"})
    );
    assert_eq!(pending(&selected).await, json!([]));
    click(&selected, &agent.id, id, DENY)
        .await
        .is(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn stale_click_is_rejected_even_before_waiter_is_polled_for_expiry() {
    let (app, state) = test_app_with_config_and_state(test_config()).await;
    let agent = create_test_agent(&state.pool, "Requester", None).await;
    let (selected, user_id) = human(&app, &state, "Selected").await;
    let mut sse = stream(&selected).await;
    let ttl = Duration::from_secs(60);
    let waiter = request(
        &state.pool,
        &state.events,
        &agent,
        &user_id,
        PREVIEW.to_owned(),
        Instant::now() + ttl,
    );
    tokio::pin!(waiter);
    let ask = tokio::select! {
        event = next_event(&mut sse) => event,
        result = &mut waiter => panic!("request returned before publication: {result:?}"),
    };
    let id = ask["callback_id"].as_str().unwrap();
    tokio::time::pause();
    advance_clock(ttl).await;
    tokio::time::resume();

    assert_eq!(pending(&selected).await, json!([]));
    click(&selected, &agent.id, id, ALLOW)
        .await
        .is(StatusCode::CONFLICT);
    assert!(matches!(waiter.await, Err(RequestError::Expired)));
    assert_eq!(
        next_event(&mut sse).await,
        json!({"type": "callback_failed", "id": id, "reason": "tool_approval_expired"})
    );
}

#[tokio::test]
async fn a_removed_canvas_member_cannot_see_or_decide_their_live_approval() {
    use crate::common::test_app_on_user_store;
    use saturn::approval_requests::recipient_is_current;

    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("users.db");
    let cfg = test_config();
    let (root, registry) = test_app_on_user_store(cfg.clone(), dir.path(), &store, "default").await;
    let (_, owner) = human(&root, &registry, "Owner").await;
    let (login, user_id) = human(&root, &registry, "Selected").await;
    let canvas = db::create_canvas(&registry.pool, "Private", &owner)
        .await
        .unwrap();
    let invite = db::create_canvas_invite(&registry.pool, &canvas.id, &owner)
        .await
        .unwrap()
        .unwrap();
    assert!(
        db::accept_canvas_invite(&registry.pool, &canvas.id, &invite.token, &user_id)
            .await
            .unwrap()
    );
    let (app, state) = test_app_on_user_store(cfg, dir.path(), &store, &canvas.id).await;
    let current = recipient_is_current(&state.pool, &canvas.id, &user_id).await;
    assert!(current.unwrap());
    let agent = create_test_agent(&state.pool, "Requester", None).await;
    let selected = Api::new(&app, &login.cookie);
    let mut open_sse = stream(&selected).await;
    let waiter = begin_request(&state, &agent, &user_id);
    let ask = next_event(&mut open_sse).await;
    let id = ask["callback_id"].as_str().unwrap();
    let mut delayed_sse = stream(&selected).await;
    let delayed = begin_request(&state, &agent, &user_id);
    let _ = next_event(&mut open_sse).await;

    let removed = db::remove_canvas_member(&registry.pool, &canvas.id, &user_id)
        .await
        .unwrap();
    assert_eq!(removed, db::RemoveMember::Removed);
    let current = recipient_is_current(&state.pool, &canvas.id, &user_id).await;
    assert!(!current.unwrap());
    marker(&state);
    assert_eq!(next_event(&mut delayed_sse).await["id"], "marker");
    selected
        .get("/api/v1/callbacks/pending")
        .await
        .is(StatusCode::FORBIDDEN);
    click(&selected, &agent.id, id, ALLOW)
        .await
        .code(StatusCode::FORBIDDEN, "not_canvas_member");
    waiter.abort();
    delayed.abort();
}
