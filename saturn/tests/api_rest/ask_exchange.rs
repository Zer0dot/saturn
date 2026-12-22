//! API/storage parity: these use synthetic settled answers to isolate native
//! admission, replay, persistence and promotion. Streaming/worker coverage is
//! separate; a database fixture is not an end-to-end model execution claim.
use crate::common::{
    agent_row, callback_row, create_test_agent, drain, say, scalar, terminate, test_config, Api,
    Reply,
};
use axum::http::StatusCode;
use genai::chat::{ChatMessage, ChatRole};
use saturn::{
    api::AppState,
    callback_answer::{answer_callback, AnswerCtx},
    config::Config,
    db::{self, MessageSender},
    events::SystemEvent,
};
use serde_json::{json, Value};

/// One reader's session on an app with workspace isolation off.
struct Cx {
    api: Api,
    state: AppState,
}

async fn cx() -> Cx {
    cx_with(test_config(), "Ask Reader").await
}

async fn cx_with(mut config: Config, reader: &str) -> Cx {
    config.workspace.enabled = false;
    let (app, state) = crate::common::test_app_with_config_and_state(config).await;
    let api = Api::login(&app, reader).await;
    Cx { api, state }
}

fn fork_id(round: &Value) -> &str {
    round["fork_id"].as_str().unwrap()
}

impl Cx {
    async fn post(&self, id: &str, action: &str, body: Value) -> Reply {
        let uri = format!("/api/v1/agents/{id}/{action}");
        self.api.post(&uri, body).await
    }

    async fn ask(&self, target: &str, question: &str) -> Value {
        let body = json!({ "question": question });
        self.post(target, "ask", body)
            .await
            .is(StatusCode::ACCEPTED)
    }

    async fn follow_up(&self, round: &Value, question: &str, key: &str) -> Reply {
        let body = json!({ "question": question, "request_id": key });
        self.post(fork_id(round), "follow_up", body).await
    }

    async fn history(&self, id: &str) -> String {
        let history = db::get_history_messages(&self.state.pool, id).await;
        serde_json::to_string(&history.unwrap()).unwrap()
    }

    /// Records `answer` as the fork's settled reply to `round`'s question.
    async fn settle(&self, round: &Value, answer: &str) {
        let pool = &self.state.pool;
        let callback_id = round["callback_id"].as_str().unwrap();
        let message = db::get_agent_inbox(pool, fork_id(round), false)
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.callback_id.as_deref() == Some(callback_id))
            .unwrap();
        let from = match &message.sender {
            MessageSender::User(id) => {
                let user = db::get_user(pool, id).await.unwrap().unwrap();
                format!("user:{id}:{}", user.display_name)
            }
            MessageSender::Agent(id) => format!("{id}:{}", agent_row(pool, id).await.title),
            MessageSender::System => "system".into(),
        };
        let question = ChatMessage::user(&message.payload);
        db::append_history_message(
            pool,
            fork_id(round),
            &question,
            Some(&message.id),
            Some(&from),
        )
        .await
        .unwrap();
        say(pool, fork_id(round), ChatRole::Assistant, answer).await;
        let parked = saturn::skills::sync_wait::new_parked();
        let ctx = AnswerCtx {
            pool,
            events: &self.state.events,
            workspace: &self.state.config.workspace,
            interrupt_map: &self.state.interrupt_map,
            sync_parked: &parked,
        };
        answer_callback(&ctx, fork_id(round), callback_id, answer, None, None)
            .await
            .unwrap();
    }
}

/// An agent-asked initial round, shaped like the REST `ask` reply.
async fn agent_ask(cx: &Cx, target: &db::Agent, asker: &db::Agent, question: &str) -> Value {
    let asker = MessageSender::Agent(asker.id.clone());
    let round = db::create_initial_ask(&cx.state.pool, target, &asker, question, &[], 60, None)
        .await
        .unwrap();
    json!({"fork_id": round.fork.id, "callback_id": round.callback.id})
}

