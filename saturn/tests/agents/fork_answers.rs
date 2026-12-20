//! A fork answers with its ordinary output: the executor hands its turn text
//! to `callback_answer`, which closes the ask and reaps the fork. These cover
//! that delivery contract per asker kind — no LLM needed.

use saturn::callback_answer::{
    answer_callback, settle_fork_ask, AnswerCtx, AnswerError, Delivered,
};
use saturn::db::{self, AgentStatus, CallbackStatus, MessageSender, MessageType};
use saturn::skills::sync_wait;
use tokio::sync::broadcast;

/// Source agent, a fork of it, and the pending ask the fork owes.
async fn seed_fork(
    pool: &sqlx::SqlitePool,
    asker: &MessageSender,
) -> (db::Agent, db::Agent, db::Callback) {
    let source = crate::common::create_test_agent(pool, "Archivist", None).await;
    let fork = db::create_ephemeral_agent(
        pool,
        &source.title,
        None,
        None,
        None,
        None,
        None,
        None,
        &source.id,
        None,
    )
    .await
    .unwrap();
    let callback = db::create_callback(
        pool,
        db::NewCallback {
            question: Some("where are the tapes?"),
            ..db::NewCallback::new(asker, Some(&fork.id), 60)
        },
    )
    .await
    .unwrap();
    db::set_agent_spawn_callback_id(pool, &fork.id, &callback.id)
        .await
        .unwrap();
    // Re-read: the pin lands in the row, not the struct create returned.
    let fork = db::get_agent(pool, &fork.id).await.unwrap().unwrap();
    (source, fork, callback)
}

fn answer_ctx<'a>(
    pool: &'a sqlx::SqlitePool,
    events: &'a broadcast::Sender<saturn::events::SystemEvent>,
    workspace: &'a saturn::config::WorkspaceConfig,
    interrupt_map: &'a saturn::InterruptMap,
    parked: &'a sync_wait::SyncParked,
) -> AnswerCtx<'a> {
    AnswerCtx {
        pool,
        events,
        workspace,
        interrupt_map,
        sync_parked: parked,
    }
}

#[tokio::test]
async fn an_agent_asker_receives_the_forks_output_and_the_fork_is_reaped() {
    let pool = crate::common::test_pool().await;
    let (events, _rx) = broadcast::channel(64);
    let workspace = saturn::config::WorkspaceConfig::default();
    let interrupt_map: saturn::InterruptMap = Default::default();
    let parked = sync_wait::new_parked();

    let asker = crate::common::create_test_agent(&pool, "Curator", None).await;
    let (_source, fork, callback) = seed_fork(&pool, &MessageSender::Agent(asker.id.clone())).await;

    let ctx = answer_ctx(&pool, &events, &workspace, &interrupt_map, &parked);
    let delivered = answer_callback(&ctx, &fork.id, &callback.id, "in the basement", None, None)
        .await
        .expect("answer must deliver");
    assert!(matches!(delivered, Delivered::Inbox { .. }));

    // The asker gets it as an ordinary callback response in their inbox.
    let inbox = db::get_agent_inbox(&pool, &asker.id, false).await.unwrap();
    let answer = inbox
        .iter()
        .find(|m| m.msg_type == MessageType::CallbackResponse)
        .expect("asker must receive the answer");
    assert_eq!(answer.payload, "in the basement");
    assert_eq!(answer.callback_id.as_deref(), Some(callback.id.as_str()));

    let resolved = db::get_callback(&pool, &callback.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resolved.status, CallbackStatus::Fulfilled);
    assert_eq!(
        resolved.response_payload.as_deref(),
        Some("in the basement")
    );

    // Answering is what ends a fork's life.
    let reaped = db::get_agent(&pool, &fork.id).await.unwrap().unwrap();
    assert_eq!(reaped.status, AgentStatus::Terminated);
}

