//!
//! Allocates a `/webhooks/<token>` URL; the 32-byte CSPRNG token is the secret
//! (URL-as-capability, no separate shared-secret; leak → revoke + regenerate).
//! Inbound POSTs become System inbox messages on attached agents, prefixed
//! `[trigger:webhook:<id>]` + optional `context_prefix`. Token stored plaintext
//! at rest (filesystem-protected `data/`, same as `github_connection.access_token`).

use super::{ToolContext, ToolResult};
use crate::db;
use crate::events::{self, IntegrationActor, SystemEvent};
use genai::chat::Tool;
use rand::RngCore;
use serde_json::{json, Value};
use tracing::{info, warn};

/// Random bytes in a webhook URL token (32 → 64 hex chars, 256-bit entropy).
const TOKEN_BYTES: usize = 32;

pub fn tool() -> Tool {
    Tool::new("create_inbound_webhook")
        .with_description(
            "Allocate a public URL that, when POSTed to, wakes you (or a target agent) with \
             the POST body as an inbox message. Use for Stripe events, Zapier, GitHub \
             webhooks, Slack slash commands, custom forms. Returns one absolute URL directly \
             in the response — the URL itself is the secret; rotate by regenerating if it \
             leaks. \
             \
             Recipient sees: `[trigger:webhook:<id>]\\n{context_prefix}\\nHeaders:\\n  ...\\nBody:\\n<body>`. \
             Authorization / Cookie / X-Saturn-Webhook-* are stripped; body is UTF-8 lossy \
             decoded, capped at 64KB.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Webhook name (also the integration's title in the visualizer)."
                },
                "context_prefix": {
                    "type": "string",
                    "description": "Optional. A line prepended to inbound payloads before headers/body. Use this when the recipient needs context the external sender can't supply (e.g. 'Stripe webhook for production account')."
                }
            },
            "required": ["name"],
            "additionalProperties": false
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let name = match args.get("name").and_then(|v| v.as_str()) {
        Some(n) if !n.is_empty() => n,
        _ => return ToolResult::Error("Missing or empty 'name'".into()),
    };
    let context_prefix = args
        .get("context_prefix")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    // Refuse if external_base_url unset + host is non-loopback (unreachable URL).
    let base = match ctx.api.webhook_base() {
        Ok(b) => b,
        Err(msg) => return ToolResult::Error(msg.to_string()),
    };
    if matches!(ctx.api.host.as_str(), "127.0.0.1" | "::1" | "localhost")
        && ctx.api.external_base_url.is_none()
    {
        warn!(
            agent_id = %ctx.agent_id,
            "create_inbound_webhook: deriving URL from loopback host; set [api] external_base_url for production"
        );
    }

    // Hex-encoded for URL safety (`/webhooks/<64-hex-chars>`).
    let mut token_bytes = [0u8; TOKEN_BYTES];
    rand::thread_rng().fill_bytes(&mut token_bytes);
    let token = hex::encode(token_bytes);
    // Stored unprefixed so rows survive a `path_prefix` change; the public
    // path (prefix applied) is what callers see.
    let stored_path = format!("/webhooks/{}", token);
    let url_path = format!("{}{}", ctx.api.path_prefix, stored_path);
    let absolute_url = format!("{}{}", base, url_path);

    // Path-only storage lets external_base_url rebrand without recreating webhooks;
    // visualizer prepends window.location.origin.
    let config = json!({
        "kind": "webhook",
        "context_prefix": context_prefix,
        "url": stored_path,
        "last_received_at": null,
    });
    let config_str = match serde_json::to_string(&config) {
        Ok(s) => s,
        Err(e) => return ToolResult::Error(format!("Failed to serialize config: {}", e)),
    };

    let integration = match db::create_integration(
        ctx.pool,
        "webhook",
        "webhook",
        name,
        &config_str,
        true,
        "self_only",
        "agent",
        ctx.agent_id,
    )
    .await
    {
        Ok(i) => i,
        Err(e) => return ToolResult::Error(format!("Failed to create webhook: {}", e)),
    };

    if let Err(e) = db::set_webhook_token(ctx.pool, &integration.id, &token).await {
        return ToolResult::Error(format!(
            "Webhook row created but failed to seed token: {}",
            e
        ));
    }

    if let Err(e) = db::create_agent_integration(ctx.pool, ctx.agent_id, &integration.id).await {
        return ToolResult::Error(format!(
            "Webhook row created but failed to attach to agent: {}",
            e
        ));
    }

    events::emit(
        ctx.events,
        SystemEvent::IntegrationCreated {
            id: integration.id.clone(),
            agent_id: ctx.agent_id.to_string(),
            kind: "webhook".to_string(),
            by: IntegrationActor::Agent(ctx.agent_id.to_string()),
        },
    );

    info!(
        agent_id = %ctx.agent_id,
        integration_id = %integration.id,
        "create_inbound_webhook: registered"
    );

    ToolResult::Success(json!({
        "status": "created",
        "integration_id": integration.id,
        "url": absolute_url,
        "url_path": url_path,
        "note": format!(
            "Webhook '{}' registered. Hand the URL to the user/external system; any POST to it \
             will wake you with the body as an inbox message. The URL is the secret — treat it \
             like a credential. If it leaks, delete this integration and create a new one to \
             rotate.",
            name
        ),
    }))
}
