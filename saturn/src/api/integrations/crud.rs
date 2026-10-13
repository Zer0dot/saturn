use super::helpers::{build_envelope, ensure_agent_exists, ensure_integration_belongs_to_agent};
use super::{
    http_credential_status, CreateIntegrationRequest, HttpAuthKind, HttpIntegrationConfig,
    IntegrationConfig, UpdateIntegrationConfig, UpdateIntegrationRequest,
};
use crate::api::auth::CurrentUser;
use crate::api::{db_error, error_response, AppState};
use crate::db;
use crate::events::{self, IntegrationActor, SystemEvent};
use crate::tools;
use crate::tools::ssrf_guard::validate_url_for_ssrf;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;

pub(super) async fn create_integration(
    State(state): State<AppState>,
    Path(agent_id): Path<String>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<CreateIntegrationRequest>,
) -> Response {
    if let Err(resp) = ensure_agent_exists(&state, &agent_id).await {
        return resp;
    }

    let (kind, name, config_value) = match body {
        CreateIntegrationRequest::Http {
            name,
            url,
            method,
            headers,
            body_schema,
            auth_kind,
            credential_token,
            tool_name,
            tool_description,
            response_mode,
            max_response_bytes,
        } => {
            // SSRF guard: reject non-public hosts (metadata/loopback/RFC1918/link-local)
            // unless the user approved this agent for the host.
            let grants = tools::ssrf_guard::agent_host_grants(&state.pool, &agent_id).await;
            if let Err(reason) = validate_url_for_ssrf(&url, &grants) {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_url",
                    &format!("URL rejected: {}", reason),
                );
            }

            // Forbidden-header gate: blocks Authorization/Cookie/Host/Proxy-*
            // from persisting (same gate as the agent-tool path).
            if let Err(msg) =
                tools::ssrf_guard::validate_header_names(headers.keys().map(String::as_str))
            {
                return error_response(StatusCode::BAD_REQUEST, "invalid_header", &msg);
            }

            // Validates tool_name format + collisions before any DB write
            // (same helper as the agent tool).
            if let Err(msg) =
                tools::validate_http_integration_tool_name(&state.pool, &agent_id, &tool_name).await
            {
                return error_response(StatusCode::BAD_REQUEST, "invalid_tool_name", &msg);
            }

            // Credential persistence lives elsewhere; refuse a token rather
            // than silently dropping it and lying about status.
            if credential_token.is_some() && auth_kind != HttpAuthKind::None {
                return error_response(
                    StatusCode::NOT_IMPLEMENTED,
                    "credential_persistence_not_wired",
                    "Setting credential_token via this endpoint is not yet wired; \
                     create the integration without a token and use the (forthcoming) \
                     credential-set flow.",
                );
            }

            let credential_status = http_credential_status(auth_kind);

            if !(1..=crate::tools::http_integration::private_artifact::MAX_RESPONSE_BYTES)
                .contains(&max_response_bytes)
            {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_response_limit",
                    "Response limit must be 1..2097152 bytes",
                );
            }
            let cfg = HttpIntegrationConfig {
                url,
                method,
                headers,
                body_schema,
                auth_kind,
                credential_status,
                tool_name,
                tool_description,
                credential_lookup_name: None,
                response_mode,
                max_response_bytes,
                artifact_owner_id: (response_mode == super::HttpResponseMode::PrivateArtifact)
                    .then(|| agent_id.clone()),
            };
            ("http", name, IntegrationConfig::Http(cfg))
        }
        CreateIntegrationRequest::Mcp { .. } => {
            return error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "use_agent_tool",
                "MCP integrations are created via the `create_mcp_integration` agent \
                 tool, not REST. The agent specifies the server command, args, and \
                 required env vars; Saturn prompts the user for credentials via ask_user. \
                 Visualizer-driven creation is a follow-on stream.",
            );
        }
        CreateIntegrationRequest::Schedule { .. } => {
            return error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "use_agent_tool",
                "Schedule integrations are created via the `create_schedule` agent tool \
                 (recurring or one-shot), not REST. Visualizer-driven creation is a \
                 follow-on stream.",
            );
        }
        CreateIntegrationRequest::Webhook { .. } => {
            return error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "use_agent_tool",
                "Webhook integrations are created via the `create_inbound_webhook` agent \
                 tool, not REST. Visualizer-driven creation is a follow-on stream.",
            );
        }
        CreateIntegrationRequest::Watcher { .. } => {
            return error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "use_agent_tool",
                "Watcher integrations are created via the `create_watcher` agent tool, \
                 not REST. The agent owns the poll_command; Saturn owns the schedule, \
                 sandbox, and fire-on-non-empty-stdout gate. Visualizer-driven creation \
                 is a follow-on stream.",
            );
        }
    };

    let config_json = match serde_json::to_string(&config_value) {
        Ok(s) => s,
        Err(_) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_config",
                "Failed to serialize integration config",
            );
        }
    };

    let row = match db::create_integration(
        &state.pool,
        kind,
        kind, // node_type mirrors kind
        &name,
        &config_json,
        true, // discoverable
        "self_only",
        "user",
        &user.id,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => return db_error(e),
    };

    // Links integration to agent so it shows in GET /agents/{id}/integrations.
    if let Err(e) = db::create_agent_integration(&state.pool, &agent_id, &row.id).await {
        return db_error(e);
    }

    events::emit(
        &state.events,
        SystemEvent::IntegrationCreated {
            id: row.id.clone(),
            agent_id: agent_id.clone(),
            kind: kind.to_string(),
            by: IntegrationActor::User(user.id.clone()),
        },
    );

    let envelope = match build_envelope(&state, &agent_id, &row).await {
        Ok(env) => env,
        Err(resp) => return resp,
    };

    // credential_status lives in envelope.config for HTTP; clients read it there.
    (StatusCode::CREATED, Json(envelope)).into_response()
}

