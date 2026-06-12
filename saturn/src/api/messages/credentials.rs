//! Credential-collection arms of the callback-response flow. Every
//! `CredentialPurpose` kind shares the persist step (validate `purpose_ref`,
//! encrypt the plaintext, store under a deterministic name) but diverges in
//! post-persist behavior: HTTP flips the integration's credential FK, MCP
//! registers with the supervisor once the last env var lands, watcher appends
//! to `credential_refs` and seeds its first poll.

use super::super::{db_error, error_response, AppState};
use crate::db::{self, User};
use crate::events::{self, SystemEvent};
use axum::http::StatusCode;
use axum::response::Response;

/// Recover the env var name from a `create_mcp_integration`-issued callback
/// question. The question is shaped as:
///   "Agent '<title>' wants to register MCP integration '<name>'. Provide the
///    value for environment variable `<ENV_VAR>`: <user-supplied prompt>"
/// We pluck out the value between the first pair of backticks. Returns None
/// if the question doesn't match the expected shape — caller logs and 500s.
fn extract_mcp_env_var_name(question: &str) -> Option<String> {
    let start = question.find('`')? + 1;
    let rest = question.get(start..)?;
    let end = rest.find('`')?;
    Some(rest[..end].to_string())
}

/// Steps 1-5 of every credential-callback arm: validate `purpose_ref`, optionally
/// parse the env-var marker out of the question text (`name_prefix == "integration"`
/// skips parsing — HTTP integrations are single-credential), encrypt the user's
/// plaintext, build the deterministic credential name (`<prefix>:<id>` for HTTP,
/// `<prefix>:<id>:<var>` for MCP/watcher), and persist. Returns
/// `(integration_id, env_var_opt, credential)`; error codes preserved exactly
/// (`callback_missing_purpose_ref`, `callback_question_unparseable`).
async fn persist_credential_from_callback(
    state: &AppState,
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

    // HTTP integrations are single-credential and don't encode an env var in
    // the question; MCP/watcher do. Drive the divergence off the prefix.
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

    let encrypted = crate::credentials::encrypt(&state.credential_key, plaintext);
    let credential = db::create_credential(&state.pool, &user.id, &cred_name, encrypted)
        .await
        .map_err(db_error)?;

    Ok((integration_id.to_string(), env_var_opt, credential))
}

/// Upgrade any HTTP integrations that reference this credential by
/// `credential_lookup_name` (catalog-install pattern). Per integration,
/// flip `config.credential_status` from `"missing"` to `"set"` and emit
/// `IntegrationUpdated` so the visualizer's "credential missing" badge
/// clears without a refetch. Best-effort: DB errors logged but not fatal —
/// the credential is persisted regardless, so the runtime request path
/// resolves successfully. Only the cosmetic status field is at stake.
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

/// Register an MCP integration with the supervisor after every required
/// credential has been collected. Pulls all stored credentials for the
/// integration, decrypts them, builds the env, and calls
/// `supervisor.register(spec)`. Status mirroring is the supervisor's job.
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

    // Helper assembles the env map; we map its variants back to the
    // distinct error responses this endpoint has always returned (db_error
    // for list failures, `credential_decrypt_failed` for decrypt failures).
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

    // Best-effort emit of IntegrationUpdated regardless of register outcome —
    // the visualizer learns the status changed and refetches.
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
            // Status row already says `error` (set inside supervisor.register).
            // We don't 500 the HTTP response — the user's credential was
            // accepted; the failure is between Saturn and the MCP server.
            // Surface in tracing; the agent will see the integration's
            // status next turn.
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

