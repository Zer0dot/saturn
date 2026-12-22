//! Tests for `POST /agents/{fork_id}/continue` — forking an ephemeral ask into
//! a brand-new persistent agent that inherits the ask's full conversation.
//!
//! New agent is independent: own id/history rows (source history up to the ask
//! snapshot + Q&A, minus the guidance marker), `ephemeral_parent_id = NULL`, no
//! auto-terminate. Works even on a terminated fork (row keeps its snapshot).
//! Also holds the title and source-rejection tables shared with `/duplicate`.

use axum::http::StatusCode;
use genai::chat::{ChatMessage, ChatRole};
use saturn::db;
use saturn::events::SystemEvent;
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::common::{agent_row, create_test_agent, drain, fork, say, test_app_with_events, Api};
use crate::copy_support::{history_blob, identity_fork, say_as, seed_source, tester_says};

/// An older binary's ask notice; promotion must still drop it by its prefix.
const LEGACY_ASK_FORK_GUIDANCE: &str = "You are an ephemeral fork answering one question via callback. Answer directly from what you know. You will terminate after responding; any agents you spawn cascade-terminate with you. Only spawn or ask helpers if you genuinely can't answer alone.";

const PROMOTION_NOTICE: &str = "promoted to a standalone, persistent agent";

/// [`seed_source`] plus an identity fork holding [notice, question, answer].
async fn seed_source_and_fork(pool: &SqlitePool) -> (db::Agent, db::Agent) {
    let source = seed_source(pool).await;
    let fork = identity_fork(pool, &source).await;
    say(pool, &fork.id, ChatRole::System, LEGACY_ASK_FORK_GUIDANCE).await;
    tester_says(pool, &fork.id, "what color is the sky?").await;
    say(pool, &fork.id, ChatRole::Assistant, "the sky is blue").await;
    (source, fork)
}

/// Continues `fork_id` with no explicit title; asserts 201.
async fn continue_ok(api: &Api, fork_id: &str) -> Value {
    let uri = format!("/api/v1/agents/{fork_id}/continue");
    api.post(&uri, json!({})).await.is(StatusCode::CREATED)
}

/// History of the agent a 201 continue of `fork_id` creates.
async fn continued_blob(api: &Api, pool: &SqlitePool, fork_id: &str) -> String {
    let body = continue_ok(api, fork_id).await;
    history_blob(pool, body["id"].as_str().unwrap()).await
}

#[tokio::test]
async fn continue_materializes_independent_persistent_agent() {
    let (api, pool) = Api::authed().await;
    let (source, fork) = seed_source_and_fork(&pool).await;

    let body = continue_ok(&api, &fork.id).await;
    let new_id = body["id"].as_str().unwrap();
    assert_ne!(new_id, fork.id, "continuation must be a brand-new agent");
    assert_eq!(body["status"], "idle");
    // Independent citizen: no ephemeral lineage; parent_id keeps visual lineage.
    assert!(body["ephemeral_parent_id"].is_null());
    assert_eq!(body["auto_terminate_after_callback"], false);
    assert_eq!(body["parent_id"].as_str(), Some(source.id.as_str()));
    assert_eq!(body["title"], "Cartographer (continued)");
    assert_eq!(body["role"], "mapper");

    let blob = history_blob(&pool, new_id).await;
    assert!(blob.contains("the sky is blue"), "answer must carry over");
    assert!(
        blob.contains("remember: the sky is blue"),
        "inherited source history must carry over"
    );
    assert!(
        blob.contains("what color is the sky?"),
        "the asked question must carry over"
    );
    assert!(
        !blob.contains("ephemeral fork answering one question"),
        "the fork notice must be dropped on promotion: {blob}"
    );
    assert!(
        blob.contains("ephemeral fork of 'Cartographer'"),
        "the notice must name the agent this fork came from: {blob}"
    );
    assert!(
        blob.contains(PROMOTION_NOTICE),
        "a continuation notice must announce the promotion: {blob}"
    );

    // The new agent owns its rows (not a virtual ephemeral view).
    let row = agent_row(&pool, new_id).await;
    assert!(row.ephemeral_parent_id.is_none());
    assert!(row.ephemeral_history_snapshot_rowid.is_none());

    let src_blob = history_blob(&pool, &source.id).await;
    assert!(!src_blob.contains("what color is the sky?"));
}

