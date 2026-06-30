//! Tests for synchronous `use_skill` support: the blocking poll helper
//! (`skills::sync_wait::block_for_skill_result`) and the boot-time orphan
//! reaper query (`db::pending_skill_fork_ids`). The full tool path (parking,
//! inbox suppression) is exercised through the executor at runtime; these lock
//! the DB-observable mechanics the tool relies on.

use saturn::db::{self, MessageSender};
use saturn::skills::sync_wait::{block_for_skill_result, SkillBlockOutcome};
use std::time::Duration;

use crate::common::{create_test_agent, create_test_callback, test_pool};

#[tokio::test]
async fn block_returns_payload_when_callback_is_fulfilled() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let fork = create_test_agent(&pool, "skill-fork", None).await;
    let cb = create_test_callback(&pool, &asker.id, Some(&fork.id), 60).await;

    // Resolve the callback shortly after we start blocking.
    let pool2 = pool.clone();
    let cb_id = cb.id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        db::set_callback_response_payload(&pool2, &cb_id, "the answer")
            .await
            .unwrap();
        db::fulfill_callback(&pool2, &cb_id).await.unwrap();
    });

    let outcome = block_for_skill_result(
        &pool,
        &cb.id,
        Duration::from_secs(5),
        Duration::from_millis(15),
    )
    .await;

    match outcome {
        SkillBlockOutcome::Fulfilled(Some(p)) => assert_eq!(p, "the answer"),
        other => panic!("expected Fulfilled(\"the answer\"), got {:?}", other),
    }
}

#[tokio::test]
async fn block_returns_failed_when_callback_fails() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let fork = create_test_agent(&pool, "skill-fork", None).await;
    let cb = create_test_callback(&pool, &asker.id, Some(&fork.id), 60).await;

    let pool2 = pool.clone();
    let cb_id = cb.id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        db::fail_callback(&pool2, &cb_id, "message_deleted")
            .await
            .unwrap();
    });

    let outcome = block_for_skill_result(
        &pool,
        &cb.id,
        Duration::from_secs(5),
        Duration::from_millis(15),
    )
    .await;

    assert!(
        matches!(outcome, SkillBlockOutcome::Failed),
        "a failed callback must surface as Failed, got {:?}",
        outcome
    );
}

#[tokio::test]
async fn block_times_out_when_callback_stays_pending() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let fork = create_test_agent(&pool, "skill-fork", None).await;
    let cb = create_test_callback(&pool, &asker.id, Some(&fork.id), 60).await;

    // Never resolve it; the backstop must fire.
    let outcome = block_for_skill_result(
        &pool,
        &cb.id,
        Duration::from_millis(120),
        Duration::from_millis(15),
    )
    .await;

    assert!(
        matches!(outcome, SkillBlockOutcome::TimedOut),
        "a never-resolved callback must time out, got {:?}",
        outcome
    );
}

// Helper: a real ephemeral skill fork (ephemeral_parent_id set) pinned to a
// pending callback carrying the `skill:<name>` marker in `question`, exactly as
// skills::run::spawn_skill_fork builds it. Returns (fork_id, callback_id).
async fn make_skill_fork(
    pool: &saturn::db::SqlitePool,
    asker_id: &str,
    name: &str,
) -> (String, String) {
    let fork = db::create_ephemeral_agent(
        pool,
        &format!("{} (skill)", name),
        None,
        None,
        None,
        None,
        None,
        None,
        asker_id, // ephemeral_parent_id (host)
        None,     // isolated: no inherited snapshot
    )
    .await
    .unwrap();
    let cb = db::create_callback(
        pool,
        &MessageSender::Agent(asker_id.to_string()),
        Some(&fork.id),
        60,
        None,
        Some(&format!("skill:{}", name)),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    db::set_agent_spawn_callback_id(pool, &fork.id, &cb.id)
        .await
        .unwrap();
    (fork.id, cb.id)
}

#[tokio::test]
async fn pending_skill_fork_ids_returns_only_pending_skill_forks() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;

    // (1) A real pending skill fork → should be reaped.
    let (skill_fork_id, _) = make_skill_fork(&pool, &asker.id, "summarize").await;

    // (2) A pinned skill fork whose callback is already fulfilled → not pending,
    // must NOT reap.
    let (_, done_cb) = make_skill_fork(&pool, &asker.id, "done").await;
    db::fulfill_callback(&pool, &done_cb).await.unwrap();

    // (3) Structural exclusion: a NON-ephemeral agent with a pending callback
    // whose user-supplied question merely starts "skill:" must NOT be reaped —
    // it is not a pinned ephemeral fork. This is the MED the audit caught.
    let plain = create_test_agent(&pool, "plain-target", None).await;
    db::create_callback(
        &pool,
        &MessageSender::Agent(asker.id.clone()),
        Some(&plain.id),
        60,
        None,
        Some("skill: which one should I learn next?"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    // (4) A plain (non-skill) pending callback → must NOT reap.
    create_test_callback(&pool, &asker.id, Some(&plain.id), 60).await;

    let ids = db::pending_skill_fork_ids(&pool).await.unwrap();
    assert_eq!(
        ids,
        vec![skill_fork_id],
        "only the pending, pinned, ephemeral skill fork should be reaped"
    );
}
