use axum::http::{Method, StatusCode};
use axum::Router;
use genai::chat::{ChatMessage, ChatRole};
use saturn::api::AppState;
use saturn::db::{self, AgentStatus, MessageSender, MessageType};
use saturn::events::SystemEvent;
use saturn::interrupt::InterruptCause;
use serde_json::json;
use sqlx::SqlitePool;
use tokio::sync::watch;

use crate::common::{
    agent_row, create_test_agent, create_test_message, drain, exec, say, test_app, test_app_authed,
    test_app_with_config_and_state, test_app_with_events, test_config, test_pool, Api, Reply, Tap,
};
use crate::support::{history, inbox_len, set_status, watch_agent};

/// A fresh app logged in as `Editor`, plus that user's id.
async fn editor() -> (AppState, Api, String) {
    let (app, state) = test_app_with_config_and_state(test_config()).await;
    let (api, user) = login_editor(&app, &state.pool).await;
    (state, api, user)
}

async fn login_editor(app: &Router, pool: &SqlitePool) -> (Api, String) {
    let api = Api::login(app, "Editor").await;
    let user = db::get_user_by_name(pool, "Editor").await.unwrap().unwrap();
    (api, user.id)
}

async fn rewind(api: &Api, agent: &str, message: &str) -> Reply {
    let uri = format!("/api/v1/agents/{agent}/history/{message}/rewind");
    api.call(Method::POST, &uri, None).await
}

async fn seed(
    pool: &SqlitePool,
    agent: &str,
    sender: &str,
    role: ChatRole,
    kind: MessageType,
) -> db::Message {
    let message = db::create_message(
        pool,
        db::NewMessage {
            msg_type: kind,
            ..db::NewMessage::new(&MessageSender::User(sender.into()), agent, "editable text")
        },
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

async fn seed_own(pool: &SqlitePool, agent: &str, user: &str) -> db::Message {
    seed(pool, agent, user, ChatRole::User, MessageType::Standard).await
}

/// Marks `agent` executing with a registered interrupt watch.
async fn executing(state: &AppState, agent: &str) -> watch::Receiver<Option<InterruptCause>> {
    set_status(&state.pool, agent, AgentStatus::Executing).await;
    watch_agent(&state.interrupt_map, agent)
}

async fn duplicate_for_edit(api: &Api, source: &str, up_to_seq: Option<i64>) -> String {
    let uri = format!("/api/v1/agents/{source}/duplicate");
    let body = json!({"title":"Copied editing", "up_to_seq":up_to_seq});
    let copy = api.post(&uri, body).await.is(StatusCode::CREATED);
    copy["id"].as_str().unwrap().into()
}

#[tokio::test]
async fn owned_rewind_uses_message_identity_and_preserves_other_agent() {
    let (app, pool, events) = test_app_with_events().await;
    let (api, user) = login_editor(&app, &pool).await;
    let agent = create_test_agent(&pool, "Editing", None).await;
    let other = create_test_agent(&pool, "Bystander", None).await;
    say(&pool, &agent.id, ChatRole::Assistant, "earlier").await;
    let message = seed_own(&pool, &agent.id, &user).await;
    say(&pool, &agent.id, ChatRole::Assistant, "later").await;
    seed_own(&pool, &other.id, &user).await;
    let queued = create_test_message(&pool, &agent.id, "queued").await;
    let bystander = history(&pool, &other.id).await;
    let mut rx = events.subscribe();

    let result = rewind(&api, &agent.id, &message.id).await.ok();
    assert_eq!(result["deleted"], 2);
    assert_eq!(result["inbox_cleared"], 1);
    let remaining = history(&pool, &agent.id).await;
    assert_eq!(remaining.len(), 1);
    assert!(remaining[0].to_string().contains("earlier"));
    assert_eq!(history(&pool, &other.id).await, bystander);
    assert!(db::get_message(&pool, &queued.id).await.unwrap().is_none());
    assert!(drain(&mut rx).iter().any(|event| matches!(event,
        SystemEvent::HistoryReverted { agent_id, deleted: 2, .. } if *agent_id == agent.id)));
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
        let (state, api, user) = editor().await;
        let pool = &state.pool;
        let agent = create_test_agent(pool, "Editing", None).await;
        let sender = if case == "nonowner" {
            "someone-else"
        } else {
            &user
        };
        let role = if case == "nonhuman" {
            ChatRole::Assistant
        } else {
            ChatRole::User
        };
        let kind = if case == "protected" {
            MessageType::CallbackResponse
        } else {
            MessageType::Standard
        };
        let message = seed(pool, &agent.id, sender, role, kind).await;
        if case == "forged-label" {
            let sql = "UPDATE agent_history SET from_label = 'user:someone-else:Person' \
                       WHERE message_id = ?";
            exec(pool, sql, &[&message.id]).await;
        }
        if case == "stale" {
            db::replace_history_with_summary(pool, &agent.id, &ChatMessage::assistant("summary"))
                .await
                .unwrap();
        }
        let target = if case == "other-target" {
            create_test_agent(pool, "Other", None).await.id
        } else {
            agent.id.clone()
        };
        create_test_message(pool, &target, "pending").await;
        let rx = executing(&state, &target).await;
        let before = history(pool, &target).await;
        let queued = inbox_len(pool, &target).await;
        let mut tap = Tap::new(&state.events, &[&target]);
        let anchor = if case == "missing" {
            "no-message"
        } else {
            &message.id
        };

        let status = rewind(&api, &target, anchor).await.status;
        assert_eq!(status, StatusCode::NOT_FOUND, "{case}");
        assert_eq!(history(pool, &target).await, before, "{case}");
        assert_eq!(inbox_len(pool, &target).await, queued, "{case}");
        assert_eq!(
            agent_row(pool, &target).await.status,
            AgentStatus::Executing,
            "{case}"
        );
        assert!(rx.borrow().is_none(), "{case}: no stop signal");
        assert!(tap.drain().is_empty(), "{case}: no mutation events");
    }
}

#[tokio::test]
async fn owned_rewind_revalidates_after_waiting_for_finalization_before_stopping() {
    let (state, api, user) = editor().await;
    let agent = create_test_agent(&state.pool, "Editing", None).await;
    let message = seed_own(&state.pool, &agent.id, &user).await;
    create_test_message(&state.pool, &agent.id, "pending").await;
    let rx = executing(&state, &agent.id).await;
    let guard = saturn::interrupt::lock_finalization(&state.interrupt_map, &agent.id).await;
    let (api2, agent_id, message_id) = (api.clone(), agent.id.clone(), message.id.clone());
    let mut pending = tokio::spawn(async move { rewind(&api2, &agent_id, &message_id).await });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(60), &mut pending)
            .await
            .is_err()
    );
    db::replace_history_with_summary(&state.pool, &agent.id, &ChatMessage::assistant("summary"))
        .await
        .unwrap();
    let before = history(&state.pool, &agent.id).await;
    let mut tap = Tap::new(&state.events, &[&agent.id]);
    drop(guard);

    pending.await.unwrap().is(StatusCode::CONFLICT);
    assert!(rx.borrow().is_none());
    assert!(tap.drain().is_empty());
    assert_eq!(history(&state.pool, &agent.id).await, before);
    assert_eq!(inbox_len(&state.pool, &agent.id).await, 1);
}

