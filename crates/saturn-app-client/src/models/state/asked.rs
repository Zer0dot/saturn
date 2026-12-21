use std::collections::HashMap;

/// In-flight agent `ask_agent` edges, keyed by callback until it settles.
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

/// Per-target questions asked of an agent: paged backfill plus live SSE.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AskedQuestionsState {
    pub by_target: HashMap<String, Vec<AskedQuestion>>,
    pub invalidations: HashMap<String, u64>,
    pub pages: HashMap<String, AskedPage>,
}

impl AskedQuestionsState {
    /// Appends a live ask; a known `callback_id` only gains missing provenance.
    pub fn push(&mut self, target_id: String, q: AskedQuestion) {
        let entries = self.by_target.entry(target_id.clone()).or_default();
        if let Some(existing) = entries.iter_mut().find(|e| e.callback_id == q.callback_id) {
            if existing.skill_name.is_none() && q.skill_name.is_some() {
                existing.skill_name = q.skill_name;
                *self.invalidations.entry(target_id.clone()).or_insert(0) += 1;
            }
            if existing.exchange_id.is_none() && q.exchange_id.is_some() {
                existing.exchange_id = q.exchange_id;
                *self.invalidations.entry(target_id).or_insert(0) += 1;
            }
            return;
        }
        entries.push(q);
        *self.invalidations.entry(target_id).or_insert(0) += 1;
    }

    pub fn update_status(&mut self, callback_id: &str, status: AskedQuestionStatus) {
        for (target_id, entries) in self.by_target.iter_mut() {
            if let Some(entry) = entries.iter_mut().find(|e| e.callback_id == callback_id) {
                if entry.status != status {
                    entry.status = status;
                    *self.invalidations.entry(target_id.clone()).or_insert(0) += 1;
                }
                return;
            }
        }
    }

    /// Upserts a fetched page and advances the cursor; `has_more` iff full.
    pub fn hydrate_page(
        &mut self,
        target_id: String,
        fetched: Vec<AskedQuestion>,
        requested: usize,
    ) {
        self.advance_page(&target_id, &fetched, requested);
        Self::upsert_all(
            self.by_target.entry(target_id.clone()).or_default(),
            fetched,
        );
        *self.invalidations.entry(target_id).or_insert(0) += 1;
    }

    fn advance_page(&mut self, target: &str, rows: &[AskedQuestion], requested: usize) {
        let returned = rows.len();
        let page = self.pages.entry(target.to_owned()).or_default();
        page.next_offset += returned;
        page.oldest_ms = rows.last().map(|row| row.asked_at as i64);
        page.has_more = requested > 0 && returned == requested;
        page.initial_loaded = true;
    }

    #[cfg(feature = "ui-production")]
    pub fn apply_discovery(&mut self, target: String, rows: Vec<AskedQuestion>) {
        if !self.pages.get(&target).is_some_and(|p| p.initial_loaded) {
            self.advance_page(&target, &rows, ASKED_PAGE_SIZE);
        }
        // Don't restart discovery on its own writes. A newly found pending
        // row may have missed resolution SSE before its id was known.
        if rows.iter().any(|q| !q.status.is_terminal()) {
            self.merge_refresh(target, rows);
        } else {
            Self::upsert_all(self.by_target.entry(target).or_default(), rows);
        }
    }

    /// Upserts a reconnect page-0 batch without moving the scroll cursor.
    pub fn merge_refresh(&mut self, target_id: String, fetched: Vec<AskedQuestion>) {
        if fetched.is_empty() {
            return;
        }
        let entries = self.by_target.entry(target_id.clone()).or_default();
        if Self::upsert_all(entries, fetched) {
            *self.invalidations.entry(target_id).or_insert(0) += 1;
        }
    }

    /// Inserts or advances each row by `callback_id`, never regressing a
    /// terminal status to Pending (live SSE can be fresher than the fetch).
    fn upsert_all(entries: &mut Vec<AskedQuestion>, fetched: Vec<AskedQuestion>) -> bool {
        let mut changed = false;
        for q in fetched {
            match entries.iter_mut().find(|e| e.callback_id == q.callback_id) {
                Some(existing) => {
                    if q.skill_name.is_some() && existing.skill_name != q.skill_name {
                        existing.skill_name = q.skill_name;
                        changed = true;
                    }
                    if (!existing.status.is_terminal() || q.status.is_terminal())
                        && existing.status != q.status
                    {
                        existing.status = q.status;
                        changed = true;
                    }
                    if q.exchange_id.is_some() && existing.exchange_id != q.exchange_id {
                        existing.exchange_id = q.exchange_id;
                        changed = true;
                    }
                }
                None => {
                    entries.push(q);
                    changed = true;
                }
            }
        }
        changed
    }
}

/// Backfill page size for `GET /agents/{id}/asked-questions`.
pub const ASKED_PAGE_SIZE: usize = 50;

/// Backfill cursor, held in state so a remount doesn't re-page from zero.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AskedPage {
    pub next_offset: usize,
    pub oldest_ms: Option<i64>,
    pub has_more: bool,
    pub initial_loaded: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AskedQuestion {
    pub callback_id: String,
    pub exchange_id: Option<String>,
    pub skill_name: Option<String>,
    pub asker: Asker,
    pub fork_id: String,
    pub question: String,
    pub options: Vec<String>,
    /// Milliseconds since epoch.
    pub asked_at: f64,
    pub status: AskedQuestionStatus,
}

