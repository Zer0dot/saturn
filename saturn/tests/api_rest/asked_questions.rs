//! `GET /agents/{id}/asked-questions`; callback resolution metadata
//! (`resolved_at`/`fail_reason`) populated at status-transition chokepoints.

use crate::common::get_req;
use axum::http::StatusCode;
use saturn::db::{self, MessageSender, ObligationFailReason};
use tower::ServiceExt;

async fn fork_of(pool: &sqlx::SqlitePool, parent_id: &str, title: &str) -> db::Agent {
    db::create_ephemeral_agent(
        pool, title, None, None, None, None, None, None, parent_id, None,
    )
    .await
    .expect("create ephemeral fork")
}

/// Each status-transition chokepoint stamps `resolved_at` and, on failure,
/// `fail_reason`.
#[tokio::test]
async fn resolution_metadata_populated() {
    let pool = crate::common::test_pool().await;
    let asker = crate::common::create_test_agent(&pool, "asker", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;
    let mk = |q: Option<&'static str>| {
        let pool = pool.clone();
        let asker = asker.id.clone();
        let responder = responder.id.clone();
        async move {
            db::create_callback(
                &pool,
                &MessageSender::Agent(asker),
                Some(&responder),
                60,
                None,
                q,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap()
        }
    };

    // fulfill → resolved_at set, fail_reason NULL.
    let c1 = mk(Some("q")).await;
    db::fulfill_callback(&pool, &c1.id).await.unwrap();
    let g1 = db::get_callback(&pool, &c1.id).await.unwrap().unwrap();
    assert_eq!(g1.status, db::CallbackStatus::Fulfilled);
    assert!(g1.resolved_at.is_some(), "fulfill stamps resolved_at");
    assert!(g1.fail_reason.is_none(), "fulfill leaves fail_reason NULL");

    // fail_callback(reason) → resolved_at + fail_reason.
    let c2 = mk(Some("q")).await;
    db::fail_callback(&pool, &c2.id, "message_deleted")
        .await
        .unwrap();
    let g2 = db::get_callback(&pool, &c2.id).await.unwrap().unwrap();
    assert!(g2.resolved_at.is_some());
    assert_eq!(g2.fail_reason.as_deref(), Some("message_deleted"));

    // fail_pending_obligations → responder_terminated.
    let c3 = mk(Some("q")).await;
    db::fail_pending_obligations(
        &pool,
        &responder.id,
        ObligationFailReason::Terminated,
        &crate::common::empty_interrupt_map(),
    )
    .await
    .unwrap();
    let g3 = db::get_callback(&pool, &c3.id).await.unwrap().unwrap();
    assert!(g3.resolved_at.is_some());
    assert_eq!(g3.fail_reason.as_deref(), Some("responder_terminated"));

    // fail_outgoing_asks → asker_terminated.
    let c4 = mk(Some("q")).await;
    db::fail_outgoing_asks(&pool, &asker.id).await.unwrap();
    let g4 = db::get_callback(&pool, &c4.id).await.unwrap().unwrap();
    assert!(g4.resolved_at.is_some());
    assert_eq!(g4.fail_reason.as_deref(), Some("asker_terminated"));
}

/// `get_asked_questions_for_agent` covers any fork of the agent (any asker
/// kind), `target_id` derived to the parent; other agents' forks excluded.
#[tokio::test]
async fn asked_questions_query_covers_asker_kinds_and_excludes_other_agents() {
    let pool = crate::common::test_pool().await;
    let agent_x = crate::common::create_test_agent(&pool, "agent-x", None).await;
    let agent_y = crate::common::create_test_agent(&pool, "agent-y", None).await;
    let asker = crate::common::create_test_agent(&pool, "asker", None).await;
    let user = db::create_user(&pool, "asker-user").await.unwrap();

    let fa = fork_of(&pool, &agent_x.id, "fork-a").await;
    let fu = fork_of(&pool, &agent_x.id, "fork-u").await;
    let fs = fork_of(&pool, &agent_x.id, "fork-s").await;
    let fo = fork_of(&pool, &agent_y.id, "fork-other").await;

    db::create_callback(
        &pool,
        &MessageSender::Agent(asker.id.clone()),
        Some(&fa.id),
        60,
        None,
        Some("qa"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    db::create_callback(
        &pool,
        &MessageSender::User(user.id.clone()),
        Some(&fu.id),
        60,
        None,
        Some("qu"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    db::create_callback(
        &pool,
        &MessageSender::System,
        Some(&fs.id),
        60,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    // A tool review ends through a system callback, not a question or answer.
    let review = fork_of(&pool, &agent_x.id, "tool-scout").await;
    let cb = db::create_callback(
        &pool,
        &MessageSender::System,
        Some(&review.id),
        60,
        None,
        None,
        None,
        None,
        Some("tool_scout"),
        None,
    )
    .await
    .unwrap();
    db::fulfill_callback(&pool, &cb.id).await.unwrap();
    // Fork of a different agent — must be excluded.
    db::create_callback(
        &pool,
        &MessageSender::Agent(asker.id.clone()),
        Some(&fo.id),
        60,
        None,
        Some("qo"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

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
    assert!(asked
        .iter()
        .any(|c| matches!(c.asker, MessageSender::System)));
}

#[tokio::test]
async fn asked_questions_endpoint() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent_x = crate::common::create_test_agent(&pool, "agent-x", None).await;
    let fork = fork_of(&pool, &agent_x.id, "fork").await;
    db::create_callback(
        &pool,
        &MessageSender::System,
        Some(&fork.id),
        60,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let resp = app
        .clone()
        .oneshot(get_req(
            &format!("/api/v1/agents/{}/asked-questions", agent_x.id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        crate::common::body_json(resp)
            .await
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let resp = app
        .clone()
        .oneshot(get_req("/api/v1/agents/nope/asked-questions", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    let resp = app
        .clone()
        .oneshot(get_req(
            &format!("/api/v1/agents/{}/asked-questions?limit=0", agent_x.id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// Fork rows are never deleted, so the ephemeral_parent_id filter must use
/// `idx_agents_ephemeral_parent`, not a full scan; locks index + planner shape.
#[tokio::test]
async fn asked_questions_filter_uses_ephemeral_parent_index() {
    let pool = crate::common::test_pool().await;

    let idx: Option<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'idx_agents_ephemeral_parent'",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert!(
        idx.is_some(),
        "migration creates idx_agents_ephemeral_parent"
    );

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

/// Resolution metadata surfaces through the asked-questions query, not just
/// the raw callback row.
#[tokio::test]
async fn asked_questions_surfaces_resolution_fields() {
    let pool = crate::common::test_pool().await;
    let agent_x = crate::common::create_test_agent(&pool, "agent-x", None).await;
    let fork = fork_of(&pool, &agent_x.id, "fork").await;
    let cb = db::create_callback(
        &pool,
        &MessageSender::System,
        Some(&fork.id),
        60,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    db::fulfill_callback(&pool, &cb.id).await.unwrap();

    let asked = db::get_asked_questions_for_agent(&pool, &agent_x.id, 50, 0)
        .await
        .unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].status, db::CallbackStatus::Fulfilled);
    assert!(
        asked[0].resolved_at.is_some(),
        "resolution metadata surfaces through get_asked_questions_for_agent"
    );
}
