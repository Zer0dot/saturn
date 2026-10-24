use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use genai::chat::{ChatMessage, ChatRole};
use saturn::db::{self, AgentStatus, HistoryOrder, MessageSender, MessageType, Urgency};
use saturn::events::SystemEvent;
use tower::ServiceExt;

fn request(agent: &str, message: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(format!("/api/v1/agents/{agent}/history/{message}/rewind"))
        .header("cookie", cookie)
        .body(Body::empty())
        .unwrap()
}

async fn seed(
    pool: &sqlx::SqlitePool,
    agent: &str,
    sender: &str,
    role: ChatRole,
    kind: MessageType,
) -> db::Message {
    let message = db::create_message(
        pool,
        &MessageSender::User(sender.into()),
        agent,
        kind,
        Urgency::Normal,
        None,
        "editable text",
        None,
        None,
    )
    .await
    .unwrap();
    let mut content = ChatMessage::user("editable text");
    content.role = role;
    db::append_history_message(
        pool,
        agent,
        &content,
        Some(&message.id),
        Some(&format!("user:{sender}:Person")),
    )
    .await
    .unwrap();
    db::mark_message_processed(pool, &message.id).await.unwrap();
    message
}

async fn history(pool: &sqlx::SqlitePool, agent: &str) -> Vec<serde_json::Value> {
    db::get_history_entries(pool, agent, 100, 0, HistoryOrder::Asc)
        .await
        .unwrap()
}

