//! Credential-collection arms of the callback-response flow. All kinds share
//! the persist step (validate `purpose_ref`, encrypt, deterministic name);
//! post-persist diverges: HTTP flips the credential FK, MCP registers with the
//! supervisor on the last env var, watcher appends to `credential_refs` and
//! seeds its first poll.

use super::super::{db_error, ApiError, AppState};
use crate::db::{self, CredentialPurpose, User};
use crate::events::{self, IntegrationActor, SystemEvent};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

/// Recovers the env-var name from a callback question (text between the
/// first pair of backticks). `None` if the shape doesn't match — caller 500s.
fn extract_mcp_env_var_name(question: &str) -> Option<String> {
    let start = question.find('`')? + 1;
    let rest = question.get(start..)?;
    let end = rest.find('`')?;
    Some(rest[..end].to_string())
}

fn internal(code: &str, message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, code, message)
}

fn emit_updated(state: &AppState, id: &str, agent_id: &str, kind: &str, field: &str, user: &User) {
    events::emit(
        &state.events,
        SystemEvent::integration_updated(
            id,
            agent_id,
            kind,
            [field],
            IntegrationActor::User(user.id.clone()),
        ),
    );
}

/// Shared persist step: validate `purpose_ref`, parse the env-var marker
/// (skipped for `integration`: HTTP is single-credential), encrypt, persist
/// as `<prefix>:<id>` or `<prefix>:<id>:<var>` (MCP/watcher).
async fn persist_credential_from_callback<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
    key: &crate::credentials::CredentialKey,
    user: &User,
    callback: &db::Callback,
    plaintext: &str,
    name_prefix: &str,
) -> Result<(String, Option<String>, db::Credential), ApiError> {
    let integration_id = callback.purpose_ref.as_deref().ok_or_else(|| {
        internal(
            "callback_missing_purpose_ref",
            "Credential callback has no integration id",
        )
    })?;
    let env_var = if name_prefix == "integration" {
        None
    } else {
        let var = callback
            .question
            .as_deref()
            .and_then(extract_mcp_env_var_name)
            .ok_or_else(|| {
                internal(
                    "callback_question_unparseable",
                    "Credential callback question doesn't carry an env-var marker",
                )
            })?;
        Some(var)
    };
    let cred_name = match env_var.as_deref() {
        Some(var) => format!("{}:{}:{}", name_prefix, integration_id, var),
        None => format!("{}:{}", name_prefix, integration_id),
    };
    let encrypted = crate::credentials::encrypt(key, plaintext);
    let credential = db::create_credential(executor, &user.id, &cred_name, encrypted).await?;
    Ok((integration_id.to_string(), env_var, credential))
}

/// Flips `credential_status` "missing"→"set" on HTTP integrations referencing
/// this credential by lookup name. Best-effort: the credential is persisted,
/// so requests resolve regardless.
async fn upgrade_companion_http_integrations(
    state: &AppState,
    agent_id: &str,
    user: &User,
    credential_name: &str,
) {
    match db::upgrade_http_integrations_for_credential_lookup(&state.pool, credential_name).await {
        Ok(upgraded) => {
            for http_id in upgraded {
                emit_updated(state, &http_id, agent_id, "http", "credential_status", user);
            }
        }
        Err(e) => {
            tracing::warn!(
                credential_name,
                error = %e,
                "post-credential companion HTTP integration upgrade failed; \
                 runtime request path will still resolve the credential by name"
            );
        }
    }
}

/// Registers with the supervisor once all credentials are collected; status
/// mirroring is its job. A failed register does not 500: the row is `error`.
async fn register_mcp_after_last_credential(
    state: &AppState,
    user: &User,
    agent_id: &str,
    integration_id: &str,
) -> Result<(), ApiError> {
    let integration = db::get_integration(&state.pool, integration_id)
        .await?
        .ok_or_else(|| {
            ApiError::not_found(
                "integration_not_found",
                "MCP integration row vanished before register",
            )
        })?;
    if crate::mcp::remote::is_remote(&integration) {
        let started =
            crate::mcp::remote::spec_from_row(&state.pool, &state.credential_key, &integration);
        let started = match started.await {
            Ok(spec) => state.mcp.register_remote(spec).await.map(|_| ()),
            Err(e) => Err(e),
        };
        if let Err(e) = started {
            tracing::warn!(integration_id, error = %e, "remote mcp connect failed after credential");
        }
        emit_updated(state, integration_id, agent_id, "mcp", "status", user);
        return Ok(());
    }
    let command = match integration.config.get("command").and_then(|v| v.as_str()) {
        Some(c) if !c.is_empty() => c.to_string(),
        _ => {
            return Err(internal(
                "mcp_config_invalid",
                "MCP integration is missing `command` in config",
            ))
        }
    };
    let args: Vec<String> = integration
        .config
        .get("args")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let env = crate::mcp::build_mcp_env_from_credentials(
        &state.pool,
        &state.credential_key,
        integration_id,
    )
    .await
    .map_err(|e| match e {
        crate::mcp::McpError::CredentialList { source, .. } => source.into(),
        crate::mcp::McpError::CredentialDecrypt { source, .. } => internal(
            "credential_decrypt_failed",
            format!("MCP credential decrypt failed: {}", source),
        ),
        e => internal(
            "mcp_env_build_failed",
            format!("MCP env build failed: {}", e),
        ),
    })?;
    let spec = crate::mcp::McpServerSpec {
        integration_id: integration_id.to_string(),
        command,
        args,
        env,
    };
    if let Err(e) = state.mcp.register(spec).await {
        tracing::warn!(
            integration_id,
            error = %e,
            "mcp register failed after last credential collected; status=error"
        );
    }
    // Emit regardless of outcome so the visualizer refetches.
    emit_updated(state, integration_id, agent_id, "mcp", "status", user);
    Ok(())
}

