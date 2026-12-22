//! Tests for `POST /agents/{id}/duplicate` — cloning a live persistent agent
//! into a new one: config + avatar, full history verbatim plus a duplicate
//! notice, and integration/skill attachments (persistent agents resolve those
//! by their own id, so real copied rows are required).
//! Title and rejection rows live in `continue_conversation.rs`; the cap row in
//! `agent_cap.rs`.

use axum::http::StatusCode;
use genai::chat::ChatRole;
use saturn::db::{self, AttachedBy, HistoryOrder, MessageSender};
use saturn::events::SystemEvent;
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::common::{
    agent_row, ask_callback, create_test_message, drain, say, scalar, test_app_with_events, Api,
};
use crate::copy_support::{history_blob, say_as, seed_source, tester_says};

/// Duplicates `agent_id` with `body`; asserts 201 and returns the new agent.
async fn duplicate_ok(api: &Api, agent_id: &str, body: Value) -> Value {
    let uri = format!("/api/v1/agents/{agent_id}/duplicate");
    api.post(&uri, body).await.is(StatusCode::CREATED)
}

/// History of the agent a 201 duplicate of `agent_id` with `body` creates.
async fn duplicate_blob(api: &Api, pool: &SqlitePool, agent_id: &str, body: Value) -> String {
    let copy = duplicate_ok(api, agent_id, body).await;
    history_blob(pool, copy["id"].as_str().unwrap()).await
}

/// Give the source distinctive values in every copied config column, so the
/// copy assertions below can only pass if each column actually persisted.
async fn decorate_source(pool: &SqlitePool, source_id: &str) {
    db::update_agent(
        pool,
        source_id,
        &db::UpdateAgentFields {
            title: None,
            role: Some("cartography-lead".into()),
            idle_timeout_secs: Some(777),
            system_prompt: Some("Speak in maps.".into()),
            model: Some(Some("claude-test-model".into())),
            reasoning_effort: Some(Some("high".into())),
            skill_scout_model: Some(Some("scout-model-x".into())),
            skill_scout_reasoning_effort: Some(Some("low".into())),
            tool_scout_model: Some(Some("cheap".into())),
            tool_scout_reasoning_effort: Some(Some("medium".into())),
            approval_scout_model: Some(Some("normal".into())),
            approval_scout_reasoning_effort: Some(Some("high".into())),
            avatar_path: Some(Some("/files/ava.png".into())),
            avatar_source_path: Some(Some("/files/ava-src.png".into())),
            avatar_transform: Some(Some(db::AvatarTransform {
                x: 1.0,
                y: 2.0,
                zoom: 3.0,
            })),
        },
    )
    .await
    .unwrap();
    db::set_agent_workstream(pool, source_id, Some("atlas"))
        .await
        .unwrap();
}

/// Seq of the agent's history row at `idx` (insertion order).
async fn seq_at(pool: &SqlitePool, agent_id: &str, idx: usize) -> i64 {
    db::get_history_entries(pool, agent_id, 1000, 0, HistoryOrder::Asc)
        .await
        .unwrap()[idx]
        .get("seq")
        .and_then(|s| s.as_i64())
        .unwrap()
}