#[tokio::test]
async fn owned_rewind_transaction_rechecks_sender_and_row_uuid() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "Editing", None).await;
    let message = seed_own(&pool, &agent.id, "owner").await;
    let (anchor, _) = db::get_owned_history_anchor(&pool, &agent.id, &message.id, "owner")
        .await
        .unwrap()
        .unwrap();
    let sql = "UPDATE messages SET sender_id = 'not-owner' WHERE id = ?";
    exec(&pool, sql, &[&message.id]).await;
    let before = history(&pool, &agent.id).await;
    assert!(db::revert_owned_history_from_anchor(
        &pool,
        &Default::default(),
        &agent.id,
        &anchor,
        &message.id,
        "owner"
    )
    .await
    .unwrap()
    .is_none());
    assert_eq!(history(&pool, &agent.id).await, before);
}

#[tokio::test]
async fn owned_rewind_resolves_current_seq_after_compaction_keeps_anchor() {
    let (app, pool, cookie) = test_app_authed().await;
    let api = Api::new(&app, &cookie);
    let user = db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap();
    let agent = create_test_agent(&pool, "Editing", None).await;
    say(&pool, &agent.id, ChatRole::Assistant, "prefix").await;
    let message = seed_own(&pool, &agent.id, &user.id).await;
    let (anchor, old_seq) = db::get_owned_history_anchor(&pool, &agent.id, &message.id, &user.id)
        .await
        .unwrap()
        .unwrap();
    let summary = ChatMessage::assistant("summary");
    db::replace_history_prefix_with_summary(&pool, &agent.id, &summary, old_seq)
        .await
        .unwrap();
    let (current, new_seq) = db::get_owned_history_anchor(&pool, &agent.id, &message.id, &user.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(anchor, current);
    assert!(new_seq > old_seq);

    rewind(&api, &agent.id, &message.id).await.ok();
    let remaining = history(&pool, &agent.id).await;
    assert_eq!(remaining.len(), 1);
    assert!(remaining[0].to_string().contains("summary"));
}

#[tokio::test]
async fn owned_rewind_requires_authenticated_operator_ingress() {
    let (app, pool) = test_app().await;
    let agent = create_test_agent(&pool, "Editing", None).await;
    let message = seed_own(&pool, &agent.id, "owner").await;
    let before = history(&pool, &agent.id).await;
    rewind(&Api::anon(&app), &agent.id, &message.id)
        .await
        .is(StatusCode::UNAUTHORIZED);
    assert_eq!(history(&pool, &agent.id).await, before);
}

#[tokio::test]
async fn copied_own_standard_message_rewinds_only_copy_while_original_is_executing() {
    for from_snapshot in [false, true] {
        let (state, api, user) = editor().await;
        let pool = &state.pool;
        let source = create_test_agent(pool, "Original editing", None).await;
        say(pool, &source.id, ChatRole::Assistant, "preserved prefix").await;
        let message = seed_own(pool, &source.id, &user).await;
        let tail = say(pool, &source.id, ChatRole::Assistant, "copied tail").await;
        let copy = duplicate_for_edit(&api, &source.id, from_snapshot.then_some(tail.seq)).await;
        let original_pending = create_test_message(pool, &source.id, "original pending").await;
        create_test_message(pool, &copy, "copy pending").await;
        let original_history = history(pool, &source.id).await;
        let original_inbox = inbox_len(pool, &source.id).await;
        let source_rx = executing(&state, &source.id).await;
        let mut copy_rx = executing(&state, &copy).await;
        let (settle_pool, settle_copy) = (pool.clone(), copy.clone());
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

        let reply = rewind(&api, &copy, &message.id).await;
        assert_eq!(reply.status, StatusCode::OK, "snapshot={from_snapshot}");
        tokio::time::timeout(std::time::Duration::from_secs(2), settle)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply.body["inbox_cleared"], 1);
        let remaining = history(pool, &copy).await;
        assert_eq!(remaining.len(), 1);
        assert!(remaining[0].to_string().contains("preserved prefix"));
        assert_eq!(history(pool, &source.id).await, original_history);
        assert_eq!(inbox_len(pool, &source.id).await, original_inbox);
        assert!(db::get_message(pool, &original_pending.id)
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            agent_row(pool, &source.id).await.status,
            AgentStatus::Executing
        );
        assert!(
            source_rx.borrow().is_none(),
            "original must not receive any stop signal"
        );
        assert!(drain(&mut events).iter().all(|event| !matches!(event,
            SystemEvent::AgentStopped { id, .. } | SystemEvent::HistoryReverted { agent_id: id, .. }
                if *id == source.id)));
    }
}

