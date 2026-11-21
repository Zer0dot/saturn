use super::validate::{invalid_reasoning_effort_error, unknown_model_error};
use super::ListAgentsQuery;
use crate::api::{db_error, error_response, require_live_agent, AppState};
use crate::db::{self, AgentStatus};
use crate::events::{self, SystemEvent};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use genai::chat::ChatMessage;

#[derive(serde::Deserialize)]
pub(super) struct CreateAgentRequest {
    title: String,
    role: Option<String>,
    idle_timeout_secs: Option<i64>,
    system_prompt: Option<String>,
    model: Option<String>,
    model_tier: Option<String>,
    reasoning_effort: Option<String>,
}

// Serde maps JSON null to the OUTER None on a plain double-Option; wrapping
// the value in Some here preserves present-null (clear) vs absent (unchanged).
fn deserialize_some<'de, T, D>(d: D) -> Result<Option<T>, D::Error>
where
    T: serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    T::deserialize(d).map(Some)
}

#[derive(serde::Deserialize)]
pub(super) struct UpdateAgentRequest {
    title: Option<String>,
    role: Option<String>,
    idle_timeout_secs: Option<i64>,
    system_prompt: Option<String>,
    #[serde(default, deserialize_with = "deserialize_some")]
    model: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    model_tier: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    reasoning_effort: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    skill_scout_model: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    skill_scout_reasoning_effort: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    avatar_path: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    avatar_source_path: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    avatar_transform: Option<Option<db::AvatarTransform>>,
}

pub(super) async fn create_agent_handler(
    State(state): State<AppState>,
    Json(body): Json<CreateAgentRequest>,
) -> Response {
    // 0 = immortal.
    let idle_timeout_secs = Some(body.idle_timeout_secs.unwrap_or(0));

    // Validate title shape + namespace availability (no name clash).
    if let Err(msg) = db::validate_agent_title(&body.title) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_title", &msg);
    }
    if let Err(msg) = db::check_agent_name_available(&state.pool, &body.title).await {
        return error_response(StatusCode::CONFLICT, "name_collision", &msg);
    }

    if state.config.limits.enabled {
        match db::check_persistent_agent_cap(&state.pool, state.config.limits.max_persistent_agents)
            .await
        {
            Ok(()) => {}
            Err(db::AgentCapError::Database(e)) => return db_error(e),
            Err(e @ db::AgentCapError::Reached { .. }) => {
                return error_response(
                    StatusCode::TOO_MANY_REQUESTS,
                    "agent_cap_reached",
                    &e.to_string(),
                );
            }
        }
    }

    // `model` remains a concrete/operator pin; explicit tiers use model_tier.
    // `model` is an `adapter::model` or `[models.*]` alias —
    // stored verbatim, resolved at turn time so config edits apply retroactively.
    if let Some(m) = body.model.as_deref() {
        if !state.is_valid_model_value(m) {
            return unknown_model_error(m);
        }
    }

    if let Some(tier) = body.model_tier.as_deref() {
        if !matches!(tier, "cheap" | "normal" | "powerful") {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_model_tier",
                "Expected cheap, normal or powerful",
            );
        }
        if body.model.is_some() {
            return error_response(
                StatusCode::BAD_REQUEST,
                "conflicting_model_binding",
                "Set model or model_tier, not both",
            );
        }
    }
    if let Some(e) = body.reasoning_effort.as_deref() {
        if !crate::config::is_valid_reasoning_effort(e) {
            return invalid_reasoning_effort_error("reasoning_effort");
        }
    }

    let agent = match db::create_agent_with_model_tier(
        &state.pool,
        &body.title,
        body.role.as_deref(),
        None,
        idle_timeout_secs,
        body.system_prompt.as_deref(),
        body.model.as_deref(),
        body.model_tier.as_deref(),
        body.reasoning_effort.as_deref(),
        false,
    )
    .await
    {
        Ok(a) => a,
        Err(e) => return super::validate::mutation_error(e),
    };

    // Create + chown the agent workspace dir so bash.user can write without sudo.
    if state.config.workspace.enabled {
        let agent_dir = std::path::PathBuf::from(&state.config.workspace.root)
            .join("agents")
            .join(&agent.id);
        if let Err(e) = crate::workspace::ensure_live_agent_dir(
            &state.pool,
            &agent_dir,
            &agent.id,
            state.config.tools.bash.user.as_deref(),
        )
        .await
        {
            tracing::warn!("Failed to create workspace for agent {}: {}", agent.id, e);
        }
    }

    events::emit(
        &state.events,
        SystemEvent::AgentSpawned {
            id: agent.id.clone(),
            parent_id: None,
            title: agent.title.clone(),
            role: agent.role.clone(),
            ephemeral_parent_id: None,
            avatar_path: None,
        },
    );

    (StatusCode::CREATED, Json(agent)).into_response()
}

