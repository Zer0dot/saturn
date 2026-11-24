use saturn::config::Config;
use saturn::credentials::CredentialKey;
use saturn::db;
use saturn::mcp::{McpSpawnConfig, McpSupervisor};
use saturn::skills::sync_wait;
use saturn::tools::{execute_tool, ToolContext, ToolResult};
use saturn::watcher::WatcherRuntime;
use serde_json::{json, Value};
use std::collections::HashMap;
use tokio::sync::broadcast;

use crate::common::{create_test_agent, create_test_callback, test_pool};
use saturn::dispatcher::ping::build_ping_payload;

async fn run_tool(pool: &sqlx::SqlitePool, agent_id: &str, name: &str, args: &Value) -> ToolResult {
    let (tx, _) = broadcast::channel(64);

    let config = Config::default();
    let resolved_tiers = config.resolve_tiers().expect("default tiers resolve");
    let sandbox = saturn::tools::sandbox::SandboxPolicy::default();
    let protected_paths = saturn::tools::protected::ProtectedPaths::default();
    let credential_key = CredentialKey::from_secret("test-credential-key-at-least-32-bytes!");
    let mcp = McpSupervisor::new(pool.clone(), McpSpawnConfig::default());
    let watcher_runtime = WatcherRuntime::new();
    let interrupt_map = saturn::InterruptMap::default();
    let sync_parked = sync_wait::new_parked();
    let injected_integrations = Vec::new();
    let mcp_namespace_map: HashMap<String, (String, String)> = HashMap::new();

    let agent = db::get_agent(pool, agent_id).await.unwrap().unwrap();
    let ctx = ToolContext {
        pool,
        agent_id,
        config: &config.tools,
        workspace: &config.workspace,
        limits: &config.limits,
        skills: &config.skills,
        mcp_config: &config.mcp,
        api: &config.api,
        events: &tx,
        sandbox: &sandbox,
        protected_paths: &protected_paths,
        uploads_dir: "data/uploads",
        injected_integrations: &injected_integrations,
        resolved_tiers: &resolved_tiers,
        workspace_dir: None,
        shared_dir: None,
        github: None,
        github_config: &config.github,
        credential_key: &credential_key,
        mcp: &mcp,
        demos: saturn::api::demos::DemoRegistry::default(),
        mcp_namespace_map: &mcp_namespace_map,
        ephemeral_parent_id: agent.ephemeral_parent_id.as_deref(),
        is_skill_scout: false,
        interrupt_map: &interrupt_map,
        sync_parked: &sync_parked,
        watcher_runtime: &watcher_runtime,
    };

    execute_tool(&ctx, name, args).await
}

fn success(result: ToolResult) -> Value {
    match result {
        ToolResult::Success(value) => value,
        ToolResult::Error(error) => panic!("unexpected tool error: {error}"),
        _ => panic!("unexpected binary result"),
    }
}

#[tokio::test]
async fn tool_replaces_and_clears_only_owned_pending_callback_deadline() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let owner = create_test_agent(&pool, "owner", None).await;
    let callback = create_test_callback(&pool, &asker.id, Some(&owner.id), 60).await;
    for seconds in [172800_u64, 60, 0] {
        let before = chrono::Utc::now().timestamp();
        let value = success(
            run_tool(
                &pool,
                &owner.id,
                "defer_callback_reminders",
                &json!({
                    "callback_id": callback.id, "defer_for_secs": seconds
                }),
            )
            .await,
        );
        assert_eq!(value["callback_id"], callback.id);
        assert_eq!(value["status"], "pending");
        let deadline = value["reminder_deferred_until"].as_i64();
        if seconds == 0 {
            assert!(value["reminder_deferred_until"].is_null());
        } else {
            assert!(
                (before + seconds as i64..=chrono::Utc::now().timestamp() + seconds as i64)
                    .contains(&deadline.unwrap())
            );
        }
        let listed =
            success(run_tool(&pool, &owner.id, "list_pending_callbacks", &json!({})).await);
        assert_eq!(
            listed["inbound_obligations"]["callbacks"][0]["reminder_deferred_until"],
            value["reminder_deferred_until"]
        );
        let current = db::get_callback(&pool, &callback.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current.status, db::CallbackStatus::Pending);
        assert_eq!(current.created_at, callback.created_at);
        assert_eq!(current.expected_wait_secs, callback.expected_wait_secs);
        assert_eq!(current.last_pinged_at, callback.last_pinged_at);
    }
    for duration in [
        json!(-1),
        json!(0.5),
        json!("60"),
        Value::Null,
        json!(i64::MAX),
        json!(u64::MAX),
    ] {
        assert!(matches!(
            run_tool(
                &pool,
                &owner.id,
                "defer_callback_reminders",
                &json!({
                    "callback_id": callback.id, "defer_for_secs": duration
                })
            )
            .await,
            ToolResult::Error(_)
        ));
    }
    for (agent, id) in [
        (&asker.id, &callback.id),
        (&owner.id, &"missing".to_string()),
    ] {
        assert!(matches!(
            run_tool(
                &pool,
                agent,
                "defer_callback_reminders",
                &json!({
                    "callback_id": id, "defer_for_secs": 60
                })
            )
            .await,
            ToolResult::Error(_)
        ));
    }
    let user_ask = create_test_callback(&pool, &owner.id, None, 60).await;
    assert!(matches!(
        run_tool(
            &pool,
            &owner.id,
            "defer_callback_reminders",
            &json!({
                "callback_id": user_ask.id, "defer_for_secs": 60
            })
        )
        .await,
        ToolResult::Error(_)
    ));
    for terminal in ["fulfilled", "failed"] {
        sqlx::query("UPDATE callbacks SET status = ? WHERE id = ?")
            .bind(terminal)
            .bind(&callback.id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            run_tool(
                &pool,
                &owner.id,
                "defer_callback_reminders",
                &json!({
                    "callback_id": callback.id, "defer_for_secs": 60
                })
            )
            .await,
            ToolResult::Error(_)
        ));
    }
}