/// `create_http_integration` credential collection: encrypt + persist the
/// user's answer against the integration row before the agent-facing message
/// is framed (which redacts the plaintext). The integration's `credential_id`
/// FK and its embedded `credential_status` flip atomically inside
/// `set_integration_credential`.
pub(super) async fn handle_http_integration_credential(
    state: &AppState,
    user: &User,
    agent_id: &str,
    callback: &db::Callback,
    payload: &str,
) -> Result<(), Response> {
    let (integration_id, _env_var, credential) =
        persist_credential_from_callback(state, user, callback, payload, "integration").await?;
    // HTTP-only: flip the integration's credential FK + embedded
    // `credential_status` atomically. MCP/watcher don't have this column;
    // their status is derived (supervisor-driven for MCP, per-poll for
    // watcher) so this step lives here rather than in the shared persist
    // helper.
    if let Err(e) =
        db::set_integration_credential(&state.pool, &integration_id, &credential.id).await
    {
        return Err(db_error(e));
    }
    // Visualizer reactivity: emit IntegrationUpdated so the credential
    // status flip is observable without a refetch.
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

/// MCP credential collection. Each `mcp_credential` callback's `purpose_ref`
/// is the integration_id; the question text encodes the env var name (set in
/// `create_mcp_integration`). Per-integration there are N callbacks, one per
/// env var. We encrypt + store this one's answer, then count remaining
/// pending callbacks for the same integration. When the count hits zero
/// (this is the last) we decrypt every stored credential, build the env, and
/// call `supervisor.register()`. The supervisor's status mirroring
/// (`connecting` → `connected` | `error`) takes care of the integration row.
///
/// The env var name is recovered from the question text (`...environment
/// variable \`<name>\`...`). This is fragile-feeling but the question text is
/// itself written by `create_mcp_integration`, so the format is controlled.
/// Future hardening: store the env var name in `callbacks.purpose_ref_aux`
/// or extend the schema. For now, `extract_mcp_env_var_name` parses the
/// marker.
pub(super) async fn handle_mcp_credential(
    state: &AppState,
    user: &User,
    agent_id: &str,
    callback: &db::Callback,
    payload: &str,
) -> Result<(), Response> {
    let (integration_id_owned, _env_var, credential) =
        persist_credential_from_callback(state, user, callback, payload, "mcp").await?;
    let integration_id = integration_id_owned.as_str();

    // Catalog-install case: a companion HTTP integration may reference
    // this credential by `credential_lookup_name` and still carry
    // `credential_status: "missing"`. Flip it now that the credential
    // exists so the visualizer's "credential missing" badge clears.
    upgrade_companion_http_integrations(state, agent_id, user, &credential.name).await;

    // Count remaining pending mcp_credential callbacks for this
    // integration. Zero = this was the last credential; trigger register.
    let remaining =
        match db::count_pending_mcp_credential_callbacks(&state.pool, integration_id).await {
            Ok(n) => n,
            Err(e) => return Err(db_error(e)),
        };

    if remaining == 0 {
        // Last credential collected. Build the env, register against
        // the supervisor. Status mirroring (connecting/connected/error)
        // is handled inside `supervisor.register()`.
        // Note: `register_mcp_after_last_credential` emits its own
        // IntegrationUpdated, so we deliberately skip a duplicate emit
        // in this branch.
        register_mcp_after_last_credential(state, user, agent_id, integration_id).await?;
        // Catalog hook: any watcher with credential_refs pointing
        // at this MCP integration's credentials may have been
        // waiting on this exact credential to land. Scan + seed
        // every dependent watcher whose refs all now resolve.
        // Watchers without all their refs ready stay parked.
        match crate::watcher::watchers_dependent_on_mcp(&state.pool, integration_id).await {
            Ok(deps) => {
                for w_id in deps {
                    if let Err(e) =
                        crate::watcher::seed_if_credentials_ready(&state.pool, &w_id).await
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
    } else {
        // Not the last — emit IntegrationUpdated so the visualizer can
        // tick down the pending count without a refetch.
        events::emit(
            &state.events,
            SystemEvent::IntegrationUpdated {
                id: integration_id.to_string(),
                agent_id: agent_id.to_string(),
                kind: "mcp".to_string(),
                fields_changed: vec!["credential_status".to_string()],
                by: crate::events::IntegrationActor::User(user.id.clone()),
            },
        );
    }
    Ok(())
}

/// Watcher credential collection. Same pattern as the MCP flow — encrypt the
/// answer, store under the deterministic `watcher:<integration_id>:<env_var>`
/// key, append to the watcher's `credential_refs`, count remaining pending
/// watcher_credential callbacks. Last answer seeds the watcher's
/// `next_fire_at = now()` so the runtime starts polling. Skipping the seed
/// for non-last callbacks keeps the runtime out of a half-credentialed state.
pub(super) async fn handle_watcher_credential(
    state: &AppState,
    user: &User,
    agent_id: &str,
    callback: &db::Callback,
    payload: &str,
) -> Result<(), Response> {
    let (integration_id_owned, env_var, credential) =
        persist_credential_from_callback(state, user, callback, payload, "watcher").await?;
    let integration_id = integration_id_owned.as_str();

    // Catalog-install case (e.g. telegram): the companion HTTP integration
    // was set up with `credential_lookup_name = "watcher:<id>:<var>"` and
    // `credential_status: "missing"`. Flip it to "set" now.
    upgrade_companion_http_integrations(state, agent_id, user, &credential.name).await;
    // Helper guarantees Some(env_var) for non-"integration" prefixes.
    let env_var_name = env_var.as_deref().unwrap_or("");
    let cred_name = credential.name.as_str();

    // Append the new credential to the watcher's `credential_refs`
    // so `run_watcher_poll` knows to decrypt and inject it. Single
    // SQL UPDATE via json_set(json_array_append) so the partial
    // update is atomic. Carry the stable id so resolution and refcount
    // follow the credential by id, not by its integration-id-embedding
    // name (the name stays as the fallback).
    let new_ref = serde_json::json!({
        "name": env_var_name,
        "source_credential_id": credential.id,
        "source_credential_name": cred_name,
    });
    if let Err(e) = sqlx::query(
        "UPDATE integrations \
         SET config = json_set(config, '$.credential_refs', \
             json_insert(COALESCE(json_extract(config, '$.credential_refs'), json('[]')), \
                         '$[#]', json(?))), \
             updated_at = ? \
         WHERE id = ?",
    )
    .bind(new_ref.to_string())
    .bind(chrono::Utc::now().timestamp())
    .bind(integration_id)
    .execute(&state.pool)
    .await
    {
        return Err(db_error(e));
    }

    let remaining =
        match db::count_pending_watcher_credential_callbacks(&state.pool, integration_id).await {
            Ok(n) => n,
            Err(e) => return Err(db_error(e)),
        };

    if remaining == 0 {
        // Last own-credential collected — but don't blindly seed.
        // The watcher may also have reuse-from-MCP refs pointing at
        // credentials still in collection. `seed_if_credentials_ready`
        // checks every credential_ref before seeding so a watcher
        // that depends on BOTH to_collect (now done) AND
        // reuse-from-pending-MCP doesn't fire-and-fail prematurely.
        if let Err(e) = crate::watcher::seed_if_credentials_ready(&state.pool, integration_id).await
        {
            return Err(db_error(e));
        }
    }

    events::emit(
        &state.events,
        SystemEvent::IntegrationUpdated {
            id: integration_id.to_string(),
            agent_id: agent_id.to_string(),
            kind: "watcher".to_string(),
            fields_changed: vec!["credential_status".to_string()],
            by: crate::events::IntegrationActor::User(user.id.clone()),
        },
    );
    Ok(())
}