pub(super) async fn update_agent_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(mut body): Json<UpdateAgentRequest>,
) -> Response {
    let agent = match require_live_agent(&state.pool, &id, "Cannot update a terminated agent").await
    {
        Ok(a) => a,
        Err(resp) => return resp,
    };

    // Normalize the mutually exclusive pair before locking/comparing changes.
    if let Some(Some(tier)) = body.model_tier.as_ref() {
        if !matches!(tier.as_str(), "cheap" | "normal" | "powerful") {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_model_tier",
                "Expected cheap, normal or powerful",
            );
        }
        if body.model.as_ref().is_some_and(Option::is_some) {
            return error_response(
                StatusCode::BAD_REQUEST,
                "conflicting_model_binding",
                "Set model or model_tier, not both",
            );
        }
        body.model = Some(None);
    } else if body.model.is_some() {
        body.model_tier = Some(None);
    }
    let old_title = agent.title.clone();
    let model_changing = body
        .model
        .as_ref()
        .is_some_and(|model| model.as_deref() != agent.model.as_deref())
        || body
            .model_tier
            .as_ref()
            .is_some_and(|tier| tier.as_deref() != agent.model_tier.as_deref());
    let title_changing = body
        .title
        .as_ref()
        .map(|t| t != &old_title)
        .unwrap_or(false);

    // `None` = field omitted (no change); compare with absent == empty.
    let system_prompt_changing = body
        .system_prompt
        .as_deref()
        .map(|new| new != agent.system_prompt.as_deref().unwrap_or(""))
        .unwrap_or(false);

    // Validate only on change — a no-op PUT must not collide with itself.
    if title_changing {
        let new_title = body.title.as_deref().unwrap();
        if let Err(msg) = db::validate_agent_title(new_title) {
            return error_response(StatusCode::BAD_REQUEST, "invalid_title", &msg);
        }
        if let Err(msg) =
            db::check_agent_name_available_except(&state.pool, new_title, Some(&id)).await
        {
            return error_response(StatusCode::CONFLICT, "name_collision", &msg);
        }
    }

    // Reject model typos synchronously, not as an errored next dispatch.
    // `null` clears to the tier default, so only a concrete value validates.
    if let Some(Some(m)) = body.model.as_ref() {
        if !state.is_valid_model_value(m) {
            return unknown_model_error(m);
        }
    }

    if let Some(Some(e)) = body.reasoning_effort.as_ref() {
        if !crate::config::is_valid_reasoning_effort(e) {
            return invalid_reasoning_effort_error("reasoning_effort");
        }
    }

    if let Some(Some(e)) = body.skill_scout_reasoning_effort.as_ref() {
        if !crate::config::is_valid_reasoning_effort(e) {
            return invalid_reasoning_effort_error("skill_scout_reasoning_effort");
        }
    }

    // Tier keywords are valid here too — the scout resolver
    // handles them (`resolve_scout_model_value`). `null` clears to default.
    if let Some(Some(m)) = body.skill_scout_model.as_ref() {
        let is_tier = matches!(m.as_str(), "cheap" | "normal" | "powerful");
        if !is_tier && !state.is_valid_model_value(m) {
            return unknown_model_error(m);
        }
    }

    let model_tier = body.model_tier;
    let fields = db::UpdateAgentFields {
        title: body.title,
        role: body.role,
        idle_timeout_secs: body.idle_timeout_secs,
        system_prompt: body.system_prompt,
        model: body.model,
        reasoning_effort: body.reasoning_effort,
        skill_scout_model: body.skill_scout_model,
        skill_scout_reasoning_effort: body.skill_scout_reasoning_effort,
        avatar_path: body.avatar_path,
        avatar_source_path: body.avatar_source_path,
        avatar_transform: body.avatar_transform,
    };

    let was_reconnecting = agent.status == AgentStatus::Reconnecting;
    let update_result = if model_changing {
        let _finalization = crate::interrupt::lock_finalization(&state.interrupt_map, &id).await;
        let current_status = match db::get_agent(&state.pool, &id).await {
            Ok(Some(current)) => current.status,
            Ok(None) => {
                return error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found")
            }
            Err(error) => return db_error(error),
        };
        let interrupts_active_turn = was_reconnecting
            || current_status == AgentStatus::Reconnecting
            || (current_status == AgentStatus::Executing
                && crate::interrupt::is_compacting(&state.interrupt_map, &id));
        let result =
            db::update_agent_with_model_tier(&state.pool, &id, &fields, model_tier.clone()).await;
        if interrupts_active_turn && matches!(result, Ok(Some(_))) {
            crate::interrupt::signal(
                &state.interrupt_map,
                &id,
                crate::interrupt::InterruptCause::ModelChanged,
            );
        }
        result
    } else {
        db::update_agent_with_model_tier(&state.pool, &id, &fields, model_tier.clone()).await
    };

    match update_result {
        Ok(Some(mut updated)) => {
            if updated.title != agent.title
                || updated.role != agent.role
                || updated.system_prompt != agent.system_prompt
                || updated.model != agent.model
                || updated.model_tier != agent.model_tier
                || updated.reasoning_effort != agent.reasoning_effort
                || updated.skill_scout_model != agent.skill_scout_model
                || updated.skill_scout_reasoning_effort != agent.skill_scout_reasoning_effort
                || updated.idle_timeout_secs != agent.idle_timeout_secs
                || updated.avatar_path != agent.avatar_path
                || updated.avatar_source_path != agent.avatar_source_path
                || updated.avatar_transform != agent.avatar_transform
            {
                events::emit(
                    &state.events,
                    SystemEvent::AgentUpdated {
                        id: updated.id.clone(),
                        title: updated.title.clone(),
                    },
                );
            }
            if model_changing
                && updated.status == AgentStatus::Errored
                && updated.ephemeral_parent_id.is_none()
                && !updated.error_message.as_deref().is_some_and(|message| {
                    message.contains(crate::dispatcher::COMPACTION_HALT_MESSAGE)
                })
            {
                match db::clear_agent_error(&state.pool, &id).await {
                    Ok(true) => {
                        updated.status = AgentStatus::Idle;
                        updated.error_message = None;
                        events::emit(
                            &state.events,
                            SystemEvent::AgentStatusChanged {
                                id: id.clone(),
                                status: "idle".to_string(),
                            },
                        );
                    }
                    Ok(false) => {}
                    Err(e) => tracing::warn!(
                        agent_id = %id,
                        error = %e,
                        "Failed to resume errored agent after model change"
                    ),
                }
            }

            // On rename, inject a system notice so the LLM adopts its new name.
            if title_changing {
                let notice = format!(
                    "[SYSTEM NOTICE] Your name has been changed from \"{}\" to \"{}\". Use the new name going forward.",
                    old_title, updated.title,
                );
                let msg = ChatMessage::user(notice);
                match db::append_history_message(
                    &state.pool,
                    &updated.id,
                    &msg,
                    None,
                    Some("system"),
                )
                .await
                {
                    Ok(row) => {
                        if let Some(entry) = events::history_entry_json(&msg, "system", &row) {
                            events::emit(
                                &state.events,
                                SystemEvent::AgentHistoryUpdated {
                                    agent_id: updated.id.clone(),
                                    entry,
                                },
                            );
                        }
                    }
                    Err(e) => {
                        tracing::warn!(agent_id = %updated.id, error = %e, "Failed to append rename notice to history");
                    }
                }
            }
            // Passive notice only, no dispatch; skip ephemeral forks (fan-out parity).
            if system_prompt_changing && updated.ephemeral_parent_id.is_none() {
                crate::api::settings::post_system_prompt_changed_notice(&state, &updated.id).await;
            }
            Json(updated).into_response()
        }
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(e) => super::validate::mutation_error(e),
    }
}

