//! Fixtures shared by several platform test modules.

use genai::resolver::{Endpoint, ServiceTargetResolver};
use genai::ServiceTarget;
use saturn::api::AppState;
use saturn::config::{build_service_target_resolver, Config};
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

/// Saturn's own routing and credentials over `state`, with every connection
/// made to the HTTP proxy at `uri` so the real host stays in the request.
pub fn proxied_client(state: &AppState, uri: &str) -> genai::Client {
    proxied_client_after(state, uri, || {})
}

/// [`proxied_client`], running `before` each time it is about to route a call.
pub fn proxied_client_after(
    state: &AppState,
    uri: &str,
    before: impl Fn() + Clone + Send + Sync + 'static,
) -> genai::Client {
    let (overrides, keys) = (state.models_overrides.clone(), state.provider_keys.clone());
    let ServiceTargetResolver::ResolverFn(real) = build_service_target_resolver(overrides, keys)
    else {
        unreachable!("Saturn installs the synchronous resolver")
    };
    let resolver = ServiceTargetResolver::from_resolver_fn(move |target| {
        before();
        let mut target: ServiceTarget = real.exec_fn(target)?;
        let plain = target.endpoint.base_url().replacen("https:", "http:", 1);
        target.endpoint = Endpoint::from_owned(plain);
        Ok(target)
    });
    let proxy = reqwest013::Proxy::all(uri).unwrap();
    let http = reqwest013::Client::builder().proxy(proxy).build().unwrap();
    genai::Client::builder()
        .with_reqwest(http)
        .with_service_target_resolver(resolver)
        .build()
        .unwrap()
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
