//! Public inbound webhook receiver — `POST /webhooks/{token}`.
//!
//! Mounted outside `/api/v1`; auth is the URL token itself (32-byte CSPRNG,
//! `integrations.webhook_token`). Enqueues a System message per attached
//! live agent, all-or-nothing in one tx. Always 202 (no probing oracle);
//! 5xx only on internal failure — delivery is at-least-once.

use super::AppState;
use crate::db::{self, MessageSender, MessageType};
use crate::events::{self, SystemEvent};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::json;
use tracing::{debug, info, warn};

/// Hard cap on inbound webhook body size: 64KB fits typical JSON payloads
/// (Stripe events run ~10-20KB) without handing an attacker a huge prompt injection.
const MAX_WEBHOOK_BODY_BYTES: usize = 64 * 1024;

/// Headers stripped before forwarding to the agent's inbox: `Authorization`/
/// `Cookie` (agent could exfiltrate other systems' bearers via tools);
/// `X-Saturn-Webhook-*` (reserved for internal signaling, don't echo back).
const STRIPPED_HEADER_NAMES: &[&str] = &["authorization", "cookie"];
const STRIPPED_HEADER_PREFIXES: &[&str] = &["x-saturn-webhook-"];

fn header_is_stripped(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if STRIPPED_HEADER_NAMES.contains(&lower.as_str()) {
        return true;
    }
    STRIPPED_HEADER_PREFIXES
        .iter()
        .any(|p| lower.starts_with(p))
}

