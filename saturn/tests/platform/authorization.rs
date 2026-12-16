use crate::common::{body_json, create_test_agent, get_req, json_req, make_test_cookie, test_app};
use axum::{
    http::{Method, StatusCode},
    Router,
};
use serde_json::{json, Value};
use tower::ServiceExt;

const URI: &str = "/api/v1/settings/authorization";

async fn view(app: &Router, cookie: &str, conversation: &str) -> Value {
    let response = app
        .clone()
        .oneshot(get_req(
            &format!("{URI}?conversation={conversation}"),
            cookie,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "private, no-store");
    body_json(response).await
}

#[tokio::test]
async fn edits_are_bound_to_the_signed_in_operator_and_selected_conversation() {
    let (app, pool) = test_app().await;
    let alice = make_test_cookie(&app, "alice").await.unwrap();
    let bob = make_test_cookie(&app, "bob").await.unwrap();
    let first = create_test_agent(&pool, "first", None).await.id;
    let second = create_test_agent(&pool, "second", None).await.id;
    let initial = view(&app, &alice, &first).await;
    let empty = json!({"grants":[],"restrictions":[]});
    assert_eq!(initial["prefilter"], false);
    let global =
        json!({"grants":["May book conference rooms"],"restrictions":["Never reserve weekends"]});
    let active = json!({"grants":["Send this invitation to Lee"],"restrictions":[]});
    let put = |body: Value| {
        app.clone()
            .oneshot(json_req(Method::PUT, URI, &alice, &body))
    };
    let edit = json!({"owner":initial["owner"],"revision":initial["revision"],"conversation":first,"global":global,"active":active,"prefilter":true});
    let (a, b) = tokio::join!(put(edit.clone()), put(edit));
    let mut statuses = [a.unwrap().status(), b.unwrap().status()];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);
    let stored = view(&app, &alice, &first).await;
    assert_eq!(stored["global"], global);
    assert_eq!(stored["active"], active);
    assert!(!stored["history"].as_array().unwrap().is_empty());
    let other = view(&app, &alice, &second).await;
    assert_eq!(other["active"], empty);
    assert_eq!(other["global"], global);
    assert_eq!(other["prefilter"], true);
    let private = view(&app, &bob, &first).await;
    assert_eq!(private["global"], empty);
    assert_eq!(private["active"], empty);
    assert_eq!(private["history"], json!([]));
    assert_eq!(private["prefilter"], false);
    let revision = view(&app, &alice, &first).await["revision"].clone();
    assert!(put(
        json!({"owner":initial["owner"],"revision":revision,"user":"bob","global":global})
    )
    .await
    .unwrap()
    .status()
    .is_client_error());
    assert_eq!(
        put(json!({"owner":initial["owner"],"revision":revision,"active":empty}))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        put(json!({"owner":private["owner"],"revision":revision,"global":empty}))
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    let reset = put(
        json!({"owner":initial["owner"],"revision":revision,"conversation":first,"active":empty}),
    )
    .await
    .unwrap();
    assert_eq!(reset.status(), StatusCode::OK);
    let after = body_json(reset).await;
    assert_eq!(after["active"], empty);
    assert_eq!(after["global"], global);
}

#[tokio::test]
async fn stopping_a_conversation_retires_its_grants_without_widening_permission() {
    let (app, pool) = test_app().await;
    let cookie = make_test_cookie(&app, "operator").await.unwrap();
    let agent = create_test_agent(&pool, "scheduler", None).await.id;
    let before = view(&app, &cookie, &agent).await;
    let global = json!({"grants":["May check availability"],"restrictions":[]});
    let edit = json!({"owner":before["owner"],"revision":before["revision"],"conversation":agent,"global":global,
          "active":{"grants":["Reserve a seat"],"restrictions":["Never book non-refundable fares"]}});
    let saved = app
        .clone()
        .oneshot(json_req(Method::PUT, URI, &cookie, &edit))
        .await
        .unwrap();
    assert_eq!(saved.status(), StatusCode::OK);
    let saved = body_json(saved).await;
    let stopped = app
        .clone()
        .oneshot(json_req(
            Method::POST,
            &format!("/api/v1/agents/{agent}/stop"),
            &cookie,
            &json!({}),
        ))
        .await
        .unwrap();
    assert!(stopped.status().is_success());
    let after = view(&app, &cookie, &agent).await;
    assert_eq!(after["active"]["grants"], json!([]));
    assert_eq!(
        after["active"]["restrictions"],
        saved["active"]["restrictions"]
    );
    assert_eq!(after["global"], global);
    assert_ne!(after["revision"], saved["revision"]);
}

#[tokio::test]
async fn stop_reaps_idle_delegated_fork_without_waking_its_asker() {
    use saturn::db::{self, AgentStatus, MessageSender, MessageType, Urgency};
    let (app, pool) = test_app().await;
    let cookie = make_test_cookie(&app, "operator").await.unwrap();
    let root = create_test_agent(&pool, "root", None).await.id;
    let target = create_test_agent(&pool, "target", None).await;
    let input = db::create_message(
        &pool,
        &MessageSender::User("operator".into()),
        &root,
        MessageType::Standard,
        Urgency::Normal,
        None,
        "investigate",
        None,
        None,
    )
    .await
    .unwrap();
    sqlx::query("INSERT INTO authorization_turns(agent,origin) VALUES (?,?)")
        .bind(&root)
        .bind(&input.id)
        .execute(&pool)
        .await
        .unwrap();
    let ask = db::create_initial_ask(
        &pool,
        &target,
        &MessageSender::Agent(root.clone()),
        "investigate",
        &[],
        60,
        None,
    )
    .await
    .unwrap();
    db::mark_messages_processed(&pool, &[input.id, ask.message.unwrap().id])
        .await
        .unwrap();
    let response = app
        .oneshot(json_req(
            Method::POST,
            &format!("/api/v1/agents/{root}/stop"),
            &cookie,
            &json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        db::get_agent(&pool, &ask.fork.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        AgentStatus::Terminated
    );
    assert!(db::get_agent_inbox(&pool, &root, false)
        .await
        .unwrap()
        .is_empty());
}