pub(super) async fn list_agents(
    State(state): State<AppState>,
    Query(query): Query<ListAgentsQuery>,
) -> Response {
    let status_filter = query
        .status
        .as_deref()
        .and_then(|s| s.parse::<AgentStatus>().ok());
    // Unparseable status filter → 400, not a silently unfiltered list.
    if query.status.is_some() && status_filter.is_none() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_status",
            "Invalid status filter. Use: idle, executing, reconnecting, errored, terminated",
        );
    }

    let include_terminated = status_filter.is_some() || query.include_terminated;

    match db::list_agents(&state.pool, status_filter, include_terminated).await {
        Ok(agents) => Json(agents).into_response(),
        Err(e) => db_error(e),
    }
}

pub(super) async fn get_agent(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match db::get_agent(&state.pool, &id).await {
        Ok(Some(agent)) => Json(agent).into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(e) => db_error(e),
    }
}

pub(super) async fn stop_agent_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match crate::lifecycle::stop_agent(
        &state.pool,
        &state.events,
        &state.config.workspace,
        &state.interrupt_map,
        &id,
    )
    .await
    {
        Ok(outcome) => Json(serde_json::json!({
            "stopped": true,
            "was_executing": outcome.was_executing,
            "obligations_failed": outcome.obligations_failed,
        }))
        .into_response(),
        Err(crate::lifecycle::StopError::NotFound) => {
            error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found")
        }
        Err(crate::lifecycle::StopError::AlreadyTerminated) => error_response(
            StatusCode::CONFLICT,
            "already_terminated",
            "Agent is terminated and cannot be stopped",
        ),
        Err(crate::lifecycle::StopError::Db(e)) => db_error(e),
    }
}

/// STOP ALL — best-effort `stop_agent` across every non-terminated agent.
/// Emits one `AgentsStoppedAll` on top of the per-agent `AgentStopped` events.
pub(super) async fn stop_all_handler(State(state): State<AppState>) -> Response {
    let agents = match db::list_agents(&state.pool, None, false).await {
        Ok(a) => a,
        Err(e) => return db_error(e),
    };

    let mut stopped = 0usize;
    let mut obligations_failed_total = 0usize;
    for agent in &agents {
        match crate::lifecycle::stop_agent(
            &state.pool,
            &state.events,
            &state.config.workspace,
            &state.interrupt_map,
            &agent.id,
        )
        .await
        {
            Ok(outcome) => {
                stopped += 1;
                obligations_failed_total += outcome.obligations_failed;
            }
            Err(crate::lifecycle::StopError::AlreadyTerminated) => {
                // Race: agent terminated between list and stop. Treat as skip.
            }
            Err(e) => {
                tracing::warn!(agent_id = %agent.id, error = %e, "stop_all: per-agent stop failed");
            }
        }
    }

    events::emit(&state.events, SystemEvent::AgentsStoppedAll { stopped });

    Json(serde_json::json!({
        "stopped": stopped,
        "obligations_failed_total": obligations_failed_total,
    }))
    .into_response()
}

/// Canvas-wide drain, ordered: Pass 1 fails every outbound ask/user callback
/// (cascading `callback_failed` into responder inboxes); Pass 2 drains all
/// inboxes, sweeping those cascades (dedup-guarded). Pause the dispatcher first.
pub(super) async fn clear_all_handler(State(state): State<AppState>) -> Response {
    let agents = match db::list_agents(&state.pool, None, false).await {
        Ok(a) => a,
        Err(e) => return db_error(e),
    };

    let mut outbound_callbacks_failed: usize = 0;
    let mut awaiting_user_callbacks_failed: usize = 0;

    // Pass 1: cascade-fail every agent's outbound obligations.
    for agent in &agents {
        match crate::lifecycle::fail_outgoing_asks_and_emit(
            &state.pool,
            &state.events,
            &state.config.workspace,
            &state.interrupt_map,
            &agent.id,
        )
        .await
        {
            Ok(n) => outbound_callbacks_failed += n,
            Err(e) => tracing::warn!(
                agent_id = %agent.id,
                error = %e,
                "clear_all: fail_outgoing_asks_and_emit failed"
            ),
        }
        awaiting_user_callbacks_failed +=
            crate::lifecycle::fail_user_callbacks_and_emit(&state.pool, &state.events, &agent.id)
                .await;
    }

    // Pass 2: drain every inbox (cascade byproducts + pre-existing work).
    let mut messages_deleted_total: u64 = 0;
    let mut inbound_callbacks_failed: u64 = 0;
    let mut auto_terminated_forks: u64 = 0;
    for agent in &agents {
        match crate::api::messages::clear_inbox_inner(&state, &agent.id).await {
            Ok(outcome) => {
                messages_deleted_total += outcome.deleted;
                inbound_callbacks_failed += outcome.callbacks_failed;
                auto_terminated_forks += outcome.auto_terminated_forks;
            }
            Err(e) => tracing::warn!(
                agent_id = %agent.id,
                error = %e,
                "clear_all: clear_inbox_inner failed"
            ),
        }
    }

    events::emit(
        &state.events,
        SystemEvent::AgentsInboxesCleared {
            agents_cleared: agents.len(),
            messages_deleted_total,
            outbound_callbacks_failed,
            awaiting_user_callbacks_failed,
            inbound_callbacks_failed,
            auto_terminated_forks,
        },
    );

    Json(serde_json::json!({
        "agents_cleared": agents.len(),
        "messages_deleted_total": messages_deleted_total,
        "outbound_callbacks_failed": outbound_callbacks_failed,
        "awaiting_user_callbacks_failed": awaiting_user_callbacks_failed,
        "inbound_callbacks_failed": inbound_callbacks_failed,
        "auto_terminated_forks": auto_terminated_forks,
    }))
    .into_response()
}

