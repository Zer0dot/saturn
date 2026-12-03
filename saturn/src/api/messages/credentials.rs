//! Credential-collection arms of the callback-response flow. All kinds share
//! the persist step (validate `purpose_ref`, encrypt, deterministic name);
//! post-persist diverges: HTTP flips the credential FK, MCP registers with the
//! supervisor on the last env var, watcher appends to `credential_refs` and
//! seeds its first poll.

use super::super::{db_error, error_response, AppState};
use crate::db::{self, CredentialPurpose, User};
use crate::events::{self, SystemEvent};
use axum::http::StatusCode;
use axum::response::Response;

/// Recovers the env-var name from a callback question (text between the
/// first pair of backticks). `None` if the shape doesn't match — caller 500s.
fn extract_mcp_env_var_name(question: &str) -> Option<String> {
    let start = question.find('`')? + 1;
    let rest = question.get(start..)?;
    let end = rest.find('`')?;
    Some(rest[..end].to_string())
}

/// Shared persist step: validate `purpose_ref`, parse the env-var marker
/// (skipped when `name_prefix == "integration"` — HTTP is single-credential),
/// encrypt, persist as `<prefix>:<id>` or `<prefix>:<id>:<var>` (MCP/watcher).
async fn persist_credential_from_callback<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
    key: &crate::credentials::CredentialKey,
    user: &User,
    callback: &db::Callback,
    plaintext: &str,
    name_prefix: &str,
) -> Result<(String, Option<String>, db::Credential), Response> {
    let integration_id = callback.purpose_ref.as_deref().ok_or_else(|| {
        error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "callback_missing_purpose_ref",
            "Credential callback has no integration id",
        )
    })?;

    // HTTP is single-credential; MCP/watcher encode an env var in the question.
    let needs_env_var = name_prefix != "integration";
    let env_var_opt = if needs_env_var {
        Some(
            callback
                .question
                .as_deref()
                .and_then(extract_mcp_env_var_name)
                .ok_or_else(|| {
                    error_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "callback_question_unparseable",
                        "Credential callback question doesn't carry an env-var marker",
                    )
                })?,
        )
    } else {
        None
    };

    let cred_name = match env_var_opt.as_deref() {
        Some(var) => format!("{}:{}:{}", name_prefix, integration_id, var),
        None => format!("{}:{}", name_prefix, integration_id),
    };

    let encrypted = crate::credentials::encrypt(key, plaintext);
    let credential = db::create_credential(executor, &user.id, &cred_name, encrypted)
        .await
        .map_err(db_error)?;

    Ok((integration_id.to_string(), env_var_opt, credential))
}

