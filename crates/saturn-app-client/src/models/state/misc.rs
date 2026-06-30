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
    /// Batched ask: 2+ questions answered as one unit. Empty for a
    /// single-question ask (use `question`/`options`). When non-empty the panel
    /// renders one grouped form and submits a single combined answer.
    pub sub_questions: Vec<crate::models::SubQuestion>,
    pub target_user: Option<String>,
    /// Server-side intent hint. `None` for plain `ask_user`. Non-null values
    /// ending in `_credential` (e.g. `integration_credential`, `mcp_credential`,
    /// `watcher_credential`) request a masked-input + lock affordance.
    pub purpose: Option<String>,
    pub created_at: f64,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct AskUserState {
    pub pending: Vec<PendingQuestion>,
    /// Callback ids the user pushed to "answer later" in the in-chat takeover.
    /// Session-scoped (no server concept): a deferred question stays out of the
    /// auto-takeover until a new question arrives or the user reopens it via the
    /// pending banner. Cleared when the question resolves or fails.
    pub deferred: HashSet<String>,
    /// Callback ids with an answer POST currently in flight. The toolbar
    /// `QuestionsPanel` and the in-chat composer takeover can both mount answer
    /// controls for the SAME callback, each with its own `sending` flag and its
    /// own window keydown listener — so a single Enter can fire two submit
    /// paths. This shared set collapses them to one network send. Cleared when
    /// the send completes or fails.
    pub submitting: HashSet<String>,
}

impl AskUserState {
    /// Claim a callback for submission. Returns `true` if THIS caller won the
    /// claim (it should POST); `false` if a sibling answer-control instance is
    /// already submitting this callback (the caller must no-op). Synchronous so
    /// two listeners firing on one keypress can't both pass before either marks
    /// the callback in flight.
    pub fn claim_submit(&mut self, callback_id: &str) -> bool {
        self.submitting.insert(callback_id.to_string())
    }

    /// Release a callback's submit claim once its send completes or fails, so a
    /// retry after an error can submit again.
    pub fn release_submit(&mut self, callback_id: &str) {
        self.submitting.remove(callback_id);
    }
}

/// One optimistic send — a message the user has sent but whose finalized
/// `agent_history` entry hasn't arrived yet. Rendered immediately as a normal
/// "sent" bubble (no "Sending…" wait — the bubble is already on screen the
/// instant the user hits send; the only thing that used to lag was the label,
/// which is gone). Reconciled away when the real history entry lands, or
/// flipped to `failed` (inline error) if the POST errors so the user is never
/// silently dropped.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingSend {
    /// Process-unique id assigned by [`PendingSendsState::push`]. Ties a send
    /// to its bubble so `mark_failed`/`dismiss` hit the exact one even when two
    /// sends carry identical text and their POSTs resolve out of order.
    pub id: u64,
    pub agent_id: String,
    pub payload: String,
    pub failed: bool,
}

/// Optimistic send feedback — sent messages not yet echoed back as history.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PendingSendsState {
    pub messages: Vec<PendingSend>,
    /// Monotonic id source. Never reused within a session (vec position is not
    /// stable as bubbles reconcile away, so it can't identify a send).
    next_id: u64,
}

impl PendingSendsState {
    /// Record an optimistic send. Renders as a sent bubble straight away.
    /// Returns the send's id so the caller can target it on POST failure.
    pub fn push(&mut self, agent_id: String, payload: String) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.messages.push(PendingSend {
            id,
            agent_id,
            payload,
            failed: false,
        });
        id
    }

    /// POST failed: flip this exact send's bubble to an inline error instead of
    /// removing it (so the failure stays visible inline, not just a transient
    /// toast). Targets by id — not payload — so concurrent identical sends that
    /// resolve out of order can't mark the wrong bubble. Returns whether the
    /// bubble was found and flipped.
    pub fn mark_failed(&mut self, id: u64) -> bool {
        match self.messages.iter_mut().find(|s| s.id == id && !s.failed) {
            Some(s) => {
                s.failed = true;
                true
            }
            None => false,
        }
    }

    /// Drop a (typically failed) bubble by id — the user dismissing an inline
    /// send error. Returns whether one was removed.
    pub fn dismiss(&mut self, id: u64) -> bool {
        let before = self.messages.len();
        self.messages.retain(|s| s.id != id);
        self.messages.len() != before
    }

    /// Reconcile arrived user-history entries: drop up to `count` of the oldest
    /// non-failed optimistic bubbles for this agent (the finalized rows now
    /// render in their place). Failed bubbles are left alone — they never get a
    /// history entry. Returns how many were removed.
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

    /// Optimistic bubbles for one agent, in send order, for rendering.
    pub fn for_agent(&self, agent_id: &str) -> Vec<PendingSend> {
        self.messages
            .iter()
            .filter(|s| s.agent_id == agent_id)
            .cloned()
            .collect()
    }
}

