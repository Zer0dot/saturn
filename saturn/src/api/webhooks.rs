//! Public inbound webhook receiver — `POST /webhooks/{token}`.
//!
//! Mounted outside `/api/v1`; auth is the URL token itself (32-byte CSPRNG,
//! `integrations.webhook_token`). Enqueues a System message per attached
//! live agent, all-or-nothing in one tx. Always 202 (no probing oracle);
//! 5xx only on internal failure — delivery is at-least-once.

use super::{db_error, AppState};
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

/// Never forwarded to the agent: bearer-carrying headers it could exfiltrate,
/// and `X-Saturn-Webhook-*`, reserved for internal signaling.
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
        // The route's body limit already caps this; direct callers may not.
        let bounded = &body_bytes[..body_bytes.len().min(MAX_WEBHOOK_BODY_BYTES)];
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

/// Plain-text 500 for failures after the token resolved.
fn failed(error: sqlx::Error, integration_id: &str, what: &str) -> Response {
    warn!(error = %error, integration_id, "webhook receiver: {what}");
    (StatusCode::INTERNAL_SERVER_ERROR, "db_error").into_response()
}

async fn receive_webhook(
    State(state): State<AppState>,
    Path(token): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // The supervisor denies new requests once retirement commits; also fail
    // closed here if a forwarded webhook races that admission check.
    match db::canvas_retired(&state.pool, &state.config.paths.canvas_id).await {
        Ok(false) => {}
        Ok(true) => return ok_response(),
        Err(error) => return db_error(error),
    }
    // Always 202 on a miss so we don't leak which tokens exist.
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
    let id = integration.id.as_str();

    // Skip terminated agents explicitly (inbox layer would silently no-op it).
    let agents = match db::get_agents_for_integration(&state.pool, id).await {
        Ok(a) => a,
        Err(e) => return failed(e, id, "failed to resolve attached agents"),
    };
    let live_agents: Vec<_> = agents
        .into_iter()
        .filter(|a| !matches!(a.status, db::AgentStatus::Terminated))
        .collect();
    let context_prefix = integration
        .config
        .get("context_prefix")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let payload = render_payload(id, context_prefix, &headers, &body);
    let now = chrono::Utc::now().timestamp();

    // All-or-nothing: a failed batch rolls back and 5xxs (no double delivery).
    let mut delivered = Vec::with_capacity(live_agents.len());
    if !live_agents.is_empty() {
        let registered_child = state.config.paths.canvas_id != db::DEFAULT_CANVAS_ID
            && match db::user_store::is_attached(&state.pool).await {
                Ok(attached) => attached,
                Err(error) => return db_error(error),
            };
        // BEGIN IMMEDIATE also locks the attached store, so no child delivery
        // slips between a passing tombstone check and the inbox commit.
        let tx = if registered_child {
            state.pool.begin_with("BEGIN IMMEDIATE").await
        } else {
            state.pool.begin().await
        };
        let mut tx = match tx {
            Ok(t) => t,
            Err(e) => return failed(e, id, "failed to begin tx"),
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
                Err(error) => return db_error(error),
            }
        }
        for agent in &live_agents {
            let message = db::NewMessage {
                msg_type: MessageType::System,
                ..db::NewMessage::new(&MessageSender::System, &agent.id, &payload)
            };
            match db::create_message(&mut *tx, message).await {
                Ok(message) => delivered.push(message),
                Err(e) => {
                    warn!(error = %e, integration_id = %id, agent_id = %agent.id, "webhook receiver: insert failed inside tx; rolling back");
                    return (StatusCode::INTERNAL_SERVER_ERROR, "db_error").into_response();
                }
            }
        }
        if let Err(e) = tx.commit().await {
            return failed(e, id, "tx commit failed");
        }
    }

    // Stamp last_received_at regardless; the messages are already enqueued.
    if let Err(e) = db::update_webhook_last_received(&state.pool, id, now).await {
        warn!(error = %e, integration_id = %id, "webhook receiver: failed to update last_received_at");
    }
    for message in &delivered {
        events::emit_message_sent(&state.events, message);
    }
    if let Some(first) = delivered.first() {
        events::emit(
            &state.events,
            SystemEvent::TriggerFired {
                integration_id: integration.id.clone(),
                agent_id: first.to_agent.clone(),
                kind: integration.kind.clone(),
                at: now,
                message_preview: crate::util::truncate(&payload, 80),
            },
        );
    }
    info!(
        integration_id = %id,
        attached = live_agents.len(),
        delivered = delivered.len(),
        body_bytes = body.len(),
        "webhook receiver: dispatched"
    );
    ok_response()
}