#[tokio::test]
async fn copied_invalid_anchors_reject_before_touching_either_active_agent() {
    for case in ["nonowner", "callback", "stale", "ambiguous"] {
        let (state, api, user) = editor().await;
        let pool = &state.pool;
        let source = create_test_agent(pool, "Original editing", None).await;
        let sender = if case == "nonowner" {
            "not-editor"
        } else {
            &user
        };
        let kind = if case == "callback" {
            MessageType::CallbackResponse
        } else {
            MessageType::Standard
        };
        let message = seed(pool, &source.id, sender, ChatRole::User, kind).await;
        // A duplicate drops a trailing unpaired human prompt; complete the pair
        // so every negative case truly contains the copied anchor.
        say(pool, &source.id, ChatRole::Assistant, "copied answer").await;
        let copy = duplicate_for_edit(&api, &source.id, None).await;
        assert!(history(pool, &copy)
            .await
            .iter()
            .any(|row| row["message_id"] == message.id));
        if case == "stale" {
            db::replace_history_with_summary(pool, &copy, &ChatMessage::assistant("summary"))
                .await
                .unwrap();
        }
        if case == "ambiguous" {
            db::append_history_message(
                pool,
                &copy,
                &ChatMessage::user("duplicate identity"),
                Some(&message.id),
                Some(&format!("user:{user}:Editor")),
            )
            .await
            .unwrap();
        }
        let mut watches = Vec::new();
        for id in [&source.id, &copy] {
            create_test_message(pool, id, "retained pending").await;
            watches.push(executing(&state, id).await);
        }
        let original_history = history(pool, &source.id).await;
        let copy_history = history(pool, &copy).await;
        let original_inbox = inbox_len(pool, &source.id).await;
        let copy_inbox = inbox_len(pool, &copy).await;
        let mut tap = Tap::new(&state.events, &[&source.id, &copy]);

        let status = rewind(&api, &copy, &message.id).await.status;
        assert_eq!(status, StatusCode::NOT_FOUND, "{case}");
        assert!(
            watches[0].borrow().is_none(),
            "{case}: original not stopped"
        );
        assert!(watches[1].borrow().is_none(), "{case}: copy not stopped");
        assert_eq!(history(pool, &source.id).await, original_history, "{case}");
        assert_eq!(history(pool, &copy).await, copy_history, "{case}");
        assert_eq!(inbox_len(pool, &source.id).await, original_inbox, "{case}");
        assert_eq!(inbox_len(pool, &copy).await, copy_inbox, "{case}");
        for id in [&source.id, &copy] {
            assert_eq!(
                agent_row(pool, id).await.status,
                AgentStatus::Executing,
                "{case}"
            );
        }
        assert!(
            tap.drain().is_empty(),
            "{case}: no stop, status, or history events"
        );
    }
}
