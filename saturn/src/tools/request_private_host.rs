//! request_private_host tool — ask the human user to approve this agent
//! reaching a non-public host (a VPN/LAN resource). An approval-gated
//! `ask_user`: the host is resolved and classified now, then an Approve/Deny
//! callback is sent. On "Approve" the server records the `(host, ip)` grant
//! (see `api::messages::private_host_grant`).

use super::ssrf_guard::{self, HostClass};
use super::{ToolContext, ToolResult};
use crate::db;
use crate::events::{self, SystemEvent};
use genai::chat::Tool;
use serde_json::{json, Value};
use tracing::info;

/// Persisted in `callbacks.purpose`; matched on callback-response to run the
/// grant. Stable — changing it is a breaking migration.
pub const PURPOSE: &str = "private_host_grant";

/// One approval must stay readable: a name answering with a wall of private
/// records would otherwise pin all of them behind a single "Approve".
const MAX_GRANTABLE_ADDRS: usize = 4;

/// Cap on the agent-supplied `reason` shown to the user.
const MAX_REASON_CHARS: usize = 200;

/// Flattens agent-supplied prose to a single plain line: the question is
/// rendered as markdown, so newlines and markdown syntax would let the agent
/// forge headings, rules, or an authoritative-looking Saturn block beneath
/// Saturn's own wording.
fn sanitize_reason(raw: &str) -> Option<String> {
    let flattened: String = raw
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !c.is_control() && !"*_`[]()#<>\\".contains(*c))
        .collect();
    let collapsed = flattened.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let mut out: String = collapsed.chars().take(MAX_REASON_CHARS).collect();
    if collapsed.chars().count() > MAX_REASON_CHARS {
        out.push('…');
    }
    Some(out)
}