/// Format the inbound POST as a System inbox message body. Headers sort
/// alphabetically for deterministic output (prompt caching, snapshot tests).
pub(crate) fn render_payload(
    integration_id: &str,
    context_prefix: Option<&str>,
    headers: &HeaderMap,
    body_bytes: &[u8],
) -> String {
    let mut header_lines: Vec<String> = headers
        .iter()
        .filter_map(|(name, value)| {
            let name_str = name.as_str();
            if header_is_stripped(name_str) {
                return None;
            }
            let value_str = value.to_str().unwrap_or("<non-utf8 header value>");
            Some(format!("  {}: {}", name_str, value_str))
        })
        .collect();
    header_lines.sort();

    // Shared with other trigger kinds for uniform reply-rule detection.
    let mut out = events::build_trigger_prefix("webhook", integration_id);
    if let Some(prefix) = context_prefix {
        out.push_str(prefix);
        out.push('\n');
    }
    out.push_str("Headers:\n");
    if header_lines.is_empty() {
        out.push_str("  (none)\n");
    } else {
        for line in &header_lines {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str("Body:\n");
    if body_bytes.is_empty() {
        out.push_str("(empty)");
    } else {
        // Lossy UTF-8 decode (invalid → U+FFFD). Router's DefaultBodyLimit
        // already enforces 64KB; this truncation is unreachable in practice.
        let bounded = if body_bytes.len() > MAX_WEBHOOK_BODY_BYTES {
            &body_bytes[..MAX_WEBHOOK_BODY_BYTES]
        } else {
            body_bytes
        };
        out.push_str(&String::from_utf8_lossy(bounded));
        if body_bytes.len() > MAX_WEBHOOK_BODY_BYTES {
            out.push_str("\n<truncated to 64KB>");
        }
    }
    out
}

pub fn routes(prefix: &str) -> Router<AppState> {
    Router::new()
        .route(
            &format!("{prefix}/webhooks/{{token}}"),
            post(receive_webhook),
        )
        // Tighter cap than /api/v1 — unauthenticated, so attackers can fire up to it.
        .layer(DefaultBodyLimit::max(MAX_WEBHOOK_BODY_BYTES))
}

/// Always-202 response. Body is intentionally minimal so existence-probing
/// attackers can't infer integration state from response shape variation.
fn ok_response() -> Response {
    (StatusCode::ACCEPTED, Json(json!({ "ok": true }))).into_response()
}

async fn receive_webhook(
    State(state): State<AppState>,
    Path(token): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // The supervisor denies new requests as soon as retirement commits. Also
    // fail closed here if a forwarded webhook races that admission check.
    match db::canvas_retired(&state.pool, &state.config.paths.canvas_id).await {
        Ok(false) => {}
        Ok(true) => return ok_response(),
        Err(error) => return super::db_error(error),
    }
    // Look up by token; always 202 on miss so we don't leak which tokens exist.
    let integration = match db::get_webhook_integration_by_token(&state.pool, &token).await {
        Ok(Some(i)) => i,
        Ok(None) => {
            debug!(
                token_prefix = &token[..token.len().min(8)],
                "webhook receiver: unknown token"
            );
            return ok_response();
        }
        Err(e) => {
            warn!(error = %e, "webhook receiver: DB error during token lookup");
            return (StatusCode::INTERNAL_SERVER_ERROR, "db_error").into_response();
        }
    };

    // Skip terminated agents explicitly (inbox layer would silently no-op it).
    let agents = match db::get_agents_for_integration(&state.pool, &integration.id).await {
        Ok(a) => a,
        Err(e) => {
            warn!(error = %e, integration_id = %integration.id, "webhook receiver: failed to resolve attached agents");
            return (StatusCode::INTERNAL_SERVER_ERROR, "db_error").into_response();
        }
    };
    let live_agents: Vec<_> = agents
        .into_iter()
        .filter(|a| !matches!(a.status, db::AgentStatus::Terminated))
        .collect();

    let context_prefix = integration
        .config
        .get("context_prefix")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    let payload = render_payload(&integration.id, context_prefix.as_deref(), &headers, &body);
    let now = chrono::Utc::now().timestamp();

    // All-or-nothing: batch failure rolls back + 5xxs (no double-delivery).
    // (msg_id, agent_id, created_at)
    let mut delivered: Vec<(String, String, i64)> = Vec::with_capacity(live_agents.len());
    if !live_agents.is_empty() {
        let registered_child = state.config.paths.canvas_id != db::DEFAULT_CANVAS_ID
            && match db::user_store::is_attached(&state.pool).await {
                Ok(attached) => attached,
                Err(error) => return super::db_error(error),
            };
        // Serialize child webhook delivery with retirement. BEGIN IMMEDIATE
        // locks the attached store as well as this canvas's DB: no delivery
        // can slip between a successful tombstone check and the inbox commit.
        let mut tx = match if registered_child {
            state.pool.begin_with("BEGIN IMMEDIATE").await
        } else {
            state.pool.begin().await
        } {
            Ok(t) => t,
            Err(e) => {
                warn!(error = %e, integration_id = %integration.id, "webhook receiver: failed to begin tx");
                return (StatusCode::INTERNAL_SERVER_ERROR, "db_error").into_response();
            }
        };
        if registered_child {
            let retired = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM us.retired_canvases WHERE id = ?)",
            )
            .bind(&state.config.paths.canvas_id)
            .fetch_one(&mut *tx)
            .await;
            match retired {
                Ok(false) => {}
                Ok(true) => return ok_response(),
                Err(error) => return super::db_error(error),
            }
        }
        for agent in &live_agents {
            let msg_id = uuid::Uuid::new_v4().to_string();
            let res = sqlx::query(
                "INSERT INTO messages (id, to_agent, msg_type, workstream, payload, callback_id, processed, created_at, attachments, sender_kind, sender_id)
                 VALUES (?, ?, 'system', NULL, ?, NULL, 0, ?, NULL, 'system', NULL)",
            )
            .bind(&msg_id)
            .bind(&agent.id)
            .bind(&payload)
            .bind(now)
            .execute(&mut *tx)
            .await;
            if let Err(e) = res {
                warn!(error = %e, integration_id = %integration.id, agent_id = %agent.id, "webhook receiver: insert failed inside tx; rolling back");
                let _ = tx.rollback().await;
                return (StatusCode::INTERNAL_SERVER_ERROR, "db_error").into_response();
            }
            delivered.push((msg_id, agent.id.clone(), now));
        }
        if let Err(e) = tx.commit().await {
            warn!(error = %e, integration_id = %integration.id, "webhook receiver: tx commit failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "db_error").into_response();
        }
    }

    // Stamp last_received_at regardless — operator wants to know it fired.
    if let Err(e) = db::update_webhook_last_received(&state.pool, &integration.id, now).await {
        warn!(error = %e, integration_id = %integration.id, "webhook receiver: failed to update last_received_at");
        // Non-fatal: messages already enqueued; surface 202 anyway.
    }

    // Emit per-recipient `MessageSent` SSE events (mirrors scheduler tick).
    for (msg_id, agent_id, created_at) in &delivered {
        crate::api::messages::emit_message_sent(
            &state.events,
            &db::Message {
                id: msg_id.clone(),
                sender: MessageSender::System,
                to_agent: agent_id.clone(),
                msg_type: MessageType::System,
                urgency: db::Urgency::Normal,
                workstream: None,
                payload: payload.clone(),
                callback_id: None,
                processed: false,
                created_at: *created_at,
                attachments: None,
            },
        );
    }

    if !delivered.is_empty() {
        let preview = if payload.len() > 80 {
            let boundary = payload
                .char_indices()
                .nth(80)
                .map(|(i, _)| i)
                .unwrap_or(payload.len());
            format!("{}…", &payload[..boundary])
        } else {
            payload.clone()
        };
        events::emit(
            &state.events,
            SystemEvent::TriggerFired {
                integration_id: integration.id.clone(),
                agent_id: delivered[0].1.clone(),
                kind: integration.kind.clone(),
                at: now,
                message_preview: preview,
            },
        );
    }

    info!(
        integration_id = %integration.id,
        attached = live_agents.len(),
        delivered = delivered.len(),
        body_bytes = body.len(),
        "webhook receiver: dispatched"
    );

    ok_response()
}