#[tokio::test]
async fn owned_rewind_uses_message_identity_and_preserves_other_agent() {
    let (app, pool, events) = crate::common::test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "Editor")
        .await
        .unwrap();
    let user = db::get_user_by_name(&pool, "Editor")
        .await
        .unwrap()
        .unwrap();
    let agent = crate::common::create_test_agent(&pool, "Editing", None).await;
    let other = crate::common::create_test_agent(&pool, "Bystander", None).await;
    db::append_history_message(
        &pool,
        &agent.id,
        &ChatMessage::assistant("earlier"),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    let message = seed(
        &pool,
        &agent.id,
        &user.id,
        ChatRole::User,
        MessageType::Standard,
    )
    .await;
    db::append_history_message(
        &pool,
        &agent.id,
        &ChatMessage::assistant("later"),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    seed(
        &pool,
        &other.id,
        &user.id,
        ChatRole::User,
        MessageType::Standard,
    )
    .await;
    let queued = crate::common::create_test_message(&pool, &agent.id, "queued").await;
    let bystander = history(&pool, &other.id).await;
    let mut rx = events.subscribe();
    let response = app
        .oneshot(request(&agent.id, &message.id, &cookie))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result = crate::common::body_json(response).await;
    assert_eq!(result["deleted"], 2);
    assert_eq!(result["inbox_cleared"], 1);
    assert_eq!(history(&pool, &agent.id).await.len(), 1);
    assert!(history(&pool, &agent.id).await[0]
        .to_string()
        .contains("earlier"));
    assert_eq!(history(&pool, &other.id).await, bystander);
    assert!(db::get_message(&pool, &queued.id).await.unwrap().is_none());
    assert!(std::iter::from_fn(|| rx.try_recv().ok()).any(|event|
        matches!(event, SystemEvent::HistoryReverted { agent_id, deleted: 2, .. } if agent_id == agent.id)));
}

#[tokio::test]
async fn owned_rewind_rejects_nonowner_nonhuman_protected_missing_and_stale_without_side_effects() {
    for case in [
        "nonowner",
        "nonhuman",
        "protected",
        "missing",
        "stale",
        "forged-label",
        "other-target",
    ] {
        let (app, state) =
            crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
        let pool = &state.pool;
        let cookie = crate::common::make_test_cookie(&app, "Editor")
            .await
            .unwrap();
        let user = db::get_user_by_name(pool, "Editor").await.unwrap().unwrap();
        let agent = crate::common::create_test_agent(pool, "Editing", None).await;
        let message = seed(
            pool,
            &agent.id,
            if case == "nonowner" {
                "someone-else"
            } else {
                &user.id
            },
            if case == "nonhuman" {
                ChatRole::Assistant
            } else {
                ChatRole::User
            },
            if case == "protected" {
                MessageType::CallbackResponse
            } else {
                MessageType::Standard
            },
        )
        .await;
        if case == "forged-label" {
            sqlx::query("UPDATE agent_history SET from_label = 'user:someone-else:Person' WHERE message_id = ?")
                .bind(&message.id).execute(pool).await.unwrap();
        }
        if case == "stale" {
            db::replace_history_with_summary(pool, &agent.id, &ChatMessage::assistant("summary"))
                .await
                .unwrap();
        }
        let target = if case == "other-target" {
            crate::common::create_test_agent(pool, "Other", None)
                .await
                .id
        } else {
            agent.id.clone()
        };
        crate::common::create_test_message(pool, &target, "pending").await;
        db::transition_agent_status(pool, &target, AgentStatus::Idle, AgentStatus::Executing)
            .await
            .unwrap();
        let (tx, rx) = tokio::sync::watch::channel(None);
        state
            .interrupt_map
            .lock()
            .unwrap()
            .insert(target.clone(), tx.into());
        let before = history(pool, &target).await;
        let queued = db::get_agent_inbox(pool, &target, false).await.unwrap();
        let mut events = state.events.subscribe();
        let response = app
            .oneshot(request(
                &target,
                if case == "missing" {
                    "no-message"
                } else {
                    &message.id
                },
                &cookie,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{case}");
        assert_eq!(history(pool, &target).await, before, "{case}");
        assert_eq!(
            db::get_agent_inbox(pool, &target, false)
                .await
                .unwrap()
                .len(),
            queued.len(),
            "{case}"
        );
        assert_eq!(
            db::get_agent(pool, &target).await.unwrap().unwrap().status,
            AgentStatus::Executing,
            "{case}"
        );
        assert!(rx.borrow().is_none(), "{case}: no stop signal");
        assert!(events.try_recv().is_err(), "{case}: no mutation events");
    }
}

#[tokio::test]
async fn owned_rewind_revalidates_after_waiting_for_finalization_before_stopping() {
    let (app, state) =
        crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
    let cookie = crate::common::make_test_cookie(&app, "Editor")
        .await
        .unwrap();
    let user = db::get_user_by_name(&state.pool, "Editor")
        .await
        .unwrap()
        .unwrap();
    let agent = crate::common::create_test_agent(&state.pool, "Editing", None).await;
    let message = seed(
        &state.pool,
        &agent.id,
        &user.id,
        ChatRole::User,
        MessageType::Standard,
    )
    .await;
    crate::common::create_test_message(&state.pool, &agent.id, "pending").await;
    db::transition_agent_status(
        &state.pool,
        &agent.id,
        AgentStatus::Idle,
        AgentStatus::Executing,
    )
    .await
    .unwrap();
    let (tx, rx) = tokio::sync::watch::channel(None);
    state
        .interrupt_map
        .lock()
        .unwrap()
        .insert(agent.id.clone(), tx.into());
    let guard = saturn::interrupt::lock_finalization(&state.interrupt_map, &agent.id).await;
    let mut pending = tokio::spawn(app.oneshot(request(&agent.id, &message.id, &cookie)));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(60), &mut pending)
            .await
            .is_err()
    );
    db::replace_history_with_summary(&state.pool, &agent.id, &ChatMessage::assistant("summary"))
        .await
        .unwrap();
    let before = history(&state.pool, &agent.id).await;
    let mut events = state.events.subscribe();
    drop(guard);
    assert_eq!(
        pending.await.unwrap().unwrap().status(),
        StatusCode::CONFLICT
    );
    assert!(rx.borrow().is_none());
    assert!(events.try_recv().is_err());
    assert_eq!(history(&state.pool, &agent.id).await, before);
    assert_eq!(
        db::get_agent_inbox(&state.pool, &agent.id, false)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn owned_rewind_transaction_rechecks_sender_and_row_uuid() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "Editing", None).await;
    let message = seed(
        &pool,
        &agent.id,
        "owner",
        ChatRole::User,
        MessageType::Standard,
    )
    .await;
    let (anchor, _) = db::get_owned_history_anchor(&pool, &agent.id, &message.id, "owner")
        .await
        .unwrap()
        .unwrap();
    sqlx::query("UPDATE messages SET sender_id = 'not-owner' WHERE id = ?")
        .bind(&message.id)
        .execute(&pool)
        .await
        .unwrap();
    let before = history(&pool, &agent.id).await;
    assert!(
        db::revert_owned_history_from_anchor(&pool, &agent.id, &anchor, &message.id, "owner")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(history(&pool, &agent.id).await, before);
}

#[tokio::test]
async fn owned_rewind_resolves_current_seq_after_compaction_keeps_anchor() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let user = db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap();
    let agent = crate::common::create_test_agent(&pool, "Editing", None).await;
    db::append_history_message(
        &pool,
        &agent.id,
        &ChatMessage::assistant("prefix"),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    let message = seed(
        &pool,
        &agent.id,
        &user.id,
        ChatRole::User,
        MessageType::Standard,
    )
    .await;
    let (anchor, old_seq) = db::get_owned_history_anchor(&pool, &agent.id, &message.id, &user.id)
        .await
        .unwrap()
        .unwrap();
    db::replace_history_prefix_with_summary(
        &pool,
        &agent.id,
        &ChatMessage::assistant("summary"),
        old_seq,
    )
    .await
    .unwrap();
    let (current, new_seq) = db::get_owned_history_anchor(&pool, &agent.id, &message.id, &user.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(anchor, current);
    assert!(new_seq > old_seq);
    let response = app
        .oneshot(request(&agent.id, &message.id, &cookie))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let remaining = history(&pool, &agent.id).await;
    assert_eq!(remaining.len(), 1);
    assert!(remaining[0].to_string().contains("summary"));
}

#[tokio::test]
async fn owned_rewind_requires_authenticated_operator_ingress() {
    let (app, pool) = crate::common::test_app().await;
    let agent = crate::common::create_test_agent(&pool, "Editing", None).await;
    let message = seed(
        &pool,
        &agent.id,
        "owner",
        ChatRole::User,
        MessageType::Standard,
    )
    .await;
    let before = history(&pool, &agent.id).await;
    assert_eq!(
        app.oneshot(request(&agent.id, &message.id, ""))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(history(&pool, &agent.id).await, before);
}

async fn duplicate_for_edit(
    app: &axum::Router,
    source: &str,
    cookie: &str,
    up_to_seq: Option<i64>,
) -> String {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{source}/duplicate"))
                .header("cookie", cookie)
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({"title":"Copied editing", "up_to_seq":up_to_seq})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    crate::common::body_json(response).await["id"]
        .as_str()
        .unwrap()
        .into()
}

#[tokio::test]
async fn copied_own_standard_message_rewinds_only_copy_while_original_is_executing() {
    for from_snapshot in [false, true] {
        let (app, state) =
            crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
        let cookie = crate::common::make_test_cookie(&app, "Editor")
            .await
            .unwrap();
        let user = db::get_user_by_name(&state.pool, "Editor")
            .await
            .unwrap()
            .unwrap();
        let source = crate::common::create_test_agent(&state.pool, "Original editing", None).await;
        db::append_history_message(
            &state.pool,
            &source.id,
            &ChatMessage::assistant("preserved prefix"),
            None,
            Some("self"),
        )
        .await
        .unwrap();
        let message = seed(
            &state.pool,
            &source.id,
            &user.id,
            ChatRole::User,
            MessageType::Standard,
        )
        .await;
        let tail = db::append_history_message(
            &state.pool,
            &source.id,
            &ChatMessage::assistant("copied tail"),
            None,
            Some("self"),
        )
        .await
        .unwrap();
        let copy =
            duplicate_for_edit(&app, &source.id, &cookie, from_snapshot.then_some(tail.seq)).await;
        let original_pending =
            crate::common::create_test_message(&state.pool, &source.id, "original pending").await;
        crate::common::create_test_message(&state.pool, &copy, "copy pending").await;
        let original_history = history(&state.pool, &source.id).await;
        let original_inbox = db::get_agent_inbox(&state.pool, &source.id, false)
            .await
            .unwrap();
        for id in [&source.id, &copy] {
            db::transition_agent_status(&state.pool, id, AgentStatus::Idle, AgentStatus::Executing)
                .await
                .unwrap();
        }
        let (source_tx, source_rx) = tokio::sync::watch::channel(None);
        let (copy_tx, mut copy_rx) = tokio::sync::watch::channel(None);
        {
            let mut interrupts = state.interrupt_map.lock().unwrap();
            interrupts.insert(source.id.clone(), source_tx.into());
            interrupts.insert(copy.clone(), copy_tx.into());
        }
        let settle_pool = state.pool.clone();
        let settle_copy = copy.clone();
        let settle = tokio::spawn(async move {
            copy_rx.changed().await.unwrap();
            assert!(copy_rx.borrow().is_some());
            db::transition_agent_status(
                &settle_pool,
                &settle_copy,
                AgentStatus::Executing,
                AgentStatus::Idle,
            )
            .await
            .unwrap();
        });
        let mut events = state.events.subscribe();
        let response = app
            .oneshot(request(&copy, &message.id, &cookie))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "snapshot={from_snapshot}"
        );
        tokio::time::timeout(std::time::Duration::from_secs(2), settle)
            .await
            .unwrap()
            .unwrap();
        let result = crate::common::body_json(response).await;
        assert_eq!(result["inbox_cleared"], 1);
        assert_eq!(history(&state.pool, &copy).await.len(), 1);
        assert!(history(&state.pool, &copy).await[0]
            .to_string()
            .contains("preserved prefix"));
        assert_eq!(history(&state.pool, &source.id).await, original_history);
        assert_eq!(
            db::get_agent_inbox(&state.pool, &source.id, false)
                .await
                .unwrap()
                .len(),
            original_inbox.len()
        );
        assert!(db::get_message(&state.pool, &original_pending.id)
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            db::get_agent(&state.pool, &source.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            AgentStatus::Executing
        );
        assert!(
            source_rx.borrow().is_none(),
            "original must not receive any stop signal"
        );
        assert!(std::iter::from_fn(||events.try_recv().ok()).all(|event| !matches!(event,
            SystemEvent::AgentStopped{ref id,..} | SystemEvent::HistoryReverted{agent_id:ref id,..} if id==&source.id)));
    }
}

#[tokio::test]
async fn copied_invalid_anchors_reject_before_touching_either_active_agent() {
    for case in ["nonowner", "callback", "stale", "ambiguous"] {
        let (app, state) =
            crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
        let cookie = crate::common::make_test_cookie(&app, "Editor")
            .await
            .unwrap();
        let user = db::get_user_by_name(&state.pool, "Editor")
            .await
            .unwrap()
            .unwrap();
        let source = crate::common::create_test_agent(&state.pool, "Original editing", None).await;
        let message = seed(
            &state.pool,
            &source.id,
            if case == "nonowner" {
                "not-editor"
            } else {
                &user.id
            },
            ChatRole::User,
            if case == "callback" {
                MessageType::CallbackResponse
            } else {
                MessageType::Standard
            },
        )
        .await;
        // A duplicate deliberately drops a trailing unpaired human prompt.
        // Complete the pair so every negative case truly contains the copied anchor.
        db::append_history_message(
            &state.pool,
            &source.id,
            &ChatMessage::assistant("copied answer"),
            None,
            Some("self"),
        )
        .await
        .unwrap();
        let copy = duplicate_for_edit(&app, &source.id, &cookie, None).await;
        assert!(history(&state.pool, &copy)
            .await
            .iter()
            .any(|row| row["message_id"] == message.id));
        if case == "stale" {
            db::replace_history_with_summary(
                &state.pool,
                &copy,
                &ChatMessage::assistant("summary"),
            )
            .await
            .unwrap();
        }
        if case == "ambiguous" {
            db::append_history_message(
                &state.pool,
                &copy,
                &ChatMessage::user("duplicate identity"),
                Some(&message.id),
                Some(&format!("user:{}:Editor", user.id)),
            )
            .await
            .unwrap();
        }
        let (source_tx, source_rx) = tokio::sync::watch::channel(None);
        let (copy_tx, copy_rx) = tokio::sync::watch::channel(None);
        {
            let mut interrupts = state.interrupt_map.lock().unwrap();
            interrupts.insert(source.id.clone(), source_tx.into());
            interrupts.insert(copy.clone(), copy_tx.into());
        }
        for id in [&source.id, &copy] {
            crate::common::create_test_message(&state.pool, id, "retained pending").await;
            db::transition_agent_status(&state.pool, id, AgentStatus::Idle, AgentStatus::Executing)
                .await
                .unwrap();
        }
        let original_history = history(&state.pool, &source.id).await;
        let copy_history = history(&state.pool, &copy).await;
        let original_inbox = db::get_agent_inbox(&state.pool, &source.id, false)
            .await
            .unwrap();
        let copy_inbox = db::get_agent_inbox(&state.pool, &copy, false)
            .await
            .unwrap();
        let mut events = state.events.subscribe();
        assert_eq!(
            app.oneshot(request(&copy, &message.id, &cookie))
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND,
            "{case}"
        );
        assert!(source_rx.borrow().is_none(), "{case}: original not stopped");
        assert!(copy_rx.borrow().is_none(), "{case}: copy not stopped");
        assert_eq!(
            history(&state.pool, &source.id).await,
            original_history,
            "{case}"
        );
        assert_eq!(history(&state.pool, &copy).await, copy_history, "{case}");
        assert_eq!(
            db::get_agent_inbox(&state.pool, &source.id, false)
                .await
                .unwrap()
                .len(),
            original_inbox.len(),
            "{case}"
        );
        assert_eq!(
            db::get_agent_inbox(&state.pool, &copy, false)
                .await
                .unwrap()
                .len(),
            copy_inbox.len(),
            "{case}"
        );
        for id in [&source.id, &copy] {
            assert_eq!(
                db::get_agent(&state.pool, id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                AgentStatus::Executing,
                "{case}"
            );
        }
        assert!(
            events.try_recv().is_err(),
            "{case}: no stop, status, or history events"
        );
    }
}
