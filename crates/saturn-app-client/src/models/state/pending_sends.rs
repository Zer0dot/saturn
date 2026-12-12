use std::collections::{HashMap, HashSet};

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
        if self.messages.is_empty() || (fresh_texts.is_empty() && stale_texts.is_empty()) {
            return 0;
        }
        let mut fresh = counts(fresh_texts);
        let mut stale = counts(stale_texts);
        let mut remove_ids = HashSet::new();
        // Delivered bubbles win duplicate matches. Spend fresh evidence first
        // so the same delivery cannot also release a reframed message.
        for queued in [false, true] {
            for send in &self.messages {
                if send.agent_id == agent_id && !send.failed && send.queued == queued {
                    let text = send.payload.trim();
                    if consume(&mut fresh, text) || consume(&mut stale, text) {
                        remove_ids.insert(send.id);
                    }
                }
            }
        }
        // Failed sends may still have landed, but remain until dismissed.
        for send in &self.messages {
            if send.agent_id == agent_id && send.failed {
                consume(&mut fresh, send.payload.trim());
            }
        }
        let mut leftover: usize = fresh.values().sum();
        for queued in [false, true] {
            for send in &self.messages {
                if leftover == 0 {
                    break;
                }
                if send.agent_id == agent_id
                    && !send.failed
                    && send.queued == queued
                    && remove_ids.insert(send.id)
                {
                    leftover -= 1;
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

fn counts(texts: &[String]) -> HashMap<&str, usize> {
    let mut counts = HashMap::new();
    for text in texts {
        *counts.entry(text.trim()).or_default() += 1;
    }
    counts
}

fn consume(counts: &mut HashMap<&str, usize>, text: &str) -> bool {
    let Some(count) = counts.get_mut(text).filter(|n| **n > 0) else {
        return false;
    };
    *count -= 1;
    true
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

    #[test]
    fn repeated_evidence_is_spent_once_across_delivery_classes_and_failed_sends() {
        let mut sends = PendingSendsState::default();
        let queued = sends.push("a".into(), "echo".into(), false, true);
        let failed = sends.push("a".into(), "late".into(), false, false);
        sends.mark_failed(failed);
        sends.push("a".into(), "echo".into(), true, false);
        sends.push("a".into(), "reframed".into(), true, false);
        let other = sends.push("b".into(), "echo".into(), false, false);
        let fresh = [" echo ".into(), "late".into(), "new body".into()];
        assert_eq!(sends.reconcile_initial("a", &fresh, &["old".into()]), 2);
        assert_eq!(
            sends
                .messages
                .iter()
                .map(|send| send.id)
                .collect::<Vec<_>>(),
            [queued, failed, other]
        );
    }
}