#[tokio::test]
async fn a_user_asker_gets_the_answer_on_the_callback_row() {
    let pool = crate::common::test_pool().await;
    let (events, mut rx) = broadcast::channel(64);
    let workspace = saturn::config::WorkspaceConfig::default();
    let interrupt_map: saturn::InterruptMap = Default::default();
    let parked = sync_wait::new_parked();

    let (_source, fork, callback) = seed_fork(&pool, &MessageSender::User("u1".into())).await;
    let ctx = answer_ctx(&pool, &events, &workspace, &interrupt_map, &parked);
    let delivered = answer_callback(&ctx, &fork.id, &callback.id, "the basement", None, None)
        .await
        .expect("answer must deliver");
    assert!(matches!(delivered, Delivered::User));

    // Users have no inbox — SSE plus response_payload is the whole delivery.
    let resolved = db::get_callback(&pool, &callback.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resolved.response_payload.as_deref(), Some("the basement"));

    let mut saw_user_event = false;
    while let Ok(event) = rx.try_recv() {
        if let saturn::events::SystemEvent::UserCallbackFulfilled { response, .. } = event {
            assert_eq!(response, "the basement");
            saw_user_event = true;
        }
    }
    assert!(saw_user_event, "the asking user must be told over SSE");
}

#[tokio::test]
async fn a_second_answer_for_the_same_ask_is_refused() {
    let pool = crate::common::test_pool().await;
    let (events, _rx) = broadcast::channel(64);
    let workspace = saturn::config::WorkspaceConfig::default();
    let interrupt_map: saturn::InterruptMap = Default::default();
    let parked = sync_wait::new_parked();

    let (_source, fork, callback) = seed_fork(&pool, &MessageSender::System).await;
    let ctx = answer_ctx(&pool, &events, &workspace, &interrupt_map, &parked);
    answer_callback(&ctx, &fork.id, &callback.id, "first", None, None)
        .await
        .expect("first answer delivers");

    // A re-dispatched turn must not overwrite an answer already sent.
    let second = answer_callback(&ctx, &fork.id, &callback.id, "second", None, None).await;
    assert!(matches!(second, Err(AnswerError::AlreadyResolved(_))));
    let resolved = db::get_callback(&pool, &callback.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resolved.response_payload.as_deref(), Some("first"));
}

#[tokio::test]
async fn an_ask_belonging_to_another_agent_is_refused() {
    let pool = crate::common::test_pool().await;
    let (events, _rx) = broadcast::channel(64);
    let workspace = saturn::config::WorkspaceConfig::default();
    let interrupt_map: saturn::InterruptMap = Default::default();
    let parked = sync_wait::new_parked();

    let (_source, _fork, callback) = seed_fork(&pool, &MessageSender::System).await;
    let stranger = crate::common::create_test_agent(&pool, "Stranger", None).await;

    let ctx = answer_ctx(&pool, &events, &workspace, &interrupt_map, &parked);
    let refused = answer_callback(&ctx, &stranger.id, &callback.id, "not mine", None, None).await;
    assert!(matches!(refused, Err(AnswerError::NotResponsible)));
}

/// The settle step is what closes an ask now, so every exit has to leave the
/// asker either answered or told — never waiting on a fork that can't reply.
mod settle {
    use super::*;

    async fn fixture() -> (
        sqlx::SqlitePool,
        broadcast::Sender<saturn::events::SystemEvent>,
        saturn::config::WorkspaceConfig,
        saturn::InterruptMap,
        sync_wait::SyncParked,
    ) {
        (
            crate::common::test_pool().await,
            broadcast::channel(64).0,
            saturn::config::WorkspaceConfig::default(),
            Default::default(),
            sync_wait::new_parked(),
        )
    }

    #[tokio::test]
    async fn a_turns_output_settles_the_ask() {
        let (pool, events, ws, im, parked) = fixture().await;
        let asker = crate::common::create_test_agent(&pool, "Curator", None).await;
        let (_s, fork, cb) = seed_fork(&pool, &MessageSender::Agent(asker.id.clone())).await;
        let ctx = answer_ctx(&pool, &events, &ws, &im, &parked);

        settle_fork_ask(&ctx, &fork, Some("in the basement"))
            .await
            .unwrap();

        let resolved = db::get_callback(&pool, &cb.id).await.unwrap().unwrap();
        assert_eq!(resolved.status, CallbackStatus::Fulfilled);
        assert_eq!(
            resolved.response_payload.as_deref(),
            Some("in the basement")
        );
    }