#[tokio::test]
async fn continue_works_on_terminated_fork() {
    let (api, pool) = Api::authed().await;
    let (_, fork) = seed_source_and_fork(&pool).await;
    // Forks auto-terminate after answering — the common case for the button.
    db::force_terminate_agent(&pool, &fork.id).await.unwrap();

    let blob = continued_blob(&api, &pool, &fork.id).await;
    assert!(blob.contains("the sky is blue"));
}

/// Both routes name the new agent through the same rules.
#[tokio::test]
async fn continue_and_duplicate_derive_and_validate_titles() {
    let (api, pool) = Api::authed().await;
    let (source, fork) = seed_source_and_fork(&pool).await;
    create_test_agent(&pool, "Taken", None).await;

    for (route, id, suffix) in [
        ("continue", &fork.id, "continued"),
        ("duplicate", &source.id, "copy"),
    ] {
        let uri = format!("/api/v1/agents/{id}/{route}");
        for title in [
            format!("Cartographer ({suffix})"),
            format!("Cartographer ({suffix} 2)"),
        ] {
            let body = api.post(&uri, json!({})).await.is(StatusCode::CREATED);
            assert_eq!(body["title"], title, "{route} derives distinct titles");
        }
        let explicit = format!("Sky Lab {route}");
        let body = api
            .post(&uri, json!({ "title": explicit }))
            .await
            .is(StatusCode::CREATED);
        assert_eq!(body["title"], explicit, "{route} takes an explicit title");
        for (title, status, code) in [
            ("Taken", StatusCode::CONFLICT, "name_collision"),
            ("   ", StatusCode::BAD_REQUEST, "invalid_title"),
        ] {
            let reply = api.post(&uri, json!({ "title": title })).await;
            assert_eq!(reply.status, status, "{route} {title:?}: {}", reply.text);
            assert_eq!(reply.body["code"], code, "{route} {title:?}");
        }
    }
}

#[tokio::test]
async fn continue_and_duplicate_reject_unusable_sources() {
    let (api, pool) = Api::authed().await;
    let source = seed_source(&pool).await;
    let ask_fork = fork(&pool, &source.title, &source, None).await;
    let gone = create_test_agent(&pool, "Gone", None).await;
    db::force_terminate_agent(&pool, &gone.id).await.unwrap();

    for (route, id, status, code) in [
        (
            "continue",
            &*source.id,
            StatusCode::BAD_REQUEST,
            "not_a_fork",
        ),
        (
            "continue",
            "does-not-exist",
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            "duplicate",
            &*gone.id,
            StatusCode::BAD_REQUEST,
            "duplicate_source_terminated",
        ),
        (
            "duplicate",
            &*ask_fork.id,
            StatusCode::BAD_REQUEST,
            "duplicate_source_is_ephemeral_fork",
        ),
        (
            "duplicate",
            "does-not-exist",
            StatusCode::NOT_FOUND,
            "duplicate_source_not_found",
        ),
    ] {
        let reply = api
            .post(&format!("/api/v1/agents/{id}/{route}"), json!({}))
            .await;
        assert_eq!(reply.status, status, "{route} {code}: {}", reply.text);
        assert_eq!(reply.body["code"], code, "{route} {code}");
    }
}

/// A skill fork's seed carries the procedure it ran, so promotion keeps the
/// seed but cuts its "you terminate after this" sentence — otherwise the
/// promoted agent reads it alongside a notice saying the opposite.
#[tokio::test]
async fn continue_keeps_a_skill_seed_but_drops_its_one_turn_sentence() {
    let (api, pool) = Api::authed().await;
    let source = create_test_agent(&pool, "Deployer", None).await;
    let fork = identity_fork(&pool, &source).await;
    let seed = saturn::skills::invoke::build_fork_seed(
        "release-notes",
        "Collect the merged PRs and write the notes.",
        &[],
        None,
    );
    say(&pool, &fork.id, ChatRole::System, &seed).await;

    let blob = continued_blob(&api, &pool, &fork.id).await;
    assert!(
        blob.contains("Collect the merged PRs"),
        "the procedure must survive promotion: {blob}"
    );
    assert!(
        !blob.contains("you terminate after it"),
        "the one-turn sentence must be cut: {blob}"
    );
}

