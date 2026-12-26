use super::helpers::{build_envelope, ensure_integration_belongs_to_agent, find, not_found};
use super::{
    http_credential_status, CreateIntegrationRequest, HttpAuthKind, HttpIntegrationConfig,
    HttpResponseMode, IntegrationConfig, UpdateIntegrationConfig, UpdateIntegrationRequest,
};
use crate::api::auth::CurrentUser;
use crate::api::{ensure_agent_exists, ApiError, AppState};
use crate::db;
use crate::events::{self, IntegrationActor, SystemEvent};
use crate::tools;
use crate::tools::http_integration::private_artifact;
use crate::tools::ssrf_guard;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use std::collections::HashMap;

pub(super) async fn create_integration(
    State(state): State<AppState>,
    Path(agent_id): Path<String>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<CreateIntegrationRequest>,
) -> Result<(StatusCode, Json<super::IntegrationEnvelope>), ApiError> {
    ensure_agent_exists(&state, &agent_id).await?;
    let use_tool = |message: &str| {
        Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "use_agent_tool",
            message,
        ))
    };
    let (name, cfg) = match body {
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
            validate_http(
                &state.pool,
                &agent_id,
                Some(&url),
                Some(&headers),
                Some(&tool_name),
            )
            .await?;
            // Refuse a token rather than silently dropping it and lying about status.
            if credential_token.is_some() && auth_kind != HttpAuthKind::None {
                return Err(ApiError::new(
                    StatusCode::NOT_IMPLEMENTED,
                    "credential_persistence_not_wired",
                    "Setting credential_token via this endpoint is not yet wired; \
                     create the integration without a token and use the (forthcoming) \
                     credential-set flow.",
                ));
            }
            if !(1..=private_artifact::MAX_RESPONSE_BYTES).contains(&max_response_bytes) {
                return Err(ApiError::bad_request(
                    "invalid_response_limit",
                    "Response limit must be 1..2097152 bytes",
                ));
            }
            let cfg = HttpIntegrationConfig {
                url,
                method,
                headers,
                body_schema,
                auth_kind,
                credential_status: http_credential_status(auth_kind),
                tool_name,
                tool_description,
                credential_lookup_name: None,
                response_mode,
                max_response_bytes,
                artifact_owner_id: (response_mode == HttpResponseMode::PrivateArtifact)
                    .then(|| agent_id.clone()),
            };
            (name, IntegrationConfig::Http(cfg))
        }
        CreateIntegrationRequest::Mcp { .. } => {
            return use_tool(
                "MCP integrations are created via the `create_mcp_integration` agent \
                 tool, not REST. The agent specifies the server command, args, and \
                 required env vars; Saturn prompts the user for credentials via ask_user. \
                 Visualizer-driven creation is a follow-on stream.",
            )
        }
        CreateIntegrationRequest::Schedule { .. } => {
            return use_tool(
                "Schedule integrations are created via the `create_schedule` agent tool \
                 (recurring or one-shot), not REST. Visualizer-driven creation is a \
                 follow-on stream.",
            )
        }
        CreateIntegrationRequest::Webhook { .. } => {
            return use_tool(
                "Webhook integrations are created via the `create_inbound_webhook` agent \
                 tool, not REST. Visualizer-driven creation is a follow-on stream.",
            )
        }
        CreateIntegrationRequest::Watcher { .. } => {
            return use_tool(
                "Watcher integrations are created via the `create_watcher` agent tool, \
                 not REST. The agent owns the poll_command; Saturn owns the schedule, \
                 sandbox, and fire-on-non-empty-stdout gate. Visualizer-driven creation \
                 is a follow-on stream.",
            )
        }
    };
    let config_json = serde_json::to_string(&cfg).map_err(|_| {
        ApiError::bad_request("invalid_config", "Failed to serialize integration config")
    })?;
    let row = tools::integration_auth::create_attached_integration(
        &state.pool,
        &state.events,
        db::NewAttachedIntegration {
            kind: "http",
            title: &name,
            config: &config_json,
            created_by_kind: "user",
            created_by_id: &user.id,
            agent_id: &agent_id,
            next_fire_at: None,
            webhook_token: None,
        },
        IntegrationActor::User(user.id.clone()),
    )
    .await?;
    let envelope = build_envelope(&state, &agent_id, &row).await?;
    Ok((StatusCode::CREATED, Json(envelope)))
}