/// Clear `Errored` so the dispatcher re-picks the agent up. The unprocessed
/// message stays queued (same context on retry); delete it first via
/// `DELETE /agents/:id/inbox/:msg_id` to skip it.
pub(super) async fn retry_agent_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let agent = match db::get_agent(&state.pool, &id).await {
        Ok(Some(a)) => a,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(e) => return db_error(e),
    };

    // Ephemeral forks are terminated on LLM error (spawn callback failed),
    // never parked errored — a retried fork would be an unreapable ghost.
    if agent.ephemeral_parent_id.is_some() {
        return error_response(
            StatusCode::CONFLICT,
            "not_retryable",
            "Ephemeral forks cannot be retried",
        );
    }

    if agent.status != AgentStatus::Errored {
        return error_response(
            StatusCode::CONFLICT,
            "not_errored",
            "Agent is not in the errored state; retry only applies to errored agents",
        );
    }

    // Only a compaction halt earns truncation. Every other cause (missing
    // key, provider 5xx) leaves a history compaction can still summarize —
    // dropping rows there would destroy recoverable context.
    let halted_on_compaction = agent
        .error_message
        .as_deref()
        .is_some_and(|m| m.contains(crate::dispatcher::COMPACTION_HALT_MESSAGE));

    let (model, context_config) = {
        let overrides = state
            .model_context
            .read()
            .expect("model_context RwLock poisoned");
        let discovered = state
            .discovered_models
            .read()
            .unwrap_or_else(|p| p.into_inner());
        let models = state
            .models_overrides
            .read()
            .unwrap_or_else(|p| p.into_inner());
        let tiers = state.tiers.read().unwrap_or_else(|p| p.into_inner());
        let model = crate::dispatcher::resolve_agent_model_binding(
            agent.model.as_deref(),
            agent.model_tier.as_deref(),
            &state.config,
            &tiers,
        );
        let context_config = crate::dispatcher::resolve_agent_context_config(
            &model,
            &overrides,
            &discovered,
            &models,
            &state.config.context,
        );
        (model, context_config)
    };
    // The guard measures history + system prompt + tool schemas, so budgeting
    // history at the whole threshold leaves the retried turn tripping it
    // again; halving what the schemas leave covers the rest, which isn't
    // measurable here. The floor keeps a threshold under the fixed overhead
    // from wiping a history that truncation could never have rescued anyway.
    let reading_agent = crate::context::calibration::reading_agent(&agent);
    let ratio = crate::context::calibration::TokenRatio::for_agent(reading_agent, &model);
    ratio.restore(&state.pool, reading_agent, &model).await;
    let history_budget = {
        let schemas = crate::context::count_tools_def_tokens(&crate::tools::get_tool_definitions());
        // Thresholds are provider tokens; the history is counted in cl100k.
        let threshold = ratio.counted(context_config.compact_threshold);
        (threshold.saturating_sub(schemas) / 2).max(threshold / 4)
    };
    let dropped = if !halted_on_compaction {
        0
    } else {
        match crate::context::force_truncate_to_budget(
            &state.pool,
            &id,
            history_budget,
            &state.events,
        )
        .await
        {
            Ok(n) => n,
            Err(e) => return db_error(e),
        }
    };

    match db::clear_agent_error(&state.pool, &id).await {
        Ok(true) => {
            events::emit(
                &state.events,
                SystemEvent::AgentStatusChanged {
                    id: id.clone(),
                    status: "idle".to_string(),
                },
            );
            Json(serde_json::json!({ "retried": true, "history_rows_dropped": dropped }))
                .into_response()
        }
        Ok(false) => error_response(
            StatusCode::CONFLICT,
            "not_errored",
            "Agent left the errored state before retry could clear it",
        ),
        Err(e) => db_error(e),
    }
}

