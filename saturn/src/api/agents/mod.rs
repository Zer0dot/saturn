mod as_user;
mod crud;
mod validate;

use super::AppState;
use axum::routing::{get, post};

use as_user::{ask_agent_as_user, use_skill_as_user};
use crud::{
    clear_all_handler, continue_conversation_handler, create_agent_handler, get_agent, list_agents,
    restore_agent_handler, retry_agent_handler, stop_agent_handler, stop_all_handler,
    terminate_agent, update_agent_handler,
};

#[derive(serde::Deserialize)]
pub struct ListAgentsQuery {
    status: Option<String>,
    #[serde(default)]
    include_terminated: bool,
}

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/agents", get(list_agents).post(create_agent_handler))
        .route("/agents/{id}", get(get_agent).put(update_agent_handler))
        .route("/agents/{id}/terminate", post(terminate_agent))
        .route("/agents/{id}/restore", post(restore_agent_handler))
        .route("/agents/{id}/stop", post(stop_agent_handler))
        .route("/agents/stop-all", post(stop_all_handler))
        .route("/agents/clear-all", post(clear_all_handler))
        .route("/agents/{id}/retry", post(retry_agent_handler))
        .route("/agents/{id}/ask", post(ask_agent_as_user))
        .route("/agents/{id}/continue", post(continue_conversation_handler))
        .route("/agents/{id}/use_skill", post(use_skill_as_user))
}
