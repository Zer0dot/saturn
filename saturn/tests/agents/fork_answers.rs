//! A fork answers with its ordinary output: the executor hands its turn text
//! to `callback_answer`, which closes the ask and reaps the fork. These cover
//! that delivery contract per asker kind — no LLM needed.

use saturn::callback_answer::{
    answer_callback, settle_fork_ask, AnswerCtx, AnswerError, Delivered,
};
use saturn::config::WorkspaceConfig;
use saturn::db::{self, AgentStatus, CallbackStatus, MessageSender, MessageType};
use saturn::events::SystemEvent;
use saturn::skills::sync_wait;
use sqlx::SqlitePool;
use tokio::sync::broadcast;

use crate::common::{
    agent_row, ask_callback, callback_row, create_test_agent, drain, fork, test_pool,
};

/// Owns what an `AnswerCtx` borrows.
struct Rig {
    pool: SqlitePool,
    events: broadcast::Sender<SystemEvent>,
    workspace: WorkspaceConfig,
    interrupts: saturn::InterruptMap,
    parked: sync_wait::SyncParked,
}

impl Rig {
    async fn new() -> Self {
        Self {
            pool: test_pool().await,
            events: broadcast::channel(64).0,
            workspace: WorkspaceConfig::default(),
            interrupts: Default::default(),
            parked: sync_wait::new_parked(),
        }
    }

    fn ctx(&self) -> AnswerCtx<'_> {
        AnswerCtx {
            pool: &self.pool,
            events: &self.events,
            workspace: &self.workspace,
            interrupt_map: &self.interrupts,
            sync_parked: &self.parked,
        }
    }

    /// A fork of a source agent and the pending ask from `asker` it owes,
    /// pinned as its spawn callback.
    async fn seed_fork(&self, asker: &MessageSender) -> (db::Agent, db::Callback) {
        let pool = &self.pool;
        let source = create_test_agent(pool, "Archivist", None).await;
        let fork = fork(pool, &source.title, &source, None).await;
        let callback = ask_callback(pool, asker, Some(&fork.id), 60, "where are the tapes?").await;
        db::set_agent_spawn_callback_id(pool, &fork.id, &callback.id)
            .await
            .unwrap();
        // Re-read: the pin lands in the row, not the struct create returned.
        (agent_row(pool, &fork.id).await, callback)
    }

    async fn answer(
        &self,
        responder: &str,
        cb: &str,
        text: &str,
    ) -> Result<Delivered, AnswerError> {
        answer_callback(&self.ctx(), responder, cb, text, None, None).await
    }
}

#[tokio::test]
async fn an_agent_asker_receives_the_forks_output_and_the_fork_is_reaped() {
    let rig = Rig::new().await;
    let asker = create_test_agent(&rig.pool, "Curator", None).await;
    let (fork, callback) = rig.seed_fork(&MessageSender::Agent(asker.id.clone())).await;

    let delivered = rig
        .answer(&fork.id, &callback.id, "in the basement")
        .await
        .expect("answer must deliver");
    assert!(matches!(delivered, Delivered::Inbox { .. }));

    let inbox = db::get_agent_inbox(&rig.pool, &asker.id, false)
        .await
        .unwrap();
    let answer = inbox
        .iter()
        .find(|m| m.msg_type == MessageType::CallbackResponse)
        .expect("asker must receive the answer");
    assert_eq!(answer.payload, "in the basement");
    assert_eq!(answer.callback_id.as_deref(), Some(callback.id.as_str()));

    let resolved = callback_row(&rig.pool, &callback.id).await;
    assert_eq!(resolved.status, CallbackStatus::Fulfilled);
    assert_eq!(
        resolved.response_payload.as_deref(),
        Some("in the basement")
    );
    let reaped = agent_row(&rig.pool, &fork.id).await;
    assert_eq!(reaped.status, AgentStatus::Terminated);
}

#[tokio::test]
async fn a_user_asker_gets_the_answer_on_the_callback_row() {
    let rig = Rig::new().await;
    let mut rx = rig.events.subscribe();
    let (fork, callback) = rig.seed_fork(&MessageSender::User("u1".into())).await;
    let delivered = rig
        .answer(&fork.id, &callback.id, "the basement")
        .await
        .expect("answer must deliver");
    assert!(matches!(delivered, Delivered::User));

    // Users have no inbox — SSE plus response_payload is the whole delivery.
    let resolved = callback_row(&rig.pool, &callback.id).await;
    assert_eq!(resolved.response_payload.as_deref(), Some("the basement"));
    let responses: Vec<String> = drain(&mut rx)
        .into_iter()
        .filter_map(|event| match event {
            SystemEvent::UserCallbackFulfilled { response, .. } => Some(response),
            _ => None,
        })
        .collect();
    assert!(
        !responses.is_empty(),
        "the asking user must be told over SSE"
    );
    assert!(responses.iter().all(|r| r == "the basement"));
}