#[tokio::test]
async fn initial_ask_freezes_inflight_context_without_touching_receiver() {
    let cx = cx().await;
    let pool = &cx.state.pool;
    let target = create_test_agent(pool, "Thinking receiver", None).await;
    say(pool, &target.id, ChatRole::Assistant, "settled past").await;
    let current = db::NewMessage::new(&MessageSender::System, &target.id, "ACTIVE input");
    let current = db::create_message(pool, current).await.unwrap();
    let input = ChatMessage::user("ACTIVE input");
    db::append_history_message(pool, &target.id, &input, Some(&current.id), Some("user"))
        .await
        .unwrap();
    let executing = db::AgentStatus::Executing;
    db::transition_agent_status(pool, &target.id, db::AgentStatus::Idle, executing.clone())
        .await
        .unwrap();
    let before = cx.history(&target.id).await;
    let (sender, receiver) = tokio::sync::watch::channel(None);
    cx.state
        .interrupt_map
        .lock()
        .unwrap()
        .insert(target.id.clone(), sender.into());

    let round = cx.ask(&target.id, "what is active?").await;
    assert_eq!(round["exchange_id"], round["callback_id"]);
    let frozen = cx.history(fork_id(&round)).await;
    assert!(
        frozen.contains("ACTIVE input"),
        "the old pre-inflight cutoff dropped this input"
    );
    assert_eq!(cx.history(&target.id).await, before);
    assert_eq!(*receiver.borrow(), None);
    assert_eq!(agent_row(pool, &target.id).await.status, executing);
    let inbox = db::get_agent_inbox(pool, &target.id, false).await.unwrap();
    assert!(!inbox[0].processed);
    let summary = ChatMessage::system("new compacted receiver context");
    db::replace_history_with_summary(pool, &target.id, &summary)
        .await
        .unwrap();
    assert_eq!(cx.history(fork_id(&round)).await, frozen);
}

#[tokio::test]
async fn human_thread_rehydrates_prior_qa_and_deduplicates_uncertain_retries() {
    let cx = cx().await;
    let target = create_test_agent(&cx.state.pool, "Side receiver", None).await;
    let first = cx.ask(&target.id, "root question").await;
    cx.settle(&first, "root answer").await;
    let key = "stable-client-key";
    let second = cx.follow_up(&first, "follow up", key).await;
    let second = second.is(StatusCode::ACCEPTED);
    assert_eq!(second["exchange_id"], first["callback_id"]);
    assert_ne!(second["fork_id"], first["fork_id"]);
    let next_context = cx.history(fork_id(&second)).await;
    assert!(next_context.contains("root question") && next_context.contains("root answer"));
    let replay = cx.follow_up(&first, "follow up", key).await;
    assert_eq!(replay.body, second);
    let changed = cx.follow_up(&first, "changed question", key).await;
    assert_eq!(changed.status, StatusCode::CONFLICT);
    cx.settle(&second, "follow-up answer").await;
    let replay = cx.follow_up(&second, "follow up", key).await;
    assert_eq!(
        replay.body, second,
        "dedup survives terminal transitions and any-round routing"
    );

    let uri = format!("/api/v1/agents/{}/ask-exchange", fork_id(&first));
    let thread = cx.api.get(&uri).await.ok();
    assert_eq!(thread["root_callback_id"], first["callback_id"]);
    assert_eq!(thread["latest_fork_id"], second["fork_id"]);
    assert_eq!(thread["turns"].as_array().unwrap().len(), 2);
    assert_eq!(thread["turns"][0]["response_payload"], "root answer");
    assert_eq!(thread["turns"][1]["response_payload"], "follow-up answer");
    assert!(thread["promoted_agent_id"].is_null());
    assert_eq!(
        db::count_persistent_agents(&cx.state.pool).await.unwrap(),
        1
    );
}

