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

    #[derive(Clone, Copy)]
    enum Kind {
        Prio,
        Idle,
        Queued,
        Failed,
    }

    fn sends(pushes: &[(&str, &str, Kind)]) -> (PendingSendsState, Vec<u64>) {
        let mut s = PendingSendsState::default();
        let mut ids = Vec::new();
        for &(agent, text, kind) in pushes {
            let (priority, executing) = match kind {
                Kind::Prio => (true, false),
                Kind::Queued => (false, true),
                Kind::Idle | Kind::Failed => (false, false),
            };
            let id = s.push(agent.into(), text.into(), priority, executing);
            if matches!(kind, Kind::Failed) {
                s.mark_failed(id);
            }
            ids.push(id);
        }
        (s, ids)
    }

    #[test]
    fn push_records_flags_attachments_and_distinct_ids() {
        let mut s = PendingSendsState::default();
        let file = PendingAttachment {
            filename: "aa.png".into(),
            mime: "image/png".into(),
        };
        let attached = s.push_with_attachments("a".into(), "f".into(), false, false, vec![file]);
        // Queued iff standard × executing-at-send: priority interrupts.
        let pushed = [(false, true), (false, false), (true, true), (true, false)]
            .map(|(priority, busy)| s.push("a".into(), "dup".into(), priority, busy));
        s.push("b".into(), "other".into(), false, false);

        let a = s.for_agent("a");
        assert_eq!(a.len(), 5);
        assert_eq!(a[0].id, attached);
        assert_eq!(a[0].attachments[0].filename, "aa.png");
        assert!(a[1].attachments.is_empty());
        let ids: Vec<u64> = a[1..].iter().map(|x| x.id).collect();
        assert_eq!(ids, pushed, "duplicate text still gets distinct ids");
        let flags: Vec<(bool, bool)> = a[1..].iter().map(|x| (x.priority, x.queued)).collect();
        assert_eq!(
            flags,
            [(false, true), (false, false), (true, false), (true, false)]
        );
        assert!(a.iter().all(|x| !x.failed));
        assert_eq!(s.for_agent("b").len(), 1);
        assert!(s.for_agent("c").is_empty());
    }

    #[test]
    fn mark_failed_and_dismiss_target_the_exact_bubble() {
        // Identical-text sends resolving out of order must flip the
        // actually-failed bubble, not the oldest same-text one.
        let (mut s, ids) = sends(&[("a", "dup", Kind::Idle), ("a", "dup", Kind::Idle)]);
        assert!(s.mark_failed(ids[1]));
        let b = s.for_agent("a");
        assert_eq!((b[0].id, b[0].failed), (ids[0], false));
        assert_eq!((b[1].id, b[1].failed), (ids[1], true));
        assert!(!s.mark_failed(ids[1]), "already failed");
        assert!(!s.mark_failed(9999));
        assert!(s.dismiss(ids[1]));
        assert!(!s.dismiss(ids[1]), "dismissing a gone id is a no-op");
        assert_eq!(s.for_agent("a").len(), 1);
        assert_eq!(s.for_agent("a")[0].id, ids[0]);
    }

    #[test]
    fn mark_failed_after_reconcile_still_targets_surviving_send() {
        let (mut s, ids) = sends(&[("a", "one", Kind::Idle), ("a", "two", Kind::Idle)]);
        assert_eq!(s.reconcile_initial("a", &[], &["one".to_string()]), 1);
        assert!(s.mark_failed(ids[1]));
        assert!(
            !s.mark_failed(ids[0]),
            "reconciled-away send can't be flipped"
        );
        let b = s.for_agent("a");
        assert_eq!(b.len(), 1);
        assert_eq!((b[0].id, b[0].failed), (ids[1], true));
    }

    #[test]
    fn reconcile_releases_matched_then_fallback_bubbles() {
        use Kind::*;
        const MASKED: &str = "\u{1F512} \u{2022}\u{2022}";
        const QA: &str = "Question: token?\n\nAnswer: [credential provided]";
        // (case, pushes, fresh, stale (None = reconcile_fresh), removed, survivors)
        type Case<'a> = (
            &'a str,
            &'a [(&'a str, &'a str, Kind)],
            &'a [&'a str],
            Option<&'a [&'a str]>,
            usize,
            &'a [usize],
        );
        let cases: &[Case] = &[
            ("empty fresh", &[("a", "hi", Queued)], &[], None, 0, &[0]),
            (
                "empty initial",
                &[("a", "hi", Queued)],
                &[],
                Some(&[]),
                0,
                &[0],
            ),
            (
                "stale without a matching row keeps the bubble",
                &[("a", "queued message", Idle)],
                &[],
                Some(&["earlier message"]),
                0,
                &[0],
            ),
            (
                "stale drops only bubbles whose row landed",
                &[("a", "delivered", Prio), ("a", "queued", Idle)],
                &[],
                Some(&["delivered", "unrelated"]),
                1,
                &[1],
            ),
            (
                "stale consumes one row per duplicate, oldest first",
                &[("a", "dup", Idle), ("a", "dup", Idle)],
                &[],
                Some(&["dup"]),
                1,
                &[1],
            ),
            (
                "stale skips failed bubbles and other agents",
                &[("a", "boom", Failed), ("b", "boom", Idle)],
                &[],
                Some(&["boom"]),
                0,
                &[0, 1],
            ),
            (
                "stale leftovers never fall back on a delivered bubble",
                &[("a", "\u{1F512} masked", Prio)],
                &[],
                Some(&["old row one", "old row two"]),
                0,
                &[0],
            ),
            (
                "stale leftovers never release a queued bubble",
                &[("a", "queued message", Queued)],
                &[],
                Some(&["old row"]),
                0,
                &[0],
            ),
            (
                "fresh fallback releases a reframed credential answer",
                &[("a", MASKED, Prio)],
                &[QA],
                None,
                1,
                &[],
            ),
            (
                "fresh fallback prefers delivered over queued",
                &[
                    ("a", "queued standard", Queued),
                    ("a", "Answered 3 questions", Prio),
                ],
                &["Q: a\nA: 1\nQ: b\nA: 2"],
                None,
                1,
                &[0],
            ),
            (
                "fresh fallback takes a queued bubble when none delivered",
                &[("a", "see [attachment:1]", Queued)],
                &["see"],
                None,
                1,
                &[],
            ),
            (
                "exact match beats the fallback preference",
                &[("a", "Answered 2 questions", Prio), ("a", "hello", Queued)],
                &["hello"],
                None,
                1,
                &[0],
            ),
            (
                "fresh fallback releases the oldest delivered first",
                &[
                    ("a", "\u{1F512} first", Prio),
                    ("a", "\u{1F512} second", Prio),
                ],
                &["reframed row"],
                None,
                1,
                &[1],
            ),
            (
                "one bubble per leftover row",
                &[
                    ("a", "old", Prio),
                    ("a", "new", Prio),
                    ("a", "queued", Queued),
                ],
                &["reframed one", "reframed two"],
                None,
                2,
                &[2],
            ),
            (
                "extra leftovers cross into the queued pass",
                &[("a", "delivered", Prio), ("a", "queued", Queued)],
                &["reframed one", "reframed two"],
                None,
                2,
                &[],
            ),
            (
                "fresh fallback skips failed bubbles and other agents",
                &[("a", "boom", Failed), ("b", "other", Idle)],
                &["unmatched row"],
                None,
                0,
                &[0, 1],
            ),
            (
                "drained fresh row releases a reframed bubble amid stale rows",
                &[("a", MASKED, Prio)],
                &[QA],
                Some(&["old row one", "old row two"]),
                1,
                &[],
            ),
            (
                "a failed bubble's own row is absorbed, not a fallback",
                &[("a", "boom", Failed), ("a", "still queued", Queued)],
                &["boom"],
                None,
                0,
                &[0, 1],
            ),
            (
                "exact match prefers delivered over an older queued duplicate",
                &[("a", "dup", Queued), ("a", "dup", Prio)],
                &["dup"],
                None,
                1,
                &[0],
            ),
            (
                "a match consumes the fresh copy over a stale duplicate",
                &[("a", "hi", Prio), ("a", "queued message", Queued)],
                &["hi"],
                Some(&["hi"]),
                1,
                &[1],
            ),
            (
                "evidence is spent once across delivery classes and failures",
                &[
                    ("a", "echo", Queued),
                    ("a", "late", Failed),
                    ("a", "echo", Prio),
                    ("a", "reframed", Prio),
                    ("b", "echo", Idle),
                ],
                &[" echo ", "late", "new body"],
                Some(&["old"]),
                2,
                &[0, 1, 4],
            ),
        ];
        for &(case, pushes, fresh, stale, removed, left) in cases {
            let (mut s, ids) = sends(pushes);
            let fresh: Vec<String> = fresh.iter().map(|t| t.to_string()).collect();
            let got = match stale {
                None => s.reconcile_fresh("a", &fresh),
                Some(stale) => {
                    let stale: Vec<String> = stale.iter().map(|t| t.to_string()).collect();
                    s.reconcile_initial("a", &fresh, &stale)
                }
            };
            assert_eq!(got, removed, "{case}");
            let kept: Vec<u64> = s.messages.iter().map(|m| m.id).collect();
            let want: Vec<u64> = left.iter().map(|&i| ids[i]).collect();
            assert_eq!(kept, want, "{case}");
        }
    }
}