/// Write-path gates shared by create and patch, in this order: SSRF on the
/// URL, forbidden header names, then tool-name format and collisions.
async fn validate_http(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
    url: Option<&str>,
    headers: Option<&HashMap<String, String>>,
    tool_name: Option<&str>,
) -> Result<(), ApiError> {
    if let Some(url) = url {
        let grants = ssrf_guard::agent_host_grants(pool, agent_id).await;
        if let Err(reason) = ssrf_guard::validate_url_for_ssrf_async(url, &grants).await {
            let message = format!("URL rejected: {}", reason);
            return Err(ApiError::bad_request("invalid_url", message));
        }
    }
    if let Some(headers) = headers {
        ssrf_guard::validate_header_names(headers.keys().map(String::as_str))
            .map_err(|msg| ApiError::bad_request("invalid_header", msg))?;
    }
    if let Some(tool_name) = tool_name {
        tools::validate_http_integration_tool_name(pool, agent_id, tool_name)
            .await
            .map_err(|msg| ApiError::bad_request("invalid_tool_name", msg))?;
    }
    Ok(())
}

pub(super) async fn update_integration(
    State(state): State<AppState>,
    Path((agent_id, int_id)): Path<(String, String)>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<UpdateIntegrationRequest>,
) -> Result<Json<super::IntegrationEnvelope>, ApiError> {
    ensure_agent_exists(&state, &agent_id).await?;
    ensure_integration_belongs_to_agent(&state, &agent_id, &int_id).await?;

    let _policy_guard = private_artifact::lock_policy(&int_id).await;
    let existing = find(&state, &int_id).await?;
    private_artifact::require_owner(&existing.config, &agent_id).map_err(|code| {
        ApiError::new(
            StatusCode::FORBIDDEN,
            code,
            "Private response policy belongs to another agent",
        )
    })?;
    if let Some(name) = body.name.as_deref() {
        if existing.kind == "mcp" && name != existing.title {
            tools::dispatch::check_new_mcp_name(&state.pool, &agent_id, name)
                .await
                .map_err(|message| ApiError::bad_request("invalid_name", message))?;
        }
    }
    let merged_config = match &body.config_patch {
        Some(patch) => {
            let new_cfg = apply_config_patch(&state.pool, &agent_id, &existing, patch).await?;
            let json = serde_json::to_string(&new_cfg).map_err(|_| {
                ApiError::bad_request("invalid_config", "Failed to re-serialize patched config")
            })?;
            Some(json)
        }
        None => None,
    };
    let mut fields_changed = Vec::new();
    if body.name.is_some() {
        fields_changed.push("name");
    }
    if body.config_patch.is_some() {
        fields_changed.push("config");
    }
    private_artifact::guarded_update(
        &state.pool,
        &int_id,
        &agent_id,
        &existing.config,
        body.name.as_deref(),
        merged_config.as_deref(),
    )
    .await
    .map_err(|code| {
        ApiError::conflict(
            code,
            "Integration changed or private response policy forbids this update",
        )
    })?;
    let Ok(Some(updated)) = db::get_integration(&state.pool, &int_id).await else {
        return Err(ApiError::not_found(
            "integration_unavailable",
            "Integration unavailable",
        ));
    };
    events::emit(
        &state.events,
        SystemEvent::integration_updated(
            &updated.id,
            &agent_id,
            &updated.kind,
            fields_changed,
            IntegrationActor::User(user.id),
        ),
    );
    Ok(Json(build_envelope(&state, &agent_id, &updated).await?))
}

pub(super) async fn delete_integration(
    State(state): State<AppState>,
    Path((agent_id, int_id)): Path<(String, String)>,
    CurrentUser(user): CurrentUser,
) -> Result<StatusCode, ApiError> {
    ensure_agent_exists(&state, &agent_id).await?;
    ensure_integration_belongs_to_agent(&state, &agent_id, &int_id).await?;
    let existing = find(&state, &int_id).await?;
    if !db::delete_integration(&state.pool, &int_id).await? {
        return Err(not_found());
    }
    let by = IntegrationActor::User(user.id);
    super::membership::finish_delete(&state, &existing, agent_id, by).await;
    Ok(StatusCode::NO_CONTENT)
}

