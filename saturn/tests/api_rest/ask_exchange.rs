//! API/storage parity: these use synthetic settled answers to isolate native
//! admission, replay, persistence and promotion. Streaming/worker coverage is
//! separate; a database fixture is not an end-to-end model execution claim.
use crate::common::{body_json, create_test_agent, get_req, json_req, make_test_cookie};
use axum::{
    http::{Method, StatusCode},
    Router,
};
use genai::chat::ChatMessage;
use saturn::{
    api::AppState,
    callback_answer::{answer_callback, AnswerCtx},
    db::{self, MessageSender},
};
use serde_json::{json, Value};
use tower::ServiceExt;

async fn app() -> (Router, AppState, String) {
    let mut config = crate::common::test_config();
    config.workspace.enabled = false;
    let (app, state) = crate::common::test_app_with_config_and_state(config).await;
    let cookie = make_test_cookie(&app, "Ask Reader").await.unwrap();
    (app, state, cookie)
}

async fn post(
    app: &Router,
    cookie: &str,
    id: &str,
    action: &str,
    body: Value,
) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(json_req(
            Method::POST,
            &format!("/api/v1/agents/{id}/{action}"),
            cookie,
            &body,
        ))
        .await
        .unwrap();
    (response.status(), body_json(response).await)
}

async fn history(state: &AppState, id: &str) -> String {
    serde_json::to_string(&db::get_history_messages(&state.pool, id).await.unwrap()).unwrap()
}