#[cfg(feature = "ui-production")]
impl AskedQuestion {
    pub fn invoked_skill(&self) -> Option<&str> {
        self.skill_name.as_deref().filter(|name| !name.is_empty())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Asker {
    User(String),
    Agent(String),
    /// Scheduled ephemeral fork — no live SSE; appears only via backfill.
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
    /// Resolved/Failed are terminal; guards against regressing a live-advanced status.
    pub fn is_terminal(&self) -> bool {
        !matches!(self, AskedQuestionStatus::Pending)
    }
}

#[cfg(test)]
mod asked_tests {
    use super::*;

    #[test]
    fn refresh_enriches_skill_provenance_without_regressing_live_resolution() {
        let mut state = AskedQuestionsState::default();
        let status = AskedQuestionStatus::Resolved {
            response: "Done".into(),
            options: vec![],
            at: 2.0,
        };
        state.push("atlas".into(), q("skill", status.clone()));
        let mut backfill = q("skill", AskedQuestionStatus::Pending);
        backfill.skill_name = Some("review-build".into());
        state.merge_refresh("atlas".into(), vec![backfill]);
        let row = &state.by_target["atlas"][0];
        assert_eq!(row.skill_name.as_deref(), Some("review-build"));
        assert_eq!(row.status, status);
    }

    fn q(cb: &str, status: AskedQuestionStatus) -> AskedQuestion {
        AskedQuestion {
            skill_name: None,
            callback_id: cb.to_string(),
            exchange_id: None,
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
    fn identical_refresh_is_quiet_but_thread_discovery_invalidates_once() {
        let mut state = AskedQuestionsState::default();
        let row = q("callback", AskedQuestionStatus::Pending);
        state.push("target".into(), row.clone());
        let before = state.invalidations["target"];
        state.merge_refresh("target".into(), vec![row.clone()]);
        state.update_status("callback", AskedQuestionStatus::Pending);
        assert_eq!(state.invalidations["target"], before);
        let mut identified = row;
        identified.exchange_id = Some("root".into());
        state.push("target".into(), identified.clone());
        assert_eq!(state.invalidations["target"], before + 1);
        assert_eq!(state.by_target["target"].len(), 1);
        state.merge_refresh("target".into(), vec![identified]);
        assert_eq!(state.invalidations["target"], before + 1);
    }

    #[cfg(feature = "ui-production")]
    #[test]
    fn discovery_skips_settled_rechecks_and_preserves_live_updates() {
        let mut state = AskedQuestionsState::default();
        state.apply_discovery("empty".into(), vec![]);
        state.apply_discovery("t".into(), vec![q("done", resolved())]);
        assert!(state.invalidations.is_empty());
        assert!(state.pages["empty"].initial_loaded);
        let pending = q("new", AskedQuestionStatus::Pending);
        state.apply_discovery("t".into(), vec![pending.clone()]);
        state.apply_discovery("t".into(), vec![pending.clone()]);
        assert_eq!(state.invalidations["t"], 1);
        state.update_status("new", resolved());
        state.apply_discovery("t".into(), vec![pending]);
        assert_eq!(state.invalidations["t"], 2);
        assert_eq!(state.by_target["t"][1].status, resolved());
        assert_eq!(state.pages["t"].next_offset, 1);
        state.hydrate_page("t".into(), vec![q("older", resolved())], 1);
        assert_eq!(state.invalidations["t"], 3);
        assert_eq!(state.pages["t"].next_offset, 2);
    }

    #[test]
    fn hydrate_page_dedups_advances_cursor_and_never_regresses_terminal() {
        let mut s = AskedQuestionsState::default();
        s.push("t".into(), q("c1", AskedQuestionStatus::Pending));
        s.push("t".into(), q("c2", resolved()));
        let bumps = s.invalidations["t"];
        s.push("t".into(), q("c1", resolved()));
        assert_eq!(s.invalidations["t"], bumps, "duplicate push is ignored");
        // Full page: c1 advances to terminal, stale pending c2 stays resolved.
        s.hydrate_page(
            "t".into(),
            vec![q("c1", resolved()), q("c2", AskedQuestionStatus::Pending)],
            2,
        );
        assert!(s.pages["t"].has_more);
        // The window shifted: c2 again plus c3 on a short page.
        s.hydrate_page(
            "t".into(),
            vec![q("c2", resolved()), q("c3", AskedQuestionStatus::Pending)],
            50,
        );
        let statuses: Vec<(&str, bool)> = s.by_target["t"]
            .iter()
            .map(|e| (e.callback_id.as_str(), e.status.is_terminal()))
            .collect();
        assert_eq!(statuses, [("c1", true), ("c2", true), ("c3", false)]);
        // The cursor counts returned rows, not the deduped count.
        let page = &s.pages["t"];
        assert_eq!(page.next_offset, 4);
        assert!(page.initial_loaded && !page.has_more);
    }
}
