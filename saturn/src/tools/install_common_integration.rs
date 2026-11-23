//! `install_common_integration` agent tool — one-shots a catalog entry:
//! installs each present half (MCP / watcher / HTTP), wires credential
//! reuse between halves, and queues ask_user callbacks.
//!
//! Forward reference: watcher `credential_refs` are written immediately,
//! naming credentials that may not exist yet; `next_fire_at` stays NULL
//! until `handle_callback_response` sees the last credential land.

use super::mcp_catalog::{
    find_by_slug, HttpCatalogPart, HttpCredentialStrategy, WatcherCatalogPart,
    WatcherCredentialStrategy,
};
use super::{ToolContext, ToolResult};
use crate::api::integrations::{
    CredentialRef, CredentialStatus, HttpIntegrationConfig, WatcherConfig,
};
use crate::db;
use crate::events::{self, IntegrationActor, SystemEvent};
use genai::chat::Tool;
use serde_json::{json, Value};
use tracing::info;

pub fn tool() -> Tool {
    Tool::new("install_common_integration")
        .with_description(
            "Install a pre-vetted integration by slug. Looks up the catalog entry, spawns \
             the MCP server with verified args, creates the paired watcher (if applicable), \
             and wires credential reuse so the user is prompted once per credential. For \
             services with both halves (Telegram, Slack), get send + receive in one call. \
             Telegram inbound messages default to persistent priority delivery. \
             \
             **Use this BEFORE `create_mcp_integration` for any service in the catalog.** \
             Catalog packages are verified; manual creation risks 404'ing on the package name.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "slug": {
                    "type": "string",
                    "description": "Catalog slug from list_common_integrations (e.g. 'telegram')."
                },
                "name_prefix": {
                    "type": "string",
                    "description": "Optional prefix for the installed integration names. Default: the slug. The MCP integration is named `<prefix>` and the watcher (if any) is named `<prefix>-watcher`."
                }
            },
            "required": ["slug"],
            "additionalProperties": false
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let slug = match args.get("slug").and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => s,
        _ => return ToolResult::Error("Missing or empty 'slug'".into()),
    };
    let entry = match find_by_slug(slug) {
        Some(e) => e,
        None => {
            return ToolResult::Error(format!(
                "Catalog entry '{}' not found. Call `list_common_integrations` to see \
                 available slugs.",
                slug
            ))
        }
    };
    let name_prefix = args
        .get("name_prefix")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(slug);

    // Name-uniqueness checks up front so we reject before mutating any state.
    let existing = match db::get_integrations_for_agent(ctx.pool, ctx.agent_id).await {
        Ok(v) => v,
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
    };
    let mcp_name = name_prefix.to_string();
    let watcher_name = format!("{}-watcher", name_prefix);
    let http_name = format!("{}-tool", name_prefix);
    if entry.mcp.is_some()
        && existing
            .iter()
            .any(|i| i.kind == "mcp" && i.title == mcp_name)
    {
        return ToolResult::Error(format!(
            "You already have an MCP integration named '{}'. Pick a different `name_prefix` \
             or delete the existing one first.",
            mcp_name
        ));
    }
    if entry.watcher.is_some()
        && existing
            .iter()
            .any(|i| i.kind == "watcher" && i.title == watcher_name)
    {
        return ToolResult::Error(format!(
            "You already have a watcher named '{}'. Pick a different `name_prefix` or \
             delete the existing one first.",
            watcher_name
        ));
    }
    if entry.http_integration.is_some()
        && existing
            .iter()
            .any(|i| i.kind == "http" && i.title == http_name)
    {
        return ToolResult::Error(format!(
            "You already have an HTTP integration named '{}'. Pick a different \
             `name_prefix` or delete the existing one first.",
            http_name
        ));
    }

    // Defense in depth: a ReuseFromCompanionMcp watcher requires an MCP half.
    if let Some(watcher) = entry.watcher.as_ref() {
        if watcher.priority && !watcher.persistent {
            return ToolResult::Error("Catalog watcher priority requires persistent: true".into());
        }
        if let WatcherCredentialStrategy::ReuseFromCompanionMcp { .. } =
            &watcher.credential_strategy
        {
            if entry.mcp.is_none() {
                return ToolResult::Error(format!(
                    "Catalog entry '{}' has watcher.credential_strategy = ReuseFromCompanionMcp \
                     but no MCP half. This is a catalog bug; report it.",
                    slug
                ));
            }
        }
    }

    let agent_title = match db::get_agent(ctx.pool, ctx.agent_id).await {
        Ok(Some(a)) => a.title,
        _ => ctx.agent_id.to_string(),
    };

    // No catalog entry ships an MCP half yet; mcp_id stays None downstream.
    let mcp_id: Option<String> = None;
    let mcp_callback_ids: Vec<String> = Vec::new();

    let mut watcher_id: Option<String> = None;
    let mut watcher_callback_ids: Vec<String> = Vec::new();
    if let Some(watcher_part) = entry.watcher.as_ref() {
        match install_watcher_half(
            ctx,
            slug,
            &agent_title,
            &watcher_name,
            watcher_part,
            mcp_id.as_deref(),
        )
        .await
        {
            Ok((id, cb_ids, ready_now)) => {
                watcher_id = Some(id);
                watcher_callback_ids = cb_ids;
                let _ = ready_now;
            }
            Err(e) => {
                return ToolResult::Error(format!(
                    "MCP installed successfully ({}); watcher install failed: {}. \
                     Use list_common_integrations + install_common_integration again, or \
                     delete the MCP integration first.",
                    mcp_id.as_deref().unwrap_or("<none>"),
                    e
                ));
            }
        }
    }

    // HTTP half runs after the watcher so ReuseFromCompanion* can resolve new ids.
    let mut http_id: Option<String> = None;
    if let Some(http_part) = entry.http_integration.as_ref() {
        match install_http_half(
            ctx,
            &http_name,
            http_part,
            mcp_id.as_deref(),
            watcher_id.as_deref(),
        )
        .await
        {
            Ok(id) => http_id = Some(id),
            Err(e) => {
                return ToolResult::Error(format!(
                    "Earlier halves installed; HTTP integration install failed: {}. Delete \
                     the partial install (mcp_id={:?}, watcher_id={:?}) before retrying.",
                    e, mcp_id, watcher_id
                ));
            }
        }
    }

    info!(
        agent_id = %ctx.agent_id,
        slug = %slug,
        mcp_id = ?mcp_id,
        watcher_id = ?watcher_id,
        http_id = ?http_id,
        pending_callbacks = mcp_callback_ids.len() + watcher_callback_ids.len(),
        "install_common_integration: registered"
    );

    let pending = mcp_callback_ids.len() + watcher_callback_ids.len();
    let mut note = if pending > 0 {
        format!(
            "Catalog entry '{}' installed. Saturn has queued {} ask_user prompt(s) for required \
             credentials — end your turn now and the user will be prompted. Once answered, \
             the integration becomes fully live (MCP server starts / watcher polls / HTTP \
             integration becomes callable).",
            slug, pending
        )
    } else {
        format!(
            "Catalog entry '{}' installed and live (no credential prompts required).",
            slug
        )
    };
    // Append the entry's post-install step, e.g. Telegram's claim-the-bot message.
    if let Some(extra) = entry.post_install_note.as_ref() {
        note.push_str("\n\n");
        note.push_str(extra);
    }

    let all_callback_ids: Vec<String> = mcp_callback_ids
        .iter()
        .chain(watcher_callback_ids.iter())
        .cloned()
        .collect();

    ToolResult::Success(json!({
        "status": if pending > 0 { "pending_credentials" } else { "registered" },
        "slug": slug,
        "mcp_integration_id": mcp_id,
        "watcher_integration_id": watcher_id,
        "http_integration_id": http_id,
        "pending_credential_callback_ids": all_callback_ids,
        "note": note,
    }))
}

