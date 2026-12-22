//! Synchronous `use_skill` mechanics: the blocking poll helper
//! (`block_for_skill_result`) and the boot-time orphan reaper query
//! (`db::pending_skill_fork_ids`).

use crate::common::{ask_callback, create_test_agent, create_test_callback, fork, test_pool};
use saturn::db::{self, Agent, MessageSender};
use saturn::skills::sync_wait::{block_for_skill_result, SkillBlockOutcome};
use sqlx::SqlitePool;
use std::time::Duration;

#[derive(Clone, Copy)]
enum Resolve {
    Fulfil,
    Fail,
    Never,
}

#[tokio::test]
async fn block_returns_the_callback_outcome_or_times_out() {
    type Expect = fn(&SkillBlockOutcome) -> bool;
    let cases: [(Resolve, Duration, Expect, &str); 3] = [
        (
            Resolve::Fulfil,
            Duration::from_secs(5),
            |outcome| matches!(outcome, SkillBlockOutcome::Fulfilled(Some(p)) if p == "the answer"),
            "a fulfilled callback must surface its payload",
        ),
        (
            Resolve::Fail,
            Duration::from_secs(5),
            |outcome| matches!(outcome, SkillBlockOutcome::Failed),
            "a failed callback must surface as Failed",
        ),
        (
            Resolve::Never,
            Duration::from_millis(120),
            |outcome| matches!(outcome, SkillBlockOutcome::TimedOut),
            "a never-resolved callback must time out",
        ),
    ];
    for (resolve, backstop, expected, why) in cases {
        let pool = test_pool().await;
        let asker = create_test_agent(&pool, "asker", None).await;
        let fork = create_test_agent(&pool, "skill-fork", None).await;
        let cb = create_test_callback(&pool, &asker.id, Some(&fork.id), 60).await;
        let (resolver, id) = (pool.clone(), cb.id.clone());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            match resolve {
                Resolve::Fulfil => {
                    db::set_callback_response_payload(&resolver, &id, "the answer")
                        .await
                        .unwrap();
                    db::fulfill_callback(&resolver, &id).await.unwrap();
                }
                Resolve::Fail => {
                    db::fail_callback(&resolver, &id, "message_deleted")
                        .await
                        .unwrap();
                }
                Resolve::Never => {}
            }
        });

        let poll = Duration::from_millis(15);
        let outcome = block_for_skill_result(&pool, &cb.id, backstop, poll).await;
        assert!(expected(&outcome), "{why}, got {outcome:?}");
    }
}

/// A pinned skill fork of `host`, as `spawn_skill_fork` builds it: an
/// isolated ephemeral child whose callback asks `skill:<name>`. Returns the
/// fork id and callback id.
async fn make_skill_fork(pool: &SqlitePool, host: &Agent, name: &str) -> (String, String) {
    let child = fork(pool, &format!("{name} (skill)"), host, None).await;
    let asker = MessageSender::Agent(host.id.clone());
    let question = format!("skill:{name}");
    let cb = ask_callback(pool, &asker, Some(&child.id), 60, &question).await;
    db::set_agent_spawn_callback_id(pool, &child.id, &cb.id)
        .await
        .unwrap();
    (child.id, cb.id)
}

#[tokio::test]
async fn pending_skill_fork_ids_returns_only_pending_skill_forks() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let (skill_fork_id, _) = make_skill_fork(&pool, &asker, "summarize").await;
    // A pinned fork whose callback is fulfilled is no longer pending.
    let (_, done_cb) = make_skill_fork(&pool, &asker, "done").await;
    db::fulfill_callback(&pool, &done_cb).await.unwrap();
    // A non-ephemeral target whose question merely starts "skill:" is no fork.
    let plain = create_test_agent(&pool, "plain-target", None).await;
    let sender = MessageSender::Agent(asker.id.clone());
    let question = "skill: which one should I learn next?";
    ask_callback(&pool, &sender, Some(&plain.id), 60, question).await;
    create_test_callback(&pool, &asker.id, Some(&plain.id), 60).await;

    let ids = db::pending_skill_fork_ids(&pool).await.unwrap();
    assert_eq!(
        ids,
        vec![skill_fork_id],
        "only the pending, pinned, ephemeral skill fork should be reaped"
    );
}
