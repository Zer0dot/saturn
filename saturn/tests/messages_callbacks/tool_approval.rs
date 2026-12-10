use crate::common::{
    advance_clock, body_json, create_test_agent, get_req, json_req, make_test_cookie,
    test_app_with_config_and_state, test_config, TEST_ORIGIN,
};
use axum::body::{Body, BodyDataStream};
use axum::http::{Method, Request, StatusCode};
use axum::{response::Response, Router};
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

async fn stream(app: &Router, cookie: &str) -> BodyDataStream {
    let res = app
        .clone()
        .oneshot(get_req("/api/v1/events", cookie))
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

async fn pending(app: &Router, cookie: &str) -> Value {
    let res = app
        .clone()
        .oneshot(get_req("/api/v1/callbacks/pending", cookie))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["cache-control"], "no-store");
    body_json(res).await
}

async fn click(app: &Router, cookie: &str, agent: &str, id: &str, body: &str) -> Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{agent}/tool-approvals/{id}"))
                .header("host", "localhost")
                .header("origin", TEST_ORIGIN)
                .header("cookie", cookie)
                .header("content-type", "application/json")
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn human(app: &Router, state: &AppState, name: &str) -> (String, String) {
    let cookie = make_test_cookie(app, name).await.unwrap();
    let user = db::get_user_by_name(&state.pool, name)
        .await
        .unwrap()
        .unwrap();
    (cookie, user.id)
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
    let selected_login_only = selected.split(';').next().unwrap();
    let mut selected_sse = stream(&app, &selected).await;
    let mut other_sse = stream(&app, &other).await;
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

    let requests = pending(&app, &selected).await;
    assert_eq!(requests[0]["id"], id);
    assert_eq!(
        requests[0]["asker"],
        json!({"id": agent.id, "kind": "agent"})
    );
    assert_eq!(requests[0]["target_user_id"], user_id);
    assert_eq!(requests[0]["purpose"], "tool_approval");
    assert_eq!(requests[0]["question"], PREVIEW);
    assert_eq!(requests[0]["options"], json!([]));
    assert_eq!(pending(&app, &other).await, json!([]));
    assert!(db::get_callback(&state.pool, id).await.unwrap().is_none());

    let allow = r#"{"decision":"allow_once"}"#;
    let deny = r#"{"decision":"deny"}"#;
    assert_eq!(
        click(&app, selected_login_only, &agent.id, id, allow)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        click(&app, &other, &agent.id, id, allow).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        click(&app, &selected, &other_agent.id, id, allow)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    for malformed in [
        r#""approve""#,
        r#"["allow_once"]"#,
        r#"{}"#,
        r#"{"decision":"always"}"#,
        r#"{"decision":{"allow_once":null}}"#,
        r#"{"decision":"allow_once","payload":"replace"}"#,
        r#"{"decision":"allow_once","decision":"deny"}"#,
    ] {
        assert_eq!(
            click(&app, &selected, &agent.id, id, malformed)
                .await
                .status(),
            StatusCode::BAD_REQUEST,
            "{malformed}"
        );
    }
    let ordinary = app
        .clone()
        .oneshot(json_req(
            Method::POST,
            &format!("/api/v1/agents/{}/inbox", agent.id),
            &selected,
            &json!({"callback_id": id, "payload": "allow_once"}),
        ))
        .await
        .unwrap();
    assert_eq!(ordinary.status(), StatusCode::NOT_FOUND);
    assert!(!waiter.is_finished());

    let (allow_res, deny_res) = tokio::join!(
        click(&app, &selected, &agent.id, id, allow),
        click(&app, &selected, &agent.id, id, deny),
    );
    let result = timeout(DEADLINE, waiter).await.unwrap().unwrap().unwrap();
    let (winner, loser) = match result {
        Decision::AllowOnce => (allow_res, deny_res),
        Decision::Deny => (deny_res, allow_res),
    };
    assert_eq!(winner.status(), StatusCode::OK);
    assert_eq!(body_json(winner).await, json!({}));
    assert_eq!(loser.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        click(&app, &selected, &agent.id, id, allow).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(pending(&app, &selected).await, json!([]));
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
    let mut sse = stream(&app, &selected).await;
    let waiter = begin_request(&state, &agent, &user_id);
    let ask = next_event(&mut sse).await;
    let id = ask["callback_id"].as_str().unwrap();
    let mut restarted = state.clone();
    restarted.events = tokio::sync::broadcast::channel(16).0;
    let restarted = router(restarted);
    let deny = r#"{"decision":"deny"}"#;
    assert_eq!(pending(&restarted, &selected).await, json!([]));
    assert_eq!(
        click(&restarted, &selected, &agent.id, id, deny)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert!(!waiter.is_finished());
    assert_eq!(pending(&app, &selected).await[0]["id"], id);

    waiter.abort();
    assert!(waiter.await.unwrap_err().is_cancelled());
    assert_eq!(
        next_event(&mut sse).await,
        json!({"type": "callback_failed", "id": id, "reason": "tool_approval_cancelled"})
    );
    assert_eq!(pending(&app, &selected).await, json!([]));
    assert_eq!(
        click(&app, &selected, &agent.id, id, deny).await.status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn stale_click_is_rejected_even_before_waiter_is_polled_for_expiry() {
    let (app, state) = test_app_with_config_and_state(test_config()).await;
    let agent = create_test_agent(&state.pool, "Requester", None).await;
    let (selected, user_id) = human(&app, &state, "Selected").await;
    let mut sse = stream(&app, &selected).await;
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

    assert_eq!(pending(&app, &selected).await, json!([]));
    let res = click(
        &app,
        &selected,
        &agent.id,
        id,
        r#"{"decision":"allow_once"}"#,
    )
    .await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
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
    let (selected, user_id) = human(&root, &registry, "Selected").await;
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
    assert!(recipient_is_current(&state.pool, &canvas.id, &user_id)
        .await
        .unwrap());
    let agent = create_test_agent(&state.pool, "Requester", None).await;
    let mut open_sse = stream(&app, &selected).await;
    let waiter = begin_request(&state, &agent, &user_id);
    let ask = next_event(&mut open_sse).await;
    let id = ask["callback_id"].as_str().unwrap();
    let mut delayed_sse = stream(&app, &selected).await;
    let delayed = begin_request(&state, &agent, &user_id);
    let _ = next_event(&mut open_sse).await;

    assert_eq!(
        db::remove_canvas_member(&registry.pool, &canvas.id, &user_id)
            .await
            .unwrap(),
        db::RemoveMember::Removed
    );
    assert!(!recipient_is_current(&state.pool, &canvas.id, &user_id)
        .await
        .unwrap());
    marker(&state);
    assert_eq!(next_event(&mut delayed_sse).await["id"], "marker");
    let read = app
        .clone()
        .oneshot(get_req("/api/v1/callbacks/pending", &selected))
        .await
        .unwrap();
    assert_eq!(read.status(), StatusCode::FORBIDDEN);
    let decision = click(
        &app,
        &selected,
        &agent.id,
        id,
        r#"{"decision":"allow_once"}"#,
    )
    .await;
    assert_eq!(decision.status(), StatusCode::FORBIDDEN);
    assert_eq!(body_json(decision).await["code"], "not_canvas_member");
    waiter.abort();
    delayed.abort();
}