/// Installs the HTTP half (mirrors `create_http_integration::exec`) with
/// `credential_lookup_name` resolved from the catalog strategy. Returns the id.
async fn install_http_half(
    ctx: &ToolContext<'_>,
    http_name: &str,
    part: &HttpCatalogPart,
    mcp_id: Option<&str>,
    watcher_id: Option<&str>,
) -> Result<String, String> {
    // tool_name is catalog-fixed; a reinstall under a new name_prefix would
    // mint a duplicate and the LLM 400s every turn on duplicate-function-name.
    super::validate_http_integration_tool_name(ctx.pool, ctx.agent_id, &part.tool_name)
        .await
        .map_err(|e| {
            format!(
                "{} (catalog slug already installed — delete the existing integration \
                 with `delete_integration` before reinstalling)",
                e
            )
        })?;

    let credential_lookup_name: Option<String> = match &part.credential_strategy {
        HttpCredentialStrategy::None => None,
        HttpCredentialStrategy::ReuseFromCompanionMcp { mcp_env_var } => {
            let id = mcp_id.ok_or_else(|| {
                "ReuseFromCompanionMcp requires the MCP half to be installed first".to_string()
            })?;
            Some(format!("mcp:{}:{}", id, mcp_env_var))
        }
        HttpCredentialStrategy::ReuseFromCompanionWatcher { watcher_env_var } => {
            let id = watcher_id.ok_or_else(|| {
                "ReuseFromCompanionWatcher requires the watcher half to be installed first"
                    .to_string()
            })?;
            Some(format!("watcher:{}:{}", id, watcher_env_var))
        }
        HttpCredentialStrategy::Collect { .. } => {
            return Err(
                "HttpCredentialStrategy::Collect not yet supported in catalog installs — \
                 use ReuseFromCompanionWatcher / ReuseFromCompanionMcp for v1"
                    .to_string(),
            );
        }
    };

    let credential_status =
        if matches!(part.auth_kind, crate::api::integrations::HttpAuthKind::None) {
            CredentialStatus::NotApplicable
        } else if credential_lookup_name.is_some() {
            // Sibling ask_user still pending; Missing until the completion hook sets Set.
            CredentialStatus::Missing
        } else {
            CredentialStatus::NotApplicable
        };

    let cfg = HttpIntegrationConfig {
        url: part.url.clone(),
        method: part.method.clone(),
        headers: part.headers.clone(),
        body_schema: part.body_schema.clone(),
        auth_kind: part.auth_kind,
        credential_status,
        tool_name: part.tool_name.clone(),
        tool_description: part.tool_description.clone(),
        credential_lookup_name,
        response_mode: crate::api::integrations::HttpResponseMode::Inline,
        max_response_bytes: crate::tools::http_integration::private_artifact::MAX_RESPONSE_BYTES,
        artifact_owner_id: None,
    };
    let config_str =
        serde_json::to_string(&cfg).map_err(|e| format!("HTTP config serialize: {}", e))?;
    let integration = db::create_integration(
        ctx.pool,
        "http",
        "http",
        http_name,
        &config_str,
        true,
        "self_only",
        "agent",
        ctx.agent_id,
    )
    .await
    .map_err(|e| format!("Failed to create HTTP integration: {}", e))?;

    db::create_agent_integration(ctx.pool, ctx.agent_id, &integration.id)
        .await
        .map_err(|e| format!("Failed to attach HTTP integration: {}", e))?;

    events::emit(
        ctx.events,
        SystemEvent::IntegrationCreated {
            id: integration.id.clone(),
            agent_id: ctx.agent_id.to_string(),
            kind: "http".to_string(),
            by: IntegrationActor::Agent(ctx.agent_id.to_string()),
        },
    );
    Ok(integration.id)
}