pub(super) async fn update_integration(
    State(state): State<AppState>,
    Path((agent_id, int_id)): Path<(String, String)>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<UpdateIntegrationRequest>,
) -> Response {
    if let Err(resp) = ensure_agent_exists(&state, &agent_id).await {
        return resp;
    }
    if let Err(resp) = ensure_integration_belongs_to_agent(&state, &agent_id, &int_id).await {
        return resp;
    }

    let _policy_guard =
        crate::tools::http_integration::private_artifact::lock_policy(&int_id).await;
    let existing = match db::get_integration(&state.pool, &int_id).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, "not_found", "Integration not found")
        }
        Err(e) => return db_error(e),
    };

    if let Err(code) =
        crate::tools::http_integration::private_artifact::require_owner(&existing.config, &agent_id)
    {
        return error_response(
            StatusCode::FORBIDDEN,
            code,
            "Private response policy belongs to another agent",
        );
    }
    // Applies typed patch onto existing config; patch kind must match the row.
    let merged_config = match body.config_patch.as_ref() {
        Some(patch) => {
            let new_cfg = match apply_config_patch(
                &state.pool,
                &agent_id,
                &existing.kind,
                &existing.config,
                patch,
            )
            .await
            {
                Ok(v) => v,
                Err(resp) => return resp,
            };
            match serde_json::to_string(&new_cfg) {
                Ok(s) => Some(s),
                Err(_) => {
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        "invalid_config",
                        "Failed to re-serialize patched config",
                    );
                }
            }
        }
        None => None,
    };

    let mut fields_changed: Vec<String> = Vec::new();
    if body.name.is_some() {
        fields_changed.push("name".into());
    }
    if body.config_patch.is_some() {
        fields_changed.push("config".into());
    }

    if let Err(code) = crate::tools::http_integration::private_artifact::guarded_update(
        &state.pool,
        &int_id,
        &agent_id,
        &existing.config,
        body.name.as_deref(),
        merged_config.as_deref(),
    )
    .await
    {
        return error_response(
            StatusCode::CONFLICT,
            code,
            "Integration changed or private response policy forbids this update",
        );
    }
    let updated = match db::get_integration(&state.pool, &int_id).await {
        Ok(Some(row)) => row,
        _ => {
            return error_response(
                StatusCode::NOT_FOUND,
                "integration_unavailable",
                "Integration unavailable",
            )
        }
    };

    events::emit(
        &state.events,
        SystemEvent::IntegrationUpdated {
            id: updated.id.clone(),
            agent_id: agent_id.clone(),
            kind: updated.kind.clone(),
            fields_changed,
            by: IntegrationActor::User(user.id.clone()),
        },
    );

    match build_envelope(&state, &agent_id, &updated).await {
        Ok(env) => Json(env).into_response(),
        Err(resp) => resp,
    }
}

