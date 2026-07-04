use std::collections::{HashMap, HashSet};

use crate::models::WorkstreamInfo;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct WorkstreamState {
    pub workstreams: HashMap<String, WorkstreamInfo>,
}

/// A pending `ask_user` callback from an agent that needs a user response.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingQuestion {
    pub agent_id: String,
    pub agent_title: String,
    pub callback_id: String,
    pub question: String,
    pub options: Vec<String>,
    /// Batched ask: 2+ questions as one unit (empty = single, use
    /// `question`/`options`). Non-empty renders one grouped form, one combined answer.
    pub sub_questions: Vec<crate::models::SubQuestion>,
    pub target_user: Option<String>,
    /// Server-side intent hint; `None` for plain `ask_user`. Values ending in
    /// `_credential` (e.g. `mcp_credential`) request a masked-input + lock affordance.
    pub purpose: Option<String>,
    pub created_at: f64,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct AskUserState {
    pub pending: Vec<PendingQuestion>,
    /// Callback ids deferred via "answer later" (session-scoped, no server
    /// concept). Excluded from auto-takeover until a new question arrives or
    /// the user reopens it; cleared when the question resolves or fails.
    pub deferred: HashSet<String>,
    /// Callback ids with an answer POST in flight. `QuestionsPanel` and the
    /// in-chat takeover can both mount controls for the same callback with
    /// separate listeners, so this set collapses double-submits to one send.
    pub submitting: HashSet<String>,
}

impl AskUserState {
    /// Claim a callback for submission: `true` if this caller won (it should
    /// POST), `false` if a sibling instance already claimed it. Synchronous so
    /// two listeners on one keypress can't both pass before one marks in-flight.
    pub fn claim_submit(&mut self, callback_id: &str) -> bool {
        self.submitting.insert(callback_id.to_string())
    }

    /// Release a submit claim after the send completes or fails, so a retry can resubmit.
    pub fn release_submit(&mut self, callback_id: &str) {
        self.submitting.remove(callback_id);
    }
}

/// An optimistic send: rendered as a "sent" bubble immediately, before the
/// finalized `agent_history` entry arrives. Reconciled away once that entry
/// lands, or flipped to `failed` (inline error) if the POST fails.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingSend {
    /// Process-unique id from [`PendingSendsState::push`], so `mark_failed`/
    /// `dismiss` target the exact send even when identical-text POSTs race.
    pub id: u64,
    pub agent_id: String,
    pub payload: String,
    /// Targets the priority endpoint. Priority sends render as instantly sent; a non-priority send to an executing agent queues in the inbox until the next turn, so its bubble shows a dimmed "Sending…" state.
    pub priority: bool,
    pub failed: bool,
}

/// Optimistic send feedback — sent messages not yet echoed back as history.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PendingSendsState {
    pub messages: Vec<PendingSend>,
    /// Monotonic, never reused — vec position isn't stable as bubbles reconcile.
    next_id: u64,
}

