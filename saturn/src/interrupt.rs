//! Per-agent interrupt signaling.
//!
//! Three emitters wake an executing agent on demand:
//! - `POST /agents/{id}/priority` (user-driven, `src/api/messages.rs`).
//! - `scheduler::fire_schedule` (time-driven, `src/scheduler.rs`).
//! - `POST /agents/{id}/stop` + lifecycle terminate (operator-driven, `src/api/agents.rs`, `src/lifecycle.rs`).
//!
//! All pass through this single helper so the executor's interrupt semantics
//! (watch channel guarded by a tokio Mutex) live in one place. The carried
//! `InterruptCause` lets the executor pick the framing string written to
//! history when an interrupt fires mid-turn.

use crate::InterruptMap;

/// Why an agent's turn was interrupted. Split on the resume-vs-die axis:
/// `PriorityMessage` and `OperatorStop` are interruptions (the agent will run
/// again). `Terminated` is a teardown (the agent is dying — history is final,
/// clean cut). They differ in how the turn ends: `PriorityMessage` is a
/// *silent merge* (partial work kept, no framing, no badge — the new message
/// folds into the next turn); `OperatorStop` writes a visible framing entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterruptCause {
    /// A Priority message landed in the agent's inbox (`post_priority` or a
    /// schedule fire). The turn ends silently: any partial answer already
    /// streamed is saved as a normal assistant turn (not overwritten by a
    /// framing notice), and the next turn processes the new message — merged
    /// onto the prior user turn if no assistant output intervened. Models the
    /// "user fires several messages in a row" case as added context, not a
    /// jarring interruption.
    PriorityMessage,
    /// An operator hit Stop via `POST /agents/{id}/stop` or `/agents/stop-all`.
    /// The current turn ends but the agent stays alive; next dispatch resumes
    /// if there's queued work. Distinct from termination — used only by
    /// `lifecycle::stop_agent`.
    OperatorStop,
    /// The agent is being torn down by `lifecycle::terminate` (operator-driven
    /// via `/agents/{id}/terminate`, idle-timeout expiry, ephemeral completion
    /// after callback fulfillment, or setup-failure rollback). No history
    /// framing — the agent won't read it; user shouldn't see a misleading
    /// "interrupted" entry in chat for what was a clean lifecycle exit.
    Terminated,
}

impl InterruptCause {
    /// Snake-case wire form for the `AgentInterrupted.cause` SSE field.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PriorityMessage => "priority_message",
            Self::OperatorStop => "operator_stop",
            Self::Terminated => "terminated",
        }
    }

    /// History-entry framing string written by the executor when this cause
    /// fires mid-turn. Only `OperatorStop` returns `Some(_)`: a deliberate stop
    /// is surfaced to the model (and as an INTERRUPTED badge) on the next turn.
    /// `Terminated` is a clean cut (the agent won't read it). `PriorityMessage`
    /// is a silent merge — see [`is_silent_merge`](Self::is_silent_merge); the
    /// executor saves any partial work as a real assistant turn instead of an
    /// "interrupted" tombstone.
    pub fn history_framing(&self) -> Option<&'static str> {
        match self {
            Self::OperatorStop => {
                Some("[Turn stopped by operator. This turn's work is saved to history.]")
            }
            Self::PriorityMessage | Self::Terminated => None,
        }
    }

    /// True when the turn should end *silently* — no framing row, no
    /// INTERRUPTED badge — because the new work merges into the next turn
    /// rather than interrupting the conversation. Only `PriorityMessage`
    /// (a user rapid-firing messages, or a schedule firing) qualifies; the
    /// executor still persists any partial answer already streamed this turn.
    pub fn is_silent_merge(&self) -> bool {
        matches!(self, Self::PriorityMessage)
    }

    /// True when this cause means execution must halt without yielding to a
    /// later signal. Used by `signal` for precedence — terminal causes can't
    /// be downgraded to `PriorityMessage`.
    fn is_terminal(&self) -> bool {
        matches!(self, Self::OperatorStop | Self::Terminated)
    }
}

/// Signal the agent's interrupt channel if it's currently executing.
/// No-op if the agent isn't in the map (idle or terminated). Best-effort:
/// the watch send is fire-and-forget — if the receiver was dropped we
/// silently fall through.
///
/// Terminal causes (`OperatorStop`, `Terminated`) win over `PriorityMessage`
/// when both race: a tokio watch channel only carries the *latest* sent value,
/// so without this rule the later signal would clobber the earlier — and a
/// teardown / operator-stop must be visible to the executor even if a priority
/// message lands in the same microsecond. The lifecycle changes (obligation
/// fails, status transition, AgentStopped/AgentTerminated emit) have already
/// committed at signal time. Between the two terminal causes, the later
/// signal wins — they're functionally identical for control flow.
pub fn signal(map: &InterruptMap, agent_id: &str, cause: InterruptCause) {
    let map = map.lock().unwrap();
    if let Some(tx) = map.get(agent_id) {
        let _ = tx.send_if_modified(|current| {
            // Don't downgrade a terminal cause to PriorityMessage.
            if current.is_some_and(|c| c.is_terminal()) && cause == InterruptCause::PriorityMessage
            {
                return false;
            }
            // Setting the same cause again is a no-op; tokio's watch::send
            // only notifies receivers on actual modification.
            if *current == Some(cause) {
                return false;
            }
            *current = Some(cause);
            true
        });
        tracing::info!(agent_id = %agent_id, cause = ?cause, "Signaled interrupt");
    }
}

#[cfg(test)]
mod tests {
    use super::InterruptCause::*;

    #[test]
    fn priority_is_silent_merge_others_are_not() {
        assert!(PriorityMessage.is_silent_merge());
        assert!(!OperatorStop.is_silent_merge());
        assert!(!Terminated.is_silent_merge());
    }

    #[test]
    fn only_operator_stop_writes_framing() {
        // Priority no longer overwrites the turn with a notice; teardown is a
        // clean cut. Operator stop stays visible.
        assert_eq!(PriorityMessage.history_framing(), None);
        assert_eq!(Terminated.history_framing(), None);
        assert!(OperatorStop.history_framing().is_some());
    }

    #[test]
    fn silent_merge_implies_no_framing() {
        // The two must agree: a silent-merge cause never carries a framing row.
        for cause in [PriorityMessage, OperatorStop, Terminated] {
            if cause.is_silent_merge() {
                assert_eq!(cause.history_framing(), None, "{cause:?}");
            }
        }
    }
}
