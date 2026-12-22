//! Fixtures shared by several platform test modules.

use saturn::api::AppState;
use saturn::config::Config;
use saturn::db::{self, AgentStatus};
use saturn::dispatcher::DispatcherDeps;
use saturn::executor::ExecutorContext;
use serde_json::Value;
use sqlx::SqlitePool;
use std::sync::{Arc, RwLock};

use crate::common::{test_app_with_config_and_state, Api};

/// App over `config` with `user` logged in.
pub async fn app_as(config: Config, user: &str) -> (Api, AppState) {
    let (app, state) = test_app_with_config_and_state(config).await;
    (Api::login(&app, user).await, state)
}

pub async fn set_executing(pool: &SqlitePool, id: &str) {
    db::transition_agent_status(pool, id, AgentStatus::Idle, AgentStatus::Executing)
        .await
        .unwrap();
}

/// A `kind` integration created by and attached to `agent_id`.
pub async fn attached_integration(
    pool: &SqlitePool,
    agent_id: &str,
    kind: &str,
    title: &str,
    config: Value,
) -> db::Integration {
    let config = config.to_string();
    let new = db::NewAttachedIntegration::by_agent(kind, title, &config, agent_id);
    db::create_attached_integration(pool, &new).await.unwrap()
}

/// Dispatcher loop deps over `state`, sending turns through `ctx`'s client.
pub fn dispatcher_deps(state: &AppState, ctx: &ExecutorContext, config: Config) -> DispatcherDeps {
    DispatcherDeps {
        pool: state.pool.clone(),
        config: Arc::new(config),
        events: state.events.clone(),
        sandbox: ctx.sandbox.clone(),
        protected_paths: ctx.protected_paths.clone(),
        client: ctx.client.clone(),
        interrupt_map: state.interrupt_map.clone(),
        resolved_tiers: Arc::new(RwLock::new((*ctx.resolved_tiers).clone())),
        credential_key: state.credential_key.clone(),
        mcp: state.mcp.clone(),
        demos: state.demos.clone(),
        watcher: saturn::watcher::WatcherRuntime::new(),
        dispatcher_control: state.dispatcher_control.clone(),
        dispatcher_cap: state.dispatcher_cap.clone(),
        provider_keys: ctx.provider_keys.clone(),
        models_overrides: ctx.models_overrides.clone(),
        model_context: state.model_context.clone(),
        discovered_models: state.discovered_models.clone(),
        user_store: state.user_store.clone(),
    }
}