/// Restore a terminated persistent agent to `idle`: history kept, inbox
/// drained (wakes clean), workspace recreated empty (files don't survive).
/// Guards: 404 missing; 409 fork/not-terminated/name-taken; 429 cap reached.
pub(super) async fn restore_agent_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let _workspace_guard = crate::workspace::lock_agent_workspace(&id).await;
    let agent = match db::get_agent(&state.pool, &id).await {
        Ok(Some(a)) => a,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(e) => return db_error(e),
    };

    // Ephemeral forks answer one question and die — never revivable.
    match db::is_revivable(&state.pool, &id).await {
        Ok(true) => {}
        Ok(false) => {
            return error_response(
                StatusCode::CONFLICT,
                "not_revivable",
                "Agent cannot be restored (ephemeral forks are not revivable)",
            )
        }
        Err(e) => return db_error(e),
    }

    if agent.status != AgentStatus::Terminated {
        return error_response(
            StatusCode::CONFLICT,
            "not_terminated",
            "Agent is not terminated; restore only applies to terminated agents",
        );
    }

    // Restore counts against the persistent-agent cap like a fresh spawn.
    if state.config.limits.enabled {
        match db::check_persistent_agent_cap(&state.pool, state.config.limits.max_persistent_agents)
            .await
        {
            Ok(()) => {}
            Err(db::AgentCapError::Database(e)) => return db_error(e),
            Err(e @ db::AgentCapError::Reached { .. }) => {
                return error_response(
                    StatusCode::TOO_MANY_REQUESTS,
                    "agent_cap_reached",
                    &e.to_string(),
                );
            }
        }
    }

    // Drain the inbox BEFORE flipping to idle, or the dispatcher re-picks
    // the stale backlog immediately. Cascade is idempotent.
    if let Err(e) = crate::api::messages::clear_inbox_inner(&state, &id).await {
        return db_error(e);
    }

    // A failed or cancelled earlier cleanup must not leave old private files
    // in a newly restored workspace. The per-id lock also waits for an
    // already-running cleanup before the status flips back to idle.
    if state.config.workspace.enabled {
        let dir = std::path::PathBuf::from(&state.config.workspace.root)
            .join("agents")
            .join(&id);
        let cleaned = match std::fs::symlink_metadata(&dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
            Ok(_) => crate::workspace::remove_agent_dir(&dir, &id),
            Err(_) => false,
        };
        if !cleaned {
            tracing::warn!(agent_id = %id, "restore: stale workspace cleanup failed; retry required");
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "workspace_cleanup_failed",
                "Could not clear the old private workspace; retry restore",
            );
        }
    }

    match db::restore_agent(&state.pool, &id).await {
        Ok(true) => {}
        Ok(false) => {
            return error_response(
                StatusCode::CONFLICT,
                "not_terminated",
                "Agent left the terminated state before restore could complete",
            )
        }
        Err(e) => return db_error(e),
    }

    let agent = match db::get_agent(&state.pool, &id).await {
        Ok(Some(agent)) => agent,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(error) => return db_error(error),
    };

    // Workspace was removed on termination; recreate empty for file tools.
    if state.config.workspace.enabled {
        let agent_dir = std::path::PathBuf::from(&state.config.workspace.root)
            .join("agents")
            .join(&agent.id);
        if let Err(e) = crate::workspace::ensure_agent_owned_dir(
            &agent_dir,
            state.config.tools.bash.user.as_deref(),
        ) {
            tracing::warn!(
                "Failed to recreate workspace for restored agent {}: {}",
                agent.id,
                e
            );
        }
    }

    events::emit(
        &state.events,
        SystemEvent::AgentRestored {
            id: agent.id.clone(),
            title: agent.title.clone(),
            role: agent.role.clone(),
            avatar_path: agent.avatar_path.clone(),
        },
    );
    // Must follow `AgentRestored` so status-only consumers see an existing node.
    events::emit(
        &state.events,
        SystemEvent::AgentStatusChanged {
            id: agent.id.clone(),
            status: AgentStatus::Idle.as_str().to_string(),
        },
    );

    Json(serde_json::json!({ "restored": true })).into_response()
}

#[derive(serde::Deserialize)]
pub(super) struct ContinueConversationRequest {
    /// Optional explicit name; omitted → `"<title> (continued)"`, uniquified.
    #[serde(default)]
    title: Option<String>,
}

/// Auto-derive `"<base> (<noun>)"` / `"<base> (<noun> N)"`, uniquified against
/// existing agent names. `Err` is a ready HTTP response (409 or DB 500).
async fn derive_suffixed_title(
    pool: &sqlx::SqlitePool,
    base: &str,
    noun: &str,
) -> Result<String, Response> {
    for n in 1..=99u32 {
        let suffix = if n == 1 {
            format!(" ({noun})")
        } else {
            format!(" ({noun} {n})")
        };
        let candidate = db::suffixed_agent_title(base, &suffix);
        // Auto-derived names still need validation (suffix trim can empty it out).
        if db::validate_agent_title(&candidate).is_err() {
            continue;
        }
        // Retry on taken; bail on DB error — don't mask a 500 as 409.
        match db::is_agent_name_available(pool, &candidate).await {
            Ok(true) => return Ok(candidate),
            Ok(false) => continue,
            Err(e) => return Err(db_error(e)),
        }
    }
    // All 99 suffixes taken — surface a clean conflict.
    Err(error_response(
        StatusCode::CONFLICT,
        "name_collision",
        "Could not derive a free name; pass an explicit title",
    ))
}

