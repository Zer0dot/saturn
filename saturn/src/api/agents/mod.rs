mod as_user;
mod ask_exchange;
mod crud;
mod skills;
mod validate;

use super::AppState;
use axum::routing::{get, post};

use as_user::use_skill_as_user;
use ask_exchange::{ask_agent_as_user, follow_up, get_exchange};
use crud::{
    clear_all_handler, continue_conversation_handler, create_agent_handler,
    duplicate_agent_handler, get_agent, list_agents, restore_agent_handler, retry_agent_handler,
    revert_agent_handler, rewind_owned_message_handler, stop_agent_handler, stop_all_handler,
    terminate_agent, update_agent_handler,
};
use skills::{attach_agent_skill, detach_agent_skill, list_agent_skills};

/// Appends a system-labelled notice to the agent's history and streams it,
/// so the agent and its card learn of a change before the next compaction.
async fn append_notice(state: &AppState, agent_id: &str, msg: genai::chat::ChatMessage) {
    use crate::events::{self, SystemEvent};
    match crate::db::append_history_message(&state.pool, agent_id, &msg, None, Some("system")).await
    {
        Ok(row) => {
            if let Some(entry) = events::history_entry_json(&msg, "system", &row) {
                let agent_id = agent_id.to_string();
                events::emit(
                    &state.events,
                    SystemEvent::AgentHistoryUpdated { agent_id, entry },
                );
            }
        }
        Err(e) => tracing::warn!(agent_id = %agent_id, error = %e, "system notice append failed"),
    }
}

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
        .route("/agents/{id}/follow_up", post(follow_up))
        .route("/agents/{id}/ask-exchange", get(get_exchange))
        .route("/agents/{id}/continue", post(continue_conversation_handler))
        .route("/agents/{id}/duplicate", post(duplicate_agent_handler))
        .route("/agents/{id}/revert", post(revert_agent_handler))
        .route(
            "/agents/{id}/history/{message_id}/rewind",
            post(rewind_owned_message_handler),
        )
        .route("/agents/{id}/use_skill", post(use_skill_as_user))
        .route("/agents/{id}/skills", get(list_agent_skills))
        .route(
            "/agents/{id}/skills/{name}",
            post(attach_agent_skill).delete(detach_agent_skill),
        )
}