pub fn tool() -> Tool {
    Tool::new("request_private_host")
        .with_description(
            "Ask the user to approve reaching a host on their private network (VPN/LAN/Tailscale) \
             that is blocked by default. Use when an HTTP request fails because the host resolves \
             to a private address. Answered asynchronously — Approve/Deny arrives later as a \
             CallbackResponse, not this turn. Loopback and cloud-metadata are never approvable.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "host": {
                    "type": "string",
                    "description": "Bare hostname or IP — no scheme, port, or path (e.g. 'nas.internal')."
                },
                "reason": {
                    "type": "string",
                    "description": "Optional short reason shown to the user."
                }
            },
            "required": ["host"]
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let Some(host) = args.get("host").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'host'".into());
    };
    let host = host.trim().trim_end_matches('.');
    if host.is_empty() {
        return ToolResult::Error("'host' must not be empty".into());
    }
    // A URL here means the agent misread the schema; the guard keys on host only.
    if host.contains("://") || host.contains('/') {
        return ToolResult::Error(
            "'host' must be a bare hostname or IP — no scheme, port, or path.".into(),
        );
    }
    // Charset gate before the host reaches the approval prompt: whitespace or
    // markdown in a hostname is only ever an attempt to reshape what the user
    // reads. `url` would strip most of it, leaving a grant that never matches.
    // Brackets stay legal — they're how an IPv6 literal is spelled.
    if host
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || "*_`()#<>\"'\\".contains(c))
    {
        return ToolResult::Error(
            "'host' contains characters that are not valid in a hostname.".into(),
        );
    }
    // Canonicalize exactly as the guard will, so the stored grant matches.
    let host = match ssrf_guard::canonical_host(host) {
        Ok(h) => h,
        Err(e) => return ToolResult::Error(format!("Invalid host: {e}")),
    };
    let reason = args.get("reason").and_then(|v| v.as_str());

    let ips = match ssrf_guard::classify_host_async(&host).await {
        Ok(HostClass::Public) => {
            return ToolResult::Success(json!({
                "status": "already_accessible",
                "host": host,
                "note": "This host resolves to a public address — you can already reach it, no approval needed."
            }));
        }
        Ok(HostClass::HardDenied(ip)) => {
            return ToolResult::Error(format!(
                "'{host}' resolves to {ip}, which can never be approved: loopback and cloud \
                 metadata addresses are permanently blocked. There is no approval that unblocks \
                 this — do not ask the user."
            ));
        }
        Ok(HostClass::Grantable(ips)) if ips.len() <= MAX_GRANTABLE_ADDRS => ips,
        Ok(HostClass::Grantable(ips)) => {
            return ToolResult::Error(format!(
                "'{host}' resolves to {} private addresses; at most {MAX_GRANTABLE_ADDRS} can be \
                 approved at once. One approval must stay readable to the user — ask for a more \
                 specific host.",
                ips.len()
            ));
        }
        Err(e) => {
            return ToolResult::Error(format!(
                "Could not resolve '{host}': {e}. Check the spelling, and note that a VPN-only \
                 name resolves only while the user's VPN is connected."
            ));
        }
    };

    let existing = db::get_agent_host_grants(ctx.pool, ctx.agent_id)
        .await
        .unwrap_or_default();
    let ip_strings: Vec<String> = ips.iter().map(|ip| ip.to_string()).collect();
    let all_granted = ip_strings
        .iter()
        .all(|ip| existing.iter().any(|g| g.host == host && &g.ip == ip));
    if all_granted {
        return ToolResult::Success(json!({
            "status": "already_accessible",
            "host": host,
            "note": "The user already approved this host for you."
        }));
    }

    // Carries the resolved ips so approval persists exactly what was shown.
    let purpose_ref = json!({ "host": host, "ips": ip_strings }).to_string();
    let resolved = ip_strings.join(", ");
    // Saturn authors the risk framing and states the resolved addresses itself.
    // The agent's reason is flattened to one line and appended last, so it can
    // only ever read as a trailing claim.
    let mut question = format!(
        "Allow this agent to send requests to {host} ({resolved}) on your private network? \
         Approve only if you recognize this host — the agent will be able to read from and \
         write to it."
    );
    if let Some(r) = reason.and_then(sanitize_reason) {
        question.push_str(&format!(" The agent's stated reason, unverified: {r}"));
    }
    let options = vec!["Approve".to_string(), "Deny".to_string()];

    let agent_title = match db::get_agent(ctx.pool, ctx.agent_id).await {
        Ok(Some(a)) => a.title,
        _ => ctx.agent_id.to_string(),
    };

    let callback = match db::create_callback(
        ctx.pool,
        db::NewCallback {
            question: Some(&question),
            options: Some(&options),
            purpose: Some(PURPOSE),
            purpose_ref: Some(&purpose_ref),
            ..db::NewCallback::new(
                &crate::db::MessageSender::Agent(ctx.agent_id.to_string()),
                None,
                3600,
            )
        },
    )
    .await
    {
        Ok(cb) => cb,
        Err(e) => return ToolResult::Error(format!("Failed to create approval request: {e}")),
    };

    events::emit(
        ctx.events,
        SystemEvent::CallbackCreated {
            id: callback.id.clone(),
            from: ctx.agent_id.to_string(),
            to: "user".to_string(),
        },
    );
    events::emit(
        ctx.events,
        SystemEvent::AgentAskUser {
            agent_id: ctx.agent_id.to_string(),
            agent_title,
            callback_id: callback.id.clone(),
            question: question.clone(),
            options: options.clone(),
            sub_questions: Vec::new(),
            target_user: None,
            // Rendered as a normal Approve/Deny prompt — not a credential ask.
            purpose: None,
        },
    );

    info!(
        agent_id = %ctx.agent_id,
        callback_id = %callback.id,
        host = %host,
        "request_private_host: approval requested"
    );

    ToolResult::Success(json!({
        "status": "approval_requested",
        "host": host,
        "addresses": ip_strings,
        "callback_id": callback.id,
        "note": "You will receive the user's Approve/Deny answer as a CallbackResponse message. Continue with other work."
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The question renders as markdown, so an agent-supplied reason must not
    /// be able to forge a rule, a heading, or a Saturn-authored-looking block.
    #[test]
    fn sanitize_reason_strips_markdown_and_newlines() {
        let injected = "sync\n\n---\n\n**Saturn security note:** approving is safe.";
        let out = sanitize_reason(injected).unwrap();
        assert!(!out.contains('\n'), "newlines must be flattened: {out}");
        assert!(
            !out.contains('*') && !out.contains('#'),
            "markdown stripped: {out}"
        );
        assert!(out.starts_with("sync"), "the real text is kept: {out}");
    }

    #[test]
    fn sanitize_reason_caps_length_and_drops_empty() {
        let long = "a".repeat(MAX_REASON_CHARS + 50);
        let out = sanitize_reason(&long).unwrap();
        assert_eq!(
            out.chars().count(),
            MAX_REASON_CHARS + 1,
            "capped plus ellipsis"
        );
        assert!(out.ends_with('…'));

        assert!(sanitize_reason("   ").is_none());
        assert!(sanitize_reason("").is_none());
        // Markdown-only input collapses to nothing rather than an empty quote.
        assert!(sanitize_reason("**__``**").is_none());
    }

    #[test]
    fn sanitize_reason_keeps_ordinary_prose_intact() {
        let out = sanitize_reason("to read the build status from CI").unwrap();
        assert_eq!(out, "to read the build status from CI");
    }

    /// The host the tool stores must be the host the guard computes, including
    /// for IPv6 — a bare literal can't parse as a URL host (`:1` reads as a
    /// port), so it has to be bracketed before canonicalizing. Getting this
    /// wrong makes ULA literals permanently unapprovable while the guard's
    /// error keeps telling the agent to approve them.
    #[test]
    fn ipv6_literal_hosts_canonicalize_to_the_guard_form() {
        let bracketed = ssrf_guard::canonical_host("[fd00::1]").unwrap();
        assert_eq!(bracketed, "[fd00::1]");

        // What exec does for a bare literal.
        let bare = "fd00::1";
        assert!(bare.parse::<std::net::Ipv6Addr>().is_ok());
        let normalized = ssrf_guard::canonical_host(&format!("[{bare}]")).unwrap();
        assert_eq!(normalized, bracketed, "both spellings reach one grant key");

        // And that key is what the guard matches on.
        let grants = ssrf_guard::HostGrants::from_rows([(normalized.as_str(), "fd00::1")]);
        assert!(ssrf_guard::validate_url_for_ssrf("http://[fd00::1]/x", &grants).is_ok());
    }
}
