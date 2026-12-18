//! Tests for `POST /agents/{fork_id}/continue` — forking an ephemeral ask into
//! a brand-new persistent agent that inherits the ask's full conversation.
//!
//! New agent is independent: own id/history rows (source history up to the ask
//! snapshot + Q&A, minus the guidance marker), `ephemeral_parent_id = NULL`, no
//! auto-terminate. Works even on a terminated fork (row keeps its snapshot).

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use genai::chat::{ChatMessage, ChatRole, MessageContent};
use http_body_util::BodyExt;
use saturn::config::Config;
use saturn::db::{self, HistoryOrder};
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

/// The fork's first `system` history row. A continuation must NOT copy it — it
/// says "you will terminate after responding", which is false once promoted.
const FORK_GUIDANCE: &str = "You are an ephemeral fork answering one question via callback. Answer directly from what you know. You will terminate after responding; any agents you spawn cascade-terminate with you. Only spawn or ask helpers if you genuinely can't answer alone.";

fn continue_req(fork_id: &str, cookie: &str, body: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(format!("/api/v1/agents/{}/continue", fork_id))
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

/// Seed a persistent source agent with two history rows and an ephemeral fork
/// with rows [guidance marker, question, answer]. Returns `(source_id, fork_id)`.
async fn seed_source_and_fork(pool: &sqlx::SqlitePool) -> (String, String) {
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

    let snapshot = db::get_latest_history_rowid(pool, &source.id)
        .await
        .unwrap();

    let fork = db::create_ephemeral_agent(
        pool,
        &source.title,
        source.role.as_deref(),
        source.parent_id.as_deref(),
        source.system_prompt.as_deref(),
        source.model.as_deref(),
        source.reasoning_effort.as_deref(),
        source.workstream.as_deref(),
        &source.id,
        snapshot,
    )
    .await
    .unwrap();

    // Fork's own rows: guidance marker, asked question, fork's answer.
    append(pool, &fork.id, ChatRole::System, FORK_GUIDANCE, "system").await;
    append(
        pool,
        &fork.id,
        ChatRole::User,
        "what color is the sky?",
        "user:u1:tester",
    )
    .await;
    append(
        pool,
        &fork.id,
        ChatRole::Assistant,
        "the sky is blue",
        "self",
    )
    .await;

    (source.id, fork.id)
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

#[tokio::test]
async fn continue_materializes_independent_persistent_agent() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let (source_id, fork_id) = seed_source_and_fork(&pool).await;

    let resp = app
        .clone()
        .oneshot(continue_req(&fork_id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body: serde_json::Value = {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    };

    let new_id = body["id"].as_str().unwrap().to_string();
    assert_ne!(new_id, fork_id, "continuation must be a brand-new agent");
    assert_eq!(body["status"], "idle");
    // Independent citizen: no ephemeral lineage; parent_id keeps visual lineage.
    assert!(body["ephemeral_parent_id"].is_null());
    assert_eq!(body["auto_terminate_after_callback"], false);
    assert_eq!(body["parent_id"].as_str(), Some(source_id.as_str()));
    assert_eq!(body["title"], "Cartographer (continued)");
    assert_eq!(body["role"], "mapper");

    // History: source rows + the Q&A, in order, guidance marker dropped.
    let blob = history_blob(&pool, &new_id).await;
    assert!(blob.contains("the sky is blue"), "answer must carry over");
    assert!(
        blob.contains("remember: the sky is blue"),
        "inherited source history must carry over"
    );
    assert!(
        blob.contains("what color is the sky?"),
        "the asked question must carry over"
    );
    // The fork's own "you will terminate" notice is false once promoted.
    assert!(
        !blob.contains("ephemeral fork answering one question"),
        "the fork notice must be dropped on promotion: {blob}"
    );
    // Provenance moves to the continuation notice, which names the source.
    assert!(
        blob.contains("ephemeral fork of 'Cartographer'"),
        "the notice must name the agent this fork came from: {blob}"
    );
    // Corrected by an appended continuation notice as the final row.
    assert!(
        blob.contains("promoted to a standalone, persistent agent"),
        "a continuation notice must announce the promotion: {blob}"
    );

    // The new agent owns its rows (not a virtual ephemeral view).
    let row = db::get_agent(&pool, &new_id).await.unwrap().unwrap();
    assert!(row.ephemeral_parent_id.is_none());
    assert!(row.ephemeral_history_snapshot_rowid.is_none());

    // Source is untouched — still its original two rows.
    let src_blob = history_blob(&pool, &source_id).await;
    assert!(!src_blob.contains("what color is the sky?"));
}

#[tokio::test]
async fn continue_works_on_terminated_fork() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let (_source_id, fork_id) = seed_source_and_fork(&pool).await;
    // Forks auto-terminate after answering — the common case for the button.
    db::force_terminate_agent(&pool, &fork_id).await.unwrap();

    let resp = app
        .clone()
        .oneshot(continue_req(&fork_id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body: serde_json::Value = {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    };
    let blob = history_blob(&pool, body["id"].as_str().unwrap()).await;
    assert!(blob.contains("the sky is blue"));
}

#[tokio::test]
async fn continue_rejects_non_fork() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let persistent = crate::common::create_test_agent(&pool, "Solid", None).await;

    let resp = app
        .clone()
        .oneshot(continue_req(&persistent.id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["code"], "not_a_fork");
}

#[tokio::test]
async fn continue_rejects_missing_fork() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = app
        .clone()
        .oneshot(continue_req("does-not-exist", &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn continue_twice_derives_distinct_titles() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let (_source_id, fork_id) = seed_source_and_fork(&pool).await;

    let first: serde_json::Value = {
        let resp = app
            .clone()
            .oneshot(continue_req(&fork_id, &cookie, json!({})))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    };
    let second: serde_json::Value = {
        let resp = app
            .clone()
            .oneshot(continue_req(&fork_id, &cookie, json!({})))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    };

    assert_eq!(first["title"], "Cartographer (continued)");
    assert_eq!(second["title"], "Cartographer (continued 2)");
}

#[tokio::test]
async fn continue_explicit_title_collision_is_409() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let (_source_id, fork_id) = seed_source_and_fork(&pool).await;
    crate::common::create_test_agent(&pool, "Taken", None).await;

    let resp = app
        .clone()
        .oneshot(continue_req(&fork_id, &cookie, json!({ "title": "Taken" })))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["code"], "name_collision");
}

/// A skill fork's seed carries the procedure it ran, so promotion keeps the
/// seed but cuts its "you terminate after this" sentence — otherwise the
/// promoted agent reads it alongside a notice saying the opposite.
#[tokio::test]
async fn continue_keeps_a_skill_seed_but_drops_its_one_turn_sentence() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let source = crate::common::create_test_agent(&pool, "Deployer", None).await;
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
    let seed = saturn::skills::invoke::build_fork_seed(
        "release-notes",
        "Collect the merged PRs and write the notes.",
        &[],
        None,
    );
    append(&pool, &fork.id, ChatRole::System, &seed, "system").await;

    let resp = app
        .clone()
        .oneshot(continue_req(&fork.id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body: serde_json::Value = {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    };
    let blob = history_blob(&pool, body["id"].as_str().unwrap()).await;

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
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let (_source_id, fork_id) = seed_source_and_fork(&pool).await;

    let summary = ChatMessage {
        role: ChatRole::System,
        content: MessageContent::from_text(
            "CONVERSATION SUMMARY: the user asked the sky's color; answered blue.",
        ),
        options: None,
    };
    db::replace_history_with_summary(&pool, &fork_id, &summary)
        .await
        .unwrap();

    let resp = app
        .clone()
        .oneshot(continue_req(&fork_id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body: serde_json::Value = {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    };

    let blob = history_blob(&pool, body["id"].as_str().unwrap()).await;
    assert!(
        blob.contains("CONVERSATION SUMMARY"),
        "the compacted fork's summary (its only own row) must survive: {blob}"
    );
}

#[tokio::test]
async fn continue_accepts_an_explicit_title() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let (_source_id, fork_id) = seed_source_and_fork(&pool).await;

    let resp = app
        .clone()
        .oneshot(continue_req(
            &fork_id,
            &cookie,
            json!({ "title": "Sky Lab" }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body: serde_json::Value = {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    };
    assert_eq!(body["title"], "Sky Lab");
}

#[tokio::test]
async fn continue_respects_persistent_agent_cap() {
    // Source already occupies the only slot (max=1); continuation must 429.
    let (app, pool) = crate::common::test_app_with_config(config_with_cap(1, true)).await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();
    let (_source_id, fork_id) = seed_source_and_fork(&pool).await;

    let resp = app
        .clone()
        .oneshot(continue_req(&fork_id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["code"], "agent_cap_reached");
}

#[tokio::test]
async fn continue_truncates_a_long_multibyte_title_on_a_char_boundary() {
    // A 60-byte multibyte title + auto-suffix exceeds the 64-byte cap;
    // `continued_title` must truncate on a char boundary (no mid-codepoint panic).
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let long_title: String = "あ".repeat(20); // 60 bytes
    let source = crate::common::create_test_agent(&pool, &long_title, None).await;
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
        .oneshot(continue_req(&fork.id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body: serde_json::Value = {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    };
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
    // Round-trips as valid UTF-8 (serde would fail otherwise): no mid-codepoint slice.
}

#[tokio::test]
async fn continue_uses_the_sources_current_config_not_the_ask_snapshot() {
    // Addendum changes AFTER asking; continuing must use the source's CURRENT
    // config, not the fork's stale ask-time snapshot.
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    // Source starts with no addendum; the fork inherits that (None).
    let source = crate::common::create_test_agent(&pool, "Mutable", None).await;
    let snapshot = db::get_latest_history_rowid(&pool, &source.id)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool,
        &source.title,
        source.role.as_deref(),
        source.parent_id.as_deref(),
        source.system_prompt.as_deref(),
        source.model.as_deref(),
        source.reasoning_effort.as_deref(),
        source.workstream.as_deref(),
        &source.id,
        snapshot,
    )
    .await
    .unwrap();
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
            avatar_path: None,
            avatar_source_path: None,
            avatar_transform: None,
        },
    )
    .await
    .unwrap();

    let resp = app
        .clone()
        .oneshot(continue_req(&fork.id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body: serde_json::Value = {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    };
    assert_eq!(
        body["system_prompt"], "Speak like a pirate.",
        "continuation must use the source's CURRENT addendum, not the fork snapshot"
    );
    assert_eq!(
        body["model"], "haiku",
        "continuation must use the source's CURRENT model"
    );
}

#[tokio::test]
async fn continue_after_real_ask_keeps_the_addendum() {
    // Promotion after native Ask settlement must retain the source addendum.
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let source = db::create_agent(
        &pool,
        "Bard",
        None,
        None,
        None,
        Some("Always answer in haiku."),
        None,
        None,
        false,
    )
    .await
    .unwrap();

    // Real ask → real ephemeral fork.
    let ask = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/v1/agents/{}/ask", source.id))
        .header("cookie", &cookie)
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "question": "what rhymes with sky?" }).to_string(),
        ))
        .unwrap();
    let ask_resp = app.clone().oneshot(ask).await.unwrap();
    assert_eq!(ask_resp.status(), StatusCode::ACCEPTED);
    let ask_body: serde_json::Value = {
        let bytes = ask_resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    };
    let fork_id = ask_body["fork_id"].as_str().unwrap();
    let pending = app
        .clone()
        .oneshot(continue_req(fork_id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(pending.status(), StatusCode::CONFLICT);
    assert!(
        db::fulfill_callback(&pool, ask_body["callback_id"].as_str().unwrap())
            .await
            .unwrap()
    );

    let resp = app
        .clone()
        .oneshot(continue_req(fork_id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body: serde_json::Value = {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    };
    assert_eq!(
        body["system_prompt"], "Always answer in haiku.",
        "continued agent must keep the source addendum through the real ask path"
    );
}

#[tokio::test]
async fn continue_preserves_the_per_agent_system_prompt() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let source = db::create_agent(
        &pool,
        "Persona",
        None,
        None,
        None,
        Some("Always answer in haiku."),
        None,
        None,
        false,
    )
    .await
    .unwrap();
    let snapshot = db::get_latest_history_rowid(&pool, &source.id)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool,
        &source.title,
        source.role.as_deref(),
        source.parent_id.as_deref(),
        source.system_prompt.as_deref(),
        source.model.as_deref(),
        source.reasoning_effort.as_deref(),
        source.workstream.as_deref(),
        &source.id,
        snapshot,
    )
    .await
    .unwrap();
    assert_eq!(
        fork.system_prompt.as_deref(),
        Some("Always answer in haiku."),
        "precondition: the fork must inherit the source addendum"
    );

    let resp = app
        .clone()
        .oneshot(continue_req(&fork.id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body: serde_json::Value = {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    };
    assert_eq!(
        body["system_prompt"], "Always answer in haiku.",
        "response must echo the inherited addendum"
    );
    let row = db::get_agent(&pool, body["id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        row.system_prompt.as_deref(),
        Some("Always answer in haiku."),
        "the persisted continued agent must keep the addendum"
    );
}

#[tokio::test]
async fn continue_works_on_a_failed_ask() {
    // The button also renders on a FAILED ask (no answer row); continuing must
    // still work and carry the question over.
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let source = crate::common::create_test_agent(&pool, "Inquirer", None).await;
    append(
        &pool,
        &source.id,
        ChatRole::User,
        "context line",
        "user:u1:tester",
    )
    .await;
    append(&pool, &source.id, ChatRole::Assistant, "ack", "self").await;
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
    // A failed ask: marker + question, but the fork never produced an answer.
    append(&pool, &fork.id, ChatRole::System, FORK_GUIDANCE, "system").await;
    append(
        &pool,
        &fork.id,
        ChatRole::User,
        "unanswered question",
        "user:u1:tester",
    )
    .await;
    db::force_terminate_agent(&pool, &fork.id).await.unwrap();

    let resp = app
        .clone()
        .oneshot(continue_req(&fork.id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body: serde_json::Value = {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    };
    let blob = history_blob(&pool, body["id"].as_str().unwrap()).await;
    assert!(
        blob.contains("unanswered question"),
        "the question must carry over"
    );
    assert!(
        blob.contains("context line"),
        "inherited source history must carry over"
    );
    assert!(
        blob.contains("promoted to a standalone, persistent agent"),
        "the continuation notice must be appended even for a failed ask: {blob}"
    );
}

#[tokio::test]
async fn continue_rejects_an_invalid_explicit_title() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let (_source_id, fork_id) = seed_source_and_fork(&pool).await;

    let resp = app
        .clone()
        .oneshot(continue_req(&fork_id, &cookie, json!({ "title": "   " })))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["code"], "invalid_title");
}

#[tokio::test]
async fn continue_drops_schedule_notice_and_appends_notice_last() {
    // A schedule fork's distinct marker is kept as provenance, and the
    // continuation notice is appended as the FINAL row (read most recently).
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let source = crate::common::create_test_agent(&pool, "Timekeeper", None).await;
    append(
        &pool,
        &source.id,
        ChatRole::User,
        "schedule context",
        "system",
    )
    .await;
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
    append(
        &pool,
        &fork.id,
        ChatRole::System,
        saturn::fork_guidance::SCHEDULE_FORK_GUIDANCE,
        "system",
    )
    .await;
    append(
        &pool,
        &fork.id,
        ChatRole::Assistant,
        "trigger handled",
        "self",
    )
    .await;

    let resp = app
        .clone()
        .oneshot(continue_req(&fork.id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body: serde_json::Value = {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    };
    let blob = history_blob(&pool, body["id"].as_str().unwrap()).await;
    assert!(
        blob.contains("trigger handled"),
        "the fork's work must survive"
    );
    assert!(
        !blob.contains("ephemeral schedule fork"),
        "the schedule notice must be dropped on promotion: {blob}"
    );
    // The continuation notice is the final row (history_blob is oldest-first).
    let last_line = blob.lines().next_back().unwrap_or_default();
    assert!(
        last_line.starts_with("system|")
            && last_line.contains("promoted to a standalone, persistent agent"),
        "the continuation notice must be the last (system) row: {last_line}"
    );
}

#[tokio::test]
async fn continue_emits_agent_spawned() {
    let (app, pool, events) = crate::common::test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();
    let (source_id, fork_id) = seed_source_and_fork(&pool).await;

    let mut rx = events.subscribe();
    let resp = app
        .clone()
        .oneshot(continue_req(&fork_id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let evt = loop {
        match rx.try_recv() {
            Ok(SystemEvent::AgentSpawned {
                id,
                parent_id,
                ephemeral_parent_id,
                ..
            }) => break (id, parent_id, ephemeral_parent_id),
            Ok(_) => continue,
            Err(_) => panic!("expected an AgentSpawned event"),
        }
    };
    let (id, parent_id, ephemeral_parent_id) = evt;
    assert_ne!(id, fork_id);
    // Spawned as a normal canvas citizen, with lineage back to the source.
    assert!(ephemeral_parent_id.is_none());
    assert_eq!(parent_id.as_deref(), Some(source_id.as_str()));
}

#[tokio::test]
async fn continue_inherits_the_source_avatar() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let (source_id, fork_id) = seed_source_and_fork(&pool).await;
    db::update_agent(
        &pool,
        &source_id,
        &db::UpdateAgentFields {
            title: None,
            role: None,
            idle_timeout_secs: None,
            system_prompt: None,
            model: None,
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

    let resp = app
        .clone()
        .oneshot(continue_req(&fork_id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body: serde_json::Value = {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    };
    // Persisted, not just echoed in the 201 body.
    let row = db::get_agent(&pool, body["id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.avatar_path.as_deref(), Some("/files/ava.png"));
}

#[tokio::test]
async fn continue_emits_workstream_entered_when_inherited() {
    let (app, pool, events) = crate::common::test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();
    let source = crate::common::create_test_agent(&pool, "Cartographer", None).await;
    db::set_agent_workstream(&pool, &source.id, Some("atlas"))
        .await
        .unwrap();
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
        Some("atlas"),
        &source.id,
        snapshot,
    )
    .await
    .unwrap();

    let mut rx = events.subscribe();
    let resp = app
        .clone()
        .oneshot(continue_req(&fork.id, &cookie, json!({})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    // AgentSpawned carries no workstream, so membership must be announced.
    let mut entered = None;
    while let Ok(evt) = rx.try_recv() {
        if let SystemEvent::AgentWorkstreamEntered { id, workstream } = evt {
            entered = Some((id, workstream));
        }
    }
    let (id, ws) = entered.expect("expected AgentWorkstreamEntered");
    assert_ne!(id, fork.id);
    assert_eq!(ws, "atlas");
}
