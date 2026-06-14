use std::collections::HashMap;

/// In-flight `ask_agent` relationships. Drives the dotted asker→target edge
/// rendered while a fork is answering. Populated on `agent.ask_agent` SSE,
/// removed on the matching `callback.fulfilled` / `callback.failed`.
///
/// Only carries the *agent*-as-asker case. `user.ask_agent` events skip this
/// state — there's no user node to anchor the edge to.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AskedEdgesState {
    /// `callback_id` → `(asker_id, target_id)`.
    pub by_callback: HashMap<String, AskedEdge>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AskedEdge {
    pub asker_id: String,
    pub target_id: String,
}

/// Per-target history of questions asked of an agent. Seeded by a paginated
/// backfill from `GET /agents/{id}/asked-questions` when the Asked tab opens,
/// then kept live by `agent.ask_agent` / `user.ask_agent` SSE. Indexed by
/// target agent id so the "Asked" tab can subscribe to only its own slice via
/// the per-target invalidation counter (mirrors `InboxStreamState`'s pattern).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AskedQuestionsState {
    pub by_target: HashMap<String, Vec<AskedQuestion>>,
    pub invalidations: HashMap<String, u64>,
    pub pages: HashMap<String, AskedPage>,
}

impl AskedQuestionsState {
    /// Append a live (SSE-delivered) ask. No-op when an entry with the same
    /// `callback_id` is already present — it may have arrived via hydration,
    /// and callback ids are unique, so a second insert is always a duplicate.
    pub fn push(&mut self, target_id: String, q: AskedQuestion) {
        let entries = self.by_target.entry(target_id.clone()).or_default();
        if entries.iter().any(|e| e.callback_id == q.callback_id) {
            return;
        }
        entries.push(q);
        *self.invalidations.entry(target_id).or_insert(0) += 1;
    }

    /// Find an entry by callback id across all targets and update its status.
    /// Bumps the matching target's invalidation counter on hit.
    pub fn update_status(&mut self, callback_id: &str, status: AskedQuestionStatus) {
        for (target_id, entries) in self.by_target.iter_mut() {
            if let Some(entry) = entries.iter_mut().find(|e| e.callback_id == callback_id) {
                entry.status = status;
                *self.invalidations.entry(target_id.clone()).or_insert(0) += 1;
                return;
            }
        }
    }

    /// Merge a fetched page of asks for `target_id`. Upserts each row by
    /// `callback_id` (insert if absent; otherwise advance status but never
    /// regress a terminal status back to Pending — a live SSE entry can be
    /// fresher than the fetch snapshot). Advances the page cursor: `has_more`
    /// is true iff the server returned a full page. Bumps invalidation once.
    pub fn hydrate_page(
        &mut self,
        target_id: String,
        fetched: Vec<AskedQuestion>,
        requested: usize,
    ) {
        let returned = fetched.len();
        let entries = self.by_target.entry(target_id.clone()).or_default();
        Self::upsert_all(entries, fetched);
        let page = self.pages.entry(target_id.clone()).or_default();
        page.next_offset += returned;
        page.has_more = requested > 0 && returned == requested;
        page.initial_loaded = true;
        *self.invalidations.entry(target_id).or_insert(0) += 1;
    }

    /// Upsert a freshly-fetched page-0 batch WITHOUT advancing the page cursor.
    /// For a reconnect refresh: it picks up asks created (and statuses advanced)
    /// during the disconnect window while leaving scroll pagination intact.
    /// Known tradeoff: only the newest page is repaired — a disconnect window
    /// with more than one page of activity leaves deeper rows stale until a
    /// full reload re-hydrates from scratch.
    pub fn merge_refresh(&mut self, target_id: String, fetched: Vec<AskedQuestion>) {
        if fetched.is_empty() {
            return;
        }
        let entries = self.by_target.entry(target_id.clone()).or_default();
        Self::upsert_all(entries, fetched);
        *self.invalidations.entry(target_id).or_insert(0) += 1;
    }

    /// Insert-or-advance each fetched row by `callback_id`. Never regresses a
    /// terminal status back to Pending — a live SSE entry can be fresher than
    /// the fetch snapshot; every other transition takes the fetched status.
    fn upsert_all(entries: &mut Vec<AskedQuestion>, fetched: Vec<AskedQuestion>) {
        for q in fetched {
            match entries.iter_mut().find(|e| e.callback_id == q.callback_id) {
                Some(existing) => {
                    // Take the fetched status unless that would regress a
                    // terminal status back to Pending (live SSE got there first).
                    if !existing.status.is_terminal() || q.status.is_terminal() {
                        existing.status = q.status;
                    }
                }
                None => entries.push(q),
            }
        }
    }
}