    /// A turn that produced nothing (tool-round cap, empty completion) must
    /// fail the ask, not hand the asker silence or executor prose.
    #[tokio::test]
    async fn a_turn_with_no_answer_fails_the_ask_and_reaps_the_fork() {
        let (pool, events, ws, im, parked) = fixture().await;
        let (_s, fork, cb) = seed_fork(&pool, &MessageSender::System).await;
        let ctx = answer_ctx(&pool, &events, &ws, &im, &parked);

        settle_fork_ask(&ctx, &fork, None).await.unwrap();

        let resolved = db::get_callback(&pool, &cb.id).await.unwrap().unwrap();
        assert_eq!(resolved.status, CallbackStatus::Failed);
        let reaped = db::get_agent(&pool, &fork.id).await.unwrap().unwrap();
        assert_eq!(reaped.status, AgentStatus::Terminated);
    }

    /// A fork waiting on help it delegated answers on a later turn.
    #[tokio::test]
    async fn a_fork_awaiting_delegated_work_defers() {
        let (pool, events, ws, im, parked) = fixture().await;
        let helper = crate::common::create_test_agent(&pool, "Helper", None).await;
        let (_s, fork, cb) = seed_fork(&pool, &MessageSender::System).await;
        db::create_callback(
            &pool,
            db::NewCallback {
                question: Some("help me"),
                ..db::NewCallback::new(&MessageSender::Agent(fork.id.clone()), Some(&helper.id), 60)
            },
        )
        .await
        .unwrap();
        let ctx = answer_ctx(&pool, &events, &ws, &im, &parked);

        settle_fork_ask(&ctx, &fork, Some("premature"))
            .await
            .unwrap();

        let resolved = db::get_callback(&pool, &cb.id).await.unwrap().unwrap();
        assert_eq!(
            resolved.status,
            CallbackStatus::Pending,
            "the ask stays open while the fork waits on its own"
        );
    }

    /// Regression: the deferral must not count a reply already answered and
    /// sitting unread — that is this very turn's input. Counting it deferred
    /// the answer forever, and nothing pings a fork to try again.
    #[tokio::test]
    async fn an_answered_but_unread_reply_does_not_defer() {
        let (pool, events, ws, im, parked) = fixture().await;
        let helper = crate::common::create_test_agent(&pool, "Helper", None).await;
        let (_s, fork, cb) = seed_fork(&pool, &MessageSender::System).await;
        let delegated = db::create_callback(
            &pool,
            db::NewCallback {
                question: Some("help me"),
                ..db::NewCallback::new(&MessageSender::Agent(fork.id.clone()), Some(&helper.id), 60)
            },
        )
        .await
        .unwrap();
        // Helper answered; the reply is queued in the fork's inbox, unread.
        db::fulfill_callback(&pool, &delegated.id).await.unwrap();
        db::create_message(
            &pool,
            db::NewMessage {
                msg_type: MessageType::CallbackResponse,
                callback_id: Some(&delegated.id),
                ..db::NewMessage::new(
                    &MessageSender::Agent(helper.id.clone()),
                    &fork.id,
                    "the tapes are in the basement",
                )
            },
        )
        .await
        .unwrap();
        let ctx = answer_ctx(&pool, &events, &ws, &im, &parked);

        settle_fork_ask(&ctx, &fork, Some("in the basement"))
            .await
            .unwrap();

        let resolved = db::get_callback(&pool, &cb.id).await.unwrap().unwrap();
        assert_eq!(
            resolved.status,
            CallbackStatus::Fulfilled,
            "an unread reply is this turn's input, not an outstanding wait"
        );
    }

    /// Persistent agents own their callbacks; settling must not touch them.
    #[tokio::test]
    async fn a_persistent_agent_is_never_settled_this_way() {
        let (pool, events, ws, im, parked) = fixture().await;
        let asker = crate::common::create_test_agent(&pool, "Curator", None).await;
        let responder = crate::common::create_test_agent(&pool, "Responder", None).await;
        let cb = db::create_callback(
            &pool,
            db::NewCallback {
                question: Some("q"),
                ..db::NewCallback::new(
                    &MessageSender::Agent(asker.id.clone()),
                    Some(&responder.id),
                    60,
                )
            },
        )
        .await
        .unwrap();
        db::set_agent_spawn_callback_id(&pool, &responder.id, &cb.id)
            .await
            .unwrap();
        let responder = db::get_agent(&pool, &responder.id).await.unwrap().unwrap();
        let ctx = answer_ctx(&pool, &events, &ws, &im, &parked);

        settle_fork_ask(&ctx, &responder, Some("not mine to give"))
            .await
            .unwrap();

        let resolved = db::get_callback(&pool, &cb.id).await.unwrap().unwrap();
        assert_eq!(resolved.status, CallbackStatus::Pending);
    }
}