/// `POST /agents/{fork_id}/continue` — materializes an ephemeral ask as a new
/// persistent agent inheriting its full conversation (works on terminated
/// forks too). Guards: 404 missing; 400 not-a-fork; 409 collision; 429 cap.
pub(super) async fn continue_conversation_handler(
    State(state): State<AppState>,
    Path(fork_id): Path<String>,
    Json(body): Json<ContinueConversationRequest>,
) -> Response {
    let exchange = match db::get_ask_exchange(&state.pool, &fork_id).await {
        Ok(exchange) => Some(exchange),
        Err(db::AskExchangeError::NotAsk) => None,
        Err(error) => return super::ask_exchange::exchange_error(error),
    };
    if let Some(exchange) = &exchange {
        if let Some(id) = &exchange.state.promoted_agent_id {
            return match db::get_agent(&state.pool, id).await {
                Ok(Some(agent)) => (StatusCode::CREATED, Json(agent)).into_response(),
                Ok(None) => error_response(
                    StatusCode::NOT_FOUND,
                    "not_found",
                    "Continued agent not found",
                ),
                Err(error) => db_error(error),
            };
        }
        if exchange
            .turns
            .last()
            .is_some_and(|turn| turn.status == db::CallbackStatus::Pending)
        {
            return super::ask_exchange::exchange_error(db::AskExchangeError::Pending);
        }
    }
    let source_fork_id = exchange
        .as_ref()
        .map(|e| e.state.latest_fork_id.as_str())
        .unwrap_or(&fork_id);
    let fork = match db::get_agent(&state.pool, source_fork_id).await {
        Ok(Some(a)) => a,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Ask not found"),
        Err(e) => return db_error(e),
    };

    // Only an ephemeral fork carries a snapshot to materialize from.
    if fork.ephemeral_parent_id.is_none() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "not_a_fork",
            "Only an ephemeral ask can be continued into a new agent",
        );
    }

    let (agent, created) = if exchange.is_some() {
        if let Some(title) = &body.title {
            if let Err(msg) = db::validate_agent_title(title) {
                return error_response(StatusCode::BAD_REQUEST, "invalid_title", &msg);
            }
        }
        match db::promote_ask_exchange(
            &state.pool,
            &fork_id,
            body.title.as_deref(),
            state
                .config
                .limits
                .enabled
                .then_some(state.config.limits.max_persistent_agents),
        )
        .await
        {
            Ok(result) => result,
            Err(db::AskExchangeError::Database(error)) => {
                return super::validate::mutation_error(error)
            }
            Err(error) => return super::ask_exchange::exchange_error(error),
        }
    } else {
        let title = match body.title {
            Some(t) => {
                if let Err(msg) = db::validate_agent_title(&t) {
                    return error_response(StatusCode::BAD_REQUEST, "invalid_title", &msg);
                }
                if let Err(msg) = db::check_agent_name_available(&state.pool, &t).await {
                    return error_response(StatusCode::CONFLICT, "name_collision", &msg);
                }
                t
            }
            None => match derive_suffixed_title(&state.pool, &fork.title, "continued").await {
                Ok(t) => t,
                Err(resp) => return resp,
            },
        };
        if state.config.limits.enabled {
            match db::check_persistent_agent_cap(
                &state.pool,
                state.config.limits.max_persistent_agents,
            )
            .await
            {
                Ok(()) => {}
                Err(db::AgentCapError::Database(e)) => return db_error(e),
                Err(e @ db::AgentCapError::Reached { .. }) => {
                    return error_response(
                        StatusCode::TOO_MANY_REQUESTS,
                        "agent_cap_reached",
                        &e.to_string(),
                    )
                }
            }
        }
        match db::materialize_persistent_fork(&state.pool, &fork, &title).await {
            Ok(agent) => (agent, true),
            Err(error) => return super::validate::mutation_error(error),
        }
    };
    if !created {
        return (StatusCode::CREATED, Json(agent)).into_response();
    }

    // Fresh empty workspace: inherited history may reference files it lacks.
    if state.config.workspace.enabled {
        let agent_dir = std::path::PathBuf::from(&state.config.workspace.root)
            .join("agents")
            .join(&agent.id);
        if let Err(e) = crate::workspace::ensure_live_agent_dir(
            &state.pool,
            &agent_dir,
            &agent.id,
            state.config.tools.bash.user.as_deref(),
        )
        .await
        {
            tracing::warn!(
                "Failed to create workspace for continued agent {}: {}",
                agent.id,
                e
            );
        }
    }

    events::emit(
        &state.events,
        SystemEvent::AgentSpawned {
            id: agent.id.clone(),
            parent_id: agent.parent_id.clone(),
            title: agent.title.clone(),
            role: agent.role.clone(),
            ephemeral_parent_id: None,
            avatar_path: agent.avatar_path.clone(),
        },
    );
    // AgentSpawned carries no workstream; without this, clients cluster the
    // continued agent wrong until the next /graph fetch.
    if let Some(ws) = agent.workstream.clone() {
        events::emit(
            &state.events,
            SystemEvent::AgentWorkstreamEntered {
                id: agent.id.clone(),
                workstream: ws,
            },
        );
    }

    (StatusCode::CREATED, Json(agent)).into_response()
}

#[derive(serde::Deserialize)]
pub(super) struct DuplicateAgentRequest {
    /// Optional explicit name; omitted → `"<title> (copy)"`, uniquified.
    #[serde(default)]
    title: Option<String>,
    /// Inclusive history cutoff: copy only rows with `seq <= up_to_seq`.
    #[serde(default)]
    up_to_seq: Option<i64>,
}