#[tokio::test]
async fn active_deferral_retracts_exact_reminder_and_revalidates_stale_work() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let owner = create_test_agent(&pool, "owner", None).await;
    let callback = create_test_callback(&pool, &asker.id, Some(&owner.id), 60).await;
    assert_eq!(
        db::list_agents_needing_callback_ping(&pool, 30)
            .await
            .unwrap()
            .len(),
        1
    );
    let queued = db::enqueue_callback_ping(&pool, &owner.id, 30, build_ping_payload)
        .await
        .unwrap()
        .unwrap();
    let old_ping = db::get_callback(&pool, &callback.id)
        .await
        .unwrap()
        .unwrap()
        .last_pinged_at;
    db::defer_callback_reminders(&pool, &owner.id, &callback.id, 60)
        .await
        .unwrap();
    assert!(db::get_message(&pool, &queued.id).await.unwrap().is_none());
    for _ in 0..3 {
        assert!(db::list_agents_needing_callback_ping(&pool, 0)
            .await
            .unwrap()
            .is_empty());
        assert!(
            db::enqueue_callback_ping(&pool, &owner.id, 0, build_ping_payload)
                .await
                .unwrap()
                .is_none()
        );
    }
    sqlx::query("INSERT INTO messages (id, sender_kind, to_agent, msg_type, urgency, payload, callback_id, created_at)
                 VALUES ('stale', 'system', ?, 'system', 'normal', 'obsolete reminder', ?, 0)")
        .bind(&owner.id).bind(&callback.id).execute(&pool).await.unwrap();
    assert!(
        db::claim_idle_agent_messages(&pool, &owner.id, build_ping_payload)
            .await
            .unwrap()
            .is_none()
    );
    assert!(db::get_message(&pool, "stale").await.unwrap().is_none());
    let other = create_test_callback(&pool, &asker.id, Some(&owner.id), 60).await;
    let other_ping = db::enqueue_callback_ping(&pool, &owner.id, 30, build_ping_payload)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(other_ping.callback_id.as_deref(), Some(other.id.as_str()));
    let ordinary = crate::common::create_test_message(&pool, &owner.id, "ordinary traffic").await;
    db::defer_callback_reminders(&pool, &owner.id, &callback.id, 60)
        .await
        .unwrap();
    assert!(db::get_message(&pool, &other_ping.id)
        .await
        .unwrap()
        .is_some());
    assert!(db::get_message(&pool, &ordinary.id)
        .await
        .unwrap()
        .is_some());
    let current = db::get_callback(&pool, &callback.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.status, db::CallbackStatus::Pending);
    assert_eq!(current.last_pinged_at, old_ping);
}