/// Installs the watcher half. Returns `(integration_id, callback_ids,
/// ready_to_fire_now)`; ready_now is informational — seeding already happened.
async fn install_watcher_half(
    ctx: &ToolContext<'_>,
    catalog_slug: &str,
    agent_title: &str,
    watcher_name: &str,
    part: &WatcherCatalogPart,
    mcp_id: Option<&str>,
) -> Result<(String, Vec<String>, bool), String> {
    // credential_refs: ReuseFromCompanionMcp needs the MCP half's just-created id.
    let mut credential_refs: Vec<CredentialRef> = Vec::new();
    let mut collect_specs: Vec<&super::mcp_catalog::EnvCredentialSpec> = Vec::new();
    match &part.credential_strategy {
        WatcherCredentialStrategy::ReuseFromCompanionMcp { pairs } => {
            let id = mcp_id.ok_or_else(|| {
                "ReuseFromCompanionMcp requires the MCP half to be installed first".to_string()
            })?;
            for (watcher_var, mcp_var) in pairs {
                credential_refs.push(CredentialRef {
                    name: watcher_var.clone(),
                    // Forward ref: no credential yet, falls back to name resolution.
                    source_credential_id: None,
                    source_credential_name: format!("mcp:{}:{}", id, mcp_var),
                });
            }
        }
        WatcherCredentialStrategy::Collect { specs } => {
            for s in specs {
                collect_specs.push(s);
            }
        }
    }

    let cfg = WatcherConfig {
        poll_command: part.poll_command.clone(),
        interval_seconds: part.interval_seconds,
        on_fire_message: part.on_fire_message.clone(),
        timeout_seconds: part.timeout_seconds,
        description: Some(part.description.clone()),
        persistent: part.persistent,
        priority: part.priority,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
        last_errors_version: 1,
        credential_refs,
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: part.http_poll.clone().map(Box::new),
    };
    let mut config_value =
        serde_json::to_value(&cfg).map_err(|e| format!("Watcher config serialize: {}", e))?;
    config_value["catalog_origin"] = json!({"slug": catalog_slug, "watcher_delivery_version": 1});
    if !collect_specs.is_empty() {
        config_value["credential_collection_count"] = json!(collect_specs.len());
    }
    let config_str = config_value.to_string();
    let integration = db::create_integration(
        ctx.pool,
        "watcher",
        "watcher",
        watcher_name,
        &config_str,
        true,
        "self_only",
        "agent",
        ctx.agent_id,
    )
    .await
    .map_err(|e| format!("Failed to create watcher: {}", e))?;

    db::create_agent_integration(ctx.pool, ctx.agent_id, &integration.id)
        .await
        .map_err(|e| format!("Failed to attach watcher: {}", e))?;

    events::emit(
        ctx.events,
        SystemEvent::IntegrationCreated {
            id: integration.id.clone(),
            agent_id: ctx.agent_id.to_string(),
            kind: "watcher".to_string(),
            by: IntegrationActor::Agent(ctx.agent_id.to_string()),
        },
    );

    // Spawn ask_user callbacks for any Collect-strategy credentials.
    let mut callback_ids = Vec::with_capacity(collect_specs.len());
    for spec in collect_specs {
        // Pre-format the intro so the shared helper stays wording-agnostic.
        let intro = format!(
            "Agent '{}' is installing watcher '{}' (catalog).",
            agent_title, watcher_name
        );
        let cb_id = super::create_watcher::spawn_watcher_credential_callback(
            ctx,
            &integration.id,
            agent_title,
            &intro,
            &spec.name,
            &spec.prompt,
            spec.where_to_get.as_deref(),
        )
        .await
        .map_err(|e| {
            format!(
                "Failed to create watcher-credential callback for {}: {}",
                spec.name, e
            )
        })?;
        callback_ids.push(cb_id);
    }

    // Seed next_fire_at only if nothing's pending; else NULL until deps land.
    let any_pending = !callback_ids.is_empty() || any_pending_dep_callbacks(ctx.pool, &cfg).await?;
    let ready_now = !any_pending;
    if ready_now {
        let now_secs = chrono::Utc::now().timestamp();
        db::set_integration_next_fire_at(ctx.pool, &integration.id, now_secs)
            .await
            .map_err(|e| format!("Failed to seed watcher next_fire_at: {}", e))?;
    }

    Ok((integration.id, callback_ids, ready_now))
}

