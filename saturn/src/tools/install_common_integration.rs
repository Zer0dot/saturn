//! `install_common_integration` agent tool — one-shots a catalog entry:
//! installs each present half (watcher / HTTP), wires credential
//! reuse between halves, and queues ask_user callbacks. The watcher's
//! `next_fire_at` stays NULL until the last collected credential lands.

use super::mcp_catalog::{
    find_by_slug, HttpCatalogPart, HttpCredentialStrategy, WatcherCatalogPart,
    WatcherCredentialStrategy,
};
use super::{integration_auth::create_attached_integration, ToolContext, ToolResult};
use crate::api::integrations::{CredentialStatus, HttpIntegrationConfig, WatcherConfig};
use crate::db;
use crate::events::IntegrationActor;
use genai::chat::Tool;
use serde_json::{json, Value};
use tracing::info;

pub fn tool() -> Tool {
    Tool::new("install_common_integration")
        .with_description(
            "Install a curated integration. Chat users are prompted once per token: a shared bot token and, for Slack, an app token; \
             remote MCP uses Saturn authorization or secure credential prompts. Never ask for secrets in chat. \
             Discord: ask_user where and who first if unclear, before IDs or tokens. Use this BEFORE manual integration setup.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "slug": {
                    "type": "string",
                    "description": "From list_common_integrations."
                },
                "bubbles_url": {"type":"string","description":"Only the public /mcp URL from Connect your AI."},
                "discord_mode":{"type":"string","enum":["private","dm","shared","both"],"description":"Discord inputs. Default private."},
                "allowed_user_ids":{"type":"array","items":{"type":"string"},"maxItems":8,"description":"Extra Discord IDs share agent history."},
                "allow_all":{"type":"boolean","description":"Explicit consent for ALL Discord inputs."},
                "channel_id": {"type":"string","description":"Discord channel; omit for dm."},
                "user_id": {"type":"string","description":"Discord only: owner’s own decimal user ID."},
                "name_prefix": {
                    "type": "string",
                    "description": "Defaults to slug."
                }
            },
            "required": ["slug"],
            "additionalProperties": false
        }))
}