pub(crate) async fn delete_integration(
    State(state): State<AppState>,
    Path((agent_id, int_id)): Path<(String, String)>,
    CurrentUser(user): CurrentUser,
) -> Response {
    if let Err(resp) = ensure_agent_exists(&state, &agent_id).await {
        return resp;
    }
    if let Err(resp) = ensure_integration_belongs_to_agent(&state, &agent_id, &int_id).await {
        return resp;
    }

    let existing = match db::get_integration(&state.pool, &int_id).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, "not_found", "Integration not found")
        }
        Err(e) => return db_error(e),
    };

    match db::delete_integration(&state.pool, &int_id).await {
        Ok(true) => {
            crate::tools::integration_auth::reap_unreferenced_credentials_for_integration(
                &state.pool,
                &existing,
            )
            .await;
            // Reap watcher's in-flight poll now rather than at timeout_seconds.
            if existing.kind == "watcher" {
                state.watcher.cancel(&int_id);
            }
            events::emit(
                &state.events,
                SystemEvent::IntegrationDeleted {
                    id: int_id.clone(),
                    agent_id: agent_id.clone(),
                    kind: existing.kind.clone(),
                    by: IntegrationActor::User(user.id.clone()),
                },
            );
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => error_response(StatusCode::NOT_FOUND, "not_found", "Integration not found"),
        Err(e) => db_error(e),
    }
}

/// Applies a typed `UpdateIntegrationConfig` patch onto existing config
/// JSON, field-by-field; absent `Option` fields are left untouched.
// `Err(Response)` unboxed by design — heavy either way, consistent with api/.
#[allow(clippy::result_large_err)]
async fn apply_config_patch(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
    existing_kind: &str,
    existing_config: &serde_json::Value,
    patch: &UpdateIntegrationConfig,
) -> Result<serde_json::Value, Response> {
    // Patch's tag must match the row's kind.
    let patch_kind = match patch {
        UpdateIntegrationConfig::Http { .. } => "http",
        UpdateIntegrationConfig::Mcp {} => "mcp",
        UpdateIntegrationConfig::Schedule {} => "schedule",
        UpdateIntegrationConfig::Webhook {} => "webhook",
    };
    if patch_kind != existing_kind {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "kind_mismatch",
            &format!(
                "config_patch kind '{}' does not match integration kind '{}'",
                patch_kind, existing_kind
            ),
        ));
    }

    match patch {
        UpdateIntegrationConfig::Http {
            url,
            method,
            headers,
            body_schema,
            tool_name,
            tool_description,
            response_mode,
            max_response_bytes,
        } => {
            let mut cfg: HttpIntegrationConfig = serde_json::from_value(existing_config.clone())
                .map_err(|_| {
                    error_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "invalid_config",
                        "Existing HTTP integration config is malformed",
                    )
                })?;
            if let Some(v) = url {
                // SSRF guard on update (mirrors the agent-tool gate) — blocks
                // PUTting a metadata IP via REST.
                let grants = tools::ssrf_guard::agent_host_grants(pool, agent_id).await;
                if let Err(reason) = validate_url_for_ssrf(v, &grants) {
                    return Err(error_response(
                        StatusCode::BAD_REQUEST,
                        "invalid_url",
                        &format!("URL rejected: {}", reason),
                    ));
                }
                cfg.url = v.clone();
            }
            if let Some(v) = method {
                cfg.method = v.clone();
            }
            if let Some(v) = headers {
                // Same forbidden-header gate as create — no edit-after-create loophole.
                if let Err(msg) =
                    tools::ssrf_guard::validate_header_names(v.keys().map(String::as_str))
                {
                    return Err(error_response(
                        StatusCode::BAD_REQUEST,
                        "invalid_header",
                        &msg,
                    ));
                }
                cfg.headers = v.clone();
            }
            if let Some(v) = body_schema {
                cfg.body_schema = v.clone();
            }
            if let Some(v) = tool_name {
                if v != &cfg.tool_name {
                    if let Err(msg) =
                        tools::validate_http_integration_tool_name(pool, agent_id, v).await
                    {
                        return Err(error_response(
                            StatusCode::BAD_REQUEST,
                            "invalid_tool_name",
                            &msg,
                        ));
                    }
                }
                cfg.tool_name = v.clone();
            }
            if let Some(v) = tool_description {
                cfg.tool_description = v.clone();
            }
            let mut value = serde_json::to_value(&cfg).map_err(|_| {
                error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_config",
                    "Invalid HTTP response policy",
                )
            })?;
            crate::tools::http_integration::private_artifact::apply_policy(
                &mut value,
                agent_id,
                *response_mode,
                *max_response_bytes,
            )
            .map_err(|code| {
                error_response(
                    StatusCode::BAD_REQUEST,
                    code,
                    "Invalid HTTP response policy",
                )
            })?;
            cfg = serde_json::from_value(value).map_err(|_| {
                error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_config",
                    "Invalid HTTP response policy",
                )
            })?;
            serde_json::to_value(IntegrationConfig::Http(cfg)).map_err(|_| {
                error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "invalid_config",
                    "Failed to re-serialize patched HTTP config",
                )
            })
        }
        // Non-http kinds can't exist yet (create returns 422); unreachable until wired.
        _ => Err(error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "kind_not_yet_implemented",
            "Updates for this integration kind are not yet supported",
        )),
    }
}
