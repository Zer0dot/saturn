//! Per-agent interrupt signaling.
//!
//! Emitters that wake an executing agent: priority sends (user POST or the
//! agent `send_message` tool), schedule fires, callback answers/failure
//! notices delivered to a waiting asker, model changes during reconnect, and
//! operator stop/terminate.
//! All go through this single helper
//! so interrupt semantics (a watch channel guarded by a Mutex) live in one
//! place; the carried `InterruptCause` picks the history framing on fire.

use crate::InterruptMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::{watch, Mutex, OwnedMutexGuard};

/// Active turn controls. Final answer persistence and reconnect-time model
/// changes share `finalization` so exactly one operation linearizes first.
#[derive(Clone)]
pub struct InterruptEntry {
    sender: watch::Sender<Option<InterruptCause>>,
    finalization: Arc<Mutex<()>>,
    compactions: Arc<AtomicUsize>,
    resolved_model: Option<String>,
    pub(crate) ask_context: Arc<std::sync::Mutex<Option<crate::ask_snapshot::ActiveAskContext>>>,
}

impl From<watch::Sender<Option<InterruptCause>>> for InterruptEntry {
    fn from(sender: watch::Sender<Option<InterruptCause>>) -> Self {
        Self {
            sender,
            finalization: Arc::new(Mutex::new(())),
            compactions: Arc::new(AtomicUsize::new(0)),
            resolved_model: None,
            ask_context: Default::default(),
        }
    }
}

pub(crate) fn install_turn_channel(
    map: &InterruptMap,
    agent_id: &str,
    sender: watch::Sender<Option<InterruptCause>>,
) -> bool {
    let mut entries = map.lock().unwrap();
    if entries.contains_key(agent_id) {
        return false;
    }
    entries.insert(agent_id.to_string(), sender.into());
    true
}

pub(crate) fn remove_turn_channel(
    map: &InterruptMap,
    agent_id: &str,
    sender: &watch::Sender<Option<InterruptCause>>,
) {
    let mut entries = map.lock().unwrap();
    if entries
        .get(agent_id)
        .is_some_and(|entry| entry.sender.same_channel(sender))
    {
        entries.remove(agent_id);
    }
}

/// Bind the actual dispatch snapshot, not the mutable default tier or DB alias.
pub fn register_turn_model(map: &InterruptMap, agent_id: &str, model: &str) {
    if let Some(entry) = map.lock().unwrap().get_mut(agent_id) {
        entry.resolved_model = Some(model.to_string());
    }
}

/// Signal matching active snapshots atomically with their turn controls.
/// A late turn must pass the provider gate after registration; logout revokes
/// ownership before calling this, so it cannot miss a newly starting request.
pub fn signal_models(
    map: &InterruptMap,
    models: &std::collections::HashSet<String>,
    cause: InterruptCause,
) {
    let entries = map.lock().unwrap();
    for (agent_id, entry) in entries.iter() {
        if entry
            .resolved_model
            .as_ref()
            .is_some_and(|model| models.contains(model))
        {
            signal_entry(agent_id, entry, cause);
        }
    }
}

/// Lock the active turn's final-answer boundary, if it still exists.
pub async fn lock_finalization(map: &InterruptMap, agent_id: &str) -> Option<OwnedMutexGuard<()>> {
    let lock = map
        .lock()
        .unwrap()
        .get(agent_id)
        .map(|entry| entry.finalization.clone())?;
    Some(lock.lock_owned().await)
}

/// True while a live turn has a terminal stop/teardown signal.
pub fn terminal_signal_pending(map: &InterruptMap, agent_id: &str) -> bool {
    map.lock().unwrap().get(agent_id).is_some_and(|entry| {
        matches!(
            *entry.sender.borrow(),
            Some(InterruptCause::OperatorStop | InterruptCause::Terminated)
        )
    })
}

/// Guard exposing active compaction to control-plane model updates.
pub struct CompactionGuard {
    active: Arc<AtomicUsize>,
}

impl Drop for CompactionGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

pub async fn begin_compaction(map: &InterruptMap, agent_id: &str) -> Option<CompactionGuard> {
    let (boundary, active) = map
        .lock()
        .unwrap()
        .get(agent_id)
        .map(|entry| (entry.finalization.clone(), entry.compactions.clone()))?;
    let boundary = boundary.lock_owned().await;
    active.fetch_add(1, Ordering::AcqRel);
    drop(boundary);
    Some(CompactionGuard { active })
}

pub fn is_compacting(map: &InterruptMap, agent_id: &str) -> bool {
    map.lock()
        .unwrap()
        .get(agent_id)
        .is_some_and(|entry| entry.compactions.load(Ordering::Acquire) > 0)
}

