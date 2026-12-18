//! Tests for `POST /agents/{id}/duplicate` — cloning a live persistent agent
//! into a new one: config + avatar, full history verbatim plus a duplicate
//! notice, and integration/skill attachments (persistent agents resolve those
//! by their own id, so real copied rows are required).

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use genai::chat::{ChatMessage, ChatRole, MessageContent};
use http_body_util::BodyExt;
use saturn::config::Config;
use saturn::db::{self, AttachedBy, HistoryOrder};
use saturn::events::SystemEvent;
use serde_json::json;
use tower::ServiceExt;

fn config_with_cap(max: usize, enabled: bool) -> Config {
    let mut cfg = Config::default();
    cfg.session.secret =
        Some("test_secret_test_secret_test_secret_test_secret_test_secret_0000".into());
    cfg.credentials.key =
        Some("test_cred_key_test_cred_key_test_cred_key_test_cred_key_00000000".into());
    cfg.limits.enabled = enabled;
    cfg.limits.max_persistent_agents = max;
    cfg
}

fn duplicate_req(agent_id: &str, cookie: &str, body: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(format!("/api/v1/agents/{}/duplicate", agent_id))
        .header("cookie", cookie)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn append(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
    role: ChatRole,
    text: &str,
    from_label: &str,
) {
    let msg = ChatMessage {
        role,
        content: MessageContent::from_text(text),
        options: None,
    };
    db::append_history_message(pool, agent_id, &msg, None, Some(from_label))
        .await
        .unwrap();
}

/// Seed a persistent source agent with a two-row conversation.
async fn seed_source(pool: &sqlx::SqlitePool) -> db::Agent {
    let source = crate::common::create_test_agent(pool, "Cartographer", Some("mapper")).await;
    append(
        pool,
        &source.id,
        ChatRole::User,
        "remember: the sky is blue",
        "user:u1:tester",
    )
    .await;
    append(pool, &source.id, ChatRole::Assistant, "noted", "self").await;
    source
}

/// Concatenate an agent's history into `"<from>|<json>"` lines, oldest first.
async fn history_blob(pool: &sqlx::SqlitePool, agent_id: &str) -> String {
    let entries = db::get_history_entries(pool, agent_id, 1000, 0, HistoryOrder::Asc)
        .await
        .unwrap();
    entries
        .iter()
        .map(|e| {
            let from = e.get("from").and_then(|f| f.as_str()).unwrap_or("");
            format!("{from}|{e}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn body_json(resp: axum::response::Response) -> serde_json::Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

/// Give the source distinctive values in every copied config column, so the
/// copy assertions below can only pass if each column actually persisted.
async fn decorate_source(pool: &sqlx::SqlitePool, source_id: &str) {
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

#[tokio::test]
async fn duplicate_clones_config_history_and_appends_notice() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let source = seed_source(&pool).await;
    decorate_source(&pool, &source.id).await;
    // A message-linked source row: retain its provenance, not a new delivery.
    let follow_up = ChatMessage {
        role: ChatRole::User,
        content: MessageContent::from_text("and the grass?"),
        options: None,
    };
    db::append_history_message(
        &pool,
        &source.id,
        &follow_up,
        Some("m-source-1"),
        Some("user:u1:tester"),
    )
    .await
    .unwrap();
    append(
        &pool,
        &source.id,
        ChatRole::Assistant,
        "grass is green",
        "self",
    )
    .await;

    let resp = app
        .clone()
        .oneshot(duplicate_req(&source.id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;

    let new_id = body["id"].as_str().unwrap().to_string();
    assert_ne!(new_id, source.id, "duplicate must be a brand-new agent");
    assert_eq!(body["status"], "idle");
    assert_eq!(body["title"], "Cartographer (copy)");
    assert_eq!(body["role"], "cartography-lead");
    assert_eq!(body["parent_id"].as_str(), Some(source.id.as_str()));
    assert!(body["ephemeral_parent_id"].is_null());
    assert_eq!(body["auto_terminate_after_callback"], false);

    // Full ordered conversation: source rows verbatim, notice last.
    let blob = history_blob(&pool, &new_id).await;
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
    .bind(&new_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(linked, vec!["m-source-1"]);
    assert_eq!(
        db::get_pre_inflight_snapshot_rowid(&pool, &new_id)
            .await
            .unwrap(),
        db::get_latest_history_rowid(&pool, &new_id).await.unwrap(),
    );

    // Every copied config column, asserted on the DB row (the 201 body is
    // built from the source struct and would mask a persistence regression).
    let row = db::get_agent(&pool, &new_id).await.unwrap().unwrap();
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

    // Source untouched: no notice row leaked into it.
    let src_blob = history_blob(&pool, &source.id).await;
    assert!(!src_blob.contains("You are a persistent fork"));
}

#[tokio::test]
async fn duplicate_copies_integration_and_skill_attachments() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let source = seed_source(&pool).await;

    let integration = db::create_integration(
        &pool,
        "http",
        "integration",
        "Weather API",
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
    // Trigger kinds fire every attached agent — the copy must NOT inherit
    // them, or duplication doubles autonomous fires.
    let schedule = db::create_integration(
        &pool,
        "schedule",
        "integration",
        "Hourly sweep",
        "{}",
        true,
        "shared",
        "user",
        "u1",
    )
    .await
    .unwrap();
    db::create_agent_integration(&pool, &source.id, &schedule.id)
        .await
        .unwrap();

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

    let resp = app
        .clone()
        .oneshot(duplicate_req(&source.id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;
    let new_id = body["id"].as_str().unwrap();

    let integrations = db::get_integrations_for_agent(&pool, new_id).await.unwrap();
    assert_eq!(
        integrations
            .iter()
            .map(|i| i.id.as_str())
            .collect::<Vec<_>>(),
        vec![integration.id.as_str()],
        "tool attachments copy; the schedule must not"
    );
    // Full attachment fidelity: provenance + usage stats ride along.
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
async fn duplicate_twice_derives_distinct_copy_titles() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let source = seed_source(&pool).await;

    let first = body_json(
        app.clone()
            .oneshot(duplicate_req(&source.id, &cookie, json!({})))
            .await
            .unwrap(),
    )
    .await;
    let second = body_json(
        app.clone()
            .oneshot(duplicate_req(&source.id, &cookie, json!({})))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(first["title"], "Cartographer (copy)");
    assert_eq!(second["title"], "Cartographer (copy 2)");
}

#[tokio::test]
async fn duplicate_explicit_title_collision_conflicts() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let source = seed_source(&pool).await;
    crate::common::create_test_agent(&pool, "Taken", None).await;

    let resp = app
        .clone()
        .oneshot(duplicate_req(
            &source.id,
            &cookie,
            json!({"title": "Taken"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert_eq!(body_json(resp).await["code"], "name_collision");
}

#[tokio::test]
async fn duplicate_rejects_terminated_source() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let source = seed_source(&pool).await;
    db::force_terminate_agent(&pool, &source.id).await.unwrap();

    let resp = app
        .clone()
        .oneshot(duplicate_req(&source.id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["code"], "duplicate_source_terminated");
}

#[tokio::test]
async fn duplicate_rejects_ephemeral_fork() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let source = seed_source(&pool).await;
    let snapshot = db::get_latest_history_rowid(&pool, &source.id)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool,
        &source.title,
        None,
        None,
        None,
        None,
        None,
        None,
        &source.id,
        snapshot,
    )
    .await
    .unwrap();

    let resp = app
        .clone()
        .oneshot(duplicate_req(&fork.id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(resp).await["code"],
        "duplicate_source_is_ephemeral_fork"
    );
}

#[tokio::test]
async fn duplicate_rejects_missing_agent() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = app
        .clone()
        .oneshot(duplicate_req("does-not-exist", &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(body_json(resp).await["code"], "duplicate_source_not_found");
}

#[tokio::test]
async fn duplicate_trims_a_trailing_unanswered_prompt() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let source = seed_source(&pool).await;
    // Mid-turn shape: a user prompt with no reply yet; its message isn't
    // copied, so the copy must not inherit the dangling prompt either.
    append(
        &pool,
        &source.id,
        ChatRole::User,
        "unanswered question",
        "user:u1:tester",
    )
    .await;

    let resp = app
        .clone()
        .oneshot(duplicate_req(&source.id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;

    let blob = history_blob(&pool, body["id"].as_str().unwrap()).await;
    assert!(!blob.contains("unanswered question"), "must trim: {blob}");
    assert!(blob.contains("noted"), "settled rows still copy: {blob}");
    // Source keeps its row — the trim applies to the copy only.
    let src_blob = history_blob(&pool, &source.id).await;
    assert!(src_blob.contains("unanswered question"));
}

#[tokio::test]
async fn duplicate_does_not_copy_inbox_or_callbacks() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let source = seed_source(&pool).await;
    crate::common::create_test_message(&pool, &source.id, "pending delivery").await;
    db::create_callback(
        &pool,
        &db::MessageSender::System,
        Some(&source.id),
        60,
        None,
        Some("still open?"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let resp = app
        .clone()
        .oneshot(duplicate_req(&source.id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let new_id = body_json(resp).await["id"].as_str().unwrap().to_string();

    let inbox: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM messages WHERE to_agent = ?")
        .bind(&new_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(inbox.0, 0, "inbox must not copy");
    let obligations = db::get_pending_obligations(&pool, &new_id).await.unwrap();
    assert!(obligations.is_empty(), "callbacks must not copy");
}

#[tokio::test]
async fn duplicate_accepts_an_explicit_title() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let source = seed_source(&pool).await;

    let resp = app
        .clone()
        .oneshot(duplicate_req(
            &source.id,
            &cookie,
            json!({"title": "Sky Lab"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    assert_eq!(body_json(resp).await["title"], "Sky Lab");
}

#[tokio::test]
async fn duplicate_rejects_an_invalid_explicit_title() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let source = seed_source(&pool).await;

    let resp = app
        .clone()
        .oneshot(duplicate_req(&source.id, &cookie, json!({"title": "   "})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["code"], "invalid_title");
}

#[tokio::test]
async fn duplicate_emits_spawn_with_avatar_and_workstream_entered() {
    let (app, pool, events) = crate::common::test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();
    let source = seed_source(&pool).await;
    decorate_source(&pool, &source.id).await;

    let mut rx = events.subscribe();
    let resp = app
        .clone()
        .oneshot(duplicate_req(&source.id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let mut spawned = None;
    let mut entered = None;
    while let Ok(evt) = rx.try_recv() {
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
async fn duplicate_respects_persistent_agent_cap() {
    // Source already occupies the only slot (max=1); the copy must 429.
    let (app, pool) = crate::common::test_app_with_config(config_with_cap(1, true)).await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();
    let source = seed_source(&pool).await;

    let resp = app
        .clone()
        .oneshot(duplicate_req(&source.id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body_json(resp).await["code"], "agent_cap_reached");
}

/// Seq of the source's row at `idx` (insertion order).
async fn seq_at(pool: &sqlx::SqlitePool, agent_id: &str, idx: usize) -> i64 {
    db::get_history_entries(pool, agent_id, 1000, 0, HistoryOrder::Asc)
        .await
        .unwrap()[idx]
        .get("seq")
        .and_then(|s| s.as_i64())
        .unwrap()
}

#[tokio::test]
async fn duplicate_up_to_seq_bounds_the_copied_history() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let source = seed_source(&pool).await;
    append(
        &pool,
        &source.id,
        ChatRole::User,
        "later ask",
        "user:u1:tester",
    )
    .await;
    append(
        &pool,
        &source.id,
        ChatRole::Assistant,
        "later answer",
        "self",
    )
    .await;

    // Cut after the first exchange: rows 0-1 copied, the later pair not.
    let cutoff = seq_at(&pool, &source.id, 1).await;
    let resp = app
        .clone()
        .oneshot(duplicate_req(
            &source.id,
            &cookie,
            json!({ "up_to_seq": cutoff }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let copy_id = body_json(resp).await["id"].as_str().unwrap().to_string();

    let blob = history_blob(&pool, &copy_id).await;
    assert!(blob.contains("the sky is blue"), "{blob}");
    assert!(blob.contains("noted"), "{blob}");
    assert!(!blob.contains("later ask"), "{blob}");
    assert!(!blob.contains("later answer"), "{blob}");
}

#[tokio::test]
async fn duplicate_up_to_seq_on_a_dangling_prompt_still_trims() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let source = seed_source(&pool).await;
    append(
        &pool,
        &source.id,
        ChatRole::User,
        "unanswered ask",
        "user:u1:tester",
    )
    .await;

    // Cutoff lands ON the dangling user prompt — the trim must still drop it.
    let cutoff = seq_at(&pool, &source.id, 2).await;
    let resp = app
        .clone()
        .oneshot(duplicate_req(
            &source.id,
            &cookie,
            json!({ "up_to_seq": cutoff }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let copy_id = body_json(resp).await["id"].as_str().unwrap().to_string();

    let blob = history_blob(&pool, &copy_id).await;
    assert!(blob.contains("noted"), "{blob}");
    assert!(!blob.contains("unanswered ask"), "{blob}");
}

#[tokio::test]
async fn duplicate_up_to_seq_zero_yields_config_only_clone() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let source = seed_source(&pool).await;

    // Fork-from-the-first-message case: nothing precedes the anchor.
    let resp = app
        .clone()
        .oneshot(duplicate_req(
            &source.id,
            &cookie,
            json!({ "up_to_seq": 0 }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let copy_id = body_json(resp).await["id"].as_str().unwrap().to_string();

    let blob = history_blob(&pool, &copy_id).await;
    assert!(!blob.contains("the sky is blue"), "{blob}");
    // Only the duplicate notice survives.
    assert!(blob.contains("system|"), "{blob}");
}