/// `POST /agents/{id}/duplicate` — clones a live persistent agent: config,
/// avatar, full history plus a duplicate notice, and integration/skill
/// attachments. Guards: 404 missing; 400 terminated/fork; 409 collision; 429 cap.
pub(super) async fn duplicate_agent_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<DuplicateAgentRequest>,
) -> Response {
    let source = match crate::api::require_live_persistent_agent(
        &state.pool,
        &id,
        "duplicate_source",
        "Agent not found",
        "Cannot duplicate a terminated agent — restore it first",
        "Cannot duplicate an ephemeral fork — continue it into a persistent agent instead",
    )
    .await
    {
        Ok(a) => a,
        Err(resp) => return resp,
    };

    let title = match body.title {
        Some(t) => {
            if let Err(msg) = db::validate_agent_title(&t) {
                return error_response(StatusCode::BAD_REQUEST, "invalid_title", &msg);
            }
            if let Err(msg) = db::check_agent_name_available(&state.pool, &t).await {
                return error_response(StatusCode::CONFLICT, "name_collision", &msg);
            }
            t
        }
        None => match derive_suffixed_title(&state.pool, &source.title, "copy").await {
            Ok(t) => t,
            Err(resp) => return resp,
        },
    };

    // A duplicate is a fresh persistent agent; counts against the cap.
    if state.config.limits.enabled {
        match db::check_persistent_agent_cap(&state.pool, state.config.limits.max_persistent_agents)
            .await
        {
            Ok(()) => {}
            Err(db::AgentCapError::Database(e)) => return db_error(e),
            Err(e @ db::AgentCapError::Reached { .. }) => {
                return error_response(
                    StatusCode::TOO_MANY_REQUESTS,
                    "agent_cap_reached",
                    &e.to_string(),
                );
            }
        }
    }

    let agent =
        match db::duplicate_persistent_agent(&state.pool, &source, &title, body.up_to_seq).await {
            Ok(a) => a,
            Err(e) => return super::validate::mutation_error(e),
        };

    // Fresh empty workspace: copied history may reference files it lacks.
    if state.config.workspace.enabled {
        let agent_dir = std::path::PathBuf::from(&state.config.workspace.root)
            .join("agents")
            .join(&agent.id);
        if let Err(e) = crate::workspace::ensure_live_agent_dir(
            &state.pool,
            &agent_dir,
            &agent.id,
            state.config.tools.bash.user.as_deref(),
        )
        .await
        {
            tracing::warn!(
                "Failed to create workspace for duplicated agent {}: {}",
                agent.id,
                e
            );
        }
    }

    events::emit(
        &state.events,
        SystemEvent::AgentSpawned {
            id: agent.id.clone(),
            parent_id: agent.parent_id.clone(),
            title: agent.title.clone(),
            role: agent.role.clone(),
            ephemeral_parent_id: None,
            avatar_path: agent.avatar_path.clone(),
        },
    );
    // AgentSpawned carries no workstream; without this, clients cluster the
    // copy wrong until the next /graph fetch.
    if let Some(ws) = agent.workstream.clone() {
        events::emit(
            &state.events,
            SystemEvent::AgentWorkstreamEntered {
                id: agent.id.clone(),
                workstream: ws,
            },
        );
    }

    (StatusCode::CREATED, Json(agent)).into_response()
}

#[derive(serde::Deserialize)]
pub(super) struct RevertAgentRequest {
    /// Delete own history rows with `seq >= from_seq` (a positive row seq).
    from_seq: i64,
}

/// Wait for an interrupted turn to finish persisting (status leaves
/// Executing/Reconnecting). False on timeout — the turn is stuck in a
/// long tool call the interrupt can't reach yet.
async fn wait_for_turn_settled(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
) -> Result<bool, sqlx::Error> {
    for _ in 0..100 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        match db::get_agent(pool, agent_id).await? {
            Some(a) if matches!(a.status, AgentStatus::Executing | AgentStatus::Reconnecting) => {}
            _ => return Ok(true),
        }
    }
    Ok(false)
}

/// `POST /agents/{id}/revert` — rewind the conversation to just before
/// `from_seq`: capture its row UUID, stop any in-flight turn, wait for it to
/// settle, clear the queued inbox, resolve any compaction re-sequencing, then
/// delete from the row's current seq. Emits `agent.history_reverted` so clients
/// drop cached history and refetch.
pub(super) async fn revert_agent_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<RevertAgentRequest>,
) -> Response {
    if body.from_seq <= 0 {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_from_seq",
            "from_seq must be a positive history seq",
        );
    }
    if let Err(resp) = crate::api::require_live_persistent_agent(
        &state.pool,
        &id,
        "revert_target",
        "Agent not found",
        "Cannot revert a terminated agent — restore it first",
        "Cannot revert an ephemeral fork",
    )
    .await
    {
        return resp;
    }

    let anchor_id = match db::get_history_row_id_by_seq(&state.pool, &id, body.from_seq).await {
        Ok(Some(row_id)) => Some(row_id),
        Ok(None) => match db::get_latest_history_rowid(&state.pool, &id).await {
            Ok(latest) if latest.is_none_or(|seq| body.from_seq > seq) => None,
            Ok(_) => {
                return error_response(
                    StatusCode::CONFLICT,
                    "revert_anchor_changed",
                    "History changed before the reset could start — refresh and retry",
                )
            }
            Err(error) => return db_error(error),
        },
        Err(error) => return db_error(error),
    };

    reset_history(state, id, anchor_id, body.from_seq, None).await
}

/// `POST /agents/{id}/history/{message_id}/rewind` prepares one's own ordinary message for editing.
pub(super) async fn rewind_owned_message_handler(
    State(state): State<AppState>,
    crate::api::auth::CurrentUser(user): crate::api::auth::CurrentUser,
    Path((id, message_id)): Path<(String, String)>,
) -> Response {
    if let Err(response) = crate::api::require_live_persistent_agent(
        &state.pool,
        &id,
        "revert_target",
        "Agent not found",
        "Cannot revert a terminated agent — restore it first",
        "Cannot revert an ephemeral fork",
    )
    .await
    {
        return response;
    }
    let (anchor_id, seq) =
        match db::get_owned_history_anchor(&state.pool, &id, &message_id, &user.id).await {
            Ok(Some(anchor)) => anchor,
            Ok(None) => {
                return error_response(
                    StatusCode::NOT_FOUND,
                    "editable_message_not_found",
                    "Editable message not found — refresh the conversation",
                )
            }
            Err(error) => return db_error(error),
        };
    reset_history(state, id, Some(anchor_id), seq, Some((message_id, user.id))).await
}