async fn settle(state: &AppState, round: &Value, answer: &str) {
    let fork = round["fork_id"].as_str().unwrap();
    let message = db::get_agent_inbox(&state.pool, fork, false)
        .await
        .unwrap()
        .into_iter()
        .find(|m| m.callback_id.as_deref() == round["callback_id"].as_str())
        .unwrap();
    let from = match &message.sender {
        MessageSender::User(id) => format!(
            "user:{id}:{}",
            db::get_user(&state.pool, id)
                .await
                .unwrap()
                .unwrap()
                .display_name
        ),
        MessageSender::Agent(id) => format!(
            "{id}:{}",
            db::get_agent(&state.pool, id).await.unwrap().unwrap().title
        ),
        MessageSender::System => "system".into(),
    };
    db::append_history_message(
        &state.pool,
        fork,
        &ChatMessage::user(&message.payload),
        Some(&message.id),
        Some(&from),
    )
    .await
    .unwrap();
    db::append_history_message(
        &state.pool,
        fork,
        &ChatMessage::assistant(answer),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    let parked = saturn::skills::sync_wait::new_parked();
    answer_callback(
        &AnswerCtx {
            pool: &state.pool,
            events: &state.events,
            workspace: &state.config.workspace,
            interrupt_map: &state.interrupt_map,
            sync_parked: &parked,
        },
        fork,
        round["callback_id"].as_str().unwrap(),
        answer,
        None,
        None,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn initial_ask_freezes_inflight_context_without_touching_receiver() {
    let (app, state, cookie) = app().await;
    let target = create_test_agent(&state.pool, "Thinking receiver", None).await;
    db::append_history_message(
        &state.pool,
        &target.id,
        &ChatMessage::assistant("settled past"),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    let current = db::create_message(
        &state.pool,
        &MessageSender::System,
        &target.id,
        db::MessageType::Standard,
        db::Urgency::Normal,
        None,
        "ACTIVE input",
        None,
        None,
    )
    .await
    .unwrap();
    db::append_history_message(
        &state.pool,
        &target.id,
        &ChatMessage::user("ACTIVE input"),
        Some(&current.id),
        Some("user"),
    )
    .await
    .unwrap();
    db::transition_agent_status(
        &state.pool,
        &target.id,
        db::AgentStatus::Idle,
        db::AgentStatus::Executing,
    )
    .await
    .unwrap();
    let before = history(&state, &target.id).await;
    let (sender, receiver) = tokio::sync::watch::channel(None);
    state
        .interrupt_map
        .lock()
        .unwrap()
        .insert(target.id.clone(), sender.into());
    let (status, round) = post(
        &app,
        &cookie,
        &target.id,
        "ask",
        json!({"question":"what is active?"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{round}");
    assert_eq!(round["exchange_id"], round["callback_id"]);
    let frozen = history(&state, round["fork_id"].as_str().unwrap()).await;
    assert!(
        frozen.contains("ACTIVE input"),
        "the old pre-inflight cutoff dropped this input"
    );
    assert_eq!(history(&state, &target.id).await, before);
    assert_eq!(*receiver.borrow(), None);
    assert_eq!(
        db::get_agent(&state.pool, &target.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        db::AgentStatus::Executing
    );
    assert!(
        !db::get_agent_inbox(&state.pool, &target.id, false)
            .await
            .unwrap()[0]
            .processed
    );
    db::replace_history_with_summary(
        &state.pool,
        &target.id,
        &ChatMessage::system("new compacted receiver context"),
    )
    .await
    .unwrap();
    assert_eq!(
        history(&state, round["fork_id"].as_str().unwrap()).await,
        frozen
    );
}

#[tokio::test]
async fn human_thread_rehydrates_prior_qa_and_deduplicates_uncertain_retries() {
    let (app, state, cookie) = app().await;
    let target = create_test_agent(&state.pool, "Side receiver", None).await;
    let (_, first) = post(
        &app,
        &cookie,
        &target.id,
        "ask",
        json!({"question":"root question"}),
    )
    .await;
    settle(&state, &first, "root answer").await;
    let body = json!({"question":"follow up", "request_id":"stable-client-key"});
    let (status, second) = post(
        &app,
        &cookie,
        first["fork_id"].as_str().unwrap(),
        "follow_up",
        body.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{second}");
    assert_eq!(second["exchange_id"], first["callback_id"]);
    assert_ne!(second["fork_id"], first["fork_id"]);
    let next_context = history(&state, second["fork_id"].as_str().unwrap()).await;
    assert!(next_context.contains("root question") && next_context.contains("root answer"));
    let (_, replay) = post(
        &app,
        &cookie,
        first["fork_id"].as_str().unwrap(),
        "follow_up",
        body.clone(),
    )
    .await;
    assert_eq!(replay, second);
    let (conflict, _) = post(
        &app,
        &cookie,
        first["fork_id"].as_str().unwrap(),
        "follow_up",
        json!({"question":"changed question", "request_id":"stable-client-key"}),
    )
    .await;
    assert_eq!(conflict, StatusCode::CONFLICT);
    settle(&state, &second, "follow-up answer").await;
    let (_, replay) = post(
        &app,
        &cookie,
        second["fork_id"].as_str().unwrap(),
        "follow_up",
        body,
    )
    .await;
    assert_eq!(
        replay, second,
        "dedup survives terminal transitions and any-round routing"
    );
    let response = app
        .oneshot(get_req(
            &format!(
                "/api/v1/agents/{}/ask-exchange",
                first["fork_id"].as_str().unwrap()
            ),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let thread = body_json(response).await;
    assert_eq!(thread["root_callback_id"], first["callback_id"]);
    assert_eq!(thread["latest_fork_id"], second["fork_id"]);
    assert_eq!(thread["turns"].as_array().unwrap().len(), 2);
    assert_eq!(thread["turns"][0]["response_payload"], "root answer");
    assert_eq!(thread["turns"][1]["response_payload"], "follow-up answer");
    assert!(thread["promoted_agent_id"].is_null());
    assert_eq!(db::count_persistent_agents(&state.pool).await.unwrap(), 1);
}

#[tokio::test]
async fn a2a_side_follow_up_answers_current_user_without_redelivering_to_principal() {
    let (app, state, cookie) = app().await;
    let asker = create_test_agent(&state.pool, "Original agent asker", None).await;
    let target = create_test_agent(&state.pool, "Original receiver", None).await;
    let initial = db::create_initial_ask(
        &state.pool,
        &target,
        &MessageSender::Agent(asker.id.clone()),
        "agent question",
        &[],
        60,
        None,
    )
    .await
    .unwrap();
    let root = json!({"fork_id":initial.fork.id,"callback_id":initial.callback.id});
    settle(&state, &root, "agent answer").await;
    let old_inbox = db::get_agent_inbox(&state.pool, &asker.id, false)
        .await
        .unwrap();
    let old_history = history(&state, &target.id).await;
    let mut events = state.events.subscribe();
    let (status, follow) = post(
        &app,
        &cookie,
        root["fork_id"].as_str().unwrap(),
        "follow_up",
        json!({"question":"human follow up", "request_id":"a2a-ui-followup"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{follow}");
    let callback = db::get_callback(&state.pool, follow["callback_id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(callback.asker, MessageSender::User(_)));
    let mut saw_correct_target = false;
    while let Ok(event) = events.try_recv() {
        if let saturn::events::SystemEvent::UserAskAgent {
            target_id,
            exchange_id,
            ..
        } = event
        {
            assert_eq!(target_id, target.id);
            assert_eq!(exchange_id.as_deref(), root["callback_id"].as_str());
            saw_correct_target = true;
        }
    }
    assert!(saw_correct_target);
    settle(&state, &follow, "human answer").await;
    let inbox = db::get_agent_inbox(&state.pool, &asker.id, false)
        .await
        .unwrap();
    assert_eq!(inbox.len(), old_inbox.len());
    assert_eq!(history(&state, &target.id).await, old_history);
    assert_eq!(
        db::get_callback(&state.pool, root["callback_id"].as_str().unwrap())
            .await
            .unwrap()
            .unwrap()
            .response_payload
            .as_deref(),
        Some("agent answer")
    );
}

#[tokio::test]
async fn pending_and_competing_rounds_are_guarded_without_partial_forks() {
    let (app, state, cookie) = app().await;
    let target = create_test_agent(&state.pool, "Serialized receiver", None).await;
    let (_, root) = post(&app, &cookie, &target.id, "ask", json!({"question":"one"})).await;
    let fork = root["fork_id"].as_str().unwrap();
    for action in ["follow_up", "continue"] {
        let (status, error) = post(
            &app,
            &cookie,
            fork,
            action,
            json!({"question":"two","request_id":"k"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error["code"], "ask_pending");
    }
    settle(&state, &root, "one answer").await;
    let (left, right) = tokio::join!(
        post(
            &app,
            &cookie,
            fork,
            "follow_up",
            json!({"question":"two","request_id":"key-one"})
        ),
        post(
            &app,
            &cookie,
            fork,
            "follow_up",
            json!({"question":"three","request_id":"key-two"})
        ),
    );
    assert!(matches!(
        (left.0, right.0),
        (StatusCode::ACCEPTED, StatusCode::CONFLICT) | (StatusCode::CONFLICT, StatusCode::ACCEPTED)
    ));
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ask_rounds WHERE exchange_id = ?")
        .bind(root["callback_id"].as_str().unwrap())
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(count, 2);
}

#[tokio::test]
async fn promotion_is_once_same_level_and_contains_the_whole_side_exchange() {
    let (app, state, cookie) = app().await;
    let parent = create_test_agent(&state.pool, "Same-level parent", None).await;
    let target = db::create_agent(
        &state.pool,
        "Promoted receiver",
        None,
        Some(&parent.id),
        None,
        None,
        None,
        None,
        false,
    )
    .await
    .unwrap();
    let (_, root) = post(
        &app,
        &cookie,
        &target.id,
        "ask",
        json!({"question":"root Q"}),
    )
    .await;
    settle(&state, &root, "root A").await;
    let body = json!({"question":"next Q","request_id":"promotion-round"});
    let (_, next) = post(
        &app,
        &cookie,
        root["fork_id"].as_str().unwrap(),
        "follow_up",
        body.clone(),
    )
    .await;
    settle(&state, &next, "next A").await;
    let (left, right) = tokio::join!(
        post(
            &app,
            &cookie,
            root["fork_id"].as_str().unwrap(),
            "continue",
            json!({})
        ),
        post(
            &app,
            &cookie,
            next["fork_id"].as_str().unwrap(),
            "continue",
            json!({})
        ),
    );
    assert_eq!(left.0, StatusCode::CREATED, "{:?}", left);
    assert_eq!(right.0, StatusCode::CREATED, "{:?}", right);
    assert_eq!(left.1["id"], right.1["id"]);
    assert_eq!(left.1["parent_id"], parent.id);
    assert!(left.1["ephemeral_parent_id"].is_null());
    let promoted = history(&state, left.1["id"].as_str().unwrap()).await;
    for text in ["root Q", "root A", "next Q", "next A"] {
        assert!(promoted.contains(text));
    }
    assert!(!promoted.contains("You are an ephemeral fork answering one question"));
    assert_eq!(db::count_persistent_agents(&state.pool).await.unwrap(), 3);
    let thread = db::get_ask_exchange(&state.pool, root["fork_id"].as_str().unwrap())
        .await
        .unwrap();
    assert_eq!(
        thread.state.promoted_agent_id.as_deref(),
        left.1["id"].as_str()
    );
    let (status, error) = post(
        &app,
        &cookie,
        root["fork_id"].as_str().unwrap(),
        "follow_up",
        json!({"question":"too late","request_id":"new-key"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "ask_promoted");
    let (status, replay) = post(
        &app,
        &cookie,
        root["fork_id"].as_str().unwrap(),
        "follow_up",
        body,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(replay, next);
}

#[tokio::test]
async fn failed_latest_can_be_followed_up_and_invalid_inputs_cannot_admit_work() {
    let (app, state, cookie) = app().await;
    let target = create_test_agent(&state.pool, "Failure receiver", None).await;
    let (_, root) = post(
        &app,
        &cookie,
        &target.id,
        "ask",
        json!({"question":"failed Q"}),
    )
    .await;
    saturn::lifecycle::terminate(
        &state.pool,
        &state.events,
        &state.config.workspace,
        &state.interrupt_map,
        root["fork_id"].as_str().unwrap(),
        "test_failure",
    )
    .await
    .unwrap();
    let (status, next) = post(
        &app,
        &cookie,
        root["fork_id"].as_str().unwrap(),
        "follow_up",
        json!({"question":"try again","request_id":"after-failure"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{next}");
    let inherited = history(&state, next["fork_id"].as_str().unwrap()).await;
    assert!(inherited.contains("failed Q") && inherited.contains("terminated"));
    let thread = db::get_ask_exchange(&state.pool, root["fork_id"].as_str().unwrap())
        .await
        .unwrap();
    assert_eq!(thread.turns[0].status, db::CallbackStatus::Failed);
    assert!(thread.turns[0].fail_reason.is_some());
    for body in [
        json!({"question":" ","request_id":"k"}),
        json!({"question":"valid","request_id":" "}),
        json!({"question":"valid","request_id":"x".repeat(129)}),
    ] {
        assert_eq!(
            post(
                &app,
                &cookie,
                root["fork_id"].as_str().unwrap(),
                "follow_up",
                body
            )
            .await
            .0,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        post(
            &app,
            &cookie,
            &target.id,
            "follow_up",
            json!({"question":"q","request_id":"k"})
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        post(
            &app,
            &cookie,
            "missing",
            "follow_up",
            json!({"question":"q","request_id":"k"})
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn simultaneous_promotions_reuse_one_agent_even_at_the_cap() {
    let mut config = crate::common::test_config();
    config.workspace.enabled = false;
    config.limits.enabled = true;
    config.limits.max_persistent_agents = 2;
    let (app, state) = crate::common::test_app_with_config_and_state(config).await;
    let cookie = make_test_cookie(&app, "Concurrent reader").await.unwrap();
    let target = create_test_agent(&state.pool, "Receiver at cap", None).await;
    let (_, root) = post(&app, &cookie, &target.id, "ask", json!({"question":"one"})).await;
    settle(&state, &root, "answer").await;
    let fork = root["fork_id"].as_str().unwrap();
    let (first, second) = tokio::join!(
        post(
            &app,
            &cookie,
            fork,
            "continue",
            json!({"title":"Single promoted agent"})
        ),
        post(
            &app,
            &cookie,
            fork,
            "continue",
            json!({"title":"Single promoted agent"})
        ),
    );
    assert_eq!(first.0, StatusCode::CREATED, "{}", first.1);
    assert_eq!(second.0, StatusCode::CREATED, "{}", second.1);
    assert_eq!(first.1["id"], second.1["id"]);
    assert_eq!(db::count_persistent_agents(&state.pool).await.unwrap(), 2);
}

#[tokio::test]
async fn failed_before_dispatch_promotion_keeps_its_unprocessed_question() {
    let (app, state, cookie) = app().await;
    let target = create_test_agent(&state.pool, "Undispatched receiver", None).await;
    let (_, root) = post(
        &app,
        &cookie,
        &target.id,
        "ask",
        json!({"question":"UNPROCESSED QUESTION"}),
    )
    .await;
    let fork = root["fork_id"].as_str().unwrap();
    saturn::lifecycle::terminate(
        &state.pool,
        &state.events,
        &state.config.workspace,
        &state.interrupt_map,
        fork,
        "before_dispatch",
    )
    .await
    .unwrap();
    let (status, promoted) = post(&app, &cookie, fork, "continue", json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{promoted}");
    let retained = history(&state, promoted["id"].as_str().unwrap()).await;
    assert!(retained.contains("UNPROCESSED QUESTION") && retained.contains("terminated"));
}

async fn native_history(app: &Router, cookie: &str, id: &str) -> Vec<Value> {
    let response = app
        .clone()
        .oneshot(get_req(
            &format!("/api/v1/agents/{id}/history?limit=100&order=asc"),
            cookie,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    body_json(response).await.as_array().unwrap().clone()
}

fn entry_with_text<'a>(entries: &'a [Value], text: &str) -> &'a Value {
    entries
        .iter()
        .find(|entry| {
            entry["content"]
                .as_array()
                .is_some_and(|parts| parts.iter().any(|part| part["Text"].as_str() == Some(text)))
        })
        .unwrap_or_else(|| panic!("missing history text {text}: {entries:?}"))
}

#[tokio::test]
async fn promoted_native_history_preserves_all_side_qa_provenance_and_collapses_only_parent_context(
) {
    for agent_origin in [false, true] {
        let (app, state, cookie) = app().await;
        let target = create_test_agent(&state.pool, "Metadata receiver", None).await;
        db::append_history_message(
            &state.pool,
            &target.id,
            &ChatMessage::user("Parent input"),
            None,
            Some("user:parent:Someone"),
        )
        .await
        .unwrap();
        db::append_history_message(
            &state.pool,
            &target.id,
            &ChatMessage::assistant("Parent output"),
            None,
            Some("self"),
        )
        .await
        .unwrap();
        let root = if agent_origin {
            let asker = create_test_agent(&state.pool, "Real agent asker", None).await;
            let round = db::create_initial_ask(
                &state.pool,
                &target,
                &MessageSender::Agent(asker.id),
                "Side question 0",
                &[],
                60,
                None,
            )
            .await
            .unwrap();
            json!({"fork_id":round.fork.id,"callback_id":round.callback.id})
        } else {
            let (status, round) = post(
                &app,
                &cookie,
                &target.id,
                "ask",
                json!({"question":"Side question 0"}),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED);
            round
        };
        let mut current = root.clone();
        let mut original = Vec::new();
        for round in 0..3 {
            if round != 0 {
                let (status, next) = post(&app, &cookie, root["fork_id"].as_str().unwrap(), "follow_up",
                    json!({"question":format!("Side question {round}"),"request_id":format!("metadata-{round}")})).await;
                assert_eq!(status, StatusCode::ACCEPTED);
                current = next;
            }
            settle(&state, &current, &format!("Side answer {round}")).await;
            let entries = native_history(&app, &cookie, current["fork_id"].as_str().unwrap()).await;
            let question = entry_with_text(&entries, &format!("Side question {round}"));
            let answer = entry_with_text(&entries, &format!("Side answer {round}"));
            assert_eq!(
                question["origin"],
                if agent_origin && round == 0 {
                    "agent"
                } else {
                    "user"
                }
            );
            assert_eq!(question["role"], "User");
            assert_eq!(question["msg_type"], "callback_request");
            assert!(question["message_id"].is_string());
            let sender = question["from"].as_str().unwrap();
            if agent_origin && round == 0 {
                let callback = db::get_callback(&state.pool, root["callback_id"].as_str().unwrap())
                    .await
                    .unwrap()
                    .unwrap();
                let MessageSender::Agent(id) = callback.asker else {
                    panic!("expected actual agent asker")
                };
                assert_eq!(sender, format!("{id}:Real agent asker"));
            } else {
                assert!(sender.starts_with("user:") && sender.ends_with(":Ask Reader"));
            }
            assert_eq!(answer["origin"], "agent");
            assert_eq!(answer["role"], "Assistant");
            assert_eq!(answer["from"], "self");
            original.push((question.clone(), answer.clone()));
        }
        let (status, promoted) = post(
            &app,
            &cookie,
            root["fork_id"].as_str().unwrap(),
            "continue",
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let entries = native_history(&app, &cookie, promoted["id"].as_str().unwrap()).await;
        for (round, (question, answer)) in original.iter().enumerate() {
            for (text, expected) in [
                (format!("Side question {round}"), question),
                (format!("Side answer {round}"), answer),
            ] {
                let retained = entry_with_text(&entries, &text);
                for key in [
                    "role",
                    "origin",
                    "from",
                    "message_id",
                    "msg_type",
                    "created_at",
                ] {
                    assert_eq!(retained[key], expected[key], "{text}: lost {key}");
                }
            }
        }
        for text in ["Parent input", "Parent output"] {
            assert_eq!(entry_with_text(&entries, text)["origin"], "runtime");
            assert!(entry_with_text(&entries, text)["message_id"].is_null());
        }
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry["origin"] == "user")
                .count(),
            if agent_origin { 2 } else { 3 }
        );
    }
}