#[tokio::test]
async fn a2a_side_follow_up_answers_current_user_without_redelivering_to_principal() {
    let cx = cx().await;
    let pool = &cx.state.pool;
    let asker = create_test_agent(pool, "Original agent asker", None).await;
    let target = create_test_agent(pool, "Original receiver", None).await;
    let root = agent_ask(&cx, &target, &asker, "agent question").await;
    cx.settle(&root, "agent answer").await;
    let old_inbox = db::get_agent_inbox(pool, &asker.id, false).await.unwrap();
    let old_history = cx.history(&target.id).await;
    let mut events = cx.state.events.subscribe();

    let follow = cx
        .follow_up(&root, "human follow up", "a2a-ui-followup")
        .await;
    let follow = follow.is(StatusCode::ACCEPTED);
    let callback = callback_row(pool, follow["callback_id"].as_str().unwrap()).await;
    assert!(matches!(callback.asker, MessageSender::User(_)));
    let mut saw_correct_target = false;
    for event in drain(&mut events) {
        if let SystemEvent::UserAskAgent {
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
    cx.settle(&follow, "human answer").await;
    let inbox = db::get_agent_inbox(pool, &asker.id, false).await.unwrap();
    assert_eq!(inbox.len(), old_inbox.len());
    assert_eq!(cx.history(&target.id).await, old_history);
    let root_callback = callback_row(pool, root["callback_id"].as_str().unwrap()).await;
    assert_eq!(
        root_callback.response_payload.as_deref(),
        Some("agent answer")
    );
}

#[tokio::test]
async fn pending_and_competing_rounds_are_guarded_without_partial_forks() {
    let cx = cx().await;
    let target = create_test_agent(&cx.state.pool, "Serialized receiver", None).await;
    let root = cx.ask(&target.id, "one").await;
    for action in ["follow_up", "continue"] {
        let body = json!({"question":"two","request_id":"k"});
        let reply = cx.post(fork_id(&root), action, body).await;
        reply.code(StatusCode::CONFLICT, "ask_pending");
    }
    cx.settle(&root, "one answer").await;
    let (left, right) = tokio::join!(
        cx.follow_up(&root, "two", "key-one"),
        cx.follow_up(&root, "three", "key-two"),
    );
    assert!(matches!(
        (left.status, right.status),
        (StatusCode::ACCEPTED, StatusCode::CONFLICT) | (StatusCode::CONFLICT, StatusCode::ACCEPTED)
    ));
    let sql = "SELECT COUNT(*) FROM ask_rounds WHERE exchange_id = ?";
    let callback_id = root["callback_id"].as_str().unwrap();
    assert_eq!(scalar::<i64>(&cx.state.pool, sql, &[callback_id]).await, 2);
}

#[tokio::test]
async fn promotion_is_once_same_level_and_contains_the_whole_side_exchange() {
    let cx = cx().await;
    let parent = create_test_agent(&cx.state.pool, "Same-level parent", None).await;
    let target = db::NewAgent {
        parent_id: Some(&parent.id),
        ..db::NewAgent::new("Promoted receiver")
    };
    let target = db::create_agent(&cx.state.pool, target).await.unwrap();
    let root = cx.ask(&target.id, "root Q").await;
    cx.settle(&root, "root A").await;
    let next = cx.follow_up(&root, "next Q", "promotion-round").await;
    let next = next.is(StatusCode::ACCEPTED);
    cx.settle(&next, "next A").await;
    let (left, right) = tokio::join!(
        cx.post(fork_id(&root), "continue", json!({})),
        cx.post(fork_id(&next), "continue", json!({})),
    );
    let left = left.is(StatusCode::CREATED);
    let right = right.is(StatusCode::CREATED);
    assert_eq!(left["id"], right["id"]);
    assert_eq!(left["parent_id"], parent.id);
    assert!(left["ephemeral_parent_id"].is_null());
    let promoted = cx.history(left["id"].as_str().unwrap()).await;
    for text in ["root Q", "root A", "next Q", "next A"] {
        assert!(promoted.contains(text));
    }
    assert!(!promoted.contains("You are an ephemeral fork answering one question"));
    assert_eq!(
        db::count_persistent_agents(&cx.state.pool).await.unwrap(),
        3
    );
    let thread = db::get_ask_exchange(&cx.state.pool, fork_id(&root))
        .await
        .unwrap();
    assert_eq!(
        thread.state.promoted_agent_id.as_deref(),
        left["id"].as_str()
    );
    let late = cx.follow_up(&root, "too late", "new-key").await;
    late.code(StatusCode::CONFLICT, "ask_promoted");
    let replay = cx.follow_up(&root, "next Q", "promotion-round").await;
    assert_eq!(replay.is(StatusCode::ACCEPTED), next);
}

#[tokio::test]
async fn failed_latest_can_be_followed_up_and_invalid_inputs_cannot_admit_work() {
    let cx = cx().await;
    let target = create_test_agent(&cx.state.pool, "Failure receiver", None).await;
    let root = cx.ask(&target.id, "failed Q").await;
    terminate(
        &cx.state.pool,
        &cx.state.events,
        fork_id(&root),
        "test_failure",
    )
    .await;
    let next = cx.follow_up(&root, "try again", "after-failure").await;
    let next = next.is(StatusCode::ACCEPTED);
    let inherited = cx.history(fork_id(&next)).await;
    assert!(inherited.contains("failed Q") && inherited.contains("terminated"));
    let thread = db::get_ask_exchange(&cx.state.pool, fork_id(&root))
        .await
        .unwrap();
    assert_eq!(thread.turns[0].status, db::CallbackStatus::Failed);
    assert!(thread.turns[0].fail_reason.is_some());

    let long_key = "x".repeat(129);
    for (id, question, key, status) in [
        (fork_id(&root), " ", "k", StatusCode::BAD_REQUEST),
        (fork_id(&root), "valid", " ", StatusCode::BAD_REQUEST),
        (
            fork_id(&root),
            "valid",
            long_key.as_str(),
            StatusCode::BAD_REQUEST,
        ),
        (target.id.as_str(), "q", "k", StatusCode::NOT_FOUND),
        ("missing", "q", "k", StatusCode::NOT_FOUND),
    ] {
        let body = json!({"question": question, "request_id": key});
        let reply = cx.post(id, "follow_up", body).await;
        assert_eq!(reply.status, status, "{id} {question:?} {key:?}");
    }
}

#[tokio::test]
async fn simultaneous_promotions_reuse_one_agent_even_at_the_cap() {
    let mut config = test_config();
    config.limits.enabled = true;
    config.limits.max_persistent_agents = 2;
    let cx = cx_with(config, "Concurrent reader").await;
    let target = create_test_agent(&cx.state.pool, "Receiver at cap", None).await;
    let root = cx.ask(&target.id, "one").await;
    cx.settle(&root, "answer").await;
    let body = json!({"title":"Single promoted agent"});
    let (first, second) = tokio::join!(
        cx.post(fork_id(&root), "continue", body.clone()),
        cx.post(fork_id(&root), "continue", body),
    );
    let first = first.is(StatusCode::CREATED);
    let second = second.is(StatusCode::CREATED);
    assert_eq!(first["id"], second["id"]);
    assert_eq!(
        db::count_persistent_agents(&cx.state.pool).await.unwrap(),
        2
    );
}

#[tokio::test]
async fn failed_before_dispatch_promotion_keeps_its_unprocessed_question() {
    let cx = cx().await;
    let target = create_test_agent(&cx.state.pool, "Undispatched receiver", None).await;
    let root = cx.ask(&target.id, "UNPROCESSED QUESTION").await;
    terminate(
        &cx.state.pool,
        &cx.state.events,
        fork_id(&root),
        "before_dispatch",
    )
    .await;
    let promoted = cx.post(fork_id(&root), "continue", json!({})).await;
    let promoted = promoted.is(StatusCode::CREATED);
    let retained = cx.history(promoted["id"].as_str().unwrap()).await;
    assert!(retained.contains("UNPROCESSED QUESTION") && retained.contains("terminated"));
}

async fn native_history(api: &Api, id: &str) -> Vec<Value> {
    let uri = format!("/api/v1/agents/{id}/history?limit=100&order=asc");
    api.get(&uri).await.ok().as_array().unwrap().clone()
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
        let cx = cx().await;
        let pool = &cx.state.pool;
        let target = create_test_agent(pool, "Metadata receiver", None).await;
        let input = ChatMessage::user("Parent input");
        db::append_history_message(pool, &target.id, &input, None, Some("user:parent:Someone"))
            .await
            .unwrap();
        say(pool, &target.id, ChatRole::Assistant, "Parent output").await;
        let root = if agent_origin {
            let asker = create_test_agent(pool, "Real agent asker", None).await;
            agent_ask(&cx, &target, &asker, "Side question 0").await
        } else {
            cx.ask(&target.id, "Side question 0").await
        };
        let mut current = root.clone();
        let mut original = Vec::new();
        for round in 0..3 {
            if round != 0 {
                let question = format!("Side question {round}");
                let key = format!("metadata-{round}");
                let next = cx.follow_up(&root, &question, &key).await;
                current = next.is(StatusCode::ACCEPTED);
            }
            cx.settle(&current, &format!("Side answer {round}")).await;
            let entries = native_history(&cx.api, fork_id(&current)).await;
            let question = entry_with_text(&entries, &format!("Side question {round}"));
            let answer = entry_with_text(&entries, &format!("Side answer {round}"));
            let agent_asked = agent_origin && round == 0;
            let origin = if agent_asked { "agent" } else { "user" };
            assert_eq!(question["origin"], origin);
            assert_eq!(question["role"], "User");
            assert_eq!(question["msg_type"], "callback_request");
            assert!(question["message_id"].is_string());
            let sender = question["from"].as_str().unwrap();
            if agent_asked {
                let callback = callback_row(pool, root["callback_id"].as_str().unwrap()).await;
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
        let promoted = cx.post(fork_id(&root), "continue", json!({})).await;
        let promoted = promoted.is(StatusCode::CREATED);
        let entries = native_history(&cx.api, promoted["id"].as_str().unwrap()).await;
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