/// Why an agent's turn was interrupted. Priority/model-change/operator causes
/// let the agent resume; `Terminated` is teardown. Only `PriorityMessage` is a
/// silent merge (no framing, no badge); `OperatorStop` writes one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterruptCause {
    /// A Priority message (user POST, agent priority send, or schedule fire)
    /// ends the turn silently: partial output is saved as a normal turn (no
    /// framing/badge), and the new message merges into the next turn rather
    /// than interrupting.
    PriorityMessage,
    /// Changing the selected model restarts the current batch so the next
    /// attempt rebuilds its executor context with the new provider/model.
    ModelChanged,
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
            Self::ModelChanged => "model_changed",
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
            Self::PriorityMessage | Self::ModelChanged | Self::Terminated => None,
        }
    }

    /// True when the turn ends silently (no framing, no badge) because new
    /// work merges into the next turn. Only `PriorityMessage` qualifies.
    pub fn is_silent_merge(&self) -> bool {
        matches!(self, Self::PriorityMessage)
    }

    /// True when this interrupt abandons the current attempt and re-dispatches
    /// its original inbox batch instead of consuming it.
    pub fn retries_batch(&self) -> bool {
        matches!(self, Self::ModelChanged)
    }

    /// True when an interrupted fork remains able to answer on a later turn.
    pub fn is_resumable(&self) -> bool {
        self.is_silent_merge() || self.retries_batch()
    }

    /// True for causes that must halt regardless of a later signal; `signal`
    /// uses this so a terminal cause is never downgraded to a resumable one.
    fn is_terminal(&self) -> bool {
        matches!(self, Self::OperatorStop | Self::Terminated)
    }
}

/// Signals the interrupt channel (no-op if idle/terminated, fire-and-forget).
/// Terminal causes always beat `PriorityMessage`: the watch channel keeps
/// only the latest value, so a race must not let a stop/terminate be lost.
pub fn signal(map: &InterruptMap, agent_id: &str, cause: InterruptCause) {
    let map = map.lock().unwrap();
    if let Some(entry) = map.get(agent_id) {
        signal_entry(agent_id, entry, cause);
    }
}

fn signal_entry(agent_id: &str, entry: &InterruptEntry, cause: InterruptCause) {
    let _ = entry.sender.send_if_modified(|current| {
        // Don't downgrade a terminal cause to a resumable one.
        if current.is_some_and(|c| c.is_terminal()) && !cause.is_terminal() {
            return false;
        }
        // A deferred priority must not let a superseded model commit a summary.
        if *current == Some(InterruptCause::ModelChanged) && cause.is_silent_merge() {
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

#[cfg(test)]
mod tests {
    use super::InterruptCause::*;
    use super::{begin_compaction, is_compacting, lock_finalization, signal};
    use tokio::sync::watch;

    #[test]
    fn priority_is_silent_merge_others_are_not() {
        assert!(PriorityMessage.is_silent_merge());
        assert!(!ModelChanged.is_silent_merge());
        assert!(!OperatorStop.is_silent_merge());
        assert!(!Terminated.is_silent_merge());
    }

    #[test]
    fn only_operator_stop_writes_framing() {
        assert_eq!(PriorityMessage.history_framing(), None);
        assert_eq!(ModelChanged.history_framing(), None);
        assert_eq!(Terminated.history_framing(), None);
        assert!(OperatorStop.history_framing().is_some());
    }

    #[test]
    fn model_change_cannot_downgrade_terminal_interrupts() {
        for terminal in [OperatorStop, Terminated] {
            let map: crate::InterruptMap = Default::default();
            let (tx, mut rx) = watch::channel(None);
            map.lock().unwrap().insert("agent".into(), tx.into());
            signal(&map, "agent", terminal);
            signal(&map, "agent", ModelChanged);
            assert_eq!(*rx.borrow_and_update(), Some(terminal));
        }
    }

    #[test]
    fn priority_cannot_mask_a_model_change() {
        let map: crate::InterruptMap = Default::default();
        let (tx, rx) = watch::channel(None);
        map.lock().unwrap().insert("agent".into(), tx.into());
        signal(&map, "agent", ModelChanged);
        signal(&map, "agent", PriorityMessage);
        assert_eq!(*rx.borrow(), Some(ModelChanged));
    }

    #[tokio::test]
    async fn compaction_registration_waits_at_the_finalization_boundary() {
        let map: crate::InterruptMap = Default::default();
        let (tx, _rx) = watch::channel(None);
        map.lock().unwrap().insert("agent".into(), tx.into());
        let boundary = lock_finalization(&map, "agent").await.unwrap();
        let registration = tokio::spawn({
            let map = map.clone();
            async move { begin_compaction(&map, "agent").await.unwrap() }
        });
        tokio::task::yield_now().await;
        assert!(!is_compacting(&map, "agent"));
        drop(boundary);
        let guard = registration.await.unwrap();
        assert!(is_compacting(&map, "agent"));
        drop(guard);
        assert!(!is_compacting(&map, "agent"));
    }

    #[test]
    fn silent_merge_implies_no_framing() {
        // The two must agree: a silent-merge cause never carries a framing row.
        for cause in [PriorityMessage, ModelChanged, OperatorStop, Terminated] {
            if cause.is_silent_merge() {
                assert_eq!(cause.history_framing(), None, "{cause:?}");
            }
        }
    }
}
