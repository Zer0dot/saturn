//! Per-agent interrupt signaling.
//!
//! Emitters that wake an executing agent: priority sends (user POST or the
//! agent `send_message` tool), schedule fires, callback answers/failure
//! notices delivered to a waiting asker, and operator stop/terminate.
//! All go through this single helper
//! so interrupt semantics (a watch channel guarded by a Mutex) live in one
//! place; the carried `InterruptCause` picks the history framing on fire.

use crate::InterruptMap;

/// Why an agent's turn was interrupted. `PriorityMessage`/`OperatorStop`
/// let the agent resume; `Terminated` is a teardown. Only `PriorityMessage`
/// is a silent merge (no framing, no badge); `OperatorStop` writes one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterruptCause {
    /// A Priority message (user POST, agent priority send, or schedule fire)
    /// ends the turn silently: partial output is saved as a normal turn (no
    /// framing/badge), and the new message merges into the next turn rather
    /// than interrupting.
    PriorityMessage,
    /// Operator Stop (`/agents/{id}/stop` or `/stop-all`): turn ends, agent
    /// stays alive and resumes on next dispatch if work is queued.
    OperatorStop,
    /// Agent teardown (operator terminate, idle-timeout, ephemeral
    /// completion, or setup-failure rollback). No history framing — the
    /// agent won't read it and a clean exit shouldn't look "interrupted".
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

    /// History framing string for this cause, if any. Only `OperatorStop`
    /// returns `Some` — surfaced as an INTERRUPTED badge on the next turn.
    /// The other two are silent (see [`is_silent_merge`](Self::is_silent_merge)).
    pub fn history_framing(&self) -> Option<&'static str> {
        match self {
            Self::OperatorStop => {
                Some("[Turn stopped by operator. This turn's work is saved to history.]")
            }
            Self::PriorityMessage | Self::Terminated => None,
        }
    }

    /// True when the turn ends silently (no framing, no badge) because new
    /// work merges into the next turn. Only `PriorityMessage` qualifies.
    pub fn is_silent_merge(&self) -> bool {
        matches!(self, Self::PriorityMessage)
    }

    /// True for causes that must halt regardless of a later signal; `signal`
    /// uses this so a terminal cause is never downgraded to `PriorityMessage`.
    fn is_terminal(&self) -> bool {
        matches!(self, Self::OperatorStop | Self::Terminated)
    }
}

/// Signals the interrupt channel (no-op if idle/terminated, fire-and-forget).
/// Terminal causes always beat `PriorityMessage`: the watch channel keeps
/// only the latest value, so a race must not let a stop/terminate be lost.
pub fn signal(map: &InterruptMap, agent_id: &str, cause: InterruptCause) {
    let map = map.lock().unwrap();
    if let Some(tx) = map.get(agent_id) {
        let _ = tx.send_if_modified(|current| {
            // Don't downgrade a terminal cause to PriorityMessage.
            if current.is_some_and(|c| c.is_terminal()) && cause == InterruptCause::PriorityMessage
            {
                return false;
            }
            // No-op if unchanged; watch::send only notifies on actual modification.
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
