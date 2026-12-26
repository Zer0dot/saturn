use super::validate::{
    invalid_reasoning_effort_error, mutation_error, unknown_model_error, validate_tier_binding,
};
use super::{post_notice, ListAgentsQuery};
use crate::api::{
    ensure_agent_exists, require_live_agent, require_live_persistent_agent, ApiError, AppState,
};
use crate::db::{self, AgentStatus};
use crate::events::{self, SystemEvent};
use crate::lifecycle::{self, StopError};
use crate::prefix::notice::{inert, quoted_name};
use crate::prefix::NoticeKind;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;
use std::path::PathBuf;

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
    tool_scout_model: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    tool_scout_reasoning_effort: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    approval_scout_model: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    approval_scout_reasoning_effort: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    avatar_path: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    avatar_source_path: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    avatar_transform: Option<Option<db::AvatarTransform>>,
}

async fn agent_or_404(pool: &sqlx::SqlitePool, id: &str) -> Result<db::Agent, ApiError> {
    db::get_agent(pool, id)
        .await?
        .ok_or_else(ApiError::agent_not_found)
}

fn agent_dir(state: &AppState, id: &str) -> PathBuf {
    PathBuf::from(&state.config.workspace.root)
        .join("agents")
        .join(id)
}

fn halted_on_compaction(agent: &db::Agent) -> bool {
    agent
        .error_message
        .as_deref()
        .is_some_and(|m| m.contains(crate::dispatcher::COMPACTION_HALT_MESSAGE))
}

async fn validate_new_title(pool: &sqlx::SqlitePool, title: &str) -> Result<(), ApiError> {
    db::validate_agent_title(title).map_err(|msg| ApiError::bad_request("invalid_title", msg))?;
    db::check_agent_name_available(pool, title)
        .await
        .map_err(|msg| ApiError::conflict("name_collision", msg))
}

async fn check_agent_cap(state: &AppState) -> Result<(), ApiError> {
    let limits = &state.config.limits;
    if !limits.enabled {
        return Ok(());
    }
    db::check_persistent_agent_cap(&state.pool, limits.max_persistent_agents)
        .await
        .map_err(|error| match error {
            db::AgentCapError::Database(e) => e.into(),
            e @ db::AgentCapError::Reached { .. } => ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "agent_cap_reached",
                e.to_string(),
            ),
        })
}

pub(super) async fn create_agent_handler(
    State(state): State<AppState>,
    Json(body): Json<CreateAgentRequest>,
) -> Result<Response, ApiError> {
    validate_new_title(&state.pool, &body.title).await?;
    check_agent_cap(&state).await?;

    // `model` is stored verbatim and resolved at turn time; tiers use model_tier.
    if let Some(m) = body.model.as_deref() {
        if !state.is_valid_model_value(m) {
            return Err(unknown_model_error(m));
        }
    }
    if let Some(tier) = body.model_tier.as_deref() {
        validate_tier_binding(tier, body.model.is_some())?;
    }
    if let Some(e) = body.reasoning_effort.as_deref() {
        if !crate::config::is_valid_reasoning_effort(e) {
            return Err(invalid_reasoning_effort_error("reasoning_effort"));
        }
    }

    let agent = db::create_agent(
        &state.pool,
        db::NewAgent {
            role: body.role.as_deref(),
            // 0 = immortal.
            idle_timeout_secs: Some(body.idle_timeout_secs.unwrap_or(0)),
            system_prompt: body.system_prompt.as_deref(),
            model: body.model.as_deref(),
            model_tier: body.model_tier.as_deref(),
            reasoning_effort: body.reasoning_effort.as_deref(),
            ..db::NewAgent::new(&body.title)
        },
    )
    .await
    .map_err(mutation_error)?;
    Ok(announce_new_agent(&state, agent, "new").await)
}

