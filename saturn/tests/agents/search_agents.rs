use axum::http::{Method, StatusCode};
use saturn::config::{Config, WorkspaceConfig};
use saturn::db::{self, AgentStatus};
use saturn::events::SystemEvent;
use saturn::tools::{execute_tool, ToolContext, ToolResult};
use serde_json::{json, Value};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::collections::{BTreeSet, HashMap};
use tokio::sync::broadcast;
use tower::ServiceExt;

use crate::common::{create_test_agent, empty_interrupt_map, test_pool};

async fn search(pool: &SqlitePool, caller: &str, args: &Value) -> Value {
    let config = Config::default();
    let ctx = ToolContext {
        pool,
        agent_id: caller,
        config: &config.tools,
        workspace: &config.workspace,
        limits: &config.limits,
        skills: &config.skills,
        mcp_config: &config.mcp,
        api: &config.api,
        events: &broadcast::channel::<SystemEvent>(64).0,
        sandbox: &Default::default(),
        protected_paths: &Default::default(),
        uploads_dir: "unused",
        injected_integrations: &[],
        resolved_tiers: &config.resolve_tiers().unwrap(),
        workspace_dir: None,
        shared_dir: None,
        github: None,
        github_config: &config.github,
        credential_key: &crate::common::test_credential_key(),
        mcp: &saturn::mcp::McpSupervisor::new(pool.clone(), Default::default()),
        demos: Default::default(),
        mcp_namespace_map: &HashMap::new(),
        ephemeral_parent_id: None,
        is_skill_scout: false,
        interrupt_map: &empty_interrupt_map(),
        sync_parked: &saturn::skills::sync_wait::new_parked(),
        watcher_runtime: &saturn::watcher::WatcherRuntime::new(),
    };
    match execute_tool(&ctx, "search_agents", args).await {
        ToolResult::Success(value) => value,
        ToolResult::Error(error) => panic!("search_agents failed: {error}"),
        ToolResult::SuccessWithBinary(..) => panic!("search_agents returned binary data"),
    }
}

fn ids(result: &Value) -> BTreeSet<String> {
    let agents = result["agents"].as_array().unwrap();
    assert_eq!(result["status"], "success");
    assert_eq!(result["count"], agents.len());
    assert!(agents.iter().all(|a| a["status"] != "terminated"));
    agents
        .iter()
        .map(|a| a["id"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn discovery_filters_terminated_but_keeps_all_live_statuses() {
    let pool = test_pool().await;
    let caller = create_test_agent(&pool, "visible caller", Some("reviewer")).await;
    let other = create_test_agent(&pool, "unrelated", Some("writer")).await;
    let mut live = BTreeSet::new();
    for status in [
        AgentStatus::Idle,
        AgentStatus::Executing,
        AgentStatus::Reconnecting,
        AgentStatus::Errored,
        AgentStatus::Terminated,
    ] {
        let agent = create_test_agent(
            &pool,
            &format!("visible {}", status.as_str()),
            Some("reviewer"),
        )
        .await;
        if status != AgentStatus::Idle {
            assert!(db::transition_agent_status(
                &pool,
                &agent.id,
                AgentStatus::Idle,
                status.clone()
            )
            .await
            .unwrap());
        }
        if status != AgentStatus::Terminated {
            live.insert(agent.id);
        }
    }
    let fork = db::create_ephemeral_agent(
        &pool,
        "visible fork",
        Some("reviewer"),
        None,
        None,
        None,
        None,
        None,
        &caller.id,
        None,
    )
    .await
    .unwrap();

    assert!(db::transition_agent_status(
        &pool,
        &fork.id,
        AgentStatus::Idle,
        AgentStatus::Executing
    )
    .await
    .unwrap());
    let terminated_fork = db::create_ephemeral_agent(
        &pool,
        "visible terminated fork",
        Some("reviewer"),
        None,
        None,
        None,
        None,
        None,
        &caller.id,
        None,
    )
    .await
    .unwrap();
    db::force_terminate_agent(&pool, &terminated_fork.id)
        .await
        .unwrap();

    for args in [
        json!({"query": "visible"}),
        json!({"role": "reviewer"}),
        json!({"query": "visible", "role": "reviewer"}),
    ] {
        assert_eq!(ids(&search(&pool, &caller.id, &args).await), live);
    }
    live.insert(other.id);
    assert_eq!(ids(&search(&pool, &caller.id, &json!({})).await), live);
    assert_eq!(
        db::get_agent(&pool, &fork.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        AgentStatus::Executing
    );
    assert!(db::get_agent(&pool, &terminated_fork.id)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn search_after_http_termination_filters_before_limit_and_preserves_history_row() {
    let mut config = crate::common::test_config();
    config.workspace.enabled = false;
    let (app, pool) = crate::common::test_app_with_config(config).await;
    let cookie = crate::common::make_test_cookie(&app, "operator")
        .await
        .unwrap();
    let caller = create_test_agent(&pool, "caller", None).await;
    let live = create_test_agent(&pool, "needle live", Some("specialist")).await;
    let terminated = create_test_agent(&pool, "needle terminated", Some("specialist")).await;
    sqlx::query("UPDATE agents SET created_at = 1 WHERE id = ?")
        .bind(&live.id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        search(&pool, &caller.id, &json!({"role": "specialist"})).await["count"],
        2
    );

    let response = app
        .oneshot(crate::common::req(
            Method::POST,
            &format!("/api/v1/agents/{}/terminate", terminated.id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        db::get_agent(&pool, &terminated.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        AgentStatus::Terminated
    );
    for args in [
        json!({"query": "needle", "limit": 1}),
        json!({"role": "specialist", "limit": 1}),
    ] {
        assert_eq!(
            ids(&search(&pool, &caller.id, &args).await),
            BTreeSet::from([live.id.clone()])
        );
    }
}

#[tokio::test]
async fn termination_committed_while_search_waits_is_seen_by_its_query() {
    let temp = tempfile::tempdir().unwrap();
    let options = SqliteConnectOptions::new()
        .filename(temp.path().join("agents.db"))
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .foreign_keys(true);
    let writer = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .unwrap();
    db::run_migrations(&writer).await.unwrap();
    let caller = create_test_agent(&writer, "caller", None).await;
    let target = create_test_agent(&writer, "race target", Some("worker")).await;
    let reader = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    let held = reader.acquire().await.unwrap();
    let args = json!({"query": "race", "role": "worker"});
    let mut pending = Box::pin(search(&reader, &caller.id, &args));
    assert!(futures::poll!(&mut pending).is_pending());

    let (events, _) = broadcast::channel(64);
    let workspace = WorkspaceConfig {
        enabled: false,
        ..Default::default()
    };
    let outcome = saturn::lifecycle::terminate(
        &writer,
        &events,
        &workspace,
        &empty_interrupt_map(),
        &target.id,
        "test",
    )
    .await
    .unwrap();
    assert!(outcome.transitioned);
    drop(held);
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), pending)
        .await
        .unwrap();
    assert!(ids(&result).is_empty());
}