/// Applies a typed patch onto the stored config; absent fields stay as they are.
async fn apply_config_patch(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
    existing: &db::Integration,
    patch: &UpdateIntegrationConfig,
) -> Result<serde_json::Value, ApiError> {
    let patch_kind = match patch {
        UpdateIntegrationConfig::Http { .. } => "http",
        UpdateIntegrationConfig::Mcp {} => "mcp",
        UpdateIntegrationConfig::Schedule {} => "schedule",
        UpdateIntegrationConfig::Webhook {} => "webhook",
    };
    if patch_kind != existing.kind {
        let message = format!(
            "config_patch kind '{}' does not match integration kind '{}'",
            patch_kind, existing.kind
        );
        return Err(ApiError::bad_request("kind_mismatch", message));
    }
    let UpdateIntegrationConfig::Http {
        url,
        method,
        headers,
        body_schema,
        tool_name,
        tool_description,
        response_mode,
        max_response_bytes,
    } = patch
    else {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "kind_not_yet_implemented",
            "Updates for this integration kind are not yet supported",
        ));
    };
    let existing_config = &existing.config;
    if tools::mcp_catalog::Chat::installed(existing_config).is_some() {
        return Err(ApiError::bad_request(
            "catalog_tool",
            "Reinstall the chat integration to change its channel",
        ));
    }
    let internal =
        |message: &str| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "invalid_config", message);
    let mut cfg: HttpIntegrationConfig = serde_json::from_value(existing_config.clone())
        .map_err(|_| internal("Existing HTTP integration config is malformed"))?;
    let renamed = tool_name.as_deref().filter(|v| *v != cfg.tool_name);
    validate_http(pool, agent_id, url.as_deref(), headers.as_ref(), renamed).await?;
    if let Some(v) = url {
        cfg.url = v.clone();
    }
    if let Some(v) = method {
        cfg.method = v.clone();
    }
    if let Some(v) = headers {
        cfg.headers = v.clone();
    }
    if let Some(v) = body_schema {
        cfg.body_schema = v.clone();
    }
    if let Some(v) = tool_name {
        cfg.tool_name = v.clone();
    }
    if let Some(v) = tool_description {
        cfg.tool_description = v.clone();
    }
    let invalid_policy = |code| ApiError::bad_request(code, "Invalid HTTP response policy");
    let mut value = serde_json::to_value(&cfg).map_err(|_| invalid_policy("invalid_config"))?;
    private_artifact::apply_policy(&mut value, agent_id, *response_mode, *max_response_bytes)
        .map_err(invalid_policy)?;
    cfg = serde_json::from_value(value).map_err(|_| invalid_policy("invalid_config"))?;
    let mut patched = serde_json::to_value(IntegrationConfig::Http(cfg))
        .map_err(|_| internal("Failed to re-serialize patched HTTP config"))?;
    // Server-owned pairing metadata isn't part of the public HTTP schema.
    if let Some(install) = existing_config.get("common_install") {
        patched["common_install"] = install.clone();
    }
    Ok(patched)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_http_reports_url_then_header_then_tool_name() {
        let _env = ssrf_guard::tests::env_guard();
        unsafe { std::env::remove_var(ssrf_guard::TEST_BYPASS_ENV) };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let pool = crate::test_support::pool().await;
            let agent = crate::test_support::agent(&pool, "validator").await;
            let headers = HashMap::from([("Cookie".to_string(), "x".to_string())]);
            let metadata = "http://169.254.169.254/latest";
            for (url, headers, code) in [
                (Some(metadata), Some(&headers), "invalid_url"),
                (None, Some(&headers), "invalid_header"),
                (None, None, "invalid_tool_name"),
            ] {
                let err = validate_http(&pool, &agent.id, url, headers, Some("send_message"))
                    .await
                    .unwrap_err();
                assert_eq!(err.code, code);
            }
            assert!(
                validate_http(&pool, &agent.id, None, None, Some("fresh_tool"))
                    .await
                    .is_ok()
            );
        });
    }
}
