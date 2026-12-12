use std::collections::{HashMap, HashSet};

use crate::models::WorkstreamInfo;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct WorkstreamState {
    pub workstreams: HashMap<String, WorkstreamInfo>,
}

impl WorkstreamState {
    /// One agent left the workstream; the last member dissolves the entry.
    pub fn decrement(&mut self, ws_id: &str) {
        if let Some(info) = self.workstreams.get_mut(ws_id) {
            info.agent_count = info.agent_count.saturating_sub(1);
            if info.agent_count == 0 {
                self.workstreams.remove(ws_id);
            }
        }
    }
}

#[cfg(test)]
mod workstream_state_tests {
    use super::*;

    fn state(count: u32) -> WorkstreamState {
        let mut s = WorkstreamState::default();
        s.workstreams.insert(
            "ws".into(),
            WorkstreamInfo {
                id: "ws".into(),
                agent_count: count,
                color: "#fff".into(),
            },
        );
        s
    }

    #[test]
    fn decrement_counts_down_and_dissolves_at_zero() {
        let mut s = state(2);
        s.decrement("ws");
        assert_eq!(s.workstreams["ws"].agent_count, 1);
        s.decrement("ws");
        assert!(!s.workstreams.contains_key("ws"));
    }

    #[test]
    fn decrement_tolerates_missing_and_zero_count_entries() {
        let mut s = state(0);
        s.decrement("ws");
        assert!(!s.workstreams.contains_key("ws"));
        s.decrement("ghost");
    }
}

pub const TOOL_APPROVAL_PURPOSE: &str = "tool_approval";

/// A pending request from an agent that needs a user response.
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

impl PendingQuestion {
    pub fn is_tool_approval(&self) -> bool {
        self.purpose.as_deref() == Some(TOOL_APPROVAL_PURPOSE)
    }