pub(super) async fn update_agent_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(mut body): Json<UpdateAgentRequest>,
) -> Result<Response, ApiError> {
    let agent = match require_live_agent(&state.pool, &id, "Cannot update a terminated agent").await
    {
        Ok(a) => a,
        Err(resp) => return Ok(resp),
    };

    // Normalize the mutually exclusive pair before locking/comparing changes.
    if let Some(Some(tier)) = body.model_tier.as_ref() {
        validate_tier_binding(tier, body.model.as_ref().is_some_and(Option::is_some))?;
        body.model = Some(None);
    } else if body.model.is_some() {
        body.model_tier = Some(None);
    }
    let model_changing = body
        .model
        .as_ref()
        .is_some_and(|model| model.as_deref() != agent.model.as_deref())
        || body
            .model_tier
            .as_ref()
            .is_some_and(|tier| tier.as_deref() != agent.model_tier.as_deref());
    // An omitted prompt is no change; an absent stored one compares as empty.
    let system_prompt_changing = body
        .system_prompt
        .as_deref()
        .is_some_and(|new| new != agent.system_prompt.as_deref().unwrap_or(""));

    // Validate only on change — a no-op PUT must not collide with itself.
    let new_title = body.title.as_deref().filter(|t| *t != agent.title);
    let title_changing = new_title.is_some();
    if let Some(new_title) = new_title {
        db::validate_agent_title(new_title)
            .map_err(|msg| ApiError::bad_request("invalid_title", msg))?;
        db::check_agent_name_available_except(&state.pool, new_title, Some(&id))
            .await
            .map_err(|msg| ApiError::conflict("name_collision", msg))?;
    }

    // `null` clears to the tier default, so only a concrete value validates.
    if let Some(Some(m)) = body.model.as_ref() {
        if !state.is_valid_model_value(m) {
            return Err(unknown_model_error(m));
        }
    }
    for (field, effort) in [
        ("reasoning_effort", &body.reasoning_effort),
        (
            "skill_scout_reasoning_effort",
            &body.skill_scout_reasoning_effort,
        ),
        (
            "tool_scout_reasoning_effort",
            &body.tool_scout_reasoning_effort,
        ),
        (
            "approval_scout_reasoning_effort",
            &body.approval_scout_reasoning_effort,
        ),
    ] {
        if let Some(Some(e)) = effort {
            if !crate::config::is_valid_reasoning_effort(e) {
                return Err(invalid_reasoning_effort_error(field));
            }
        }
    }
    for model in [
        &body.skill_scout_model,
        &body.tool_scout_model,
        &body.approval_scout_model,
    ] {
        let Some(Some(m)) = model else { continue };
        if m != "@chat" && !state.is_valid_scout_model(m) {
            return Err(unknown_model_error(m));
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
        tool_scout_model: body.tool_scout_model,
        tool_scout_reasoning_effort: body.tool_scout_reasoning_effort,
        approval_scout_model: body.approval_scout_model,
        approval_scout_reasoning_effort: body.approval_scout_reasoning_effort,
        avatar_path: body.avatar_path,
        avatar_source_path: body.avatar_source_path,
        avatar_transform: body.avatar_transform,
    };

    let result = if model_changing {
        let _finalization = crate::interrupt::lock_finalization(&state.interrupt_map, &id).await;
        let current_status = agent_or_404(&state.pool, &id).await?.status;
        let interrupts_active_turn = agent.status == AgentStatus::Reconnecting
            || current_status == AgentStatus::Reconnecting
            || (current_status == AgentStatus::Executing
                && crate::interrupt::is_compacting(&state.interrupt_map, &id));
        let result = db::update_agent_with_model_tier(&state.pool, &id, &fields, model_tier).await;
        if interrupts_active_turn && matches!(result, Ok(Some(_))) {
            crate::interrupt::signal(
                &state.interrupt_map,
                &id,
                crate::interrupt::InterruptCause::ModelChanged,
            );
        }
        result
    } else {
        db::update_agent_with_model_tier(&state.pool, &id, &fields, model_tier).await
    };
    let mut updated = result
        .map_err(mutation_error)?
        .ok_or_else(ApiError::agent_not_found)?;

    if updated.title != agent.title
        || updated.role != agent.role
        || updated.system_prompt != agent.system_prompt
        || updated.model != agent.model
        || updated.model_tier != agent.model_tier
        || updated.reasoning_effort != agent.reasoning_effort
        || updated.skill_scout_model != agent.skill_scout_model
        || updated.skill_scout_reasoning_effort != agent.skill_scout_reasoning_effort
        || updated.tool_scout_model != agent.tool_scout_model
        || updated.tool_scout_reasoning_effort != agent.tool_scout_reasoning_effort
        || updated.approval_scout_model != agent.approval_scout_model
        || updated.approval_scout_reasoning_effort != agent.approval_scout_reasoning_effort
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
        && !halted_on_compaction(&updated)
    {
        match db::clear_agent_error(&state.pool, &id).await {
            Ok(true) => {
                updated.status = AgentStatus::Idle;
                updated.error_message = None;
                events::emit(
                    &state.events,
                    SystemEvent::status_changed(id.clone(), AgentStatus::Idle),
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
    if title_changing {
        let notice = format!(
            "Your name has been changed from \"{}\" to \"{}\". Use the new name going forward.",
            quoted_name(&agent.title),
            quoted_name(&updated.title),
        );
        post_notice(&state, &updated.id, NoticeKind::Identity, &notice).await;
    }
    let role = updated.role.as_deref().unwrap_or_default();
    if role != agent.role.as_deref().unwrap_or_default() {
        let notice = role_notice(role);
        post_notice(&state, &updated.id, NoticeKind::Identity, &notice).await;
    }
    // Passive notice only, no dispatch; skip ephemeral forks (fan-out parity).
    if system_prompt_changing && updated.ephemeral_parent_id.is_none() {
        crate::api::settings::post_system_prompt_changed_notice(&state, &updated.id).await;
    }
    Ok(Json(updated).into_response())
}

/// Tells a role with its line breaks, or how much of it is left out.
fn role_notice(role: &str) -> String {
    const MAX: usize = 8_000;
    if role.is_empty() {
        return "Your role has been removed.".to_owned();
    }
    let shown: String = role.chars().take(MAX).collect();
    let shown = inert(&shown.replace('\n', "\\n"));
    let cut = match role.chars().count().saturating_sub(MAX) {
        0 => String::new(),
        left => format!("… ({left} more characters)"),
    };
    format!("Your role has been changed to: {shown}{cut}")
}

pub(super) async fn list_agents(
    State(state): State<AppState>,
    Query(query): Query<ListAgentsQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let status_filter = query
        .status
        .as_deref()
        .and_then(|s| s.parse::<AgentStatus>().ok());
    if query.status.is_some() && status_filter.is_none() {
        return Err(ApiError::bad_request(
            "invalid_status",
            "Invalid status filter. Use: idle, executing, reconnecting, errored, terminated",
        ));
    }
    let include_terminated = status_filter.is_some() || query.include_terminated;
    let agents = db::list_agents(&state.pool, status_filter, include_terminated).await?;
    Ok(Json(agents))
}

pub(super) async fn get_agent(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    Ok(Json(agent_or_404(&state.pool, &id).await?))
}

pub(super) async fn stop_agent_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let outcome = lifecycle::stop_agent(
        &state.pool,
        &state.events,
        &state.config.workspace,
        &state.interrupt_map,
        &id,
    )
    .await
    .map_err(|error| match error {
        StopError::NotFound => ApiError::agent_not_found(),
        StopError::AlreadyTerminated => ApiError::conflict(
            "already_terminated",
            "Agent is terminated and cannot be stopped",
        ),
        StopError::Db(e) => e.into(),
    })?;
    Ok(Json(json!({
        "stopped": true,
        "was_executing": outcome.was_executing,
        "obligations_failed": outcome.obligations_failed,
    })))
}

/// Best-effort `stop_agent` across every non-terminated agent, then one
/// `AgentsStoppedAll` on top of the per-agent `AgentStopped` events.
pub(super) async fn stop_all_handler(
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiError> {
    let agents = db::list_agents(&state.pool, None, false).await?;
    let mut stopped = 0usize;
    let mut obligations_failed_total = 0usize;
    for agent in &agents {
        match lifecycle::stop_agent(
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
            // Terminated between the list and the stop.
            Err(StopError::AlreadyTerminated) => {}
            Err(e) => {
                tracing::warn!(agent_id = %agent.id, error = %e, "stop_all: per-agent stop failed");
            }
        }
    }
    events::emit(&state.events, SystemEvent::AgentsStoppedAll { stopped });
    Ok(Json(json!({
        "stopped": stopped,
        "obligations_failed_total": obligations_failed_total,
    })))
}

/// Canvas-wide drain, ordered: Pass 1 fails every outbound ask/user callback
/// (cascading `callback_failed` into responder inboxes); Pass 2 drains all
/// inboxes, sweeping those cascades (dedup-guarded). Pause the dispatcher first.
pub(super) async fn clear_all_handler(
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiError> {
    // Pass 1 wakes the dispatcher on the very notices that Pass 2 sweeps.
    let scan_gate = state.dispatcher_control.lock().unwrap().scan_gate.clone();
    let _no_scans = scan_gate.lock().await;
    let agents = db::list_agents(&state.pool, None, false).await?;
    let mut outbound_callbacks_failed: usize = 0;
    let mut awaiting_user_callbacks_failed: usize = 0;
    for agent in &agents {
        match lifecycle::fail_outgoing_asks_and_emit(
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
            lifecycle::fail_user_callbacks_and_emit(&state.pool, &state.events, &agent.id).await;
    }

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
    Ok(Json(json!({
        "agents_cleared": agents.len(),
        "messages_deleted_total": messages_deleted_total,
        "outbound_callbacks_failed": outbound_callbacks_failed,
        "awaiting_user_callbacks_failed": awaiting_user_callbacks_failed,
        "inbound_callbacks_failed": inbound_callbacks_failed,
        "auto_terminated_forks": auto_terminated_forks,
    })))
}

/// Clear `Errored` so the dispatcher re-picks the agent up. The unprocessed
/// message stays queued (same context on retry); delete it first via
/// `DELETE /agents/:id/inbox/:msg_id` to skip it.
pub(super) async fn retry_agent_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let agent = agent_or_404(&state.pool, &id).await?;
    // Forks are terminated on LLM error, never parked; a retried one is a ghost.
    if agent.ephemeral_parent_id.is_some() {
        return Err(ApiError::conflict(
            "not_retryable",
            "Ephemeral forks cannot be retried",
        ));
    }
    if agent.status != AgentStatus::Errored {
        return Err(ApiError::conflict(
            "not_errored",
            "Agent is not in the errored state; retry only applies to errored agents",
        ));
    }

    // Only a compaction halt earns truncation; any other cause leaves a history
    // compaction can still summarize.
    let dropped = if halted_on_compaction(&agent) {
        let budget = retry_history_budget(&state, &agent).await;
        crate::context::force_truncate_to_budget(&state.pool, &id, budget, &state.events).await?
    } else {
        0
    };

    if !db::clear_agent_error(&state.pool, &id).await? {
        return Err(ApiError::conflict(
            "not_errored",
            "Agent left the errored state before retry could clear it",
        ));
    }
    events::emit(
        &state.events,
        SystemEvent::status_changed(id, AgentStatus::Idle),
    );
    Ok(Json(
        json!({ "retried": true, "history_rows_dropped": dropped }),
    ))
}

/// History budget for a retried turn, in counted tokens.
async fn retry_history_budget(state: &AppState, agent: &db::Agent) -> usize {
    let (model, context_config) = {
        let overrides = state
            .model_context
            .read()
            .expect("model_context RwLock poisoned");
        let discovered = state
            .discovered_models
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
            &state.config.context,
        );
        (model, context_config)
    };
    // The guard also counts the prompt and tool schemas, so halve what the
    // schemas leave; the floor keeps a tiny threshold from wiping everything.
    let reading_agent = crate::context::calibration::reading_agent(agent);
    let ratio = crate::context::calibration::TokenRatio::for_agent(reading_agent, &model);
    ratio.restore(&state.pool, reading_agent, &model).await;
    let schemas = crate::context::count_tools_def_tokens(crate::tools::builtin_definitions(true));
    // Thresholds are provider tokens; the history is counted in cl100k.
    let threshold = ratio.counted(context_config.compact_threshold);
    (threshold.saturating_sub(schemas) / 2).max(threshold / 4)
}

/// Restore a terminated persistent agent to `idle`: history kept, inbox
/// drained (wakes clean), workspace recreated empty (files don't survive).
/// Guards: 404 missing; 409 fork/not-terminated/name-taken; 429 cap reached.
pub(super) async fn restore_agent_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let _workspace_guard = crate::workspace::lock_agent_workspace(&id).await;
    let agent = agent_or_404(&state.pool, &id).await?;
    if agent.ephemeral_parent_id.is_some() {
        return Err(ApiError::conflict(
            "not_revivable",
            "Agent cannot be restored (ephemeral forks are not revivable)",
        ));
    }
    if agent.status != AgentStatus::Terminated {
        return Err(ApiError::conflict(
            "not_terminated",
            "Agent is not terminated; restore only applies to terminated agents",
        ));
    }
    check_agent_cap(&state).await?;

    // Drain BEFORE flipping to idle, or the dispatcher re-picks the stale backlog.
    crate::api::messages::clear_inbox_inner(&state, &id).await?;

    // Old private files must not survive into the restored workspace; the
    // per-id lock also waits for a cleanup that is still running.
    if state.config.workspace.enabled {
        let dir = agent_dir(&state, &id);
        let cleaned = match std::fs::symlink_metadata(&dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
            Ok(_) => crate::workspace::remove_agent_dir(&dir, &id),
            Err(_) => false,
        };
        if !cleaned {
            tracing::warn!(agent_id = %id, "restore: stale workspace cleanup failed; retry required");
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "workspace_cleanup_failed",
                "Could not clear the old private workspace; retry restore",
            ));
        }
    }

    if !db::restore_agent(&state.pool, &id).await? {
        return Err(ApiError::conflict(
            "not_terminated",
            "Agent left the terminated state before restore could complete",
        ));
    }
    let old_title = agent.title;
    let agent = agent_or_404(&state.pool, &id).await?;
    let renamed = (agent.title != old_title).then(|| {
        format!(
            "You were restored as \"{}\" because another agent has taken the name \"{}\".",
            quoted_name(&agent.title),
            quoted_name(&old_title),
        )
    });

    if state.config.workspace.enabled {
        if let Err(e) = crate::workspace::ensure_agent_owned_dir(
            &agent_dir(&state, &agent.id),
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
            title: agent.title,
            role: agent.role,
            avatar_path: agent.avatar_path,
        },
    );
    // Must follow `AgentRestored` so status-only consumers see an existing node.
    events::emit(
        &state.events,
        SystemEvent::status_changed(agent.id, AgentStatus::Idle),
    );
    if let Some(notice) = renamed {
        post_notice(&state, &id, NoticeKind::Identity, &notice).await;
    }
    Ok(Json(json!({ "restored": true })))
}

#[derive(serde::Deserialize)]
pub(super) struct ContinueConversationRequest {
    /// Optional explicit name; omitted → `"<title> (continued)"`, uniquified.
    #[serde(default)]
    title: Option<String>,
}

async fn copy_title(
    pool: &sqlx::SqlitePool,
    requested: Option<String>,
    base: &str,
    noun: &str,
) -> Result<String, ApiError> {
    if let Some(title) = requested {
        validate_new_title(pool, &title).await?;
        return Ok(title);
    }
    for n in 1..=99u32 {
        let suffix = if n == 1 {
            format!(" ({noun})")
        } else {
            format!(" ({noun} {n})")
        };
        let candidate = db::suffixed_agent_title(base, &suffix);
        // The suffix trim can empty an auto-derived name.
        if db::validate_agent_title(&candidate).is_err() {
            continue;
        }
        // A DB error is a 500, never masked as a 409.
        if db::is_agent_name_available(pool, &candidate).await? {
            return Ok(candidate);
        }
    }
    Err(ApiError::conflict(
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
) -> Result<Response, ApiError> {
    let exchange = match db::get_ask_exchange(&state.pool, &fork_id).await {
        Ok(exchange) => Some(exchange),
        Err(db::AskExchangeError::NotAsk) => None,
        Err(error) => return Err(error.into()),
    };
    if let Some(exchange) = &exchange {
        if let Some(id) = &exchange.state.promoted_agent_id {
            let agent = db::get_agent(&state.pool, id)
                .await?
                .ok_or_else(|| ApiError::not_found("not_found", "Continued agent not found"))?;
            return Ok((StatusCode::CREATED, Json(agent)).into_response());
        }
        if exchange
            .turns
            .last()
            .is_some_and(|turn| turn.status == db::CallbackStatus::Pending)
        {
            return Err(db::AskExchangeError::Pending.into());
        }
    }
    let source_fork_id = exchange
        .as_ref()
        .map(|e| e.state.latest_fork_id.as_str())
        .unwrap_or(&fork_id);
    let fork = db::get_agent(&state.pool, source_fork_id)
        .await?
        .ok_or_else(|| ApiError::not_found("not_found", "Ask not found"))?;
    // Only an ephemeral fork carries a snapshot to materialize from.
    if fork.ephemeral_parent_id.is_none() {
        return Err(ApiError::bad_request(
            "not_a_fork",
            "Only an ephemeral ask can be continued into a new agent",
        ));
    }

    let (agent, created) = if exchange.is_some() {
        if let Some(title) = &body.title {
            db::validate_agent_title(title)
                .map_err(|msg| ApiError::bad_request("invalid_title", msg))?;
        }
        let limits = &state.config.limits;
        db::promote_ask_exchange(
            &state.pool,
            &fork_id,
            body.title.as_deref(),
            limits.enabled.then_some(limits.max_persistent_agents),
        )
        .await
        .map_err(|error| match error {
            db::AskExchangeError::Database(error) => mutation_error(error),
            error => error.into(),
        })?
    } else {
        let title = copy_title(&state.pool, body.title, &fork.title, "continued").await?;
        check_agent_cap(&state).await?;
        let agent = db::materialize_persistent_fork(&state.pool, &fork, &title)
            .await
            .map_err(mutation_error)?;
        (agent, true)
    };
    if !created {
        return Ok((StatusCode::CREATED, Json(agent)).into_response());
    }
    Ok(announce_new_agent(&state, agent, "continued").await)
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
) -> Result<Response, ApiError> {
    let source = match require_live_persistent_agent(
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
        Err(resp) => return Ok(resp),
    };
    let title = copy_title(&state.pool, body.title, &source.title, "copy").await?;
    check_agent_cap(&state).await?;
    let agent = db::duplicate_persistent_agent(&state.pool, &source, &title, body.up_to_seq)
        .await
        .map_err(mutation_error)?;
    Ok(announce_new_agent(&state, agent, "duplicated").await)
}

async fn announce_new_agent(state: &AppState, agent: db::Agent, label: &str) -> Response {
    // Fresh empty workspace: copied history may reference files it lacks.
    if state.config.workspace.enabled {
        if let Err(e) = crate::workspace::ensure_live_agent_dir(
            &state.pool,
            &agent_dir(state, &agent.id),
            &agent.id,
            state.config.tools.bash.user.as_deref(),
        )
        .await
        {
            tracing::warn!(
                "Failed to create workspace for {label} agent {}: {}",
                agent.id,
                e
            );
        }
    }
    events::emit(&state.events, SystemEvent::agent_spawned(&agent));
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

async fn require_revert_target(pool: &sqlx::SqlitePool, id: &str) -> Result<(), Response> {
    require_live_persistent_agent(
        pool,
        id,
        "revert_target",
        "Agent not found",
        "Cannot revert a terminated agent — restore it first",
        "Cannot revert an ephemeral fork",
    )
    .await
    .map(|_| ())
}

/// Waits for an interrupted turn to persist (status leaves Executing or
/// Reconnecting). False on timeout: a long tool call the interrupt can't reach.
async fn wait_for_turn_settled(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
) -> Result<bool, sqlx::Error> {
    for _ in 0..100 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        match db::get_agent_status(pool, agent_id).await? {
            Some(AgentStatus::Executing | AgentStatus::Reconnecting) => {}
            _ => return Ok(true),
        }
    }
    Ok(false)
}

fn anchor_changed(message: &str) -> ApiError {
    ApiError::conflict("revert_anchor_changed", message)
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
) -> Result<Response, ApiError> {
    if body.from_seq <= 0 {
        return Err(ApiError::bad_request(
            "invalid_from_seq",
            "from_seq must be a positive history seq",
        ));
    }
    if let Err(resp) = require_revert_target(&state.pool, &id).await {
        return Ok(resp);
    }
    let anchor_id = match db::get_history_row_id_by_seq(&state.pool, &id, body.from_seq).await? {
        Some(row_id) => Some(row_id),
        None => {
            let latest = db::get_latest_history_rowid(&state.pool, &id).await?;
            if latest.is_some_and(|seq| body.from_seq <= seq) {
                return Err(anchor_changed(
                    "History changed before the reset could start — refresh and retry",
                ));
            }
            None
        }
    };
    reset_history(state, id, anchor_id, body.from_seq, None).await
}

/// `POST /agents/{id}/history/{message_id}/rewind` prepares one's own ordinary message for editing.
pub(super) async fn rewind_owned_message_handler(
    State(state): State<AppState>,
    crate::api::auth::CurrentUser(user): crate::api::auth::CurrentUser,
    Path((id, message_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    if let Err(resp) = require_revert_target(&state.pool, &id).await {
        return Ok(resp);
    }
    let (anchor_id, seq) = db::get_owned_history_anchor(&state.pool, &id, &message_id, &user.id)
        .await?
        .ok_or_else(|| {
            ApiError::not_found(
                "editable_message_not_found",
                "Editable message not found — refresh the conversation",
            )
        })?;
    reset_history(state, id, Some(anchor_id), seq, Some((message_id, user.id))).await
}

async fn owned_anchor_unchanged(
    pool: &sqlx::SqlitePool,
    id: &str,
    owner: Option<&(String, String)>,
    anchor_id: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let Some((message_id, user_id)) = owner else {
        return Ok(true);
    };
    let actual = db::get_owned_history_anchor(pool, id, message_id, user_id).await?;
    Ok(actual.is_some_and(|(actual, _)| Some(actual.as_str()) == anchor_id))
}

async fn reset_history(
    state: AppState,
    id: String,
    anchor_id: Option<String>,
    from_seq: i64,
    owner: Option<(String, String)>,
) -> Result<Response, ApiError> {
    let finalization = crate::interrupt::lock_finalization(&state.interrupt_map, &id).await;
    if !owned_anchor_unchanged(&state.pool, &id, owner.as_ref(), anchor_id.as_deref()).await? {
        return Err(anchor_changed(
            "Editable message changed before the reset could stop the turn — refresh and retry",
        ));
    }
    if let Some(anchor_id) = anchor_id.as_deref() {
        if db::get_history_row_seq_by_id(&state.pool, &id, anchor_id)
            .await?
            .is_none()
        {
            return Err(anchor_changed(
                "History was compacted before the reset could stop the turn — refresh and retry",
            ));
        }
    }
    let stop = lifecycle::stop_agent_with_finalization(
        &state.pool,
        &state.events,
        &state.config.workspace,
        &state.interrupt_map,
        &id,
        finalization,
    )
    .await
    .map_err(|error| match error {
        StopError::NotFound => ApiError::not_found("revert_target_not_found", "Agent not found"),
        StopError::AlreadyTerminated => ApiError::bad_request(
            "revert_target_terminated",
            "Cannot revert a terminated agent — restore it first",
        ),
        StopError::Db(e) => e.into(),
    })?;

    // The interrupted turn persists asynchronously and the dispatcher
    // re-dispatches while messages remain: loop settle, clear inbox, re-check
    // until nothing is mid-flight and no dispatch fuel remains.
    let mut needs_wait = stop.was_executing;
    let mut inbox_cleared: u64 = 0;
    let mut settled = false;
    for _ in 0..3 {
        if needs_wait && !wait_for_turn_settled(&state.pool, &id).await? {
            break;
        }
        if !owned_anchor_unchanged(&state.pool, &id, owner.as_ref(), anchor_id.as_deref()).await? {
            return Err(anchor_changed(
                "Editable message changed while the turn settled — refresh and retry",
            ));
        }
        inbox_cleared += crate::api::messages::clear_inbox_inner(&state, &id)
            .await?
            .deleted;
        match db::get_agent_status(&state.pool, &id).await? {
            Some(AgentStatus::Terminated) => {
                return Err(ApiError::bad_request(
                    "revert_target_terminated",
                    "Agent terminated mid-revert",
                ));
            }
            Some(AgentStatus::Executing | AgentStatus::Reconnecting) => {
                // A dispatcher tick grabbed a message between settle and clear.
                crate::interrupt::signal(
                    &state.interrupt_map,
                    &id,
                    crate::interrupt::InterruptCause::OperatorStop,
                );
                needs_wait = true;
            }
            Some(_) => {
                settled = true;
                break;
            }
            None => {
                return Err(ApiError::not_found(
                    "revert_target_not_found",
                    "Agent deleted mid-revert",
                ));
            }
        }
    }
    if !settled {
        return Err(ApiError::conflict(
            "revert_timeout",
            "Agent is still finishing its turn — retry in a moment",
        ));
    }

    let (deleted, effective_from_seq) = match anchor_id {
        Some(anchor_id) => {
            let reverted = match &owner {
                Some((message_id, user_id)) => {
                    db::revert_owned_history_from_anchor(
                        &state.pool,
                        &id,
                        &anchor_id,
                        message_id,
                        user_id,
                    )
                    .await?
                }
                None => db::revert_history_from_row_id(&state.pool, &id, &anchor_id).await?,
            };
            reverted.ok_or_else(|| {
                anchor_changed("History was compacted while the turn settled — refresh and retry")
            })?
        }
        None => (0, from_seq),
    };

    // The turn that poisoned an errored agent was just deleted.
    if db::clear_agent_error(&state.pool, &id).await? {
        events::emit(
            &state.events,
            SystemEvent::status_changed(id.clone(), AgentStatus::Idle),
        );
    }
    events::emit(
        &state.events,
        SystemEvent::HistoryReverted {
            agent_id: id,
            from_seq: effective_from_seq,
            deleted,
        },
    );
    Ok(Json(json!({
        "deleted": deleted,
        "inbox_cleared": inbox_cleared,
    }))
    .into_response())
}

pub(super) async fn terminate_agent(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    ensure_agent_exists(&state, &id).await?;
    let outcome = lifecycle::terminate(
        &state.pool,
        &state.events,
        &state.config.workspace,
        &state.interrupt_map,
        &id,
        "forced",
    )
    .await?;
    if !outcome.transitioned && !outcome.workspace_removed && outcome.workspace_cleaned {
        return Err(ApiError::conflict(
            "already_terminated",
            "Agent is already terminated",
        ));
    }
    let status = if outcome.workspace_cleaned {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    Ok((
        status,
        Json(json!({
            "terminated": true,
            "workspace_cleaned": outcome.workspace_cleaned,
            "obligations_failed": outcome.obligations_failed,
        })),
    ))
}

#[cfg(test)]
mod tests {
    use super::UpdateAgentRequest;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn scout_patch_preserves_omitted_null_and_explicit_values(values in any::<[Option<Option<String>>; 6]>()) {
            let mut payload = serde_json::json!({});
            let fields = [
                "skill_scout_model", "skill_scout_reasoning_effort",
                "tool_scout_model", "tool_scout_reasoning_effort",
                "approval_scout_model", "approval_scout_reasoning_effort",
            ];
            for (key, value) in fields.into_iter().zip(&values) {
                if let Some(value) = value {
                    payload[key] = serde_json::json!(value);
                }
            }
            let request: UpdateAgentRequest = serde_json::from_value(payload).unwrap();
            prop_assert_eq!([
                request.skill_scout_model, request.skill_scout_reasoning_effort,
                request.tool_scout_model, request.tool_scout_reasoning_effort,
                request.approval_scout_model, request.approval_scout_reasoning_effort,
            ], values);
        }
    }
}