#[tokio::test]
async fn duplicate_clones_config_history_and_appends_notice() {
    let (api, pool) = Api::authed().await;
    let source = seed_source(&pool).await;
    decorate_source(&pool, &source.id).await;
    // A message-linked source row: retain its provenance, not a new delivery.
    say_as(
        &pool,
        &source.id,
        ChatRole::User,
        "and the grass?",
        "user:u1:tester",
        Some("m-source-1"),
    )
    .await;
    say(&pool, &source.id, ChatRole::Assistant, "grass is green").await;

    let body = duplicate_ok(&api, &source.id, json!({})).await;
    let new_id = body["id"].as_str().unwrap();
    assert_ne!(new_id, source.id, "duplicate must be a brand-new agent");
    assert_eq!(body["status"], "idle");
    assert_eq!(body["title"], "Cartographer (copy)");
    assert_eq!(body["role"], "cartography-lead");
    assert_eq!(body["parent_id"].as_str(), Some(source.id.as_str()));
    assert!(body["ephemeral_parent_id"].is_null());
    assert_eq!(body["auto_terminate_after_callback"], false);

    let blob = history_blob(&pool, new_id).await;
    let lines: Vec<&str> = blob.lines().collect();
    assert_eq!(lines.len(), 5, "4 copied rows + notice: {blob}");
    assert!(lines[0].contains("remember: the sky is blue"));
    assert!(lines[1].contains("noted"));
    assert!(lines[2].contains("and the grass?"));
    assert!(lines[3].contains("grass is green"));
    assert!(
        lines[4].starts_with("system|")
            && lines[4].contains("You are a persistent fork of 'Cartographer'"),
        "duplicate notice must be the final system row: {blob}"
    );
    assert!(
        !blob.contains("ephemeral fork"),
        "no ask/fork guidance may appear in a duplicate: {blob}"
    );

    // Copied links remain authoritative attachment provenance. They must not
    // turn the original recipient's delivery into an in-flight copy turn.
    let linked: Vec<String> = sqlx::query_scalar(
        "SELECT message_id FROM agent_history WHERE agent_id = ? AND message_id IS NOT NULL",
    )
    .bind(new_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(linked, vec!["m-source-1"]);
    assert_eq!(
        db::get_pre_inflight_snapshot_rowid(&pool, new_id)
            .await
            .unwrap(),
        db::get_latest_history_rowid(&pool, new_id).await.unwrap(),
    );

    // Every copied config column, asserted on the DB row (the 201 body is
    // built from the source struct and would mask a persistence regression).
    let row = agent_row(&pool, new_id).await;
    assert_eq!(row.parent_id.as_deref(), Some(source.id.as_str()));
    assert_eq!(row.role.as_deref(), Some("cartography-lead"));
    assert_eq!(row.system_prompt.as_deref(), Some("Speak in maps."));
    assert_eq!(row.model.as_deref(), Some("claude-test-model"));
    assert_eq!(row.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(row.workstream.as_deref(), Some("atlas"));
    assert_eq!(row.idle_timeout_secs, Some(777));
    assert_eq!(row.skill_scout_model.as_deref(), Some("scout-model-x"));
    assert_eq!(row.skill_scout_reasoning_effort.as_deref(), Some("low"));
    assert_eq!(row.tool_scout_model.as_deref(), Some("cheap"));
    assert_eq!(row.tool_scout_reasoning_effort.as_deref(), Some("medium"));
    assert_eq!(row.approval_scout_model.as_deref(), Some("normal"));
    assert_eq!(row.approval_scout_reasoning_effort.as_deref(), Some("high"));
    assert_eq!(row.avatar_path.as_deref(), Some("/files/ava.png"));
    assert_eq!(
        row.avatar_source_path.as_deref(),
        Some("/files/ava-src.png")
    );
    let t = row.avatar_transform.expect("avatar_transform must copy");
    assert_eq!((t.x, t.y, t.zoom), (1.0, 2.0, 3.0));
    assert!(row.ephemeral_parent_id.is_none());

    let src_blob = history_blob(&pool, &source.id).await;
    assert!(!src_blob.contains("You are a persistent fork"));
}

#[tokio::test]
async fn duplicate_copies_integration_and_skill_attachments() {
    let (api, pool) = Api::authed().await;
    let source = seed_source(&pool).await;
    let mut integrations = Vec::new();
    for (kind, name) in [("http", "Weather API"), ("schedule", "Hourly sweep")] {
        let integration = db::create_integration(
            &pool,
            kind,
            "integration",
            name,
            "{}",
            true,
            "shared",
            "user",
            "u1",
        )
        .await
        .unwrap();
        db::create_agent_integration(&pool, &source.id, &integration.id)
            .await
            .unwrap();
        integrations.push(integration.id);
    }
    db::upsert_skill(
        &pool,
        &db::Skill {
            name: "chart".into(),
            description: "draw charts".into(),
            when_to_use: None,
            argument_hint: None,
            allowed_tools_json: None,
            source_dir: "chart".into(),
            disable_model_invocation: false,
            user_invocable: true,
            model: None,
            effort: None,
            created_by_agent_id: None,
            created_at: 1,
            updated_at: 1,
            last_used_at: None,
        },
    )
    .await
    .unwrap();
    db::attach_skill(&pool, &source.id, "chart", AttachedBy::User, 100)
        .await
        .unwrap();
    db::bump_skill_usage(&pool, &source.id, "chart", 150)
        .await
        .unwrap();

    let body = duplicate_ok(&api, &source.id, json!({})).await;
    let new_id = body["id"].as_str().unwrap();

    let copied = db::get_integrations_for_agent(&pool, new_id).await.unwrap();
    let copied: Vec<&str> = copied.iter().map(|i| i.id.as_str()).collect();
    // Trigger kinds fire every attached agent — the copy must NOT inherit
    // them, or duplication doubles autonomous fires.
    assert_eq!(
        copied,
        vec![integrations[0].as_str()],
        "tool attachments copy; the schedule must not"
    );
    let copied = db::list_attached_skills(&pool, new_id).await.unwrap();
    let originals = db::list_attached_skills(&pool, &source.id).await.unwrap();
    let stats = |s: &[db::AttachedSkill]| {
        s.iter()
            .map(|a| {
                (
                    a.skill.name.clone(),
                    a.attached_by,
                    a.attached_at,
                    a.attachment_last_used_at,
                    a.use_count,
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        stats(&copied),
        stats(&originals),
        "the copy must keep the source's skill loadout verbatim"
    );
    assert_eq!(copied.len(), 1);
}

#[tokio::test]
async fn duplicate_trims_a_trailing_unanswered_prompt() {
    let (api, pool) = Api::authed().await;
    let source = seed_source(&pool).await;
    // Mid-turn shape: a user prompt with no reply yet; its message isn't
    // copied, so the copy must not inherit the dangling prompt either.
    tester_says(&pool, &source.id, "unanswered question").await;

    let blob = duplicate_blob(&api, &pool, &source.id, json!({})).await;
    assert!(!blob.contains("unanswered question"), "must trim: {blob}");
    assert!(blob.contains("noted"), "settled rows still copy: {blob}");
    let src_blob = history_blob(&pool, &source.id).await;
    assert!(src_blob.contains("unanswered question"));
}

#[tokio::test]
async fn duplicate_does_not_copy_inbox_or_callbacks() {
    let (api, pool) = Api::authed().await;
    let source = seed_source(&pool).await;
    create_test_message(&pool, &source.id, "pending delivery").await;
    ask_callback(
        &pool,
        &MessageSender::System,
        Some(&source.id),
        60,
        "still open?",
    )
    .await;

    let body = duplicate_ok(&api, &source.id, json!({})).await;
    let new_id = body["id"].as_str().unwrap();
    let inbox: i64 = scalar(
        &pool,
        "SELECT COUNT(*) FROM messages WHERE to_agent = ?",
        &[new_id],
    )
    .await;
    assert_eq!(inbox, 0, "inbox must not copy");
    let obligations = db::get_pending_obligations(&pool, new_id).await.unwrap();
    assert!(obligations.is_empty(), "callbacks must not copy");
}

#[tokio::test]
async fn duplicate_emits_spawn_with_avatar_and_workstream_entered() {
    let (app, pool, events) = test_app_with_events().await;
    let api = Api::login(&app, "test_user").await;
    let source = seed_source(&pool).await;
    decorate_source(&pool, &source.id).await;

    let mut rx = events.subscribe();
    duplicate_ok(&api, &source.id, json!({})).await;

    let mut spawned = None;
    let mut entered = None;
    for evt in drain(&mut rx) {
        match evt {
            SystemEvent::AgentSpawned {
                id,
                parent_id,
                ephemeral_parent_id,
                avatar_path,
                ..
            } => spawned = Some((id, parent_id, ephemeral_parent_id, avatar_path)),
            SystemEvent::AgentWorkstreamEntered { id, workstream } => {
                entered = Some((id, workstream))
            }
            _ => continue,
        }
    }
    let (id, parent_id, eph, avatar) = spawned.expect("expected an AgentSpawned event");
    assert_ne!(id, source.id);
    assert_eq!(parent_id.as_deref(), Some(source.id.as_str()));
    assert!(eph.is_none());
    // Copied avatar rides the event — clients re-add the node without /graph.
    assert_eq!(avatar.as_deref(), Some("/files/ava.png"));
    // AgentSpawned carries no workstream; membership must be announced too.
    let (entered_id, ws) = entered.expect("expected AgentWorkstreamEntered");
    assert_eq!(entered_id, id);
    assert_eq!(ws, "atlas");
}

#[tokio::test]
async fn duplicate_up_to_seq_bounds_the_copied_history() {
    let (api, pool) = Api::authed().await;
    let source = seed_source(&pool).await;
    tester_says(&pool, &source.id, "later ask").await;
    say(&pool, &source.id, ChatRole::Assistant, "later answer").await;

    // Cut after the first exchange: rows 0-1 copied, the later pair not.
    let cutoff = seq_at(&pool, &source.id, 1).await;
    let body = json!({ "up_to_seq": cutoff });
    let blob = duplicate_blob(&api, &pool, &source.id, body).await;
    assert!(blob.contains("the sky is blue"), "{blob}");
    assert!(blob.contains("noted"), "{blob}");
    assert!(!blob.contains("later ask"), "{blob}");
    assert!(!blob.contains("later answer"), "{blob}");
}

#[tokio::test]
async fn duplicate_up_to_seq_on_a_dangling_prompt_still_trims() {
    let (api, pool) = Api::authed().await;
    let source = seed_source(&pool).await;
    tester_says(&pool, &source.id, "unanswered ask").await;

    // Cutoff lands ON the dangling user prompt — the trim must still drop it.
    let cutoff = seq_at(&pool, &source.id, 2).await;
    let body = json!({ "up_to_seq": cutoff });
    let blob = duplicate_blob(&api, &pool, &source.id, body).await;
    assert!(blob.contains("noted"), "{blob}");
    assert!(!blob.contains("unanswered ask"), "{blob}");
}

#[tokio::test]
async fn duplicate_up_to_seq_zero_yields_config_only_clone() {
    let (api, pool) = Api::authed().await;
    let source = seed_source(&pool).await;

    // Fork-from-the-first-message case: nothing precedes the anchor.
    let body = json!({ "up_to_seq": 0 });
    let blob = duplicate_blob(&api, &pool, &source.id, body).await;
    assert!(!blob.contains("the sky is blue"), "{blob}");
    // Only the duplicate notice survives.
    assert!(blob.contains("system|"), "{blob}");
}