    pub fn is_for_user(&self, user_id: &str) -> bool {
        match self.target_user.as_deref() {
            Some(target) => target == user_id,
            None => !self.is_tool_approval(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct AskUserState {
    pub pending: Vec<PendingQuestion>,
    /// Browser-local callback IDs, scoped to this canvas and user.
    pub deferred: HashSet<String>,
    /// Callback ids with an answer POST in flight. `QuestionsPanel` and the
    /// in-chat takeover can both mount controls for the same callback with
    /// separate listeners, so this set collapses double-submits to one send.
    pub submitting: HashSet<String>,
    /// Settled callbacks cannot be resurrected by an older REST response.
    settled: HashSet<String>,
    session_user_id: Option<String>,
    session_revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingQuestionsRefresh {
    callback_ids: HashSet<String>,
    session_revision: u64,
}

fn deferred_key(user: &str) -> String {
    saturn_app_client::canvas::scoped_key(&format!("saturn_deferred_v1:{user}")).into_owned()
}

impl AskUserState {
    pub fn set_deferred(&mut self, id: &str, deferred: bool) {
        let changed = if deferred {
            self.deferred.insert(id.to_owned())
        } else {
            self.deferred.remove(id)
        };
        if changed {
            self.save_deferred();
        }
    }

    fn save_deferred(&self) {
        if let Some(user) = &self.session_user_id {
            crate::helpers::storage::set_json(&deferred_key(user), &self.deferred);
        }
    }

    /// Clear user-scoped state whenever the authenticated identity changes.
    pub fn sync_user(&mut self, my_id: Option<&str>) -> bool {
        self.sync_user_with(my_id, |key| {
            crate::helpers::storage::get_json(key).unwrap_or_default()
        })
    }

    fn sync_user_with(
        &mut self,
        my_id: Option<&str>,
        load: impl FnOnce(&str) -> HashSet<String>,
    ) -> bool {
        if self.session_user_id.as_deref() == my_id {
            return false;
        }
        self.pending.clear();
        self.deferred = my_id
            .map(|user| load(&deferred_key(user)))
            .unwrap_or_default();
        self.submitting.clear();
        self.settled.clear();
        self.session_user_id = my_id.map(str::to_string);
        self.session_revision = self.session_revision.wrapping_add(1);
        true
    }

    pub fn questions_for_user(&self, my_id: Option<&str>) -> Vec<PendingQuestion> {
        let Some(my_id) = my_id else {
            return Vec::new();
        };
        self.pending
            .iter()
            .filter(|question| question.is_for_user(my_id))
            .cloned()
            .collect()
    }

    /// Capture the callbacks a REST refresh is authoritative for.
    pub fn begin_refresh(&mut self, my_id: Option<&str>) -> PendingQuestionsRefresh {
        self.sync_user(my_id);
        PendingQuestionsRefresh {
            callback_ids: self.pending.iter().map(|q| q.callback_id.clone()).collect(),
            session_revision: self.session_revision,
        }
    }

    /// Add or update one live question if this user can answer it.
    pub fn upsert_for_user(&mut self, question: PendingQuestion, my_id: Option<&str>) -> bool {
        self.sync_user(my_id);
        let Some(my_id) = my_id else {
            return false;
        };
        if !question.is_for_user(my_id) {
            return false;
        }
        self.upsert(question)
    }

    /// Reconcile a user-scoped REST result without dropping newer SSE asks.
    pub fn reconcile_refresh(
        &mut self,
        refresh: PendingQuestionsRefresh,
        questions: Vec<PendingQuestion>,
        my_id: Option<&str>,
    ) {
        if refresh.session_revision != self.session_revision
            || self.session_user_id.as_deref() != my_id
            || my_id.is_none()
        {
            return;
        }
        let questions: Vec<PendingQuestion> = questions
            .into_iter()
            .filter(|question| my_id.is_some_and(|user| question.is_for_user(user)))
            .collect();
        let fetched_ids: HashSet<String> =
            questions.iter().map(|q| q.callback_id.clone()).collect();
        for callback_id in refresh.callback_ids.difference(&fetched_ids) {
            self.remove_pending(callback_id);
        }
        for question in questions {
            self.upsert(question);
        }
        // Only a successful refresh can prune callbacks resolved while offline.
        let before = self.deferred.len();
        self.deferred
            .retain(|id| self.pending.iter().any(|q| q.callback_id == *id));
        if self.deferred.len() != before {
            self.save_deferred();
        }
    }

    /// Remove and tombstone a settled callback so stale refreshes cannot revive it.
    pub fn remove_pending(&mut self, callback_id: &str) {
        self.pending.retain(|q| q.callback_id != callback_id);
        self.set_deferred(callback_id, false);
        self.submitting.remove(callback_id);
        self.settled.insert(callback_id.to_string());
    }

    fn upsert(&mut self, question: PendingQuestion) -> bool {
        if self.settled.contains(&question.callback_id) {
            return false;
        }
        if let Some(existing) = self
            .pending
            .iter_mut()
            .find(|q| q.callback_id == question.callback_id)
        {
            *existing = question;
            return false;
        }
        self.pending.push(question);
        true
    }

    /// Claim a callback for submission: `true` if this caller won (it should
    /// POST), `false` if a sibling instance already claimed it. Synchronous so
    /// two listeners on one keypress can't both pass before one marks in-flight.
    pub fn claim_submit(&mut self, callback_id: &str) -> bool {
        !self
            .pending
            .iter()
            .any(|question| question.callback_id == callback_id && question.is_tool_approval())
            && self.submitting.insert(callback_id.to_string())
    }

    fn tool_approval(&self, callback_id: &str, user_id: &str) -> Option<&PendingQuestion> {
        if self.session_user_id.as_deref() != Some(user_id) {
            return None;
        }
        self.pending.iter().find(|question| {
            question.callback_id == callback_id
                && question.is_tool_approval()
                && question.is_for_user(user_id)
        })
    }

    pub fn claim_tool_approval(
        &mut self,
        callback_id: &str,
        user_id: &str,
    ) -> Option<(String, u64)> {
        let agent_id = self.tool_approval(callback_id, user_id)?.agent_id.clone();
        self.submitting
            .insert(callback_id.to_string())
            .then_some((agent_id, self.session_revision))
    }

    pub fn tool_approval_is_current(
        &self,
        callback_id: &str,
        user_id: &str,
        revision: u64,
    ) -> bool {
        revision == self.session_revision
            && self.submitting.contains(callback_id)
            && self.tool_approval(callback_id, user_id).is_some()
    }

    /// Release a submit claim after the send completes or fails, so a retry can resubmit.
    pub fn release_submit(&mut self, callback_id: &str) {
        self.submitting.remove(callback_id);
    }
}

#[cfg(test)]
mod ask_user_state_tests {
    use super::*;

    fn question(callback_id: &str, target_user: Option<&str>) -> PendingQuestion {
        PendingQuestion {
            agent_id: "agent-1".into(),
            agent_title: "Atlas".into(),
            callback_id: callback_id.into(),
            question: "Which color?".into(),
            options: vec!["Gold".into(), "Blue".into()],
            sub_questions: vec![],
            target_user: target_user.map(str::to_string),
            purpose: None,
            created_at: 1.0,
        }
    }

    #[test]
    fn minimized_questions_survive_reopen_without_hiding_new_asks() {
        let mut state = AskUserState::default();
        let user = Some("alice");
        state.sync_user_with(user, |key| {
            assert_ne!(key, deferred_key("bob"));
            HashSet::from(["old".into(), "resolved".into()])
        });
        let refresh = state.begin_refresh(user);
        state.upsert_for_user(question("live", None), user);
        state.reconcile_refresh(refresh, vec![question("old", None)], user);
        assert_eq!(state.deferred, HashSet::from(["old".into()]));
        state.set_deferred("old", false);
        state.sync_user_with(user, |_| panic!("must not reload on chat switch"));
        assert!(state.deferred.is_empty());
        state.set_deferred("live", true);
        state.remove_pending("live");
        assert!(state.deferred.is_empty());
    }

    #[test]
    fn approval_is_targeted_decision_only_and_settles_without_resurrection() {
        let approval = |target_user| PendingQuestion {
            purpose: Some(TOOL_APPROVAL_PURPOSE.into()),
            options: vec![],
            ..question("approval", target_user)
        };
        let mut state = AskUserState::default();
        assert!(!state.upsert_for_user(approval(None), Some("alice")));
        assert!(!state.upsert_for_user(approval(Some("alice")), Some("alice")));
        assert!(state.upsert_for_user(approval(Some("alice")), Some("alice")));
        let refresh = state.begin_refresh(Some("alice"));
        state.reconcile_refresh(refresh, vec![approval(Some("alice"))], Some("alice"));
        assert_eq!(state.questions_for_user(Some("alice")).len(), 1);
        assert!(!state.claim_submit("approval"));
        assert!(state.claim_tool_approval("approval", "alice").is_none());
        let (agent, revision) = state.claim_tool_approval("approval", "alice").unwrap();
        assert_eq!(agent, "agent-1");
        assert!(state.claim_tool_approval("approval", "alice").is_none());
        assert!(state.tool_approval_is_current("approval", "alice", revision));

        let stale = state.begin_refresh(Some("alice"));
        state.remove_pending("approval");
        state.reconcile_refresh(stale, vec![approval(Some("alice"))], Some("alice"));
        assert!(!state.tool_approval_is_current("approval", "alice", revision));
        assert!(state.questions_for_user(Some("alice")).is_empty());
    }

    #[test]
    fn live_asks_route_only_to_the_target_user_and_deduplicate() {
        let mut state = AskUserState::default();
        assert!(!state.upsert_for_user(question("foreign", Some("alice")), Some("alice")));
        assert!(state.pending.is_empty());

        assert!(state.upsert_for_user(question("mine", Some("alice")), Some("alice")));
        assert!(!state.upsert_for_user(question("mine", Some("alice")), Some("alice")));
        assert!(state.upsert_for_user(question("open", None), Some("alice")));
        assert_eq!(
            state
                .pending
                .iter()
                .map(|q| q.callback_id.as_str())
                .collect::<Vec<_>>(),
            ["mine", "open"]
        );
    }

    #[test]
    fn refresh_composes_with_live_events_without_hiding_or_duplicating_asks() {
        let mut state = AskUserState::default();
        state.upsert_for_user(question("existing", None), Some("alice"));
        let refresh = state.begin_refresh(Some("alice"));

        state.upsert_for_user(question("arrived-live", Some("alice")), Some("alice"));
        state.reconcile_refresh(
            refresh,
            vec![
                question("existing", None),
                question("from-rest", Some("alice")),
                question("foreign-rest", Some("alice")),
            ],
            Some("alice"),
        );

        assert_eq!(state.pending.len(), 3);
        assert_eq!(
            state
                .pending
                .iter()
                .filter(|q| q.callback_id == "existing")
                .count(),
            1
        );
        assert!(state
            .pending
            .iter()
            .any(|q| q.callback_id == "arrived-live"));
        assert!(state.pending.iter().any(|q| q.callback_id == "from-rest"));
    }

    #[test]
    fn refresh_removes_closed_asks_and_stale_results_cannot_revive_them() {
        let mut state = AskUserState::default();
        state.upsert_for_user(question("closed-offline", None), Some("alice"));
        let refresh = state.begin_refresh(Some("alice"));
        state.reconcile_refresh(refresh, vec![], Some("alice"));
        assert!(state.pending.is_empty());

        let stale_refresh = state.begin_refresh(Some("alice"));
        state.remove_pending("settled-during-request");
        state.reconcile_refresh(
            stale_refresh,
            vec![
                question("closed-offline", None),
                question("settled-during-request", None),
            ],
            Some("alice"),
        );
        assert!(state.pending.is_empty());
    }

    #[test]
    fn identity_switch_clears_old_asks_and_rejects_old_refresh_results() {
        let mut state = AskUserState::default();
        state.upsert_for_user(question("alice-secret", Some("alice")), Some("alice"));
        let alice_refresh = state.begin_refresh(Some("alice"));

        assert!(state.sync_user(None));
        assert!(state.pending.is_empty());
        assert!(state.sync_user(Some("alice")));
        state.reconcile_refresh(
            alice_refresh,
            vec![question("alice-from-rest", Some("alice"))],
            Some("alice"),
        );
        assert!(state.pending.is_empty());

        let alice_refresh = state.begin_refresh(Some("alice"));
        state.reconcile_refresh(
            alice_refresh,
            vec![question("alice-from-rest", Some("alice"))],
            Some("alice"),
        );
        assert_eq!(state.pending[0].callback_id, "alice-from-rest");
    }

    #[test]
    fn stale_refresh_cannot_return_after_logout_and_same_user_login() {
        let mut state = AskUserState::default();
        let old_refresh = state.begin_refresh(Some("alice"));
        state.sync_user(None);
        state.sync_user(Some("alice"));

        state.reconcile_refresh(
            old_refresh,
            vec![question("already-closed", Some("alice"))],
            Some("alice"),
        );
        assert!(state.pending.is_empty());
    }
}

/// An optimistic send: rendered as a "sent" bubble immediately, before the
/// finalized `agent_history` entry arrives. Reconciled away once that entry
/// lands, or flipped to `failed` (inline error) if the POST fails.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingSend {
    /// Distinguishes identical-text POSTs so `mark_failed`/`dismiss` hit the right one.
    pub id: u64,
    pub agent_id: String,
    pub payload: String,
    pub priority: bool,
    pub failed: bool,
    /// Standard send to a then-executing agent: renders dimmed "Sending…"
    /// until the agent picks it up. Fixed at push time.
    pub queued: bool,
    /// Ordered to match `[attachment:N]` markers (N = idx+1).
    pub attachments: Vec<PendingAttachment>,
}

/// Display metadata for one uploaded attachment of a pending send. `filename`
/// is the server-side stored name (upload-path basename) — the same label and
/// `/files/` URL the finalized history placeholder resolves to.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingAttachment {
    pub filename: String,
    pub mime: String,
}

/// Optimistic send feedback — sent messages not yet echoed back as history.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PendingSendsState {
    pub messages: Vec<PendingSend>,
    /// Monotonic, never reused — vec position isn't stable as bubbles reconcile.
    next_id: u64,
}

impl PendingSendsState {
    /// Record an optimistic send; returns its id so a later POST failure can
    /// target this exact bubble. `agent_executing` is the target's status at
    /// send time: only a standard send to an executing agent is queued —
    /// priority sends interrupt and idle-target sends dispatch immediately.
    pub fn push(
        &mut self,
        agent_id: String,
        payload: String,
        priority: bool,
        agent_executing: bool,
    ) -> u64 {
        self.push_with_attachments(agent_id, payload, priority, agent_executing, Vec::new())
    }

    /// [`Self::push`] carrying attachment display metadata for the bubble.
    pub fn push_with_attachments(
        &mut self,
        agent_id: String,
        payload: String,
        priority: bool,
        agent_executing: bool,
        attachments: Vec<PendingAttachment>,
    ) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.messages.push(PendingSend {
            id,
            agent_id,
            payload,
            priority,
            failed: false,
            queued: !priority && agent_executing,
            attachments,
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

    /// Exact text matches consume first; leftover rows fall back to releasing
    /// the oldest unmatched bubble, since the server reframes some payloads
    /// (ask_user Q/A framing, credential redaction, marker splitting) so they
    /// never text-match. Returns the number removed.
    pub fn reconcile_fresh(&mut self, agent_id: &str, row_texts: &[String]) -> usize {
        self.reconcile_inner(agent_id, row_texts, &[])
    }

    /// Card-(re)open reconcile: `stale_texts` (REST batch) are match-only;
    /// `fresh_texts` (SSE rows drained while closed) also fall back like
    /// [`Self::reconcile_fresh`]. Returns the number removed.
    pub fn reconcile_initial(
        &mut self,
        agent_id: &str,
        fresh_texts: &[String],
        stale_texts: &[String],
    ) -> usize {
        self.reconcile_inner(agent_id, fresh_texts, stale_texts)
    }

    fn reconcile_inner(
        &mut self,
        agent_id: &str,
        fresh_texts: &[String],
        stale_texts: &[String],
    ) -> usize {
        // Fresh-before-stale order: an exact match consumes the fresh copy
        // over a stale duplicate, so it never reaches the fallback.
        let texts: Vec<&String> = fresh_texts.iter().chain(stale_texts.iter()).collect();
        let mut consumed = vec![false; texts.len()];
        let mut remove_ids: Vec<u64> = Vec::new();
        // Delivered before queued: a queued send's row only lands at its own turn.
        for queued_pass in [false, true] {
            for send in self
                .messages
                .iter()
                .filter(|s| !s.failed && s.agent_id == agent_id && s.queued == queued_pass)
            {
                let payload = send.payload.trim();
                if let Some(idx) = texts
                    .iter()
                    .enumerate()
                    .position(|(i, t)| !consumed[i] && t.trim() == payload)
                {
                    consumed[idx] = true;
                    remove_ids.push(send.id);
                }
            }
        }
        // A failed bubble's row can still land server-side; absorb its text so
        // it can't fallback-release another bubble. The bubble itself stays —
        // Dismiss is its only exit.
        for send in self
            .messages
            .iter()
            .filter(|s| s.failed && s.agent_id == agent_id)
        {
            let payload = send.payload.trim();
            if let Some(idx) = texts[..fresh_texts.len()]
                .iter()
                .enumerate()
                .position(|(i, t)| !consumed[i] && t.trim() == payload)
            {
                consumed[idx] = true;
            }
        }
        // Only leftover FRESH rows release unmatched bubbles; stale leftovers
        // are old history and must not clear a still-queued bubble.
        let mut leftover = consumed[..fresh_texts.len()]
            .iter()
            .filter(|c| !**c)
            .count();
        for queued_pass in [false, true] {
            while leftover > 0 {
                let next = self.messages.iter().find(|s| {
                    !s.failed
                        && s.agent_id == agent_id
                        && s.queued == queued_pass
                        && !remove_ids.contains(&s.id)
                });
                match next {
                    Some(s) => {
                        remove_ids.push(s.id);
                        leftover -= 1;
                    }
                    None => break,
                }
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
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToastState {
    pub toasts: Vec<Toast>,
    next_id: u64,
    exiting: HashSet<u64>,
    dialog_hosts: Vec<String>,
}

/// The one notification path: every notice is pushed here, rendered by the
/// shared top-right stack, and expires on its own per-id deadline.
impl ToastState {
    pub fn push(&mut self, kind: ToastKind, message: impl Into<String>) {
        self.push_with_id(kind, message);
    }

    /// Adds a notice and returns its id. An identical visible notice is
    /// replaced (fresh id, fresh deadline) rather than stacked; the replaced
    /// id's pending deadlines then find nothing to act on.
    pub fn push_with_id(&mut self, kind: ToastKind, message: impl Into<String>) -> u64 {
        let message = message.into();
        let duplicates: Vec<u64> = self
            .toasts
            .iter()
            .filter(|toast| toast.kind == kind && toast.message == message)
            .map(|toast| toast.id)
            .collect();
        for id in duplicates {
            self.remove(id);
        }
        self.next_id += 1;
        self.toasts.push(Toast {
            id: self.next_id,
            kind,
            message,
        });
        self.next_id
    }

    pub fn remove(&mut self, id: u64) {
        self.toasts.retain(|t| t.id != id);
        self.exiting.remove(&id);
    }

    pub fn begin_exit(&mut self, id: u64) -> bool {
        self.toasts.iter().any(|toast| toast.id == id) && self.exiting.insert(id)
    }

    pub fn is_exiting(&self, id: u64) -> bool {
        self.exiting.contains(&id)
    }

    pub fn open_dialog_host(&mut self, token: String) {
        if !self.dialog_hosts.contains(&token) {
            self.dialog_hosts.push(token);
        }
    }

    pub fn close_dialog_host(&mut self, token: &str) {
        self.dialog_hosts.retain(|host| host != token);
    }

    pub fn active_dialog_host(&self) -> Option<&str> {
        self.dialog_hosts.last().map(String::as_str)
    }
}

#[cfg(test)]
mod toast_state_tests {
    use super::*;

    #[test]
    fn dialog_hosts_keep_mount_order_and_remove_only_their_own_token() {
        let mut state = ToastState::default();
        state.open_dialog_host("settings".into());
        state.open_dialog_host("nested".into());
        state.open_dialog_host("settings".into());
        assert_eq!(state.active_dialog_host(), Some("nested"));
        state.close_dialog_host("stale");
        assert_eq!(state.active_dialog_host(), Some("nested"));
        state.close_dialog_host("settings");
        assert_eq!(state.active_dialog_host(), Some("nested"));
        state.close_dialog_host("nested");
        assert_eq!(state.active_dialog_host(), None);
    }

    #[test]
    fn closing_the_top_host_falls_back_without_changing_notice_identity() {
        let mut state = ToastState::default();
        state.toasts.push(Toast {
            id: 1,
            kind: ToastKind::Success,
            message: "retained".into(),
        });
        let original = state.toasts.clone();
        state.open_dialog_host("settings".into());
        state.open_dialog_host("nested".into());
        state.close_dialog_host("nested");
        assert_eq!(state.active_dialog_host(), Some("settings"));
        state.close_dialog_host("settings");
        assert_eq!(state.active_dialog_host(), None);
        assert_eq!(state.toasts, original);
    }

    #[test]
    fn exiting_and_removal_are_per_notice_and_survive_host_transfers() {
        let mut state = ToastState::default();
        for id in [1, 2] {
            state.toasts.push(Toast {
                id,
                kind: ToastKind::Info,
                message: id.to_string(),
            });
        }
        assert!(state.begin_exit(1));
        assert!(!state.begin_exit(1));
        assert!(!state.is_exiting(2));
        state.open_dialog_host("settings".into());
        state.close_dialog_host("settings");
        assert!(state.is_exiting(1));
        state.remove(1);
        assert_eq!(
            state
                .toasts
                .iter()
                .map(|toast| toast.id)
                .collect::<Vec<_>>(),
            [2]
        );
        assert!(!state.is_exiting(1));
        assert!(
            !state.begin_exit(1),
            "an expired callback cannot resurrect a removed notice"
        );
    }

    #[test]
    fn repeated_notice_replaces_its_copy_and_stale_deadlines_cannot_touch_it() {
        let mut state = ToastState::default();
        let first = state.push_with_id(ToastKind::Info, "Queue cleared.");
        let other = state.push_with_id(ToastKind::Error, "Queue cleared.");
        assert!(state.begin_exit(first));
        let second = state.push_with_id(ToastKind::Info, "Queue cleared.");
        assert_ne!(first, second);
        assert_eq!(
            state
                .toasts
                .iter()
                .map(|toast| toast.id)
                .collect::<Vec<_>>(),
            [other, second],
            "only the identical kind+message is replaced"
        );
        assert!(!state.is_exiting(second), "the replacement starts fresh");
        assert!(!state.begin_exit(first), "the old deadline is inert");
        state.remove(first);
        assert_eq!(state.toasts.len(), 2);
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
    pub embeds: EmbedInvalidations,
}

/// Tracks which rows from a same-scope snapshot can still be shown during a read.
/// Watcher/trigger delivery agents may differ from all agents using that definition.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EmbedInvalidations {
    pub revision: u64,
    floor: u64,
    definitions: HashMap<String, u64>,
    attachments: HashMap<String, HashMap<String, u64>>,
}

impl EmbedInvalidations {
    pub fn invalidate(&mut self, id: Option<&str>, agent_id: Option<&str>) {
        self.revision += 1;
        match (id, agent_id) {
            (Some(id), Some(agent)) => {
                self.attachments
                    .entry(agent.into())
                    .or_default()
                    .insert(id.into(), self.revision);
            }
            (Some(id), None) => {
                self.definitions.insert(id.into(), self.revision);
            }
            (None, _) => {
                self.floor = self.revision;
                self.definitions.clear();
                self.attachments.clear();
            }
        }
    }

    pub fn row_is_current(&self, id: &str, agent: &str, revision: u64) -> bool {
        let definition = self.definitions.get(id).copied().unwrap_or(0);
        let attachment = self
            .attachments
            .get(agent)
            .and_then(|rows| rows.get(id))
            .copied()
            .unwrap_or(0);
        revision >= self.floor.max(definition).max(attachment)
    }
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

/// Avatar crop modal state: `Some(agent_id)` shows it, `None` hides it.
/// App-root mounted — the agent panel's `transform` makes it the containing
/// block for fixed-pos descendants, trapping an inline modal in the panel.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AvatarModalState {
    pub agent_id: Option<String>,
    pub write_guard: Option<AvatarWriteGuard>,
}

#[derive(Clone)]
pub struct AvatarWriteGuard {
    pub identity: u64,
    pub mounted: crate::helpers::hooks::Mounted,
    pub valid: dioxus::prelude::Callback<(), bool>,
    pub pending: dioxus::prelude::Callback<bool>,
}

impl PartialEq for AvatarWriteGuard {
    fn eq(&self, other: &Self) -> bool {
        self.identity == other.identity
            && self.valid == other.valid
            && self.pending == other.pending
    }
}

impl std::fmt::Debug for AvatarWriteGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AvatarWriteGuard")
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

/// One live installation of the App on GitHub, offered by the picker when
/// several exist and none is connected.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct GithubCandidate {
    pub installation_id: i64,
    pub account_login: String,
    #[serde(default)]
    pub account_type: Option<String>,
    #[serde(default)]
    pub repository_selection: Option<String>,
    #[serde(default)]
    pub suspended: bool,
}

/// GitHub App connect-panel state, from `GET /auth/github/status` (which
/// reconciles against GitHub) + SSE (`github.connected/.disconnected/…`).
/// Lifecycle: NotProvisioned → Provisioned → Connected; KeyError and
/// AppUnreachable are stuck-but-provisioned states with explicit exits.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum GithubAuthState {
    #[default]
    Unknown,
    NotProvisioned,
    /// Stored App's private key won't decrypt with this instance's credential key.
    KeyError,
    /// GitHub answered 401/404 to the App probe: deleted or key-revoked upstream.
    AppUnreachable {
        source: Option<String>,
        owner_login: Option<String>,
    },
    /// Provisioned but not yet installed on any repositories.
    Provisioned {
        source: Option<String>,
        owner_login: Option<String>,
    },
    /// Several live installations exist and none is connected; user picks one.
    PickInstallation {
        candidates: Vec<GithubCandidate>,
    },
    Connected {
        account: String,
        bot_login: String,
        repository_selection: String,
        connected_by: Option<crate::models::UserRef>,
        /// Only a `manifest` App can be "forgotten" (deprovisioned) from the UI.
        source: Option<String>,
        suspended: bool,
        /// GitHub was unreachable for the probe; fields are last-known.
        stale: bool,
    },
}

/// Which credential agents use for GitHub: the App installation or a
/// personal access token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GithubAuthMode {
    #[default]
    App,
    Pat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GithubCanGrant {
    #[default]
    Unknown,
    Checking,
    Allowed,
    Denied,
}

/// PAT half of the GitHub connect panel, alongside [`GithubAuthState`] (the
/// App half). Both configurations coexist; `mode` says which one is active.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GithubPatState {
    pub mode: GithubAuthMode,
    /// A token is stored (whether or not PAT is the active mode).
    pub configured: bool,
    /// Token owner's login (live from the server's probe when available).
    pub login: Option<String>,
    /// GitHub definitively rejected the active token (expired/revoked).
    pub invalid: bool,
    /// The stored token won't decrypt with the instance credential key.
    pub key_error: bool,
    /// GitHub unreachable for the probe — fields are last-known.
    pub stale: bool,
}

/// Built-ins added from the "+ Add provider" catalog but not yet keyed. Held
/// app-lifetime (not in the Settings component) so light-dismissing Settings
/// mid-add doesn't drop the row before its key is saved.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PendingBuiltinKeysState {
    ids: Vec<&'static str>,
}

impl PendingBuiltinKeysState {
    pub fn ids(&self) -> &[&'static str] {
        &self.ids
    }

    pub fn contains(&self, id: &str) -> bool {
        self.ids.contains(&id)
    }

    /// Idempotent — a second add of the same built-in is a no-op.
    pub fn add(&mut self, id: &'static str) {
        if !self.contains(id) {
            self.ids.push(id);
        }
    }

    pub fn remove(&mut self, id: &str) {
        self.ids.retain(|p| *p != id);
    }
}

#[cfg(test)]
mod pending_builtin_keys_tests {
    use super::PendingBuiltinKeysState;

    #[test]
    fn add_is_idempotent_and_remove_prunes() {
        let mut s = PendingBuiltinKeysState::default();
        s.add("anthropic");
        s.add("anthropic");
        assert_eq!(s.ids(), &["anthropic"]);
        assert!(s.contains("anthropic"));
        s.add("openai");
        assert_eq!(s.ids().len(), 2);
        s.remove("anthropic");
        assert!(!s.contains("anthropic"));
        assert_eq!(s.ids(), &["openai"]);
    }
}

#[cfg(test)]
mod pending_sends_tests {
    use super::{PendingAttachment, PendingSendsState};

    #[test]
    fn push_with_attachments_stores_them_and_plain_push_stays_empty() {
        let mut s = PendingSendsState::default();
        s.push_with_attachments(
            "a".into(),
            "with file".into(),
            false,
            false,
            vec![PendingAttachment {
                filename: "aa.png".into(),
                mime: "image/png".into(),
            }],
        );
        s.push("a".into(), "plain".into(), false, false);
        let sends = s.for_agent("a");
        assert_eq!(sends[0].attachments.len(), 1);
        assert_eq!(sends[0].attachments[0].filename, "aa.png");
        assert!(sends[1].attachments.is_empty());
    }

    #[test]
    fn push_assigns_unique_ids_and_for_agent_filters() {
        let mut s = PendingSendsState::default();
        let id0 = s.push("a".into(), "hi".into(), false, false);
        let id1 = s.push("a".into(), "hi".into(), false, false);
        assert_ne!(id0, id1, "duplicate text still gets distinct ids");
        s.push("b".into(), "other".into(), false, false);
        let a = s.for_agent("a");
        assert_eq!(a.len(), 2);
        assert!(a.iter().all(|x| !x.failed));
        assert_eq!(s.for_agent("b").len(), 1);
        assert!(s.for_agent("c").is_empty());
    }

    #[test]
    fn push_stores_priority_flag() {
        let mut s = PendingSendsState::default();
        let p = s.push("a".into(), "urgent".into(), true, false);
        let n = s.push("a".into(), "normal".into(), false, false);
        let sends = s.for_agent("a");
        assert!(sends.iter().find(|x| x.id == p).unwrap().priority);
        assert!(!sends.iter().find(|x| x.id == n).unwrap().priority);
    }

    #[test]
    fn push_captures_queued_from_priority_and_executing_at_send_time() {
        // Truth table — queued iff standard × executing-at-send.
        let mut s = PendingSendsState::default();
        let busy = s.push("a".into(), "standard-to-busy".into(), false, true);
        let idle = s.push("a".into(), "standard-to-idle".into(), false, false);
        let p_busy = s.push("a".into(), "priority-to-busy".into(), true, true);
        let p_idle = s.push("a".into(), "priority-to-idle".into(), true, false);
        let find = |s: &PendingSendsState, id: u64| {
            s.for_agent("a").iter().find(|x| x.id == id).unwrap().queued
        };
        assert!(find(&s, busy));
        assert!(!find(&s, idle), "idle target sends instantly");
        assert!(!find(&s, p_busy), "priority interrupts, not queues");
        assert!(!find(&s, p_idle));
    }

    #[test]
    fn mark_failed_targets_the_exact_send_even_with_identical_text() {
        // Regression: identical-text sends resolving out of order must flip
        // the actually-failed bubble, not the oldest same-text one.
        let mut s = PendingSendsState::default();
        let first = s.push("a".into(), "dup".into(), false, false);
        let second = s.push("a".into(), "dup".into(), false, false);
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
        let a = s.push("x".into(), "one".into(), false, false);
        let b = s.push("x".into(), "two".into(), false, false);
        s.mark_failed(a);
        assert!(s.dismiss(a));
        let left = s.for_agent("x");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, b);
        assert!(!s.dismiss(a), "dismissing a gone id is a no-op");
    }

    #[test]
    fn mark_failed_after_reconcile_still_targets_surviving_send() {
        let mut s = PendingSendsState::default();
        let one = s.push("a".into(), "one".into(), false, false);
        let two = s.push("a".into(), "two".into(), false, false);
        // `one`'s history row arrives → reconcile drops it.
        assert_eq!(s.reconcile_initial("a", &[], &["one".to_string()]), 1);
        assert!(s.mark_failed(two));
        assert!(!s.mark_failed(one), "reconciled-away send can't be flipped");
        let b = s.for_agent("a");
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].id, two);
        assert!(b[0].failed);
    }

    #[test]
    fn reconcile_with_empty_inputs_removes_nothing() {
        let mut s = PendingSendsState::default();
        s.push("a".into(), "hi".into(), false, true);
        assert_eq!(s.reconcile_fresh("a", &[]), 0);
        assert_eq!(s.reconcile_initial("a", &[], &[]), 0);
        assert_eq!(s.for_agent("a").len(), 1);
    }

    #[test]
    fn reconcile_initial_stale_keeps_bubbles_with_no_matching_row() {
        // Re-open mid-turn: batch holds a prior user row but NOT the still-queued
        // send's row. Matching by body text leaves the queued bubble standing.
        let mut s = PendingSendsState::default();
        s.push("a".into(), "queued message".into(), false, false);
        let rows = vec!["earlier message".to_string()];
        assert_eq!(s.reconcile_initial("a", &[], &rows), 0);
        assert_eq!(s.for_agent("a").len(), 1);
    }

    #[test]
    fn reconcile_initial_stale_drops_only_bubbles_whose_row_landed() {
        let mut s = PendingSendsState::default();
        s.push("a".into(), "delivered".into(), true, false);
        s.push("a".into(), "queued".into(), false, false);
        // Only "delivered" has a finalized row in the batch.
        let rows = vec!["delivered".to_string(), "unrelated".to_string()];
        assert_eq!(s.reconcile_initial("a", &[], &rows), 1);
        let left = s.for_agent("a");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].payload, "queued", "queued bubble survives");
    }

    #[test]
    fn reconcile_initial_stale_consumes_one_row_per_bubble_for_duplicates() {
        // Two identical payloads but only one matching row → drop exactly one.
        let mut s = PendingSendsState::default();
        s.push("a".into(), "dup".into(), false, false);
        let second = s.push("a".into(), "dup".into(), false, false);
        let rows = vec!["dup".to_string()];
        assert_eq!(s.reconcile_initial("a", &[], &rows), 1);
        let left = s.for_agent("a");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, second, "oldest matching bubble removed first");
    }

    #[test]
    fn reconcile_initial_stale_skips_failed_and_other_agents() {
        let mut s = PendingSendsState::default();
        let failed = s.push("a".into(), "boom".into(), false, false);
        s.mark_failed(failed);
        s.push("b".into(), "boom".into(), false, false);
        // A row matching a failed bubble's text must not clear it, nor touch other agents.
        let rows = vec!["boom".to_string()];
        assert_eq!(s.reconcile_initial("a", &[], &rows), 0);
        assert!(s.for_agent("a")[0].failed);
        assert_eq!(s.for_agent("b").len(), 1);
    }

    #[test]
    fn reconcile_initial_stale_never_falls_back_on_unmatched_rows() {
        // Initial-load variant: the full-history batch is mostly old rows, so
        // leftover rows must not release a still-pending bubble on re-open.
        let mut s = PendingSendsState::default();
        s.push("a".into(), "\u{1F512} masked".into(), true, false);
        let rows = vec!["old row one".to_string(), "old row two".to_string()];
        assert_eq!(s.reconcile_initial("a", &[], &rows), 0);
        assert_eq!(s.for_agent("a").len(), 1);
    }

    #[test]
    fn reconcile_fresh_fallback_releases_reframed_delivered_bubble() {
        // Credential answers: masked client-side, redacted + Q/A-framed
        // server-side — the row can never text-match the bubble.
        let mut s = PendingSendsState::default();
        s.push("a".into(), "\u{1F512} \u{2022}\u{2022}".into(), true, false);
        let rows = vec!["Question: token?\n\nAnswer: [credential provided]".to_string()];
        assert_eq!(s.reconcile_fresh("a", &rows), 1);
        assert!(s.for_agent("a").is_empty());
    }

    #[test]
    fn reconcile_fresh_fallback_prefers_delivered_over_queued() {
        // A queued send's row only lands at its own turn, so a mid-turn
        // reframed row must take the delivered bubble, not the queued one.
        let mut s = PendingSendsState::default();
        s.push("a".into(), "queued standard".into(), false, true);
        s.push("a".into(), "Answered 3 questions".into(), true, false);
        let rows = vec!["Q: a\nA: 1\nQ: b\nA: 2".to_string()];
        assert_eq!(s.reconcile_fresh("a", &rows), 1);
        let left = s.for_agent("a");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].payload, "queued standard");
        assert!(left[0].queued, "queued bubble keeps its Sending… state");
    }

    #[test]
    fn reconcile_fresh_fallback_takes_queued_bubble_when_no_delivered_left() {
        // Marker-bearing text is split server-side with markers removed, so a
        // queued attachment send's row never matches; it must still reconcile.
        let mut s = PendingSendsState::default();
        s.push("a".into(), "see [attachment:1]".into(), false, true);
        let rows = vec!["see".to_string()];
        assert_eq!(s.reconcile_fresh("a", &rows), 1);
        assert!(s.for_agent("a").is_empty());
    }

    #[test]
    fn reconcile_fresh_exact_match_beats_fallback_preference() {
        // A row text-matching a queued bubble releases that bubble, not the
        // older delivered-but-reframed one the fallback would prefer.
        let mut s = PendingSendsState::default();
        s.push("a".into(), "Answered 2 questions".into(), true, false);
        s.push("a".into(), "hello".into(), false, true);
        assert_eq!(s.reconcile_fresh("a", &["hello".to_string()]), 1);
        let left = s.for_agent("a");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].payload, "Answered 2 questions");
    }

    #[test]
    fn reconcile_fresh_fallback_releases_oldest_delivered_first() {
        let mut s = PendingSendsState::default();
        let older = s.push("a".into(), "\u{1F512} first".into(), true, false);
        let newer = s.push("a".into(), "\u{1F512} second".into(), true, false);
        assert_eq!(s.reconcile_fresh("a", &["reframed row".to_string()]), 1);
        let left = s.for_agent("a");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, newer, "oldest delivered bubble goes first");
        assert!(!s.messages.iter().any(|b| b.id == older));
    }

    #[test]
    fn reconcile_fresh_fallback_releases_one_bubble_per_leftover_row() {
        // Two leftover rows must release the two oldest delivered bubbles in
        // one call, leaving the queued bubble (and nothing more) standing.
        let mut s = PendingSendsState::default();
        s.push("a".into(), "delivered old".into(), true, false);
        s.push("a".into(), "delivered new".into(), true, false);
        s.push("a".into(), "queued".into(), false, true);
        let rows = vec!["reframed one".to_string(), "reframed two".to_string()];
        assert_eq!(s.reconcile_fresh("a", &rows), 2);
        let left = s.for_agent("a");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].payload, "queued");
    }

    #[test]
    fn reconcile_fresh_fallback_crosses_into_queued_pass_for_extra_leftovers() {
        // More leftovers than delivered bubbles: the delivered pass exhausts,
        // then the queued pass releases the rest.
        let mut s = PendingSendsState::default();
        s.push("a".into(), "delivered".into(), true, false);
        s.push("a".into(), "queued".into(), false, true);
        let rows = vec!["reframed one".to_string(), "reframed two".to_string()];
        assert_eq!(s.reconcile_fresh("a", &rows), 2);
        assert!(s.for_agent("a").is_empty());
    }

    #[test]
    fn reconcile_fresh_fallback_skips_failed_bubbles_and_other_agents() {
        let mut s = PendingSendsState::default();
        let failed = s.push("a".into(), "boom".into(), false, false);
        s.mark_failed(failed);
        s.push("b".into(), "other".into(), false, false);
        assert_eq!(s.reconcile_fresh("a", &["unmatched row".to_string()]), 0);
        assert!(s.for_agent("a")[0].failed, "failed bubble untouched");
        assert_eq!(s.for_agent("b").len(), 1, "other agent's queue untouched");
    }

    #[test]
    fn reconcile_initial_releases_reframed_bubble_from_drained_fresh_row() {
        // Answer sent with the card closed: on reopen the reframed row arrives
        // via the SSE drain (fresh) amid old REST rows (stale) — the masked
        // bubble must still release instead of ghosting until page reload.
        let mut s = PendingSendsState::default();
        s.push("a".into(), "\u{1F512} \u{2022}\u{2022}".into(), true, false);
        let stale = vec!["old row one".to_string(), "old row two".to_string()];
        let fresh = vec!["Question: token?\n\nAnswer: [credential provided]".to_string()];
        assert_eq!(s.reconcile_initial("a", &fresh, &stale), 1);
        assert!(s.for_agent("a").is_empty());
    }

    #[test]
    fn reconcile_initial_stale_leftovers_never_release_a_bubble() {
        // REST rows are old history; unmatched ones must not clear a
        // still-queued bubble persisting across a card re-open.
        let mut s = PendingSendsState::default();
        s.push("a".into(), "queued message".into(), false, true);
        let stale = vec!["old row".to_string()];
        assert_eq!(s.reconcile_initial("a", &[], &stale), 0);
        assert_eq!(s.for_agent("a").len(), 1);
    }

    #[test]
    fn fresh_row_matching_failed_bubble_does_not_fallback_release_another() {
        // POST errored client-side but landed server-side: the failed bubble's
        // row arrives fresh. It must be absorbed (bubble kept, Dismiss-only),
        // not left over to fallback-release an unrelated live bubble.
        let mut s = PendingSendsState::default();
        let failed = s.push("a".into(), "boom".into(), false, false);
        s.mark_failed(failed);
        s.push("a".into(), "still queued".into(), false, true);
        assert_eq!(s.reconcile_fresh("a", &["boom".to_string()]), 0);
        let left = s.for_agent("a");
        assert_eq!(left.len(), 2, "failed and queued bubbles both survive");
        assert!(left.iter().any(|b| b.failed));
        assert!(left.iter().any(|b| b.queued && !b.failed));
    }

    #[test]
    fn exact_match_prefers_delivered_bubble_over_older_queued_duplicate() {
        // Identical text on an older queued and a newer delivered bubble: a
        // mid-turn row belongs to the delivered send, so the queued bubble
        // must keep its Sending… state until its own row lands.
        let mut s = PendingSendsState::default();
        let queued = s.push("a".into(), "dup".into(), false, true);
        s.push("a".into(), "dup".into(), true, false);
        assert_eq!(s.reconcile_fresh("a", &["dup".to_string()]), 1);
        let left = s.for_agent("a");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, queued);
        assert!(left[0].queued, "queued bubble keeps Sending…");
    }

    #[test]
    fn reconcile_initial_match_consumes_fresh_copy_over_stale_duplicate() {
        // The echo row text-equals an older stale row: the match must consume
        // the fresh copy so no leftover fallback-releases the queued bubble.
        let mut s = PendingSendsState::default();
        s.push("a".into(), "hi".into(), true, false);
        s.push("a".into(), "queued message".into(), false, true);
        let stale = vec!["hi".to_string()];
        let fresh = vec!["hi".to_string()];
        assert_eq!(s.reconcile_initial("a", &fresh, &stale), 1);
        let left = s.for_agent("a");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].payload, "queued message");
    }
}
