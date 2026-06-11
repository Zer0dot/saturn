//! Public inbound webhook receiver — `POST /webhooks/{token}`.
//!
//! Mounted **outside** `/api/v1` because external senders (Stripe, Zapier,
//! GitHub, custom forms) can't carry session cookies. Auth is the URL token
//! itself: `webhook_token` is 32 bytes of CSPRNG randomness in the path; the
//! receiver looks it up in `integrations.webhook_token` (partial unique
//! index). No header-based shared-secret because the URL is the secret.
//!
//! On match: enqueue a `MessageSender::System` inbox message on every
//! attached non-terminated agent, all-or-nothing in one DB transaction. On
//! mismatch (token unknown / kind not webhook / no agents attached / row
//! gone): always 202 anyway, so the URL space isn't a probing oracle.
//!
//! Returns 5xx only on internal failure (DB, etc.) so external senders'
//! built-in retry behaviour kicks in. At-least-once delivery semantics are
//! documented for senders to dedup if they care.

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

/// Hard cap on inbound webhook body size. 64KB is comfortable for typical
/// JSON event payloads from external services (Stripe events run ~10–20KB)
/// without giving an attacker control of a 1MB chunk of an agent's prompt.
const MAX_WEBHOOK_BODY_BYTES: usize = 64 * 1024;

/// Headers stripped before forwarding to the agent's inbox.
/// - `Authorization` / `Cookie`: the agent has no business seeing other
///   systems' bearers; risk that an agent exfiltrates them via tools.
/// - `X-Saturn-Webhook-*`: reserved for future Saturn-internal signaling; don't
///   echo our own headers back into agent context.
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

/// Format the inbound POST as the body of a System inbox message. Headers
/// are sorted alphabetically for deterministic output (helps with prompt
/// caching and snapshot tests).
fn render_payload(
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

    // Prefix construction lives in `events::build_trigger_prefix` — shared
    // with the scheduler and watcher paths so the NORMS reply-rule has a
    // single detection surface.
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
        // Lossy decode — valid UTF-8 round-trips exactly; invalid sequences
        // are replaced with the U+FFFD replacement character. The router's
        // `DefaultBodyLimit` already enforces our 64KB cap, so reaching this
        // function with a > MAX_WEBHOOK_BODY_BYTES body is impossible. Belt-
        // and-suspenders truncation guard kept for safety.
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

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/webhooks/{token}", post(receive_webhook))
        // Tighter body cap than /api/v1 — external attackers can fire this
        // un-authenticated up to the cap.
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
    // Look up the integration by token. Always 202 on miss — don't leak
    // which tokens exist.
    let integration = match db::find_webhook_integration_by_token(&state.pool, &token).await {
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

    // Resolve attached agents. Skip terminated agents (live-message-to-dead is
    // a no-op the inbox layer accepts but it's clearer to skip explicitly).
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

    // Pull `context_prefix` out of the integration's config blob.
    let context_prefix = integration
        .config
        .get("context_prefix")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    let payload = render_payload(&integration.id, context_prefix.as_deref(), &headers, &body);
    let now = chrono::Utc::now().timestamp();

    // All-or-nothing enqueue across the live attached agents. If any insert
    // fails, the whole batch is rolled back and we 5xx so the sender's retry
    // path delivers cleanly. Without the tx, partial enqueue + 5xx would
    // mean some agents see the event on first delivery and again on retry.
    let mut delivered: Vec<(String, String, i64)> = Vec::with_capacity(live_agents.len()); // (msg_id, agent_id, created_at)
    if !live_agents.is_empty() {
        let mut tx = match state.pool.begin().await {
            Ok(t) => t,
            Err(e) => {
                warn!(error = %e, integration_id = %integration.id, "webhook receiver: failed to begin tx");
                return (StatusCode::INTERNAL_SERVER_ERROR, "db_error").into_response();
            }
        };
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

    // Stamp last_received_at regardless of whether anyone was attached — the
    // operator wants to know the URL fired even if no agent listens.
    if let Err(e) = db::update_webhook_last_received(&state.pool, &integration.id, now).await {
        warn!(error = %e, integration_id = %integration.id, "webhook receiver: failed to update last_received_at");
        // Non-fatal: messages already enqueued; surface 202 anyway.
    }

    // Emit per-recipient `MessageSent` SSE events (mirrors scheduler tick).
    for (msg_id, agent_id, created_at) in &delivered {
        events::emit(
            &state.events,
            SystemEvent::MessageSent {
                id: msg_id.clone(),
                sender: MessageSender::System,
                to: agent_id.clone(),
                msg_type: MessageType::System.as_str().to_string(),
                payload: payload.clone(),
                created_at: *created_at,
                workstream: None,
                attachments: vec![],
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