#[tokio::test]
async fn continue_preserves_a_compacted_forks_conversation() {
    // A mid-turn compaction collapses the fork's own rows into one summary row;
    // materialization copies own rows verbatim, so it must survive intact.
    let (api, pool) = Api::authed().await;
    let (_, fork) = seed_source_and_fork(&pool).await;
    let summary = ChatMessage {
        role: ChatRole::System,
        content: "CONVERSATION SUMMARY: the user asked the sky's color; answered blue.".into(),
        options: None,
    };
    db::replace_history_with_summary(&pool, &fork.id, &summary)
        .await
        .unwrap();

    let blob = continued_blob(&api, &pool, &fork.id).await;
    assert!(
        blob.contains("CONVERSATION SUMMARY"),
        "the compacted fork's summary (its only own row) must survive: {blob}"
    );
}

#[tokio::test]
async fn continue_truncates_a_long_multibyte_title_on_a_char_boundary() {
    // A 60-byte multibyte title + auto-suffix exceeds the 64-byte cap;
    // `continued_title` must truncate on a char boundary (no mid-codepoint panic).
    let (api, pool) = Api::authed().await;
    let source = create_test_agent(&pool, &"あ".repeat(20), None).await;
    let fork = identity_fork(&pool, &source).await;

    let body = continue_ok(&api, &fork.id).await;
    let title = body["title"].as_str().unwrap();
    // 17 codepoints (51 bytes, largest 3-byte boundary ≤ 52-byte budget) +
    // " (continued)" (12 bytes) = 63; locks char-boundary back-off + full suffix.
    assert_eq!(
        title.len(),
        63,
        "expected a char-boundary truncation to 63 bytes, got {} ({title})",
        title.len()
    );
    assert!(title.ends_with(" (continued)"));
}

#[tokio::test]
async fn continue_uses_the_sources_current_config_not_the_ask_snapshot() {
    let (api, pool) = Api::authed().await;
    let source = create_test_agent(&pool, "Mutable", None).await;
    let fork = identity_fork(&pool, &source).await;
    assert!(
        fork.system_prompt.is_none(),
        "precondition: fork snapshot has no addendum"
    );
    db::update_agent(
        &pool,
        &source.id,
        &db::UpdateAgentFields {
            title: None,
            role: None,
            idle_timeout_secs: None,
            system_prompt: Some("Speak like a pirate.".to_string()),
            model: Some(Some("haiku".to_string())),
            reasoning_effort: None,
            skill_scout_model: None,
            skill_scout_reasoning_effort: None,
            tool_scout_model: None,
            tool_scout_reasoning_effort: None,
            approval_scout_model: None,
            approval_scout_reasoning_effort: None,
            avatar_path: Some(Some("/files/ava.png".into())),
            avatar_source_path: None,
            avatar_transform: None,
        },
    )
    .await
    .unwrap();

    let body = continue_ok(&api, &fork.id).await;
    assert_eq!(
        body["system_prompt"], "Speak like a pirate.",
        "continuation must use the source's CURRENT addendum, not the fork snapshot"
    );
    assert_eq!(
        body["model"], "haiku",
        "continuation must use the source's CURRENT model"
    );
    // Persisted, not just echoed in the 201 body.
    let row = agent_row(&pool, body["id"].as_str().unwrap()).await;
    assert_eq!(
        row.system_prompt.as_deref(),
        Some("Speak like a pirate."),
        "the persisted continued agent must keep the addendum"
    );
    assert_eq!(row.avatar_path.as_deref(), Some("/files/ava.png"));
}

#[tokio::test]
async fn continue_after_real_ask_keeps_the_addendum() {
    let (api, pool) = Api::authed().await;
    let source = db::create_agent(
        &pool,
        db::NewAgent {
            system_prompt: Some("Always answer in haiku."),
            ..db::NewAgent::new("Bard")
        },
    )
    .await
    .unwrap();

    let ask = api
        .post(
            &format!("/api/v1/agents/{}/ask", source.id),
            json!({ "question": "what rhymes with sky?" }),
        )
        .await
        .is(StatusCode::ACCEPTED);
    let fork_id = ask["fork_id"].as_str().unwrap();
    api.post(&format!("/api/v1/agents/{fork_id}/continue"), json!({}))
        .await
        .is(StatusCode::CONFLICT);
    let callback_id = ask["callback_id"].as_str().unwrap();
    assert!(db::fulfill_callback(&pool, callback_id).await.unwrap());

    let body = continue_ok(&api, fork_id).await;
    assert_eq!(
        body["system_prompt"], "Always answer in haiku.",
        "continued agent must keep the source addendum through the real ask path"
    );
}

