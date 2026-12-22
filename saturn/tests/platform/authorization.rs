use crate::common::{agent_row, create_test_agent, exec, test_app, Api};
use axum::http::StatusCode;
use saturn::db::{self, AgentStatus, MessageSender};
use serde_json::{json, Value};

const URI: &str = "/api/v1/settings/authorization";

async fn view(api: &Api, conversation: &str) -> Value {
    let reply = api.get(&format!("{URI}?conversation={conversation}")).await;
    assert_eq!(reply.header("cache-control"), "private, no-store");
    reply.ok()
}

#[tokio::test]
async fn edits_are_bound_to_the_signed_in_operator_and_selected_conversation() {
    let (app, pool) = test_app().await;
    let alice = Api::login(&app, "alice").await;
    let bob = Api::login(&app, "bob").await;
    let first = create_test_agent(&pool, "first", None).await.id;
    let second = create_test_agent(&pool, "second", None).await.id;
    let initial = view(&alice, &first).await;
    let empty = json!({"grants":[],"restrictions":[]});
    assert_eq!(initial["prefilter"], false);
    let global =
        json!({"grants":["May book conference rooms"],"restrictions":["Never reserve weekends"]});
    let active = json!({"grants":["Send this invitation to Lee"],"restrictions":[]});
    let edit = json!({"owner":initial["owner"],"revision":initial["revision"],"conversation":first,"global":global,"active":active,"prefilter":true});
    let (a, b) = tokio::join!(alice.put(URI, edit.clone()), alice.put(URI, edit));
    let mut statuses = [a.status, b.status];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);
    let stored = view(&alice, &first).await;
    assert_eq!(stored["global"], global);
    assert_eq!(stored["active"], active);
    assert!(!stored["history"].as_array().unwrap().is_empty());
    let other = view(&alice, &second).await;
    assert_eq!(other["active"], empty);
    assert_eq!(other["global"], global);
    assert_eq!(other["prefilter"], true);
    let private = view(&bob, &first).await;
    assert_eq!(private["global"], empty);
    assert_eq!(private["active"], empty);
    assert_eq!(private["history"], json!([]));
    assert_eq!(private["prefilter"], false);
    let revision = view(&alice, &first).await["revision"].clone();
    let foreign_user =
        json!({"owner":initial["owner"],"revision":revision,"user":"bob","global":global});
    assert!(alice.put(URI, foreign_user).await.status.is_client_error());
    alice
        .put(
            URI,
            json!({"owner":initial["owner"],"revision":revision,"active":empty}),
        )
        .await
        .is(StatusCode::BAD_REQUEST);
    alice
        .put(
            URI,
            json!({"owner":private["owner"],"revision":revision,"global":empty}),
        )
        .await
        .is(StatusCode::CONFLICT);
    let reset =
        json!({"owner":initial["owner"],"revision":revision,"conversation":first,"active":empty});
    let after = alice.put(URI, reset).await.ok();
    assert_eq!(after["active"], empty);
    assert_eq!(after["global"], global);
}

#[tokio::test]
async fn stopping_a_conversation_retires_its_grants_without_widening_permission() {
    let (app, pool) = test_app().await;
    let api = Api::login(&app, "operator").await;
    let agent = create_test_agent(&pool, "scheduler", None).await.id;
    let before = view(&api, &agent).await;
    let global = json!({"grants":["May check availability"],"restrictions":[]});
    let edit = json!({"owner":before["owner"],"revision":before["revision"],"conversation":agent,"global":global,
          "active":{"grants":["Reserve a seat"],"restrictions":["Never book non-refundable fares"]}});
    let saved = api.put(URI, edit).await.ok();
    let stopped = api
        .post(&format!("/api/v1/agents/{agent}/stop"), json!({}))
        .await;
    assert!(stopped.status.is_success(), "{}", stopped.text);
    let after = view(&api, &agent).await;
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
    let (app, pool) = test_app().await;
    let api = Api::login(&app, "operator").await;
    let root = create_test_agent(&pool, "root", None).await.id;
    let target = create_test_agent(&pool, "target", None).await;
    let operator = MessageSender::User("operator".into());
    let input = db::NewMessage::new(&operator, &root, "investigate");
    let input = db::create_message(&pool, input).await.unwrap();
    let sql = "INSERT INTO authorization_turns(agent,origin) VALUES (?,?)";
    exec(&pool, sql, &[&root, &input.id]).await;
    let asker = MessageSender::Agent(root.clone());
    let ask = db::create_initial_ask(&pool, &target, &asker, "investigate", &[], 60, None)
        .await
        .unwrap();
    db::mark_messages_processed(&pool, &[input.id, ask.message.unwrap().id])
        .await
        .unwrap();
    api.post(&format!("/api/v1/agents/{root}/stop"), json!({}))
        .await
        .ok();
    let fork = agent_row(&pool, &ask.fork.id).await;
    assert_eq!(fork.status, AgentStatus::Terminated);
    assert!(db::get_agent_inbox(&pool, &root, false)
        .await
        .unwrap()
        .is_empty());
}