async fn reset_history(
    state: AppState,
    id: String,
    anchor_id: Option<String>,
    from_seq: i64,
    owner: Option<(String, String)>,
) -> Response {
    let finalization = crate::interrupt::lock_finalization(&state.interrupt_map, &id).await;
    if let Some((message_id, user_id)) = &owner {
        match db::get_owned_history_anchor(&state.pool, &id, message_id, user_id).await {
            Ok(Some((actual, _))) if Some(&actual) == anchor_id.as_ref() => {}
            Ok(_) => return error_response(
                StatusCode::CONFLICT,
                "revert_anchor_changed",
                "Editable message changed before the reset could stop the turn — refresh and retry",
            ),
            Err(error) => return db_error(error),
        }
    }
    if let Some(anchor_id) = anchor_id.as_deref() {
        match db::get_history_row_seq_by_id(&state.pool, &id, anchor_id).await {
            Ok(Some(_)) => {}
            Ok(None) => return error_response(
                StatusCode::CONFLICT,
                "revert_anchor_changed",
                "History was compacted before the reset could stop the turn — refresh and retry",
            ),
            Err(error) => return db_error(error),
        }
    }
    let stop = match crate::lifecycle::stop_agent_with_finalization(
        &state.pool,
        &state.events,
        &state.config.workspace,
        &state.interrupt_map,
        &id,
        finalization,
    )
    .await
    {
        Ok(o) => o,
        Err(crate::lifecycle::StopError::NotFound) => {
            return error_response(
                StatusCode::NOT_FOUND,
                "revert_target_not_found",
                "Agent not found",
            )
        }
        Err(crate::lifecycle::StopError::AlreadyTerminated) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "revert_target_terminated",
                "Cannot revert a terminated agent — restore it first",
            )
        }
        Err(crate::lifecycle::StopError::Db(e)) => return db_error(e),
    };

    // The interrupted turn persists its partial rows asynchronously, and the
    // dispatcher re-dispatches the instant it settles while messages remain
    // queued. Loop settle→clear-inbox→re-check until no turn is mid-flight
    // AND no dispatch fuel remains, so nothing writes across the delete.
    let mut needs_wait = stop.was_executing;
    let mut inbox_cleared: u64 = 0;
    let mut settled = false;
    for _ in 0..3 {
        if needs_wait {
            match wait_for_turn_settled(&state.pool, &id).await {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => return db_error(e),
            }
        }
        if let Some((message_id, user_id)) = &owner {
            match db::get_owned_history_anchor(&state.pool, &id, message_id, user_id).await {
                Ok(Some((actual, _))) if Some(&actual) == anchor_id.as_ref() => {}
                Ok(_) => {
                    return error_response(
                        StatusCode::CONFLICT,
                        "revert_anchor_changed",
                        "Editable message changed while the turn settled — refresh and retry",
                    )
                }
                Err(error) => return db_error(error),
            }
        }
        match crate::api::messages::clear_inbox_inner(&state, &id).await {
            Ok(o) => inbox_cleared += o.deleted,
            Err(e) => return db_error(e),
        }
        match db::get_agent(&state.pool, &id).await {
            Ok(Some(a)) if a.status == AgentStatus::Terminated => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "revert_target_terminated",
                    "Agent terminated mid-revert",
                );
            }
            Ok(Some(a))
                if matches!(a.status, AgentStatus::Executing | AgentStatus::Reconnecting) =>
            {
                // A dispatcher tick grabbed a message between settle + clear.
                crate::interrupt::signal(
                    &state.interrupt_map,
                    &id,
                    crate::interrupt::InterruptCause::OperatorStop,
                );
                needs_wait = true;
            }
            Ok(Some(_)) => {
                settled = true;
                break;
            }
            Ok(None) => {
                return error_response(
                    StatusCode::NOT_FOUND,
                    "revert_target_not_found",
                    "Agent deleted mid-revert",
                );
            }
            Err(e) => return db_error(e),
        }
    }
    if !settled {
        return error_response(
            StatusCode::CONFLICT,
            "revert_timeout",
            "Agent is still finishing its turn — retry in a moment",
        );
    }

    let (deleted, effective_from_seq) = match anchor_id {
        Some(anchor_id) => match match &owner {
            Some((message_id, user_id)) => {
                db::revert_owned_history_from_anchor(
                    &state.pool,
                    &id,
                    &anchor_id,
                    message_id,
                    user_id,
                )
                .await
            }
            None => db::revert_history_from_row_id(&state.pool, &id, &anchor_id).await,
        } {
            Ok(Some(outcome)) => outcome,
            Ok(None) => {
                return error_response(
                    StatusCode::CONFLICT,
                    "revert_anchor_changed",
                    "History was compacted while the turn settled — refresh and retry",
                )
            }
            Err(error) => return db_error(error),
        },
        None => (0, from_seq),
    };

    // The turn that poisoned an errored agent was just deleted — make it
    // dispatchable again.
    match db::clear_agent_error(&state.pool, &id).await {
        Ok(true) => {
            events::emit(
                &state.events,
                SystemEvent::AgentStatusChanged {
                    id: id.clone(),
                    status: "idle".to_string(),
                },
            );
        }
        Ok(false) => {}
        Err(e) => return db_error(e),
    }

    events::emit(
        &state.events,
        SystemEvent::HistoryReverted {
            agent_id: id.clone(),
            from_seq: effective_from_seq,
            deleted,
        },
    );

    Json(serde_json::json!({
        "deleted": deleted,
        "inbox_cleared": inbox_cleared,
    }))
    .into_response()
}

pub(super) async fn terminate_agent(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match db::get_agent(&state.pool, &id).await {
        Ok(Some(_)) => {}
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(e) => return db_error(e),
    };

    let outcome = match crate::lifecycle::terminate(
        &state.pool,
        &state.events,
        &state.config.workspace,
        &state.interrupt_map,
        &id,
        "forced",
    )
    .await
    {
        Ok(o) => o,
        Err(e) => return db_error(e),
    };

    if !outcome.transitioned && !outcome.workspace_removed && outcome.workspace_cleaned {
        return error_response(
            StatusCode::CONFLICT,
            "already_terminated",
            "Agent is already terminated",
        );
    }

    let status = if outcome.workspace_cleaned {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    (
        status,
        Json(serde_json::json!({
            "terminated": true,
            "workspace_cleaned": outcome.workspace_cleaned,
            "obligations_failed": outcome.obligations_failed,
        })),
    )
        .into_response()
}