#[tokio::test]
async fn a_second_answer_for_the_same_ask_is_refused() {
    let rig = Rig::new().await;
    let (fork, callback) = rig.seed_fork(&MessageSender::System).await;
    rig.answer(&fork.id, &callback.id, "first")
        .await
        .expect("first answer delivers");

    let second = rig.answer(&fork.id, &callback.id, "second").await;
    assert!(matches!(second, Err(AnswerError::AlreadyResolved(_))));
    let resolved = callback_row(&rig.pool, &callback.id).await;
    assert_eq!(resolved.response_payload.as_deref(), Some("first"));
}

#[tokio::test]
async fn an_ask_belonging_to_another_agent_is_refused() {
    let rig = Rig::new().await;
    let (_fork, callback) = rig.seed_fork(&MessageSender::System).await;
    let stranger = create_test_agent(&rig.pool, "Stranger", None).await;
    let refused = rig.answer(&stranger.id, &callback.id, "not mine").await;
    assert!(matches!(refused, Err(AnswerError::NotResponsible)));
}

#[derive(Clone, Copy, PartialEq)]
enum Delegated {
    No,
    Pending,
    AnsweredUnread,
}

struct Settle {
    why: &'static str,
    agent_asker: bool,
    delegated: Delegated,
    output: Option<&'static str>,
    status: CallbackStatus,
    reaped: bool,
}

/// Every settle exit leaves the asker answered or told, never waiting on a
/// fork that cannot reply.
#[tokio::test]
async fn settle_fork_ask_fulfils_fails_or_defers() {
    use CallbackStatus::{Failed, Fulfilled, Pending};
    for case in [
        Settle {
            why: "turn output is the answer",
            agent_asker: true,
            delegated: Delegated::No,
            output: Some("in the basement"),
            status: Fulfilled,
            reaped: true,
        },
        // Tool-round cap or empty completion: fail, never hand over silence.
        Settle {
            why: "a turn with no answer fails the ask",
            agent_asker: false,
            delegated: Delegated::No,
            output: None,
            status: Failed,
            reaped: true,
        },
        Settle {
            why: "the ask stays open while the fork waits on its own",
            agent_asker: false,
            delegated: Delegated::Pending,
            output: Some("premature"),
            status: Pending,
            reaped: false,
        },
        // Deferring on it would wait forever: nothing re-pings a deferred fork.
        Settle {
            why: "an unread reply is this turn's input, not an outstanding wait",
            agent_asker: false,
            delegated: Delegated::AnsweredUnread,
            output: Some("in the basement"),
            status: Fulfilled,
            reaped: true,
        },
    ] {
        let why = case.why;
        let rig = Rig::new().await;
        let pool = &rig.pool;
        let asker = if case.agent_asker {
            let curator = create_test_agent(pool, "Curator", None).await;
            MessageSender::Agent(curator.id)
        } else {
            MessageSender::System
        };
        let (fork, cb) = rig.seed_fork(&asker).await;
        if case.delegated != Delegated::No {
            let helper = create_test_agent(pool, "Helper", None).await;
            let fork_sender = MessageSender::Agent(fork.id.clone());
            let help = ask_callback(pool, &fork_sender, Some(&helper.id), 60, "help me").await;
            if case.delegated == Delegated::AnsweredUnread {
                db::fulfill_callback(pool, &help.id).await.unwrap();
                db::create_message(
                    pool,
                    db::NewMessage {
                        msg_type: MessageType::CallbackResponse,
                        callback_id: Some(&help.id),
                        ..db::NewMessage::new(
                            &MessageSender::Agent(helper.id.clone()),
                            &fork.id,
                            "the tapes are in the basement",
                        )
                    },
                )
                .await
                .unwrap();
            }
        }

        settle_fork_ask(&rig.ctx(), &fork, case.output)
            .await
            .unwrap();

        let resolved = callback_row(pool, &cb.id).await;
        assert_eq!(resolved.status, case.status, "{why}");
        if case.status == Fulfilled {
            assert_eq!(resolved.response_payload.as_deref(), case.output, "{why}");
        }
        let fork_status = agent_row(pool, &fork.id).await.status;
        assert_eq!(fork_status == AgentStatus::Terminated, case.reaped, "{why}");
    }
}

/// Persistent agents own their callbacks; settling must not touch them.
#[tokio::test]
async fn a_persistent_agent_is_never_settled_this_way() {
    let rig = Rig::new().await;
    let asker = create_test_agent(&rig.pool, "Curator", None).await;
    let responder = create_test_agent(&rig.pool, "Responder", None).await;
    let asker = MessageSender::Agent(asker.id.clone());
    let cb = ask_callback(&rig.pool, &asker, Some(&responder.id), 60, "q").await;
    db::set_agent_spawn_callback_id(&rig.pool, &responder.id, &cb.id)
        .await
        .unwrap();
    let responder = agent_row(&rig.pool, &responder.id).await;

    settle_fork_ask(&rig.ctx(), &responder, Some("not mine to give"))
        .await
        .unwrap();

    assert_eq!(
        callback_row(&rig.pool, &cb.id).await.status,
        CallbackStatus::Pending
    );
}