#[tokio::test]
async fn expiry_and_early_clear_reuse_current_eligibility_and_normal_throttle() {
    for clear_early in [false, true] {
        let pool = test_pool().await;
        let asker = create_test_agent(&pool, "asker", None).await;
        let owner = create_test_agent(&pool, "owner", None).await;
        let callback = create_test_callback(&pool, &asker.id, Some(&owner.id), 60).await;
        db::defer_callback_reminders(&pool, &owner.id, &callback.id, 60)
            .await
            .unwrap();
        if clear_early {
            db::defer_callback_reminders(&pool, &owner.id, &callback.id, 0)
                .await
                .unwrap();
        } else {
            sqlx::query("UPDATE callbacks SET reminder_deferred_until = 1 WHERE id = ?")
                .bind(&callback.id)
                .execute(&pool)
                .await
                .unwrap();
        }
        let user_wait = create_test_callback(&pool, &owner.id, None, 1).await;
        assert!(db::list_agents_needing_callback_ping(&pool, 30)
            .await
            .unwrap()
            .is_empty());
        assert!(
            db::enqueue_callback_ping(&pool, &owner.id, 30, build_ping_payload)
                .await
                .unwrap()
                .is_none()
        );
        db::fulfill_callback(&pool, &user_wait.id).await.unwrap();
        db::transition_agent_status(
            &pool,
            &owner.id,
            db::AgentStatus::Idle,
            db::AgentStatus::Executing,
        )
        .await
        .unwrap();
        assert!(
            db::enqueue_callback_ping(&pool, &owner.id, 30, build_ping_payload)
                .await
                .unwrap()
                .is_none()
        );
        db::transition_agent_status(
            &pool,
            &owner.id,
            db::AgentStatus::Executing,
            db::AgentStatus::Idle,
        )
        .await
        .unwrap();
        let work = crate::common::create_test_message(&pool, &owner.id, "work").await;
        assert!(
            db::enqueue_callback_ping(&pool, &owner.id, 30, build_ping_payload)
                .await
                .unwrap()
                .is_none()
        );
        db::mark_message_processed(&pool, &work.id).await.unwrap();
        let ping = db::enqueue_callback_ping(&pool, &owner.id, 30, build_ping_payload)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ping.callback_id.as_deref(), Some(callback.id.as_str()));
        db::mark_message_processed(&pool, &ping.id).await.unwrap();
        for _ in 0..3 {
            assert!(db::list_agents_needing_callback_ping(&pool, 30)
                .await
                .unwrap()
                .is_empty());
            assert!(
                db::enqueue_callback_ping(&pool, &owner.id, 30, build_ping_payload)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        assert_eq!(
            db::get_callback(&pool, &callback.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            db::CallbackStatus::Pending
        );
    }
}

#[tokio::test]
async fn deferral_survives_pool_reopen_without_resetting_callback() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = saturn::config::DatabaseConfig {
        path: dir
            .path()
            .join("callbacks.db")
            .to_string_lossy()
            .into_owned(),
        ..Default::default()
    };
    let pool = db::create_pool(&cfg).await.unwrap();
    db::run_migrations(&pool).await.unwrap();
    let asker = create_test_agent(&pool, "asker", None).await;
    let owner = create_test_agent(&pool, "owner", None).await;
    let callback = create_test_callback(&pool, &asker.id, Some(&owner.id), 60).await;
    let deadline = db::defer_callback_reminders(&pool, &owner.id, &callback.id, 60)
        .await
        .unwrap();
    pool.close().await;
    let pool = db::create_pool(&cfg).await.unwrap();
    db::run_migrations(&pool).await.unwrap();
    let inbound = db::list_inbound_pending_obligations(&pool, &owner.id)
        .await
        .unwrap();
    assert_eq!(inbound.len(), 1);
    assert_eq!(inbound[0].id, callback.id);
    assert_eq!(inbound[0].reminder_deferred_until, deadline);
    assert!(db::list_agents_needing_callback_ping(&pool, 30)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn failed_reminder_retraction_rolls_back_deadline_update() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let owner = create_test_agent(&pool, "owner", None).await;
    let callback = create_test_callback(&pool, &asker.id, Some(&owner.id), 60).await;
    let queued = db::enqueue_callback_ping(&pool, &owner.id, 30, build_ping_payload)
        .await
        .unwrap()
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER block_reminder_delete BEFORE DELETE ON messages
                 BEGIN SELECT RAISE(ABORT, 'blocked'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert!(
        db::defer_callback_reminders(&pool, &owner.id, &callback.id, 60)
            .await
            .is_err()
    );
    let inbound = db::list_inbound_pending_obligations(&pool, &owner.id)
        .await
        .unwrap();
    assert!(inbound[0].reminder_deferred_until.is_none());
    assert!(db::get_message(&pool, &queued.id).await.unwrap().is_some());
}

async fn seed_callback(
    pool: &db::SqlitePool,
    prefix: &str,
    asker: &str,
    owner: &str,
    status: &str,
) -> String {
    let id = format!("{prefix}-0000-4000-8000-000000000000");
    sqlx::query("INSERT INTO callbacks (id,sender_kind,sender_id,to_agent,status,created_at) VALUES (?, 'agent', ?, ?, ?, 0)")
        .bind(&id).bind(asker).bind(owner).bind(status).execute(pool).await.unwrap();
    id
}

#[tokio::test]
async fn only_owned_pending_callbacks_compete_for_short_answers_and_deferrals() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await.id;
    let owner = create_test_agent(&pool, "owner", None).await.id;
    let mine = seed_callback(&pool, "abcd1111", &asker, &owner, "pending").await;
    let other = seed_callback(&pool, "abcd2222", &asker, &owner, "pending").await;
    let foreign = seed_callback(&pool, "abcd3333", &owner, &asker, "pending").await;
    let terminal = seed_callback(&pool, "abcd4444", &asker, &owner, "fulfilled").await;
    for (reference, expected) in [
        ("abcd", "Ambiguous"),
        ("abcd3", "No pending"),
        ("abcd4", "No pending"),
        ("ffff", "No pending"),
        ("abc", "Invalid"),
        ("abc%", "Invalid"),
        ("abcd-1111", "Invalid"),
    ] {
        for tool in ["send_message", "defer_callback_reminders"] {
            let args = json!({"callback_id":reference, "payload":"wrong", "defer_for_secs":60});
            assert!(
                matches!(run_tool(&pool, &owner, tool, &args).await, ToolResult::Error(msg) if msg.contains(expected)),
                "{tool}: {reference}"
            );
        }
    }
    for (reference, diagnostic) in [
        (&foreign[..], "not responsible"),
        (&terminal[..], "already Fulfilled"),
        ("abcd1111-0000-4000-8000-000000000001", "Callback not found"),
    ] {
        let args = json!({"callback_id":reference,"payload":"wrong"});
        assert!(
            matches!(run_tool(&pool, &owner, "send_message", &args).await, ToolResult::Error(msg) if msg.contains(diagnostic))
        );
    }
    let statuses: Vec<(String, Option<i64>)> =
        sqlx::query_as("SELECT status, reminder_deferred_until FROM callbacks ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        statuses,
        [
            ("pending".into(), None),
            ("pending".into(), None),
            ("pending".into(), None),
            ("fulfilled".into(), None)
        ]
    );
    let deferred = success(
        run_tool(
            &pool,
            &owner,
            "defer_callback_reminders",
            &json!({"callback_id":"ABCD1111-0","defer_for_secs":60}),
        )
        .await,
    );
    assert_eq!(deferred["callback_id"], mine);
    assert!(deferred["reminder_deferred_until"].is_i64());
    let sent = success(
        run_tool(
            &pool,
            &owner,
            "send_message",
            &json!({"callback_id":"abcd2","payload":"received"}),
        )
        .await,
    );
    assert_eq!(sent["callback_id"], other);
    let sent = success(
        run_tool(
            &pool,
            &owner,
            "send_message",
            &json!({"callback_id":"AbCd","payload":"finished"}),
        )
        .await,
    );
    assert_eq!(sent["callback_id"], mine);
    let inbox = db::get_agent_inbox(&pool, &asker, false).await.unwrap();
    assert_eq!(inbox.len(), 2);
    assert!(inbox
        .iter()
        .any(|msg| msg.payload == "finished" && msg.callback_id.as_ref() == Some(&mine)));
}

#[tokio::test]
async fn fork_cannot_answer_its_bound_ask_by_prefix() {
    let pool = test_pool().await;
    let parent = create_test_agent(&pool, "parent", None).await.id;
    let fork = db::create_ephemeral_agent(
        &pool, "fork", None, None, None, None, None, None, &parent, None,
    )
    .await
    .unwrap()
    .id;
    let bound = seed_callback(&pool, "abcd1111", &parent, &fork, "pending").await;
    db::set_agent_spawn_callback_id(&pool, &fork, &bound)
        .await
        .unwrap();
    assert!(
        matches!(run_tool(&pool, &fork, "send_message", &json!({"callback_id":"abcd","payload":"early"})).await, ToolResult::Error(msg) if msg.contains("forked to answer"))
    );
    assert_eq!(
        db::get_callback(&pool, &bound)
            .await
            .unwrap()
            .unwrap()
            .status,
        db::CallbackStatus::Pending
    );
    assert!(db::get_agent_inbox(&pool, &parent, false)
        .await
        .unwrap()
        .is_empty());
}
