//! Exact-obligation callback reminder formatting.

use crate::db::OutboundPendingCallback;

pub type InboundObligation = (String, String, String); // (callback_id, requester, original_message)

/// Snapshot guidance for reconciling an owned, unfinished callback.
pub fn build_ping_payload(
    inbound: &[InboundObligation],
    outbound: &[OutboundPendingCallback],
    now_ts: i64,
) -> String {
    if inbound.is_empty() {
        return String::new();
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
    }

    msg.push_str(
        "\nReconcile these exact callback IDs with list_pending_callbacks. Target status \
        and age are snapshots, not live progress telemetry. Return a completed assigned \
        result through its original callback_id; never fulfill unfinished work. A healthy \
        dependent wait can end this turn quietly with its obligation open. A response \
        queued in your inbox is not a reason to respawn, retry, or duplicate work. \
        Send an external update without callback_id only for an action-needed decision \
        or real blocker, or one measured diagnosis/replan after a missed estimate. \
        Do not send unchanged waiting-status or heartbeat relays, spawn to show progress, \
        invent progress, weaken checks, or silently renew a budget.\n",
    );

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
    fn reminder_lists_exact_obligations_then_reconcile_guidance() {
        let mut queued = outbound("reply", Some("reviewer"), Some("idle"), 800);
        queued.response_queued = true;
        let owed = [inbound("cb-in", "parent", "please review the PR")];
        let waits = [
            outbound("cb-out", Some("reviewer"), Some("idle"), 800),
            outbound("cb-user", None, None, 500),
            queued,
            outbound("blocked", Some("worker"), Some("errored"), 800),
        ];
        let header = "SYSTEM REMINDER: You have unfulfilled callbacks.\n\n\
            Inbound (you owe these responses):\n\
            --- Callback ID: cb-in\nRequested by: parent\n\
            Original request: please review the PR\n\n";
        let p = build_ping_payload(&owed, &waits, 1000);
        let expected = format!(
            "{header}Outbound (you are waiting on these):\n\
            --- Callback ID: cb-out → reviewer (idle, age 200s)\n\
            --- Callback ID: cb-user → the user (?, age 500s)\n\
            --- Callback ID: reply → reviewer (idle, age 200s) — response already queued in your inbox\n\
            --- Callback ID: blocked → worker (errored, age 200s)\n\
            \nReconcile these exact callback IDs"
        );
        assert!(p.starts_with(&expected), "{p}");
        let inbound_only = build_ping_payload(&owed, &[], 1000);
        assert!(
            inbound_only.starts_with(&format!("{header}\nReconcile these exact")),
            "{inbound_only}"
        );
        for phrase in [
            "original callback_id",
            "never fulfill unfinished work",
            "end this turn quietly",
            "not a reason to respawn, retry, or duplicate work",
            "without callback_id",
            "action-needed decision",
            "real blocker",
            "one measured diagnosis/replan",
            "Do not send unchanged waiting-status",
        ] {
            assert!(inbound_only.contains(phrase), "{phrase}");
        }
        for phrase in ["MUST", "spawn a child"] {
            assert!(!p.contains(phrase), "{phrase}");
        }
        assert!(build_ping_payload(&[], &[], 0).is_empty());
    }
}