impl PendingSendsState {
    /// Record an optimistic send; returns its id so a later POST failure can target this exact bubble.
    pub fn push(&mut self, agent_id: String, payload: String, priority: bool) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.messages.push(PendingSend {
            id,
            agent_id,
            payload,
            priority,
            failed: false,
        });
        id
    }

    /// POST failed: flip this bubble to an inline error (kept visible, not a
    /// toast). Targets by id, not payload, so out-of-order concurrent
    /// identical sends can't mark the wrong bubble.
    pub fn mark_failed(&mut self, id: u64) -> bool {
        match self.messages.iter_mut().find(|s| s.id == id && !s.failed) {
            Some(s) => {
                s.failed = true;
                true
            }
            None => false,
        }
    }

    /// Drop a (typically failed) bubble by id, e.g. dismissing an inline send error.
    pub fn dismiss(&mut self, id: u64) -> bool {
        let before = self.messages.len();
        self.messages.retain(|s| s.id != id);
        self.messages.len() != before
    }

    /// Drop up to `count` oldest non-failed bubbles for this agent as their
    /// finalized rows arrive; failed bubbles are left alone (no history entry).
    pub fn reconcile(&mut self, agent_id: &str, count: usize) -> usize {
        let mut removed = 0;
        while removed < count {
            match self
                .messages
                .iter()
                .position(|s| !s.failed && s.agent_id == agent_id)
            {
                Some(idx) => {
                    self.messages.remove(idx);
                    removed += 1;
                }
                None => break,
            }
        }
        removed
    }

    /// Reconcile bubbles against the finalized user-row bodies actually present
    /// in a batch: drop each non-failed bubble whose payload matches an
    /// as-yet-unconsumed row text (oldest bubble first), consuming one row per
    /// bubble. A send still queued in the inbox has no row here yet, so its
    /// bubble is left standing instead of being cleared by a whole-batch count.
    /// Returns the number removed.
    pub fn reconcile_matching(&mut self, agent_id: &str, row_texts: &[String]) -> usize {
        let mut consumed = vec![false; row_texts.len()];
        let mut remove_ids: Vec<u64> = Vec::new();
        for send in self
            .messages
            .iter()
            .filter(|s| !s.failed && s.agent_id == agent_id)
        {
            let payload = send.payload.trim();
            if let Some(idx) = row_texts
                .iter()
                .enumerate()
                .position(|(i, t)| !consumed[i] && t.trim() == payload)
            {
                consumed[idx] = true;
                remove_ids.push(send.id);
            }
        }
        self.messages.retain(|s| !remove_ids.contains(&s.id));
        remove_ids.len()
    }

    /// Optimistic bubbles for one agent, in send order, for rendering.
    pub fn for_agent(&self, agent_id: &str) -> Vec<PendingSend> {
        self.messages
            .iter()
            .filter(|s| s.agent_id == agent_id)
            .cloned()
            .collect()
    }
}

/// A file reference from some agent's history, cached for the global Files
/// panel so it doesn't re-scan history every render.
#[derive(Debug, Clone, PartialEq)]
pub struct FileRef {
    pub filename: String,
    pub mime_type: String,
    pub agent_id: String,
    /// Timestamp (seconds since epoch), matches `HistoryEntry.created_at`.
    pub created_at: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FilesState {
    pub files: Vec<FileRef>,
}

impl FilesState {
    /// Dedups by (filename, agent_id) — content-addressed, so that pair
    /// always names one file. Keeps the earliest `created_at`.
    pub fn insert_unique(&mut self, file: FileRef) {
        if let Some(existing) = self
            .files
            .iter_mut()
            .find(|f| f.filename == file.filename && f.agent_id == file.agent_id)
        {
            if file.created_at < existing.created_at {
                existing.created_at = file.created_at;
            }
            return;
        }
        self.files.push(file);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ToastKind {
    Info,
    Success,
    Error,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Toast {
    pub id: u64,
    pub kind: ToastKind,
    pub message: String,
    pub created_at: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToastState {
    pub toasts: Vec<Toast>,
    next_id: u64,
}

impl ToastState {
    pub fn push(&mut self, kind: ToastKind, message: impl Into<String>) {
        self.next_id += 1;
        self.toasts.push(Toast {
            id: self.next_id,
            kind,
            message: message.into(),
            created_at: js_sys::Date::now(),
        });
    }

    pub fn remove(&mut self, id: u64) {
        self.toasts.retain(|t| t.id != id);
    }
}

/// Per-agent cache of integration summaries plus a detail cache populated
/// lazily on Edit-modal open. SSE invalidation bumps a counter (like
/// `HistoryStreamState.invalidations`) to trigger a refetch in the consumer.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IntegrationsState {
    pub summaries: HashMap<String, Vec<crate::models::IntegrationSummary>>,
    pub details: HashMap<String, crate::models::Integration>,
    /// Bumped on integration created/updated/deleted events; IntegrationsView
    /// watches this to re-fetch the summary list.
    pub invalidations: HashMap<String, u64>,
}

impl IntegrationsState {
    pub fn invalidate_agent(&mut self, agent_id: &str) {
        let n = self.invalidations.entry(agent_id.to_string()).or_insert(0);
        *n += 1;
    }

    pub fn put_summaries(
        &mut self,
        agent_id: String,
        list: Vec<crate::models::IntegrationSummary>,
    ) {
        self.summaries.insert(agent_id, list);
    }

    pub fn put_detail(&mut self, integration: crate::models::Integration) {
        self.details.insert(integration.id.clone(), integration);
    }

    pub fn forget(&mut self, int_id: &str) {
        self.details.remove(int_id);
        for list in self.summaries.values_mut() {
            list.retain(|s| s.id != int_id);
        }
    }
}

/// Full-screen image viewer state: `Some(url)` shows it, `None` hides it.
/// Triggered by clicking a chat-bubble image; cleared by backdrop click or Esc.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LightboxState {
    pub url: Option<String>,
}

/// GitHub App connect-panel state, from `GET /auth/github/status` + SSE
/// (`github.connected/.disconnected/.app_provisioned`). Lifecycle:
/// NotProvisioned → Provisioned → Connected; KeyError = stuck-but-provisioned.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum GithubAuthState {
    /// Before bootstrap fetch has resolved.
    #[default]
    Unknown,
    /// The instance's redirect URLs aren't configured, so neither provisioning
    /// nor install can run — the operator must set them.
    NotConfigured,
    /// URLs are configured but no App exists yet (no manifest row, no config
    /// key). Offer "Set up GitHub".
    NotProvisioned,
    /// A stored App registration exists but its private key won't decrypt with
    /// this instance's credential key — provisioned-but-unusable. Re-provision.
    KeyError,
    /// An App is provisioned (manifest or config) but not yet installed on any
    /// repositories. Offer "Install on repos".
    Provisioned {
        /// `"manifest"` | `"config"` — how the App was provisioned.
        source: Option<String>,
        /// Account the App was created under (manifest only).
        owner_login: Option<String>,
    },
    /// App installed — agents can act on the installed repos.
    Connected {
        /// Account (org/user) the App is installed on.
        account: String,
        /// Bot identity `{slug}[bot]` agents act as.
        bot_login: String,
        /// `"all"` | `"selected"` — how the user scoped the App at install time.
        repository_selection: String,
        connected_by: Option<crate::models::UserRef>,
        /// `"manifest"` | `"config"` — provenance of the resolved App. Only a
        /// `manifest` App can be "forgotten" (deprovisioned) from the UI.
        source: Option<String>,
    },
}

#[cfg(test)]
mod pending_sends_tests {
    use super::PendingSendsState;

