//! `GET /agents/{id}/asked-questions`; callback resolution metadata
//! (`resolved_at`/`fail_reason`) populated at status-transition chokepoints.

use crate::common::{
    ask_callback, callback_row, create_test_agent, empty_interrupt_map, fork, scalar, test_pool,
    Api,
};
use axum::http::StatusCode;
use saturn::db::{self, CallbackStatus, MessageSender, ObligationFailReason};

#[track_caller]
fn assert_resolved(row: db::Callback, case: &str, status: CallbackStatus, reason: Option<&str>) {
    assert_eq!(row.status, status, "{case}");
    assert!(row.resolved_at.is_some(), "{case} stamps resolved_at");
    assert_eq!(row.fail_reason.as_deref(), reason, "{case}");
}

/// Each status-transition chokepoint stamps `resolved_at` and, on failure,
/// `fail_reason`.
#[tokio::test]
async fn resolution_metadata_populated() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let responder = create_test_agent(&pool, "responder", None).await;
    let from = MessageSender::Agent(asker.id.clone());
    let failed = || CallbackStatus::Failed;

    let cb = ask_callback(&pool, &from, Some(&responder.id), 60, "q").await;
    db::fulfill_callback(&pool, &cb.id).await.unwrap();
    let row = callback_row(&pool, &cb.id).await;
    assert_resolved(row, "fulfill_callback", CallbackStatus::Fulfilled, None);

    let cb = ask_callback(&pool, &from, Some(&responder.id), 60, "q").await;
    db::fail_callback(&pool, &cb.id, "message_deleted")
        .await
        .unwrap();
    let row = callback_row(&pool, &cb.id).await;
    assert_resolved(row, "fail_callback", failed(), Some("message_deleted"));

    let cb = ask_callback(&pool, &from, Some(&responder.id), 60, "q").await;
    let reason = ObligationFailReason::Terminated;
    let interrupts = empty_interrupt_map();
    db::fail_pending_obligations(&pool, &responder.id, reason, &interrupts)
        .await
        .unwrap();
    let row = callback_row(&pool, &cb.id).await;
    let reason = Some("responder_terminated");
    assert_resolved(row, "fail_pending_obligations", failed(), reason);

    let cb = ask_callback(&pool, &from, Some(&responder.id), 60, "q").await;
    db::fail_outgoing_asks(&pool, &asker.id).await.unwrap();
    let row = callback_row(&pool, &cb.id).await;
    assert_resolved(
        row,
        "fail_outgoing_asks",
        failed(),
        Some("asker_terminated"),
    );
}

/// `get_asked_questions_for_agent` covers any fork of the agent (any asker
/// kind), `target_id` derived to the parent, resolution metadata surfaced;
/// internal reviews and other agents' forks excluded.
#[tokio::test]
async fn asked_questions_query_covers_asker_kinds_and_excludes_other_agents() {
    let pool = test_pool().await;
    let agent_x = create_test_agent(&pool, "agent-x", None).await;
    let agent_y = create_test_agent(&pool, "agent-y", None).await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let user = db::create_user(&pool, "asker-user").await.unwrap();
    let asker = MessageSender::Agent(asker.id.clone());
    let user = MessageSender::User(user.id.clone());

    let fa = fork(&pool, "fork-a", &agent_x, None).await;
    let fu = fork(&pool, "fork-u", &agent_x, None).await;
    let fs = fork(&pool, "fork-s", &agent_x, None).await;
    let fo = fork(&pool, "fork-other", &agent_y, None).await;
    ask_callback(&pool, &asker, Some(&fa.id), 60, "qa").await;
    ask_callback(&pool, &user, Some(&fu.id), 60, "qu").await;
    let system = db::NewCallback::new(&MessageSender::System, Some(&fs.id), 60);
    let system = db::create_callback(&pool, system).await.unwrap();
    db::fulfill_callback(&pool, &system.id).await.unwrap();
    // A tool review ends through a system callback, not a question or answer.
    let review = fork(&pool, "tool-scout", &agent_x, None).await;
    let cb = db::NewCallback {
        purpose: Some("tool_scout"),
        ..db::NewCallback::new(&MessageSender::System, Some(&review.id), 60)
    };
    let cb = db::create_callback(&pool, cb).await.unwrap();
    db::fulfill_callback(&pool, &cb.id).await.unwrap();
    ask_callback(&pool, &asker, Some(&fo.id), 60, "qo").await;

    let asked = db::get_asked_questions_for_agent(&pool, &agent_x.id, 50, 0)
        .await
        .unwrap();
    assert_eq!(
        asked.len(),
        3,
        "the three real asker kinds remain; internal reviews and other agents’ forks are excluded"
    );
    assert!(
        asked
            .iter()
            .all(|c| c.target_id.as_deref() == Some(agent_x.id.as_str())),
        "target_id derives to the persistent parent for every row"
    );
    assert!(asked
        .iter()
        .any(|c| matches!(c.asker, MessageSender::Agent(_))));
    assert!(asked
        .iter()
        .any(|c| matches!(c.asker, MessageSender::User(_))));
    let system = asked.iter().find(|c| c.id == system.id).unwrap();
    assert!(matches!(system.asker, MessageSender::System));
    assert_eq!(system.status, CallbackStatus::Fulfilled);
    assert!(
        system.resolved_at.is_some(),
        "resolution metadata surfaces through get_asked_questions_for_agent"
    );
}

#[tokio::test]
async fn asked_questions_endpoint() {
    let (api, pool) = Api::authed().await;
    let agent_x = create_test_agent(&pool, "agent-x", None).await;
    let fork = fork(&pool, "fork", &agent_x, None).await;
    let cb = db::NewCallback::new(&MessageSender::System, Some(&fork.id), 60);
    db::create_callback(&pool, cb).await.unwrap();

    let uri = format!("/api/v1/agents/{}/asked-questions", agent_x.id);
    assert_eq!(api.get(&uri).await.ok().as_array().unwrap().len(), 1);
    let missing = api.get("/api/v1/agents/nope/asked-questions").await;
    missing.is(StatusCode::NOT_FOUND);
    let zero = api.get(&format!("{uri}?limit=0")).await;
    zero.is(StatusCode::BAD_REQUEST);
}

/// Fork rows are never deleted, so the ephemeral_parent_id filter must use
/// `idx_agents_ephemeral_parent`, not a full scan; locks index + planner shape.
#[tokio::test]
async fn asked_questions_filter_uses_ephemeral_parent_index() {
    let pool = test_pool().await;
    let sql = "SELECT COUNT(*) FROM sqlite_master \
               WHERE type = 'index' AND name = 'idx_agents_ephemeral_parent'";
    let indexes: i64 = scalar(&pool, sql, &[]).await;
    assert_eq!(indexes, 1, "migration creates idx_agents_ephemeral_parent");

    // Same join + filter shape as `get_asked_questions_for_agent`.
    let plan_rows: Vec<(i64, i64, i64, String)> = sqlx::query_as(
        "EXPLAIN QUERY PLAN
         SELECT c.id FROM callbacks c
         LEFT JOIN agents a ON a.id = c.to_agent
         WHERE a.ephemeral_parent_id = ?
         ORDER BY c.created_at DESC LIMIT 50",
    )
    .bind("some-agent")
    .fetch_all(&pool)
    .await
    .unwrap();
    let plan = plan_rows
        .iter()
        .map(|(_, _, _, detail)| detail.as_str())
        .collect::<Vec<_>>()
        .join(" | ");
    assert!(
        plan.contains("idx_agents_ephemeral_parent"),
        "planner uses the ephemeral-parent index, got plan: {plan}"
    );
}