#[tokio::test]
async fn continue_works_on_a_failed_ask() {
    // The button also renders on a FAILED ask (no answer row); continuing must
    // still work and carry the question over.
    let (api, pool) = Api::authed().await;
    let source = create_test_agent(&pool, "Inquirer", None).await;
    tester_says(&pool, &source.id, "context line").await;
    say(&pool, &source.id, ChatRole::Assistant, "ack").await;
    let fork = identity_fork(&pool, &source).await;
    say(&pool, &fork.id, ChatRole::System, LEGACY_ASK_FORK_GUIDANCE).await;
    tester_says(&pool, &fork.id, "unanswered question").await;
    db::force_terminate_agent(&pool, &fork.id).await.unwrap();

    let blob = continued_blob(&api, &pool, &fork.id).await;
    assert!(
        blob.contains("unanswered question"),
        "the question must carry over"
    );
    assert!(
        blob.contains("context line"),
        "inherited source history must carry over"
    );
    assert!(
        blob.contains(PROMOTION_NOTICE),
        "the continuation notice must be appended even for a failed ask: {blob}"
    );
}

#[tokio::test]
async fn continue_drops_schedule_notice_and_appends_notice_last() {
    let (api, pool) = Api::authed().await;
    let source = create_test_agent(&pool, "Timekeeper", None).await;
    say_as(
        &pool,
        &source.id,
        ChatRole::User,
        "schedule context",
        "system",
        None,
    )
    .await;
    let fork = identity_fork(&pool, &source).await;
    let notice = saturn::fork_guidance::SCHEDULE_FORK_GUIDANCE;
    say(&pool, &fork.id, ChatRole::System, notice).await;
    say(&pool, &fork.id, ChatRole::Assistant, "trigger handled").await;

    let blob = continued_blob(&api, &pool, &fork.id).await;
    assert!(
        blob.contains("trigger handled"),
        "the fork's work must survive"
    );
    assert!(
        !blob.contains("ephemeral schedule fork"),
        "the schedule notice must be dropped on promotion: {blob}"
    );
    let last_line = blob.lines().next_back().unwrap_or_default();
    assert!(
        last_line.starts_with("system|") && last_line.contains(PROMOTION_NOTICE),
        "the continuation notice must be the last (system) row: {last_line}"
    );
}

#[tokio::test]
async fn continue_emits_agent_spawned_and_workstream_entered() {
    let (app, pool, events) = test_app_with_events().await;
    let api = Api::login(&app, "test_user").await;
    let source = seed_source(&pool).await;
    db::set_agent_workstream(&pool, &source.id, Some("atlas"))
        .await
        .unwrap();
    let fork = identity_fork(&pool, &agent_row(&pool, &source.id).await).await;

    let mut rx = events.subscribe();
    continue_ok(&api, &fork.id).await;

    let events = drain(&mut rx);
    let (id, parent_id, ephemeral_parent_id) = events
        .iter()
        .find_map(|e| match e {
            SystemEvent::AgentSpawned {
                id,
                parent_id,
                ephemeral_parent_id,
                ..
            } => Some((id, parent_id, ephemeral_parent_id)),
            _ => None,
        })
        .expect("expected an AgentSpawned event");
    assert_ne!(*id, fork.id);
    // Spawned as a normal canvas citizen, with lineage back to the source.
    assert!(ephemeral_parent_id.is_none());
    assert_eq!(parent_id.as_deref(), Some(source.id.as_str()));
    // AgentSpawned carries no workstream, so membership must be announced.
    let (entered_id, workstream) = events
        .iter()
        .rev()
        .find_map(|e| match e {
            SystemEvent::AgentWorkstreamEntered { id, workstream } => Some((id, workstream)),
            _ => None,
        })
        .expect("expected AgentWorkstreamEntered");
    assert_ne!(*entered_id, fork.id);
    assert_eq!(workstream, "atlas");
}
