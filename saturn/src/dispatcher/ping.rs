//! Callback ping payload formatting.
//!
//! Extracted as a pure function so tests can assert on the exact wording.
//! The ping is what wakes an agent that's been idle while holding pending
//! callbacks; its wording shapes whether the agent waits on delegated work
//! or rashly tries to do it all themselves.

use crate::db::OutboundPendingCallback;

/// Inbound obligation details, as returned by `db::get_pending_callback_details`.
pub type InboundObligation = (String, String, String); // (callback_id, requester, original_message)

/// Build the SYSTEM REMINDER payload for an agent being pinged about unfulfilled
/// callbacks. The payload is structured differently depending on whether the
/// agent also has outbound callbacks in flight: if they do, the ping explicitly
/// teaches the "send a plain status update" move so they don't default to
/// redoing delegated work.
pub fn build_ping_payload(
    inbound: &[InboundObligation],
    outbound: &[OutboundPendingCallback],
    now_ts: i64,
) -> String {
    if inbound.is_empty() {
        return "SYSTEM REMINDER: You have unfulfilled callbacks. Use search_agents or \
            check your context to identify who you owe responses to, then fulfill them \
            with send_message(callback_id=...)."
            .to_string();
    }

    let mut msg = String::from("SYSTEM REMINDER: You have unfulfilled callbacks.\n");

    msg.push_str("\nInbound (you owe these responses):\n");
    for (callback_id, requester, original_message) in inbound {
        msg.push_str(&format!(
            "--- Callback ID: {}\nRequested by: {}\nOriginal request: {}\n\n",
            callback_id, requester, original_message
        ));
    }

    if !outbound.is_empty() {
        msg.push_str("Outbound (you are waiting on these):\n");
        for cb in outbound {
            let target = cb.to_agent_title.as_deref().unwrap_or("the user");
            let status = cb.to_agent_status.as_deref().unwrap_or("?");
            let age = now_ts.saturating_sub(cb.created_at);
            let queued_note = if cb.response_queued {
                " — response already queued in your inbox"
            } else {
                ""
            };
            msg.push_str(&format!(
                "--- Callback ID: {} → {} ({}, age {}s){}\n",
                cb.id, target, status, age, queued_note
            ));
        }
        msg.push_str(
            "\nIf any outbound above is blocking your inbound response, send the \
            inbound asker a plain status update via send_message WITHOUT callback_id \
            — that keeps the obligation open and signals liveness. Do NOT redo work \
            you've delegated. Only respond to an inbound callback directly (with \
            callback_id) if you can answer it now.\n",
        );
    } else {
        msg.push_str(
            "Respond to each one using send_message with the given callback_id. If \
            you genuinely cannot answer yet and have not delegated the work, spawn \
            a child to help or send a plain status update without callback_id to \
            keep the obligation open.\n",
        );
    }

    msg
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::OutboundPendingCallback;

    fn inbound(id: &str, requester: &str, msg: &str) -> InboundObligation {
        (id.to_string(), requester.to_string(), msg.to_string())
    }

    fn outbound(
        id: &str,
        to_title: Option<&str>,
        status: Option<&str>,
        created_at: i64,
    ) -> OutboundPendingCallback {
        OutboundPendingCallback {
            id: id.to_string(),
            to_agent_id: to_title.map(|_| "agent-id".to_string()),
            to_agent_title: to_title.map(String::from),
            to_agent_status: status.map(String::from),
            created_at,
            expected_wait_secs: 60,
            last_pinged_at: None,
            question: None,
            sub_questions: None,
            response_queued: false,
        }
    }

    #[test]
    fn inbound_only_uses_legacy_respond_wording() {
        let p = build_ping_payload(
            &[inbound("cb-1", "parent", "please review the PR")],
            &[],
            1000,
        );
        assert!(p.contains("Inbound (you owe these responses):"));
        assert!(p.contains("Callback ID: cb-1"));
        assert!(p.contains("Requested by: parent"));
        assert!(p.contains("Respond to each one using send_message"));
        assert!(!p.contains("Outbound"));
        // No "MUST" — dropped on purpose.
        assert!(!p.contains("MUST"));
    }

    #[test]
    fn inbound_plus_outbound_teaches_status_update() {
        let inbound_list = vec![inbound("cb-in", "parent", "please review the PR")];
        let outbound_list = vec![outbound("cb-out", Some("reviewer"), Some("idle"), 800)];
        let p = build_ping_payload(&inbound_list, &outbound_list, 1000);

        assert!(p.contains("Inbound (you owe these responses):"));
        assert!(p.contains("Outbound (you are waiting on these):"));
        assert!(p.contains("Callback ID: cb-out → reviewer (idle, age 200s)"));
        assert!(p.contains("send_message WITHOUT callback_id"));
        assert!(p.contains("Do NOT redo work you've delegated"));
        assert!(!p.contains("MUST"));
    }

    #[test]
    fn outbound_to_user_renders_as_the_user() {
        let outbound_list = vec![outbound("cb-user", None, None, 500)];
        let p = build_ping_payload(&[inbound("cb-in", "parent", "q")], &outbound_list, 1000);
        assert!(p.contains("Callback ID: cb-user → the user (?, age 500s)"));
    }

    #[test]
    fn empty_inbound_falls_back_to_generic_reminder() {
        let p = build_ping_payload(&[], &[], 0);
        assert!(p.contains("Use search_agents"));
        assert!(!p.contains("Inbound"));
    }
}
