//! Exact-obligation callback reminder formatting.

use crate::db::OutboundPendingCallback;

/// Inbound obligation details used to build one callback reminder.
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
    fn inbound_only_reconciles_without_spawning_or_status_pressure() {
        let p = build_ping_payload(
            &[inbound("cb-1", "parent", "please review the PR")],
            &[],
            1000,
        );
        assert!(p.contains("Inbound (you owe these responses):"));
        assert!(p.contains("Callback ID: cb-1"));
        assert!(p.contains("Requested by: parent"));
        assert!(p.contains("original callback_id"));
        assert!(p.contains("never fulfill unfinished work"));
        assert!(p.contains("end this turn quietly"));
        assert!(!p.contains("spawn a child"));
        assert!(!p.contains("Outbound"));
        // Wording intentionally avoids "MUST".
        assert!(!p.contains("MUST"));
    }

    #[test]
    fn dependent_wait_stays_open_without_a_liveness_relay() {
        let inbound_list = vec![inbound("cb-in", "parent", "please review the PR")];
        let outbound_list = vec![outbound("cb-out", Some("reviewer"), Some("idle"), 800)];
        let p = build_ping_payload(&inbound_list, &outbound_list, 1000);

        assert!(p.contains("Inbound (you owe these responses):"));
        assert!(p.contains("Outbound (you are waiting on these):"));
        assert!(p.contains("Callback ID: cb-out → reviewer (idle, age 200s)"));
        assert!(p.contains("action-needed decision"));
        assert!(p.contains("Do not send unchanged waiting-status"));
        assert!(!p.contains("MUST"));
    }

    #[test]
    fn outbound_to_user_renders_as_the_user() {
        let outbound_list = vec![outbound("cb-user", None, None, 500)];
        let p = build_ping_payload(&[inbound("cb-in", "parent", "q")], &outbound_list, 1000);
        assert!(p.contains("Callback ID: cb-user → the user (?, age 500s)"));
    }

    #[test]
    fn queued_response_is_distinct_from_waiting_and_never_retry_guidance() {
        let mut queued = outbound("reply", Some("reviewer"), Some("idle"), 800);
        queued.response_queued = true;
        let p = build_ping_payload(&[inbound("owed", "parent", "review")], &[queued], 1000);
        assert!(p.contains("response already queued in your inbox"));
        assert!(p.contains("not a reason to respawn, retry, or duplicate work"));
    }

    #[test]
    fn failure_or_needed_decision_is_actionable_without_fulfilling() {
        let p = build_ping_payload(
            &[inbound("owed", "parent", "validation")],
            &[outbound("blocked", Some("worker"), Some("errored"), 800)],
            1000,
        );
        assert!(p.contains("worker (errored"));
        assert!(p.contains("real blocker"));
        assert!(p.contains("without callback_id"));
        assert!(p.contains("never fulfill unfinished work"));
        assert!(p.contains("one measured diagnosis/replan"));
    }

    #[test]
    fn empty_inbound_is_silent() {
        let p = build_ping_payload(&[], &[], 0);
        assert!(p.is_empty());
    }
}
