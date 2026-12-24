//! Turns the event bus into wake-ups. Writers emit after they commit, so a
//! scan started by an event already sees the work that event announces.

use crate::db::AgentStatus;
use crate::events::SystemEvent;
use crate::skills::sync_wait;
use tokio::sync::broadcast::{error::RecvError, Receiver};
use tokio::sync::Notify;

/// Pokes `work`, and blocked `use_skill` callers, for as long as the bus lives.
pub(super) async fn forward(mut events: Receiver<SystemEvent>, work: &Notify) {
    loop {
        match events.recv().await {
            Ok(event) => {
                if let SystemEvent::CallbackFulfilled { id, .. }
                | SystemEvent::CallbackFailed { id, .. } = &event
                {
                    sync_wait::wake(Some(id));
                }
                if may_add_work(&event) {
                    work.notify_one();
                }
            }
            Err(RecvError::Lagged(_)) => {
                sync_wait::wake(None);
                work.notify_one();
            }
            Err(RecvError::Closed) => return,
        }
    }
}

/// Whether `event` can make an agent dispatchable or free a dispatch slot.
fn may_add_work(event: &SystemEvent) -> bool {
    match event {
        SystemEvent::AgentStatusChanged { status, .. } => {
            status != AgentStatus::Executing.as_str()
                && status != AgentStatus::Reconnecting.as_str()
        }
        SystemEvent::MessageSent { .. }
        // These two also announce inbox notices that emit no `MessageSent`.
        | SystemEvent::CallbackFailed { .. }
        | SystemEvent::IntegrationUpdated { .. }
        | SystemEvent::AgentWorkstreamEntered { .. }
        | SystemEvent::AgentWorkstreamExited { .. }
        | SystemEvent::SettingsDispatcherCapUpdated { .. }
        | SystemEvent::DispatcherResumed {} => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::callback_answer::{answer_callback, AnswerCtx};
    use crate::db::{create_callback, MessageSender, NewCallback};
    use crate::events::{EventBus, IntegrationActor};
    use crate::skills::sync_wait::{block_for_skill_result, ParkGuard, SkillBlockOutcome};
    use crate::test_support::agent;
    use crate::tools::test_rig::Rig;
    use futures::FutureExt;
    use std::time::Duration;

    const PAUSED: SystemEvent = SystemEvent::DispatcherPaused { paused_since: 0 };

    /// Runs `forward` over `events` sent to a bus that holds only the last.
    async fn pokes(events: Vec<SystemEvent>) -> bool {
        let (bus, seen) = EventBus::channel(1);
        for event in events {
            bus.emit(event);
        }
        drop(bus);
        let work = Notify::new();
        forward(seen, &work).await;
        work.notified().now_or_never().is_some()
    }

    #[tokio::test]
    async fn only_events_that_may_add_work_poke_the_dispatcher() {
        let status = |status| SystemEvent::status_changed("a", status);
        let (id, workstream) = (|| "a".to_string(), || "w".to_string());
        for (event, expected) in [
            (status(AgentStatus::Idle), true),
            (status(AgentStatus::Errored), true),
            (status(AgentStatus::Terminated), true),
            (status(AgentStatus::Executing), false),
            (status(AgentStatus::Reconnecting), false),
            (
                SystemEvent::AgentWorkstreamEntered {
                    id: id(),
                    workstream: workstream(),
                },
                true,
            ),
            (
                SystemEvent::AgentWorkstreamExited {
                    id: id(),
                    workstream: workstream(),
                },
                true,
            ),
            (
                SystemEvent::integration_updated(
                    "i",
                    "a",
                    "watcher",
                    ["status"],
                    IntegrationActor::System,
                ),
                true,
            ),
            (
                SystemEvent::MessageSent {
                    id: "m".into(),
                    sender: MessageSender::System,
                    to: id(),
                    msg_type: "standard".into(),
                    urgency: "normal".into(),
                    payload: "go".into(),
                    created_at: 0,
                    workstream: None,
                    attachments: Vec::new(),
                },
                true,
            ),
            (
                SystemEvent::CallbackFailed {
                    id: "c".into(),
                    reason: "message_deleted".into(),
                },
                true,
            ),
            (
                SystemEvent::SettingsDispatcherCapUpdated {
                    value: 2,
                    set_by_user_id: "u".into(),
                },
                true,
            ),
            (SystemEvent::DispatcherResumed {}, true),
            (PAUSED, false),
        ] {
            let name = format!("{event:?}");
            assert_eq!(pokes(vec![event]).await, expected, "{name}");
        }
        assert!(pokes(vec![PAUSED; 2]).await, "a lagged bus");
        let chunk = SystemEvent::AgentStreamChunk {
            agent_id: id(),
            content: "token".into(),
        };
        assert!(!pokes(vec![chunk; 2]).await, "tokens lag no in-process bus");
    }

    /// The answer's own event was among those the bus dropped.
    #[tokio::test]
    async fn a_lagged_bus_makes_blocked_callers_look_again() {
        let pool = crate::test_support::pool().await;
        let caller = MessageSender::Agent(agent(&pool, "caller").await.id);
        let fork = agent(&pool, "fork").await.id;
        let ask = create_callback(&pool, NewCallback::new(&caller, Some(&fork), 30));
        let id = ask.await.unwrap().id;
        let minute = Duration::from_secs(60);
        let wait = block_for_skill_result(&pool, &id, minute, minute);
        let resolve = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            crate::db::fulfill_callback(&pool, &id).await.unwrap();
            pokes(vec![PAUSED; 2]).await;
        };
        let both = async { tokio::join!(wait, resolve).0 };
        let outcome = tokio::time::timeout(Duration::from_secs(15), both).await;
        let outcome = outcome.expect("nothing woke the caller");
        assert!(
            matches!(outcome, SkillBlockOutcome::Fulfilled(_)),
            "{outcome:?}"
        );
    }

    /// Re-reading the callback takes ten minutes, so only a wake-up is prompt.
    #[tokio::test]
    async fn an_answer_or_a_dead_fork_ends_a_blocked_skill_wait() {
        let rig = Rig::empty().await;
        let caller = MessageSender::Agent(agent(&rig.pool, "caller").await.id);
        let bus = rig.events.subscribe();
        tokio::spawn(async move { forward(bus, &Notify::new()).await });
        for answered in [true, false] {
            let fork = agent(&rig.pool, &format!("fork {answered}")).await.id;
            let ask = create_callback(&rig.pool, NewCallback::new(&caller, Some(&fork), 30));
            let id = ask.await.unwrap().id;
            let ctx = rig.ctx(&fork);
            let _parked = ParkGuard::new(ctx.sync_parked.clone(), id.clone());
            let minute = Duration::from_secs(60);
            let wait = block_for_skill_result(ctx.pool, &id, minute, minute);
            let resolve = async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let actx = AnswerCtx {
                    pool: ctx.pool,
                    events: ctx.events,
                    workspace: ctx.workspace,
                    interrupt_map: ctx.interrupt_map,
                    sync_parked: ctx.sync_parked,
                };
                if answered {
                    let sent = answer_callback(&actx, &fork, &id, "tidy", None, None);
                    sent.await.unwrap();
                } else {
                    let (events, map) = (ctx.events, ctx.interrupt_map);
                    let ended = crate::lifecycle::terminate(
                        ctx.pool,
                        events,
                        ctx.workspace,
                        map,
                        &fork,
                        "test",
                    );
                    ended.await.unwrap();
                }
            };
            let both = async { tokio::join!(wait, resolve).0 };
            let outcome = tokio::time::timeout(Duration::from_secs(15), both).await;
            match outcome.expect("nothing woke the caller") {
                SkillBlockOutcome::Fulfilled(Some(text)) if answered => assert_eq!(text, "tidy"),
                SkillBlockOutcome::Failed if !answered => {}
                other => panic!("answered {answered}: {other:?}"),
            }
        }
    }
}