/// Backfill page size for `GET /agents/{id}/asked-questions`. Shared by the
/// Asked tab's initial/scroll fetches and the SSE reconnect refresh.
pub const ASKED_PAGE_SIZE: usize = 50;

/// Pagination cursor for one target's Asked-tab backfill. Held in
/// `AskedQuestionsState` (not the view) so it survives the card's stale-hook
/// remount and tab re-entry doesn't re-page from zero.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AskedPage {
    pub next_offset: usize,
    pub has_more: bool,
    pub initial_loaded: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AskedQuestion {
    pub callback_id: String,
    pub asker: Asker,
    pub fork_id: String,
    pub question: String,
    pub options: Vec<String>,
    /// Seconds since epoch (matches `helpers::format::relative_time`).
    pub asked_at: f64,
    pub status: AskedQuestionStatus,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Asker {
    User(String),
    Agent(String),
    /// A scheduled ephemeral fork — no live SSE surfaces these, so they appear
    /// only via the asked-questions backfill.
    System,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AskedQuestionStatus {
    Pending,
    Resolved {
        response: String,
        options: Vec<String>,
        at: f64,
    },
    Failed {
        reason: String,
        at: f64,
    },
}

impl AskedQuestionStatus {
    /// Resolved/Failed are terminal; Pending isn't. Guards `hydrate_page`
    /// against regressing a status a live SSE event already advanced.
    pub fn is_terminal(&self) -> bool {
        !matches!(self, AskedQuestionStatus::Pending)
    }
}

#[cfg(test)]
mod asked_tests {
    use super::*;

    fn q(cb: &str, status: AskedQuestionStatus) -> AskedQuestion {
        AskedQuestion {
            callback_id: cb.to_string(),
            asker: Asker::Agent("a".to_string()),
            fork_id: "f".to_string(),
            question: "q".to_string(),
            options: vec![],
            asked_at: 0.0,
            status,
        }
    }

    fn resolved() -> AskedQuestionStatus {
        AskedQuestionStatus::Resolved {
            response: "r".to_string(),
            options: vec![],
            at: 1.0,
        }
    }

    #[test]
    fn hydrate_page_dedups_by_callback_id_and_advances_cursor() {
        let mut s = AskedQuestionsState::default();
        // Page 0: two rows, full page (requested 2) → has_more.
        s.hydrate_page(
            "t".to_string(),
            vec![q("c1", AskedQuestionStatus::Pending), q("c2", resolved())],
            2,
        );
        // Page 1 overlaps c2 (server window shifted) + adds c3; short page.
        s.hydrate_page(
            "t".to_string(),
            vec![q("c2", resolved()), q("c3", AskedQuestionStatus::Pending)],
            2,
        );
        let entries = &s.by_target["t"];
        assert_eq!(entries.len(), 3, "c2 is not duplicated across pages");
        let page = &s.pages["t"];
        // 2 returned + 2 returned = next_offset 4; second page was short (we
        // passed 2 rows but the dedup is client-side — `returned` counts what
        // the server sent, so has_more reflects requested==returned).
        assert_eq!(page.next_offset, 4);
        assert!(page.initial_loaded);
    }

    #[test]
    fn hydrate_page_does_not_regress_terminal_to_pending() {
        let mut s = AskedQuestionsState::default();
        s.push("t".to_string(), q("c1", resolved()));
        // A later (stale) fetch snapshot still shows it pending.
        s.hydrate_page(
            "t".to_string(),
            vec![q("c1", AskedQuestionStatus::Pending)],
            1,
        );
        assert!(
            s.by_target["t"][0].status.is_terminal(),
            "a terminal status survives a stale pending hydrate"
        );
    }

    #[test]
    fn hydrate_page_advances_pending_to_terminal() {
        let mut s = AskedQuestionsState::default();
        s.push("t".to_string(), q("c1", AskedQuestionStatus::Pending));
        s.hydrate_page("t".to_string(), vec![q("c1", resolved())], 1);
        assert!(s.by_target["t"][0].status.is_terminal());
    }

    #[test]
    fn has_more_false_on_short_page() {
        let mut s = AskedQuestionsState::default();
        s.hydrate_page(
            "t".to_string(),
            vec![q("c1", AskedQuestionStatus::Pending)],
            50,
        );
        assert!(
            !s.pages["t"].has_more,
            "1 row for a 50-row request → no more"
        );
    }

    #[test]
    fn push_is_noop_for_existing_callback_id() {
        let mut s = AskedQuestionsState::default();
        s.push("t".to_string(), q("c1", AskedQuestionStatus::Pending));
        let inv = s.invalidations["t"];
        s.push("t".to_string(), q("c1", resolved()));
        assert_eq!(s.by_target["t"].len(), 1, "duplicate push ignored");
        assert_eq!(s.invalidations["t"], inv, "no invalidation bump on dup");
    }
}
