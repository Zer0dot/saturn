//! `install_common_integration` agent tool — one-shots a catalog entry:
//! installs each present half (watcher / HTTP), wires credential
//! reuse between halves, and queues ask_user callbacks. The watcher's
//! `next_fire_at` stays NULL until the last collected credential lands.

use super::mcp_catalog::{
    find_by_slug, setup, Chat, HttpCatalogPart, HttpCredentialStrategy, WatcherCatalogPart,
    WatcherCredentialStrategy,
};
use super::{
    integration_auth::create_attached_integration, Args, ToolContext, ToolError, ToolResult,
};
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
    install(ctx, args, activity)
        .await
        .unwrap_or_else(|ToolError(message)| ToolResult::Error(message))
}

// Ok(ToolResult) because the remote-MCP branch passes its result through.
async fn install(
    ctx: &ToolContext<'_>,
    args: &Value,
    activity: Option<&mut super::ToolActivity>,
) -> Result<ToolResult, ToolError> {
    let slug = args.nonempty_str("slug")?;
    let mut entry = find_by_slug(slug).ok_or_else(|| {
        format!(
            "Catalog entry '{}' not found. Call `list_common_integrations` to see \
             available slugs.",
            slug
        )
    })?;
    let name_prefix = args
        .opt_str("name_prefix")
        .filter(|s| !s.is_empty())
        .unwrap_or(slug);

    // Serialize competing installs for the same agent through preflight and insert.
    let lock = super::dispatch::file_lock(&format!("common-install:{}", ctx.agent_id));
    let _install = lock.lock().await;
    // Every rejection must happen before the first row is created.
    let existing = db::get_integrations_for_agent(ctx.pool, ctx.agent_id).await?;
    let rows =
        super::uninstall_common_integration::installed_rows(&existing, name_prefix, ctx.agent_id);
    if !rows.is_empty() {
        if slug == "discord"
            && rows
                .iter()
                .all(|r| r.config["common_install"]["slug"] == "discord")
        {
            return Ok(ToolResult::Success(json!({
                "status": "already_installed",
                "watcher_id": rows.iter().find(|row| row.kind == "watcher").map(|w| &w.id),
                "current": rows[0].config["common_install"],
                "setup": setup::guide(&entry),
                "note": "To change access use update_watcher with allowed_user_ids or explicit allow_all; wait for token owner approval. No reinstall.",
            })));
        }
        return Err("A catalog install already uses this prefix. Uninstall it first or choose another prefix.".into());
    }
    if let Some(remote) = entry.remote_mcp {
        if super::ssrf_guard::running_on_fly() {
            return Err("Remote OAuth requires self-hosted Saturn".into());
        }
        let url = if slug == "bubbles" {
            super::mcp_catalog::bubbles::install_url(args)?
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
        return Ok(result);
    }
    let chat = Chat::for_slug(slug);
    let mut install = json!({"slug":slug,"prefix":name_prefix});
    if let Some(chat) = chat {
        if let Err(e) = chat.configure(&mut entry, args) {
            if (args.get("channel_id").is_none() && args.get("user_id").is_none())
                || (slug == "discord"
                    && args.get("user_id").is_none()
                    && args
                        .opt_str("channel_id")
                        .is_some_and(|id| super::mcp_catalog::discord::snowflake(id).is_ok()))
            {
                return Ok(ToolResult::Success(
                    json!({"status":"needs_setup", "slug":slug, "setup":setup::guide(&entry)}),
                ));
            }
            return Err(format!("{e}. Nothing installed. Use list_common_integrations(search=\"{slug}\") for the steps. Request only the corrected ID, never a token.").into());
        }
        if slug == "discord" {
            let policy = super::mcp_catalog::discord_policy::Policy::parse(args)?;
            install = json!(policy);
            install["slug"] = json!(slug);
            install["prefix"] = json!(name_prefix);
            install["revision"] = json!(uuid::Uuid::new_v4().to_string());
            install["since"] = json!(entry
                .watcher
                .as_ref()
                .and_then(|w| w.http_poll.as_ref())
                .and_then(|hp| hp.cursor.clone()));
        } else {
            install["revision"] = json!(uuid::Uuid::new_v4().to_string());
            install["allowed_user_ids"] = json!([]);
        }
    }
    let watcher_name = format!("{}-watcher", name_prefix);
    let http_name = format!("{}-tool", name_prefix);
    let taken =
        |kind: &str, title: &str| existing.iter().any(|i| i.kind == kind && i.title == title);
    if entry.watcher.is_some() && taken("watcher", &watcher_name) {
        return Err(format!(
            "You already have a watcher named '{}'. Pick a different `name_prefix` or \
             delete the existing one first.",
            watcher_name
        )
        .into());
    }
    if entry.http_integration.is_some() && taken("http", &http_name) {
        return Err(format!(
            "You already have an HTTP integration named '{}'. Pick a different \
             `name_prefix` or delete the existing one first.",
            http_name
        )
        .into());
    }
    if entry
        .watcher
        .as_ref()
        .is_some_and(|watcher| watcher.priority && !watcher.persistent)
    {
        return Err("Catalog watcher priority requires persistent: true".into());
    }
    // Reject duplicate sender names before creating a watcher or prompting.
    if let Some(part) = &entry.http_integration {
        super::validate_http_integration_tool_name(ctx.pool, ctx.agent_id, &part.tool_name).await?;
    }
    let agent_title = match db::get_agent(ctx.pool, ctx.agent_id).await {
        Ok(Some(a)) => a.title,
        _ => ctx.agent_id.to_string(),
    };

    let mut watcher_id: Option<String> = None;
    let mut callback_ids: Vec<String> = Vec::new();
    if let Some(part) = entry.watcher.as_ref() {
        let (id, ids) = install_watcher_half(ctx, &install, &agent_title, &watcher_name, part)
            .await
            .map_err(|e| format!("Watcher install failed: {}", e))?;
        watcher_id = Some(id);
        callback_ids = ids;
    }

    // The HTTP half reuses the watcher's credential, so it installs second.
    let mut http_id: Option<String> = None;
    if let Some(part) = entry.http_integration.as_ref() {
        let id = install_http_half(ctx, &install, &http_name, part, watcher_id.as_deref())
            .await
            .map_err(|e| {
                format!(
                    "Earlier halves installed; HTTP integration install failed: {}. Delete \
                     the partial install (watcher_id={:?}) before retrying.",
                    e, watcher_id
                )
            })?;
        http_id = Some(id);
    }

    let pending = callback_ids.len();
    info!(
        agent_id = %ctx.agent_id,
        slug = %slug,
        watcher_id = ?watcher_id,
        http_id = ?http_id,
        pending_callbacks = pending,
        "install_common_integration: registered"
    );
    let mut note = if chat.is_some() {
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
    if let Some(extra) = entry.post_install_note.as_ref() {
        note.push_str("\n\n");
        note.push_str(extra);
    }

    Ok(ToolResult::Success(json!({
        "status": if pending > 0 { "pending_credentials" } else { "registered" },
        "slug": slug,
        "watcher_integration_id": watcher_id,
        "http_integration_id": http_id,
        "pending_credential_callback_ids": callback_ids,
        "note": note,
    })))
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
    let HttpCredentialStrategy::ReuseFromCompanionWatcher { watcher_env_var } =
        &part.credential_strategy;
    let id = watcher_id
        .ok_or("ReuseFromCompanionWatcher requires the watcher half to be installed first")?;

    let cfg = HttpIntegrationConfig {
        url: part.url.clone(),
        method: part.method.clone(),
        headers: part.headers.clone(),
        body_schema: part.body_schema.clone(),
        auth_kind: part.auth_kind,
        // The sibling ask_user is pending; the completion hook sets it.
        credential_status: CredentialStatus::Missing,
        tool_name: part.tool_name.clone(),
        tool_description: part.tool_description.clone(),
        credential_lookup_name: Some(format!("watcher:{id}:{watcher_env_var}")),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::dispatch::fixture::Fixture;

    #[tokio::test]
    async fn rejected_installs_name_the_conflict_and_what_was_left_behind() {
        let f = Fixture::new().await;
        let agent = crate::test_support::agent(&f.pool, "me").await.id;
        for (kind, title) in [("watcher", "one-watcher"), ("http", "two-tool")] {
            let new = db::NewAttachedIntegration::by_agent(kind, title, "{}", &agent);
            db::create_attached_integration(&f.pool, &new)
                .await
                .unwrap();
        }
        let install = |args| f.run(&agent, "install_common_integration", args);
        for (args, error) in [
            (
                json!({"slug": "telegram", "name_prefix": "one"}),
                "You already have a watcher named 'one-watcher'. Pick a different `name_prefix` or \
                 delete the existing one first.",
            ),
            (
                json!({"slug": "telegram", "name_prefix": "two"}),
                "You already have an HTTP integration named 'two-tool'. Pick a different \
                 `name_prefix` or delete the existing one first.",
            ),
        ] {
            assert_eq!(install(args).await, Err(error.into()));
        }
        let args = json!({"slug": "discord", "user_id": "nope", "channel_id": "123"});
        let ToolError(invalid) = install(args).await.unwrap_err();
        let suffix = ". Nothing installed. Use list_common_integrations(search=\"discord\") for \
                      the steps. Request only the corrected ID, never a token.";
        assert!(invalid.ends_with(suffix), "{invalid}");
        let rows = db::get_integrations_for_agent(&f.pool, &agent)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2, "rejections must precede the first row");

        assert!(install(json!({"slug": "telegram"})).await.is_ok());
        assert_eq!(
            install(json!({"slug": "telegram"})).await,
            Err("A catalog install already uses this prefix. Uninstall it first or choose another prefix.".into())
        );

        sqlx::query(
            "CREATE TRIGGER block_sender BEFORE INSERT ON integrations WHEN NEW.kind = 'http' \
             BEGIN SELECT RAISE(ABORT, 'unavailable'); END",
        )
        .execute(&f.pool)
        .await
        .unwrap();
        let other = crate::test_support::agent(&f.pool, "other").await.id;
        let partial = f.run(
            &other,
            "install_common_integration",
            json!({"slug": "telegram"}),
        );
        let ToolError(partial) = partial.await.unwrap_err();
        let rows = db::get_integrations_for_agent(&f.pool, &other)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        let left = format!(
            "unavailable. Delete the partial install (watcher_id=Some({:?})) before retrying.",
            rows[0].id
        );
        assert!(
            partial.starts_with("Earlier halves installed; HTTP integration install failed: Failed to create HTTP integration: ")
                && partial.ends_with(&left),
            "{partial}"
        );
    }
}
