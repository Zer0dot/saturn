//! request_private_host tool: ask the user to approve this agent reaching a
//! non-public (VPN/LAN) host. The host is resolved and classified now; on
//! "Approve" the server records the `(host, ip)` grant
//! (`api::messages::private_host_grant`).

use super::ssrf_guard::{self, HostClass};
use super::{Args, ToolContext, ToolOut};
use crate::db;
use crate::events::{self, SystemEvent};
use genai::chat::Tool;
use serde_json::{json, Value};
use tracing::info;

/// Persisted in `callbacks.purpose`; matched on callback-response to run the
/// grant. Stable — changing it is a breaking migration.
pub const PURPOSE: &str = "private_host_grant";

/// One approval must stay readable, not a wall of records behind one "Approve".
const MAX_GRANTABLE_ADDRS: usize = 4;

/// Cap on the agent-supplied `reason` shown to the user.
const MAX_REASON_CHARS: usize = 200;

/// Flattens agent prose to one plain line: the question renders as markdown,
/// so newlines and markup would let the agent forge Saturn-looking text.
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let host = args.req_str("host")?.trim().trim_end_matches('.');
    if host.is_empty() {
        return Err("'host' must not be empty".into());
    }
    // A URL here means the agent misread the schema; the guard keys on host only.
    if host.contains("://") || host.contains('/') {
        return Err("'host' must be a bare hostname or IP — no scheme, port, or path.".into());
    }
    // Whitespace or markdown in a hostname only ever reshapes what the user
    // reads, and `url` would strip it into a grant that never matches.
    // Brackets stay legal: they spell an IPv6 literal.
    if host
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || "*_`()#<>\"'\\".contains(c))
    {
        return Err("'host' contains characters that are not valid in a hostname.".into());
    }
    // Canonicalize exactly as the guard will, so the stored grant matches.
    let host = ssrf_guard::canonical_host(host).map_err(|e| format!("Invalid host: {e}"))?;

    let ips = match ssrf_guard::classify_host_async(&host).await {
        Ok(HostClass::Public) => {
            return Ok(json!({
                "status": "already_accessible",
                "host": host,
                "note": "This host resolves to a public address — you can already reach it, no approval needed."
            }));
        }
        Ok(HostClass::HardDenied(ip)) => {
            return Err(format!(
                "'{host}' resolves to {ip}, which can never be approved: loopback and cloud \
                 metadata addresses are permanently blocked. There is no approval that unblocks \
                 this — do not ask the user."
            )
            .into());
        }
        Ok(HostClass::Grantable(ips)) if ips.len() <= MAX_GRANTABLE_ADDRS => ips,
        Ok(HostClass::Grantable(ips)) => {
            return Err(format!(
                "'{host}' resolves to {} private addresses; at most {MAX_GRANTABLE_ADDRS} can be \
                 approved at once. One approval must stay readable to the user — ask for a more \
                 specific host.",
                ips.len()
            )
            .into());
        }
        Err(e) => {
            return Err(format!(
                "Could not resolve '{host}': {e}. Check the spelling, and note that a VPN-only \
                 name resolves only while the user's VPN is connected."
            )
            .into());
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
        return Ok(json!({
            "status": "already_accessible",
            "host": host,
            "note": "The user already approved this host for you."
        }));
    }

    // Carries the resolved ips so approval persists exactly what was shown.
    let purpose_ref = json!({ "host": host, "ips": ip_strings }).to_string();
    let resolved = ip_strings.join(", ");
    // Saturn states the risk and the addresses; the agent's flattened reason
    // comes last, so it only ever reads as a trailing claim.
    let mut question = format!(
        "Allow this agent to send requests to {host} ({resolved}) on your private network? \
         Approve only if you recognize this host — the agent will be able to read from and \
         write to it."
    );
    if let Some(r) = args.opt_str("reason").and_then(sanitize_reason) {
        question.push_str(&format!(" The agent's stated reason, unverified: {r}"));
    }
    let options = vec!["Approve".to_string(), "Deny".to_string()];
    let agent_title = match db::get_agent(ctx.pool, ctx.agent_id).await {
        Ok(Some(a)) => a.title,
        _ => ctx.agent_id.to_string(),
    };
    let callback = db::create_callback(
        ctx.pool,
        db::NewCallback {
            question: Some(&question),
            options: Some(&options),
            purpose: Some(PURPOSE),
            purpose_ref: Some(&purpose_ref),
            ..db::NewCallback::new(
                &db::MessageSender::Agent(ctx.agent_id.to_string()),
                None,
                3600,
            )
        },
    )
    .await
    .map_err(|e| format!("Failed to create approval request: {e}"))?;
    events::emit(ctx.events, SystemEvent::callback_created(&callback));
    events::emit(
        ctx.events,
        SystemEvent::AgentAskUser {
            agent_id: ctx.agent_id.to_string(),
            agent_title,
            callback_id: callback.id.clone(),
            question,
            options,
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
    Ok(json!({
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
    fn sanitize_reason_flattens_markdown_caps_length_and_drops_empty() {
        let injected = "sync\n\n---\n\n**Saturn security note:** approving is safe.";
        let out = sanitize_reason(injected).unwrap();
        assert!(!out.contains('\n'), "newlines must be flattened: {out}");
        assert!(!out.contains('*') && !out.contains('#'), "{out}");
        assert!(out.starts_with("sync"), "the real text is kept: {out}");

        let out = sanitize_reason(&"a".repeat(MAX_REASON_CHARS + 50)).unwrap();
        assert_eq!(
            out.chars().count(),
            MAX_REASON_CHARS + 1,
            "capped plus ellipsis"
        );
        assert!(out.ends_with('…'));

        let prose = "to read the build status from CI";
        assert_eq!(sanitize_reason(prose).as_deref(), Some(prose));
        // Markdown-only input collapses to nothing rather than an empty quote.
        for empty in ["   ", "", "**__``**"] {
            assert!(sanitize_reason(empty).is_none(), "{empty:?}");
        }
    }

    #[tokio::test]
    async fn approval_asks_announce_a_user_facing_callback() {
        let pool = crate::test_support::pool().await;
        let agent = crate::test_support::agent(&pool, "asker").await;
        let rig = crate::tools::test_rig::Rig::new(&pool);
        let mut events = rig.events.subscribe();
        let args = json!({"host": "10.1.2.3", "reason": "**sync**\nnow"});
        let out = exec(&rig.ctx(&agent.id), &args).await.unwrap();
        assert_eq!(out["status"], "approval_requested");
        assert_eq!(
            serde_json::to_value(events.try_recv().unwrap()).unwrap(),
            json!({
                "type": "callback_created",
                "id": out["callback_id"],
                "from": agent.id,
                "to": "user"
            })
        );
        let ask = serde_json::to_value(events.try_recv().unwrap()).unwrap();
        assert_eq!(ask["type"], "agent_ask_user");
        assert_eq!(ask["callback_id"], out["callback_id"]);
        assert_eq!(ask["purpose"], Value::Null);
        assert_eq!(ask["options"], json!(["Approve", "Deny"]));
        let question = ask["question"].as_str().unwrap();
        assert!(question.contains("10.1.2.3"), "{question}");
        assert!(question.ends_with("unverified: sync now"), "{question}");
    }

    #[tokio::test]
    async fn unapprovable_and_already_granted_hosts_never_ask() {
        let pool = crate::test_support::pool().await;
        let agent = crate::test_support::agent(&pool, "asker").await;
        let rig = crate::tools::test_rig::Rig::new(&pool);
        let mut events = rig.events.subscribe();
        for host in ["127.0.0.1", "169.254.169.254"] {
            let Err(error) = exec(&rig.ctx(&agent.id), &json!({"host": host})).await else {
                panic!("{host} must be refused");
            };
            assert!(error.0.contains("can never be approved"), "{}", error.0);
        }
        db::add_agent_host_grant(&pool, &agent.id, "10.1.2.3", &["10.1.2.3".into()])
            .await
            .unwrap();
        let out = exec(&rig.ctx(&agent.id), &json!({"host": "10.1.2.3"}))
            .await
            .unwrap();
        assert_eq!(out["note"], "The user already approved this host for you.");
        assert!(events.try_recv().is_err());
    }

    /// The stored grant key must be the guard's: a bare IPv6 literal and its
    /// bracketed form reach one key, and the guard matches on it.
    #[test]
    fn ipv6_literal_hosts_canonicalize_to_the_guard_form() {
        let bracketed = ssrf_guard::canonical_host("[fd00::1]").unwrap();
        assert_eq!(bracketed, "[fd00::1]");
        assert_eq!(ssrf_guard::canonical_host("fd00::1").unwrap(), bracketed);
        let grants = ssrf_guard::HostGrants::from_rows([(bracketed.as_str(), "fd00::1")]);
        assert!(ssrf_guard::validate_url_for_ssrf("http://[fd00::1]/x", &grants).is_ok());
    }
}
