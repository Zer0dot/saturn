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
/// again — model needs framing context in history). `Terminated` is a
/// teardown (the agent is dying — history is final, no framing, clean cut).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterruptCause {
    /// A Priority message landed in the agent's inbox (`post_priority` or a
    /// schedule fire). Next turn will process it.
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
    /// fires mid-turn. Returns `None` for `Terminated` — terminations are a
    /// clean cut, with no model-facing "interrupted" entry appended to
    /// history. Interruptions (`PriorityMessage`, `OperatorStop`) return
    /// `Some(_)` because the agent will read this on its next turn.
    pub fn history_framing(&self) -> Option<&'static str> {
        match self {
            Self::PriorityMessage => Some("[Turn interrupted: a priority message has arrived. This turn's work is saved to history. You will process the priority message next.]"),
            Self::OperatorStop => Some("[Turn stopped by operator. This turn's work is saved to history.]"),
            Self::Terminated => None,
        }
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