/// HTTP-integration credential collection: encrypt + persist before the
/// agent-facing message is framed (which redacts the plaintext).
pub(super) async fn handle_http_integration_credential(
    state: &AppState,
    user: &User,
    agent_id: &str,
    callback: &db::Callback,
    payload: &str,
) -> Result<(), Response> {
    let (integration_id, _, credential) = persist_credential_from_callback(
        &state.pool,
        &state.credential_key,
        user,
        callback,
        payload,
        "integration",
    )
    .await
    .map_err(IntoResponse::into_response)?;
    // HTTP-only: flip credential FK + status atomically (MCP/watcher derive theirs).
    db::set_integration_credential(&state.pool, &integration_id, &credential.id)
        .await
        .map_err(db_error)?;
    emit_updated(
        state,
        &integration_id,
        agent_id,
        "http",
        "credential_status",
        user,
    );
    Ok(())
}

/// Claim and store before notification; failed writes leave the request pending.
pub(super) async fn handle_collected_env_credential(
    state: &AppState,
    user: &User,
    agent_id: &str,
    callback: &db::Callback,
    purpose: CredentialPurpose,
    payload: &str,
) -> Result<(), Response> {
    match store_env_credential(state, user, agent_id, callback, purpose, payload).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(super::callback_already_resolved()),
        Err(e) => Err(e.into_response()),
    }
}

/// `Ok(false)` when another answer already claimed the callback.
async fn store_env_credential(
    state: &AppState,
    user: &User,
    agent_id: &str,
    callback: &db::Callback,
    purpose: CredentialPurpose,
    payload: &str,
) -> Result<bool, ApiError> {
    let kind = match purpose {
        CredentialPurpose::Mcp => "mcp",
        CredentialPurpose::Watcher => "watcher",
        CredentialPurpose::Integration => unreachable!(),
    };
    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    if !db::claim_callback_answer(&mut tx, &callback.id).await? {
        return Ok(false);
    }
    let (integration_id, env_var, credential) = persist_credential_from_callback(
        &mut *tx,
        &state.credential_key,
        user,
        callback,
        payload,
        kind,
    )
    .await?;
    let integration_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM integrations WHERE id = ? AND kind = ?)")
            .bind(&integration_id)
            .bind(kind)
            .fetch_one(&mut *tx)
            .await?;
    if !integration_exists {
        return Err(ApiError::not_found(
            "integration_not_found",
            "Integration not found",
        ));
    }
    if purpose == CredentialPurpose::Watcher {
        let new_ref = serde_json::json!({
            "name": env_var,
            "source_credential_id": credential.id,
            "source_credential_name": credential.name,
        });
        sqlx::query(
            "UPDATE integrations \
             SET config = json_set(config, '$.credential_refs', \
                 json_insert(COALESCE(json_extract(config, '$.credential_refs'), json('[]')), \
                             '$[#]', json(?))), \
                 updated_at = ? \
             WHERE id = ?",
        )
        .bind(new_ref.to_string())
        .bind(chrono::Utc::now().timestamp())
        .bind(&integration_id)
        .execute(&mut *tx)
        .await?;
    }
    let collected = purpose.agent_history_hint();
    db::set_callback_response_payload(&mut *tx, &callback.id, collected).await?;
    let mcp_ready = purpose == CredentialPurpose::Mcp
        && db::mcp_credentials_ready(&mut tx, &integration_id).await?;
    tx.commit().await?;
    super::emit_callback_fulfilled(state, callback, collected);
    upgrade_companion_http_integrations(state, agent_id, user, &credential.name).await;
    if mcp_ready {
        register_mcp_and_seed_watchers(state, user, agent_id, &integration_id).await?;
        return Ok(true);
    }
    if purpose == CredentialPurpose::Watcher {
        crate::watcher::seed_if_credentials_ready(&state.pool, &integration_id).await?;
    }
    emit_updated(
        state,
        &integration_id,
        agent_id,
        kind,
        "credential_status",
        user,
    );
    Ok(true)
}

async fn register_mcp_and_seed_watchers(
    state: &AppState,
    user: &User,
    agent_id: &str,
    integration_id: &str,
) -> Result<(), ApiError> {
    register_mcp_after_last_credential(state, user, agent_id, integration_id).await?;
    // Seed watchers whose credential_refs now resolve; pending ones stay parked.
    match crate::watcher::watchers_dependent_on_mcp(&state.pool, integration_id).await {
        Ok(deps) => {
            for w_id in deps {
                if let Err(e) = crate::watcher::seed_if_credentials_ready(&state.pool, &w_id).await
                {
                    tracing::warn!(
                        watcher_id = %w_id,
                        error = %e,
                        "post-mcp-credential watcher seed failed"
                    );
                }
            }
        }
        Err(e) => tracing::warn!(error = %e, "watchers_dependent_on_mcp lookup failed"),
    }
    Ok(())
}