    #[test]
    fn push_assigns_unique_ids_and_for_agent_filters() {
        let mut s = PendingSendsState::default();
        let id0 = s.push("a".into(), "hi".into(), false);
        let id1 = s.push("a".into(), "hi".into(), false);
        assert_ne!(id0, id1, "duplicate text still gets distinct ids");
        s.push("b".into(), "other".into(), false);
        let a = s.for_agent("a");
        assert_eq!(a.len(), 2);
        assert!(a.iter().all(|x| !x.failed));
        assert_eq!(s.for_agent("b").len(), 1);
        assert!(s.for_agent("c").is_empty());
    }

    #[test]
    fn push_stores_priority_flag() {
        let mut s = PendingSendsState::default();
        let p = s.push("a".into(), "urgent".into(), true);
        let n = s.push("a".into(), "normal".into(), false);
        let sends = s.for_agent("a");
        assert!(sends.iter().find(|x| x.id == p).unwrap().priority);
        assert!(!sends.iter().find(|x| x.id == n).unwrap().priority);
    }

    #[test]
    fn mark_failed_targets_the_exact_send_even_with_identical_text() {
        // Regression: identical-text sends resolving out of order must flip
        // the actually-failed bubble, not the oldest same-text one.
        let mut s = PendingSendsState::default();
        let first = s.push("a".into(), "dup".into(), false);
        let second = s.push("a".into(), "dup".into(), false);
        assert!(s.mark_failed(second));
        let b = s.for_agent("a");
        assert_eq!(b[0].id, first);
        assert!(!b[0].failed, "the in-flight send stays sent");
        assert_eq!(b[1].id, second);
        assert!(b[1].failed, "the actually-failed send shows the error");
        // Already-failed / unknown id → no-op.
        assert!(!s.mark_failed(second));
        assert!(!s.mark_failed(9999));
    }

    #[test]
    fn dismiss_removes_only_the_named_bubble() {
        let mut s = PendingSendsState::default();
        let a = s.push("x".into(), "one".into(), false);
        let b = s.push("x".into(), "two".into(), false);
        s.mark_failed(a);
        assert!(s.dismiss(a));
        let left = s.for_agent("x");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, b);
        assert!(!s.dismiss(a), "dismissing a gone id is a no-op");
    }