/// A file reference observed in some agent's history. Used by the global
/// Files panel to aggregate attachments across agents without re-scanning
/// history every render.
#[derive(Debug, Clone, PartialEq)]
pub struct FileRef {
    pub filename: String,
    pub mime_type: String,
    pub agent_id: String,
    /// History entry timestamp (seconds since epoch, matches `HistoryEntry.created_at`).
    pub created_at: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FilesState {
    pub files: Vec<FileRef>,
}

impl FilesState {
    /// Insert a file reference if it's not already present. Dedup key is
    /// (filename, agent_id) — filenames are content-addressed SHA prefixes
    /// (`docs/api/http.md`), so the same `(filename, agent_id)` is always the
    /// same physical file. If an existing entry has a later `created_at`
    /// (e.g. the user upload was scanned after a `read_upload` tool response),
    /// keep the smallest one so the panel reflects the original share time.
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
/// lazily when the user opens an Edit modal. SSE-driven invalidation works
/// like `HistoryStreamState.invalidations`: bumping a counter triggers a
/// refetch in the consuming component.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IntegrationsState {
    pub summaries: HashMap<String, Vec<crate::models::IntegrationSummary>>,
    pub details: HashMap<String, crate::models::Integration>,
    /// Bumped on `integration.created/.updated/.deleted` events for the agent.
    /// IntegrationsView watches this and re-fetches the summary list.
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

/// Full-screen image viewer state. `Some(url)` shows the lightbox; `None` hides
/// it. Triggered by clicking a chat-bubble image; cleared by backdrop click or
/// Esc.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LightboxState {
    pub url: Option<String>,
}

/// GitHub App connection state — the connect-panel state machine. Sourced from
/// Saturn via `GET /auth/github/status` and updated live through
/// `github.connected` / `github.disconnected` / `github.app_provisioned` SSE
/// events. Lifecycle: `NotProvisioned` → (set up) → `Provisioned` → (install) →
/// `Connected`, with `KeyError` as a stuck-but-provisioned branch.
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
        let id0 = s.push("a".into(), "hi".into());
        let id1 = s.push("a".into(), "hi".into());
        assert_ne!(id0, id1, "duplicate text still gets distinct ids");
        s.push("b".into(), "other".into());
        let a = s.for_agent("a");
        assert_eq!(a.len(), 2);
        assert!(a.iter().all(|x| !x.failed));
        assert_eq!(s.for_agent("b").len(), 1);
        assert!(s.for_agent("c").is_empty());
    }

    #[test]
    fn mark_failed_targets_the_exact_send_even_with_identical_text() {
        // The regression this guards: two identical sends whose POSTs resolve
        // out of order must flip the bubble whose POST actually failed, not the
        // oldest same-text one.
        let mut s = PendingSendsState::default();
        let first = s.push("a".into(), "dup".into());
        let second = s.push("a".into(), "dup".into());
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
        let a = s.push("x".into(), "one".into());
        let b = s.push("x".into(), "two".into());
        s.mark_failed(a);
        assert!(s.dismiss(a));
        let left = s.for_agent("x");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, b);
        assert!(!s.dismiss(a), "dismissing a gone id is a no-op");
    }

    #[test]
    fn reconcile_removes_oldest_unfailed_and_skips_failed() {
        // A failed bubble must survive reconciliation (it never gets a history
        // entry); only the live optimistic ones are replaced by real rows.
        let mut s = PendingSendsState::default();
        let failed = s.push("a".into(), "failed".into());
        s.mark_failed(failed);
        s.push("a".into(), "live1".into());
        s.push("a".into(), "live2".into());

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
        s.push("a".into(), "a-live".into());
        let af = s.push("a".into(), "a-failed".into());
        s.mark_failed(af);
        s.push("b".into(), "b-live".into());

        // Asked to remove 5 for agent a, but only 1 non-failed exists there;
        // agent b is untouched.
        assert_eq!(s.reconcile("a", 5), 1);
        assert_eq!(s.for_agent("a").len(), 1);
        assert!(s.for_agent("a")[0].failed);
        assert_eq!(s.for_agent("b").len(), 1, "other agent's queue untouched");
    }

    #[test]
    fn reconcile_zero_is_a_noop() {
        let mut s = PendingSendsState::default();
        s.push("a".into(), "x".into());
        assert_eq!(s.reconcile("a", 0), 0);
        assert_eq!(s.for_agent("a").len(), 1);
    }

    #[test]
    fn mark_failed_after_reconcile_still_targets_surviving_send() {
        let mut s = PendingSendsState::default();
        let one = s.push("a".into(), "one".into());
        let two = s.push("a".into(), "two".into());
        // `one`'s history row arrives → reconcile drops the oldest live (one).
        assert_eq!(s.reconcile("a", 1), 1);
        // `two`'s POST now errors → only `two` remains to flip.
        assert!(s.mark_failed(two));
        assert!(!s.mark_failed(one), "reconciled-away send can't be flipped");
        let b = s.for_agent("a");
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].id, two);
        assert!(b[0].failed);
    }
}