/// True when any `credential_refs` credential is still being collected via a
/// pending callback; decides whether install seeds `next_fire_at`.
async fn any_pending_dep_callbacks(
    pool: &sqlx::SqlitePool,
    cfg: &WatcherConfig,
) -> Result<bool, String> {
    for cref in &cfg.credential_refs {
        // Key shape `<kind>:<id>:<env_var>`; pending callback = credential not ready.
        let parts: Vec<&str> = cref.source_credential_name.splitn(3, ':').collect();
        if parts.len() != 3 {
            continue; // malformed; let runtime handle
        }
        let kind = parts[0];
        let integration_id = parts[1];
        let count = match kind {
            "mcp" => db::count_pending_mcp_credential_callbacks(pool, integration_id)
                .await
                .map_err(|e| format!("DB error counting pending MCP callbacks: {}", e))?,
            "watcher" => db::count_pending_watcher_credential_callbacks(pool, integration_id)
                .await
                .map_err(|e| format!("DB error counting pending watcher callbacks: {}", e))?,
            _ => 0,
        };
        if count > 0 {
            return Ok(true);
        }
        // Defensive: no pending callback and no credential means nothing collects it.
        let exists = db::get_encrypted_credential_by_name(pool, &cref.source_credential_name)
            .await
            .map_err(|e| format!("DB error checking credential: {}", e))?
            .is_some();
        if !exists {
            return Ok(true); // not ready; leave next_fire_at NULL rather than fire-and-fail
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    async fn test_pool() -> sqlx::SqlitePool {
        let options = SqliteConnectOptions::new()
            .filename(":memory:")
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("test pool");
        crate::db::run_migrations(&pool).await.expect("migrations");
        pool
    }

    /// Regression: gate must reject a duplicate catalog tool_name across
    /// reinstalls under a different name_prefix (else the LLM 400-loops).
    #[tokio::test]
    async fn install_http_validates_tool_name_collision() {
        let pool = test_pool().await;
        let agent =
            crate::db::create_agent(&pool, "agent-a", None, None, None, None, None, None, false)
                .await
                .expect("create agent");

        // Pre-existing HTTP integration with the catalog's tool_name.
        let cfg = crate::api::integrations::HttpIntegrationConfig {
            url: "https://example.com".into(),
            method: "POST".into(),
            headers: std::collections::HashMap::new(),
            body_schema: serde_json::json!({}),
            auth_kind: crate::api::integrations::HttpAuthKind::None,
            credential_status: crate::api::integrations::CredentialStatus::NotApplicable,
            tool_name: "telegram_send_message".into(),
            tool_description: "first install".into(),
            credential_lookup_name: None,
            response_mode: crate::api::integrations::HttpResponseMode::Inline,
            max_response_bytes:
                crate::tools::http_integration::private_artifact::MAX_RESPONSE_BYTES,
            artifact_owner_id: None,
        };
        let cfg_str = serde_json::to_string(&cfg).expect("serialize");
        let existing = crate::db::create_integration(
            &pool,
            "http",
            "http",
            "telegram-tool",
            &cfg_str,
            true,
            "self_only",
            "agent",
            &agent.id,
        )
        .await
        .expect("create existing");
        crate::db::create_agent_integration(&pool, &agent.id, &existing.id)
            .await
            .expect("attach existing");

        // name_prefix can't sidestep the gate — it changes the title, not tool_name.
        let result = super::super::validate_http_integration_tool_name(
            &pool,
            &agent.id,
            "telegram_send_message",
        )
        .await;

        assert!(
            result.is_err(),
            "validation must reject re-install of a tool_name already attached \
             to the agent; got Ok"
        );
        let err = result.unwrap_err();
        assert!(
            err.contains("already have"),
            "error must clearly tell the agent the tool_name already exists so \
             they know to delete first; got: {}",
            err
        );

        // Non-colliding name must pass — proves the check is collision-specific.
        let other_ok =
            super::super::validate_http_integration_tool_name(&pool, &agent.id, "some_other_tool")
                .await;
        assert!(
            other_ok.is_ok(),
            "validation must allow tool_names that don't collide; got: {:?}",
            other_ok
        );
    }

    /// Source guard: `exec` must append `post_install_note`, or the agent
    /// silently drops the entry's manual post-setup step.
    #[test]
    fn exec_appends_post_install_note() {
        let src = include_str!("install_common_integration.rs");
        let fn_start = src.find("pub async fn exec(").expect("exec must exist");
        let window = &src[fn_start..];
        assert!(
            window.contains("entry.post_install_note"),
            "exec must append entry.post_install_note to the install note so the \
             agent relays the entry's manual post-setup step to the user"
        );
    }

    /// Source guard: `install_http_half` must call the validation fn — the
    /// unit test above tests the fn directly and wouldn't catch call-site removal.
    #[test]
    fn install_http_half_calls_tool_name_validation() {
        let src = include_str!("install_common_integration.rs");
        // Loose 4KB window around the fn signature, not exact-format matching.
        let fn_start = src
            .find("async fn install_http_half(")
            .expect("install_http_half must exist");
        let window_end = (fn_start + 4096).min(src.len());
        let window = &src[fn_start..window_end];
        assert!(
            window.contains("validate_http_integration_tool_name"),
            "install_http_half must call validate_http_integration_tool_name \
             before creating the HTTP integration — without it, two catalog \
             installs of the same slug under different name_prefix mint \
             integrations sharing a tool_name and the LLM returns 400 \
             'function name X is duplicated' every turn (unrecoverable loop)"
        );
    }
}