    #[test]
    fn reconcile_removes_oldest_unfailed_and_skips_failed() {
        // Failed bubbles survive reconciliation (never get a history entry);
        // only live ones are replaced by real rows.
        let mut s = PendingSendsState::default();
        let failed = s.push("a".into(), "failed".into(), false);
        s.mark_failed(failed);
        s.push("a".into(), "live1".into(), false);
        s.push("a".into(), "live2".into(), false);

        assert_eq!(s.reconcile("a", 1), 1);
        let b = s.for_agent("a");
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].id, failed, "failed bubble retained");
        assert!(b[0].failed);
        assert_eq!(b[1].payload, "live2", "oldest live one removed first");
    }

    #[test]
    fn reconcile_stops_when_no_more_unfailed_and_ignores_other_agents() {
        let mut s = PendingSendsState::default();
        s.push("a".into(), "a-live".into(), false);
        let af = s.push("a".into(), "a-failed".into(), false);
        s.mark_failed(af);
        s.push("b".into(), "b-live".into(), false);

        // Requesting more than available caps at what exists; other agents untouched.
        assert_eq!(s.reconcile("a", 5), 1);
        assert_eq!(s.for_agent("a").len(), 1);
        assert!(s.for_agent("a")[0].failed);
        assert_eq!(s.for_agent("b").len(), 1, "other agent's queue untouched");
    }

    #[test]
    fn reconcile_zero_is_a_noop() {
        let mut s = PendingSendsState::default();
        s.push("a".into(), "x".into(), false);
        assert_eq!(s.reconcile("a", 0), 0);
        assert_eq!(s.for_agent("a").len(), 1);
    }

    #[test]
    fn mark_failed_after_reconcile_still_targets_surviving_send() {
        let mut s = PendingSendsState::default();
        let one = s.push("a".into(), "one".into(), false);
        let two = s.push("a".into(), "two".into(), false);
        // `one`'s history row arrives → reconcile drops the oldest live (one).
        assert_eq!(s.reconcile("a", 1), 1);
        assert!(s.mark_failed(two));
        assert!(!s.mark_failed(one), "reconciled-away send can't be flipped");
        let b = s.for_agent("a");
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].id, two);
        assert!(b[0].failed);
    }

    #[test]
    fn reconcile_matching_keeps_bubbles_with_no_matching_row() {
        // Re-open mid-turn: batch holds a prior user row but NOT the still-queued
        // send's row. Matching by body text leaves the queued bubble standing.
        let mut s = PendingSendsState::default();
        s.push("a".into(), "queued message".into(), false);
        let rows = vec!["earlier message".to_string()];
        assert_eq!(s.reconcile_matching("a", &rows), 0);
        assert_eq!(s.for_agent("a").len(), 1);
    }

    #[test]
    fn reconcile_matching_drops_only_bubbles_whose_row_landed() {
        let mut s = PendingSendsState::default();
        s.push("a".into(), "delivered".into(), true);
        s.push("a".into(), "queued".into(), false);
        // Only "delivered" has a finalized row in the batch.
        let rows = vec!["delivered".to_string(), "unrelated".to_string()];
        assert_eq!(s.reconcile_matching("a", &rows), 1);
        let left = s.for_agent("a");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].payload, "queued", "queued bubble survives");
    }

    #[test]
    fn reconcile_matching_consumes_one_row_per_bubble_for_duplicates() {
        // Two identical payloads but only one matching row → drop exactly one.
        let mut s = PendingSendsState::default();
        s.push("a".into(), "dup".into(), false);
        let second = s.push("a".into(), "dup".into(), false);
        let rows = vec!["dup".to_string()];
        assert_eq!(s.reconcile_matching("a", &rows), 1);
        let left = s.for_agent("a");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, second, "oldest matching bubble removed first");
    }

    #[test]
    fn reconcile_matching_skips_failed_and_other_agents() {
        let mut s = PendingSendsState::default();
        let failed = s.push("a".into(), "boom".into(), false);
        s.mark_failed(failed);
        s.push("b".into(), "boom".into(), false);
        // A row matching a failed bubble's text must not clear it, nor touch other agents.
        let rows = vec!["boom".to_string()];
        assert_eq!(s.reconcile_matching("a", &rows), 0);
        assert!(s.for_agent("a")[0].failed);
        assert_eq!(s.for_agent("b").len(), 1);
    }
}
