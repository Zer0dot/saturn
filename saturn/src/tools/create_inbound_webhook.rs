//! `create_inbound_webhook` agent tool.
//!
//! Lets an agent register an inbound webhook for itself. Saturn allocates a
//! `/webhooks/<token>` URL where `<token>` is 32 bytes of CSPRNG randomness
//! (URL-as-capability — Slack incoming-webhook pattern). The agent hands the
//! absolute URL to the user; the user pastes it into Stripe / Zapier / etc.
//! Inbound POSTs are translated into System-sent inbox messages on every
//! attached agent, prefixed with `[trigger:webhook:<id>]` and (optionally)
//! `context_prefix`.
//!
//! There is no separate shared-secret flow. The token IS the secret; URL
//! leak = revoke + regenerate. Stored plaintext at rest, mirroring
//! `github_connection.access_token` (filesystem-protected `data/`).

use super::{ToolContext, ToolResult};
use crate::db;
use crate::events::{self, IntegrationActor, SystemEvent};
use genai::chat::Tool;
use rand::RngCore;
use serde_json::{json, Value};
use tracing::{info, warn};

/// Number of random bytes in a webhook URL token. 32 bytes → 64 hex chars,
/// 256 bits of entropy. Way past brute-force territory; rotate via
/// regenerating the integration if the URL leaks.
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

    // Resolve the public-facing base URL up front. If the operator hasn't set
    // `external_base_url` and Saturn is bound to a non-loopback host, refuse —
    // a webhook URL the external sender can't reach is a footgun.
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

    // Generate the URL-as-capability token. 32 bytes = 256 bits, hex-encoded
    // for URL safety (`/webhooks/<64-hex-chars>`).
    let mut token_bytes = [0u8; TOKEN_BYTES];
    rand::thread_rng().fill_bytes(&mut token_bytes);
    let token = hex::encode(token_bytes);
    let url_path = format!("/webhooks/{}", token);
    let absolute_url = format!("{}{}", base, url_path);

    // Build config. URL stored as path only — operator can rebrand
    // external_base_url without recreating webhooks; visualizer composes the
    // absolute URL with `window.location.origin`.
    let config = json!({
        "kind": "webhook",
        "context_prefix": context_prefix,
        "url": url_path,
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
