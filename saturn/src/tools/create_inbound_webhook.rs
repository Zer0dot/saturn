//! Allocates a `/webhooks/<token>` URL; the 32-byte CSPRNG token is the secret
//! (URL-as-capability, no separate shared-secret; leak → revoke + regenerate).
//! Inbound POSTs become System inbox messages on attached agents, prefixed
//! `[trigger:webhook:<id>]` + optional `context_prefix`. Token stored plaintext
//! at rest (filesystem-protected `data/`, same as `github_connection.access_token`).

use super::{integration_auth::create_attached_integration, Args, ToolContext, ToolOut};
use crate::db;
use crate::events::IntegrationActor;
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let name = args.nonempty_str("name")?;
    let context_prefix = args.opt_str("context_prefix").filter(|s| !s.is_empty());

    // Refuse if external_base_url unset + host is non-loopback (unreachable URL).
    let base = ctx.api.webhook_base()?;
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
    let config_str = json!({
        "kind": "webhook",
        "context_prefix": context_prefix,
        "url": stored_path,
        "last_received_at": null,
    })
    .to_string();
    let integration = create_attached_integration(
        ctx.pool,
        ctx.events,
        db::NewAttachedIntegration {
            webhook_token: Some(&token),
            ..db::NewAttachedIntegration::by_agent("webhook", name, &config_str, ctx.agent_id)
        },
        IntegrationActor::Agent(ctx.agent_id.to_string()),
    )
    .await
    .map_err(|e| format!("Failed to create webhook: {}", e))?;

    info!(
        agent_id = %ctx.agent_id,
        integration_id = %integration.id,
        "create_inbound_webhook: registered"
    );

    Ok(json!({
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{agent, pool};
    use crate::tools::test_rig::Rig;

    #[tokio::test]
    async fn the_url_carries_the_prefix_and_the_row_stores_the_bare_path() {
        let pool = pool().await;
        let caller = agent(&pool, "Caller").await;
        let mut rig = Rig::new(&pool);
        rig.config.api.external_base_url = Some("https://saturn.example.com".into());
        rig.config.api.path_prefix = "/c/one".into();
        let args = json!({"name": "stripe", "context_prefix": ""});
        let made = rig
            .run(&caller.id, "create_inbound_webhook", &args)
            .await
            .unwrap();
        let id = made["integration_id"].as_str().unwrap();
        let row = db::get_integration(&pool, id).await.unwrap().unwrap();
        let stored = row.config["url"].as_str().unwrap();
        let token = stored.strip_prefix("/webhooks/").unwrap();
        assert_eq!(token.len(), 2 * TOKEN_BYTES);
        assert_eq!(row.config["context_prefix"], Value::Null);
        assert_eq!(made["url_path"], json!(format!("/c/one{stored}")));
        assert_eq!(
            made["url"],
            json!(format!("https://saturn.example.com/c/one{stored}"))
        );
    }
}