pub async fn exec(
    ctx: &ToolContext<'_>,
    args: &Value,
    activity: Option<&mut super::ToolActivity>,
) -> ToolResult {
    let slug = match args.get("slug").and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => s,
        _ => return ToolResult::Error("Missing or empty 'slug'".into()),
    };
    let mut entry = match find_by_slug(slug) {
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

    // Serialize competing installs for the same agent through preflight and insert.
    let lock = super::dispatch::file_lock(&format!("common-install:{}", ctx.agent_id));
    let _install = lock.lock().await;
    // Name-uniqueness checks up front so we reject before mutating any state.
    let existing = match db::get_integrations_for_agent(ctx.pool, ctx.agent_id).await {
        Ok(v) => v,
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
    };
    let rows =
        super::uninstall_common_integration::installed_rows(&existing, name_prefix, ctx.agent_id);
    if !rows.is_empty() {
        if slug == "discord"
            && rows
                .iter()
                .all(|r| r.config["common_install"]["slug"] == "discord")
        {
            return ToolResult::Success(
                json!({"status":"already_installed","watcher_id":rows.iter().find(|row|row.kind=="watcher").map(|w|&w.id),"current":rows[0].config["common_install"],"setup":super::mcp_catalog::setup::guide(&entry),"note":"To change access use update_watcher with allowed_user_ids or explicit allow_all; wait for token owner approval. No reinstall."}),
            );
        }
        return ToolResult::Error("A catalog install already uses this prefix. Uninstall it first or choose another prefix.".into());
    }
    if let Some(remote) = entry.remote_mcp {
        if super::ssrf_guard::running_on_fly() {
            return ToolResult::Error("Remote OAuth requires self-hosted Saturn".into());
        }
        let url = if slug == "bubbles" {
            match super::mcp_catalog::bubbles::install_url(args) {
                Ok(url) => url,
                Err(error) => return ToolResult::Error(error),
            }
        } else {
            remote.url
        };
        let setup = json!({"name":name_prefix,"url":url,"oauth_guide":remote.oauth_guide});
        let mut result =
            super::create_remote_mcp_integration::create(ctx, &setup, activity, Some(slug)).await;
        if let ToolResult::Success(data) = &mut result {
            data["slug"] = json!(slug);
            data["server"] = json!(url);
            if let Some(extra) = entry.post_install_note {
                data["post_install_note"] = json!(extra);
            }
        }
        return result;
    }
    let mut install = json!({"slug":slug,"prefix":name_prefix});
    if let Some(chat) = super::mcp_catalog::Chat::for_slug(slug) {
        if let Err(e) = chat.configure(&mut entry, args) {
            if (args.get("channel_id").is_none() && args.get("user_id").is_none())
                || (slug == "discord"
                    && args.get("user_id").is_none()
                    && args.get("channel_id").is_some_and(|id| {
                        id.as_str()
                            .is_some_and(|id| super::mcp_catalog::discord::snowflake(id).is_ok())
                    }))
            {
                return ToolResult::Success(
                    json!({"status":"needs_setup", "slug":slug, "setup":super::mcp_catalog::setup::guide(&entry)}),
                );
            }
            return ToolResult::Error(format!("{e}. Nothing installed. Use list_common_integrations(search=\"{slug}\") for the steps. Request only the corrected ID, never a token."));
        }
        if slug == "discord" {
            let policy = match super::mcp_catalog::discord_policy::Policy::parse(args) {
                Ok(p) => p,
                Err(e) => return ToolResult::Error(e),
            };
            let mut policy_json = json!(policy);
            policy_json["slug"] = json!(slug);
            policy_json["prefix"] = json!(name_prefix);
            policy_json["revision"] = json!(uuid::Uuid::new_v4().to_string());
            policy_json["since"] = json!(entry
                .watcher
                .as_ref()
                .and_then(|w| w.http_poll.as_ref())
                .and_then(|hp| hp.cursor.clone()));
            install = policy_json;
        } else {
            install["revision"] = json!(uuid::Uuid::new_v4().to_string());
            install["allowed_user_ids"] = json!([]);
        }
    }
    let watcher_name = format!("{}-watcher", name_prefix);
    let http_name = format!("{}-tool", name_prefix);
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

    if let Some(watcher) = entry.watcher.as_ref() {
        if watcher.priority && !watcher.persistent {
            return ToolResult::Error("Catalog watcher priority requires persistent: true".into());
        }
    }

    // Reject duplicate sender names before creating a watcher or prompting.
    if let Some(part) = &entry.http_integration {
        if let Err(e) =
            super::validate_http_integration_tool_name(ctx.pool, ctx.agent_id, &part.tool_name)
                .await
        {
            return ToolResult::Error(e);
        }
    }
    let agent_title = match db::get_agent(ctx.pool, ctx.agent_id).await {
        Ok(Some(a)) => a.title,
        _ => ctx.agent_id.to_string(),
    };

    let mut watcher_id: Option<String> = None;
    let mut watcher_callback_ids: Vec<String> = Vec::new();
    if let Some(watcher_part) = entry.watcher.as_ref() {
        match install_watcher_half(ctx, &install, &agent_title, &watcher_name, watcher_part).await {
            Ok((id, cb_ids)) => {
                watcher_id = Some(id);
                watcher_callback_ids = cb_ids;
            }
            Err(e) => return ToolResult::Error(format!("Watcher install failed: {}", e)),
        }
    }

    // HTTP half runs after the watcher so ReuseFromCompanionWatcher resolves its id.
    let mut http_id: Option<String> = None;
    if let Some(http_part) = entry.http_integration.as_ref() {
        match install_http_half(ctx, &install, &http_name, http_part, watcher_id.as_deref()).await {
            Ok(id) => http_id = Some(id),
            Err(e) => {
                return ToolResult::Error(format!(
                    "Earlier halves installed; HTTP integration install failed: {}. Delete \
                     the partial install (watcher_id={:?}) before retrying.",
                    e, watcher_id
                ));
            }
        }
    }

    info!(
        agent_id = %ctx.agent_id,
        slug = %slug,
        watcher_id = ?watcher_id,
        http_id = ?http_id,
        pending_callbacks = watcher_callback_ids.len(),
        "install_common_integration: registered"
    );

    let pending = watcher_callback_ids.len();
    let mut note = if super::mcp_catalog::Chat::for_slug(slug).is_some() {
        format!("Not yet connected. End your turn for {pending} protected credential prompt(s). Never ask for tokens. After all prompts, check list_watchers for this watcher ID and errors. Confirm a test message and reply before claiming success.")
    } else if pending > 0 {
        format!(
            "Catalog entry '{}' installed. Saturn has queued {} ask_user prompt(s) for required \
             credentials — end your turn now and the user will be prompted. Once answered, \
             the integration becomes fully live (watcher polls / HTTP integration becomes \
             callable).",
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

    ToolResult::Success(json!({
        "status": if pending > 0 { "pending_credentials" } else { "registered" },
        "slug": slug,
        "watcher_integration_id": watcher_id,
        "http_integration_id": http_id,
        "pending_credential_callback_ids": watcher_callback_ids,
        "note": note,
    }))
}

/// Installs the HTTP half (mirrors `create_http_integration::exec`) with
/// `credential_lookup_name` resolved from the catalog strategy. Returns the id.
async fn install_http_half(
    ctx: &ToolContext<'_>,
    install: &Value,
    http_name: &str,
    part: &HttpCatalogPart,
    watcher_id: Option<&str>,
) -> Result<String, String> {
    let credential_lookup_name: Option<String> = match &part.credential_strategy {
        HttpCredentialStrategy::None => None,
        HttpCredentialStrategy::ReuseFromCompanionWatcher { watcher_env_var } => {
            let id = watcher_id.ok_or_else(|| {
                "ReuseFromCompanionWatcher requires the watcher half to be installed first"
                    .to_string()
            })?;
            Some(format!("watcher:{}:{}", id, watcher_env_var))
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
    let mut config =
        serde_json::to_value(&cfg).map_err(|e| format!("HTTP config serialize: {}", e))?;
    config["common_install"] = install.clone();
    let config_str = config.to_string();
    let integration = create_attached_integration(
        ctx.pool,
        ctx.events,
        db::NewAttachedIntegration::by_agent("http", http_name, &config_str, ctx.agent_id),
        IntegrationActor::Agent(ctx.agent_id.to_string()),
    )
    .await
    .map_err(|e| format!("Failed to create HTTP integration: {}", e))?;
    Ok(integration.id)
}

/// Installs the watcher half. Returns `(integration_id, callback_ids)`.
async fn install_watcher_half(
    ctx: &ToolContext<'_>,
    install: &Value,
    agent_title: &str,
    watcher_name: &str,
    part: &WatcherCatalogPart,
) -> Result<(String, Vec<String>), String> {
    let WatcherCredentialStrategy::Collect {
        specs: collect_specs,
    } = &part.credential_strategy;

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
        credential_refs: Vec::new(),
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: part.http_poll.clone().map(Box::new),
    };
    let mut config_value =
        serde_json::to_value(&cfg).map_err(|e| format!("Watcher config serialize: {}", e))?;
    config_value["common_install"] = install.clone();
    config_value["catalog_origin"] =
        json!({"slug": install["slug"], "watcher_delivery_version": 1});
    if !collect_specs.is_empty() {
        config_value["credential_collection_count"] = json!(collect_specs.len());
    }
    let config_str = config_value.to_string();
    let integration = create_attached_integration(
        ctx.pool,
        ctx.events,
        db::NewAttachedIntegration {
            next_fire_at: collect_specs
                .is_empty()
                .then(|| chrono::Utc::now().timestamp()),
            ..db::NewAttachedIntegration::by_agent(
                "watcher",
                watcher_name,
                &config_str,
                ctx.agent_id,
            )
        },
        IntegrationActor::Agent(ctx.agent_id.to_string()),
    )
    .await
    .map_err(|e| format!("Failed to create watcher: {}", e))?;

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

    Ok((integration.id, callback_ids))
}