/// Flips `credential_status` "missing"→"set" on HTTP integrations referencing
/// this credential by lookup name, emitting `IntegrationUpdated`. Best-effort
/// — the credential is already persisted, so requests resolve regardless.
async fn upgrade_companion_http_integrations(
    state: &AppState,
    agent_id: &str,
    user: &User,
    credential_name: &str,
) {
    match db::upgrade_http_integrations_for_credential_lookup(&state.pool, credential_name).await {
        Ok(upgraded) => {
            for http_id in upgraded {
                events::emit(
                    &state.events,
                    SystemEvent::IntegrationUpdated {
                        id: http_id,
                        agent_id: agent_id.to_string(),
                        kind: "http".to_string(),
                        fields_changed: vec!["credential_status".to_string()],
                        by: crate::events::IntegrationActor::User(user.id.clone()),
                    },
                );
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

/// Registers with the supervisor once all credentials are collected
/// (decrypt, build env, `supervisor.register`); status mirroring is its job.
async fn register_mcp_after_last_credential(
    state: &AppState,
    user: &User,
    agent_id: &str,
    integration_id: &str,
) -> Result<(), Response> {
    let integration = match db::get_integration(&state.pool, integration_id).await {
        Ok(Some(i)) => i,
        Ok(None) => {
            return Err(error_response(
                StatusCode::NOT_FOUND,
                "integration_not_found",
                "MCP integration row vanished before register",
            ));
        }
        Err(e) => return Err(db_error(e)),
    };
    if crate::mcp::remote::is_remote(&integration) {
        let started = match crate::mcp::remote::spec_from_row(
            &state.pool,
            &state.credential_key,
            &integration,
        )
        .await
        {
            Ok(spec) => state.mcp.register_remote(spec).await.map(|_| ()),
            Err(e) => Err(e),
        };
        if let Err(e) = started {
            tracing::warn!(integration_id, error = %e, "remote mcp connect failed after credential");
        }
        events::emit(
            &state.events,
            SystemEvent::IntegrationUpdated {
                id: integration_id.to_string(),
                agent_id: agent_id.to_string(),
                kind: "mcp".to_string(),
                fields_changed: vec!["status".to_string()],
                by: crate::events::IntegrationActor::User(user.id.clone()),
            },
        );
        return Ok(());
    }
    let command = match integration.config.get("command").and_then(|v| v.as_str()) {
        Some(c) if !c.is_empty() => c.to_string(),
        _ => {
            return Err(error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "mcp_config_invalid",
                "MCP integration is missing `command` in config",
            ));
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

    // Map variants to distinct errors: db_error (list) vs credential_decrypt_failed.
    let env = match crate::mcp::build_mcp_env_from_credentials(
        &state.pool,
        &state.credential_key,
        integration_id,
    )
    .await
    {
        Ok(e) => e,
        Err(crate::mcp::McpError::CredentialList { source, .. }) => return Err(db_error(source)),
        Err(crate::mcp::McpError::CredentialDecrypt { source, .. }) => {
            return Err(error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "credential_decrypt_failed",
                &format!("MCP credential decrypt failed: {}", source),
            ));
        }
        Err(e) => {
            return Err(error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "mcp_env_build_failed",
                &format!("MCP env build failed: {}", e),
            ));
        }
    };

    let spec = crate::mcp::McpServerSpec {
        integration_id: integration_id.to_string(),
        command,
        args,
        env,
    };

    // Emit IntegrationUpdated regardless of outcome so the visualizer refetches.
    let emit_updated = || {
        events::emit(
            &state.events,
            SystemEvent::IntegrationUpdated {
                id: integration_id.to_string(),
                agent_id: agent_id.to_string(),
                kind: "mcp".to_string(),
                fields_changed: vec!["status".to_string()],
                by: crate::events::IntegrationActor::User(user.id.clone()),
            },
        );
    };

    match state.mcp.register(spec).await {
        Ok(_tools) => {
            emit_updated();
            Ok(())
        }
        Err(e) => {
            // Don't 500 — credential accepted, MCP failed; row already `error`.
            tracing::warn!(
                integration_id,
                error = %e,
                "mcp register failed after last credential collected; status=error"
            );
            emit_updated();
            Ok(())
        }
    }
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
    let (integration_id, _env_var, credential) = persist_credential_from_callback(
        &state.pool,
        &state.credential_key,
        user,
        callback,
        payload,
        "integration",
    )
    .await?;
    // HTTP-only: flip credential FK + status atomically (MCP/watcher derive theirs).
    if let Err(e) =
        db::set_integration_credential(&state.pool, &integration_id, &credential.id).await
    {
        return Err(db_error(e));
    }
    // Emit so the status flip is observable without a refetch.
    events::emit(
        &state.events,
        SystemEvent::IntegrationUpdated {
            id: integration_id,
            agent_id: agent_id.to_string(),
            kind: "http".to_string(),
            fields_changed: vec!["credential_status".to_string()],
            by: crate::events::IntegrationActor::User(user.id.clone()),
        },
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
    let kind = match purpose {
        CredentialPurpose::Mcp => "mcp",
        CredentialPurpose::Watcher => "watcher",
        CredentialPurpose::Integration => unreachable!(),
    };
    let mut tx = state
        .pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(db_error)?;
    if !db::claim_callback_answer(&mut tx, &callback.id)
        .await
        .map_err(db_error)?
    {
        return Err(super::callback_already_resolved());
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
            .await
            .map_err(db_error)?;
    if !integration_exists {
        return Err(error_response(
            StatusCode::NOT_FOUND,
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
        .await
        .map_err(db_error)?;
    }
    let collected = purpose.agent_history_hint();
    db::set_callback_response_payload(&mut *tx, &callback.id, collected)
        .await
        .map_err(db_error)?;
    let mcp_ready = purpose == CredentialPurpose::Mcp
        && db::mcp_credentials_ready(&mut tx, &integration_id)
            .await
            .map_err(db_error)?;
    tx.commit().await.map_err(db_error)?;
    super::emit_callback_fulfilled(state, callback, collected);
    upgrade_companion_http_integrations(state, agent_id, user, &credential.name).await;
    if mcp_ready {
        return register_mcp_and_seed_watchers(state, user, agent_id, &integration_id).await;
    }
    if purpose == CredentialPurpose::Watcher {
        crate::watcher::seed_if_credentials_ready(&state.pool, &integration_id)
            .await
            .map_err(db_error)?;
    }
    events::emit(
        &state.events,
        SystemEvent::IntegrationUpdated {
            id: integration_id,
            agent_id: agent_id.to_string(),
            kind: kind.to_string(),
            fields_changed: vec!["credential_status".to_string()],
            by: crate::events::IntegrationActor::User(user.id.clone()),
        },
    );
    Ok(())
}

async fn register_mcp_and_seed_watchers(
    state: &AppState,
    user: &User,
    agent_id: &str,
    integration_id: &str,
) -> Result<(), Response> {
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
