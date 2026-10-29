use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Target {
    Settings,
    Agent(String),
    Skill(String),
    Integration(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ticket {
    pub session: u64,
    pub target: Target,
    pub generation: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Lifecycle {
    pub session: u64,
    next: u64,
    reads: BTreeMap<Target, u64>,
    writes: BTreeMap<Target, u64>,
    dirty: BTreeSet<Target>,
    pub guard: Option<Target>,
}

impl Lifecycle {
    pub fn begin_read(&mut self, target: Target) -> Ticket {
        self.next += 1;
        self.reads.insert(target.clone(), self.next);
        Ticket {
            session: self.session,
            target,
            generation: self.next,
        }
    }

    pub fn current_read(&self, ticket: &Ticket) -> bool {
        ticket.session == self.session
            && self.reads.get(&ticket.target) == Some(&ticket.generation)
            && !self.writes.contains_key(&ticket.target)
    }

    pub fn begin_write(&mut self, target: Target) -> Option<Ticket> {
        if self.writes.contains_key(&target) {
            return None;
        }
        self.next += 1;
        self.reads.remove(&target);
        self.writes.insert(target.clone(), self.next);
        Some(Ticket {
            session: self.session,
            target,
            generation: self.next,
        })
    }

    pub fn current_write(&self, ticket: &Ticket) -> bool {
        ticket.session == self.session
            && self.writes.get(&ticket.target) == Some(&ticket.generation)
    }

    pub fn can_dispatch_write(
        &self,
        ticket: &Ticket,
        session_live: bool,
        capability: bool,
    ) -> bool {
        session_live && capability && self.current_write(ticket)
    }

    pub fn finish_write(&mut self, ticket: &Ticket, success: bool) -> bool {
        if !self.current_write(ticket) {
            return false;
        }
        self.writes.remove(&ticket.target);
        if success {
            self.dirty.remove(&ticket.target);
        }
        true
    }

    pub fn busy(&self, target: &Target) -> bool {
        self.writes.contains_key(target)
    }
    pub fn any_pending(&self) -> bool {
        !self.writes.is_empty()
    }
    pub fn set_dirty(&mut self, target: Target, dirty: bool) {
        if dirty {
            self.dirty.insert(target);
        } else {
            self.dirty.remove(&target);
        }
    }

    pub fn request_close(&mut self, target: Target) -> bool {
        if self.any_pending() || self.dirty.contains(&target) {
            self.guard = Some(target);
            false
        } else {
            true
        }
    }

    /// A settled, clean target no longer needs an unapplied-changes dialog.
    /// This only consumes the guard; the controller must drop the deferred
    /// destination rather than navigating after an asynchronous save/revert.
    pub fn reconcile_guard(&mut self, target_has_error: bool) -> bool {
        let Some(target) = self.guard.as_ref() else {
            return false;
        };
        if self.any_pending() || self.dirty.contains(target) || target_has_error {
            return false;
        }
        self.guard = None;
        true
    }

    pub fn discard(&mut self) -> Option<Target> {
        if self.any_pending() {
            return None;
        }
        let target = self.guard.take()?;
        self.dirty.remove(&target);
        Some(target)
    }

    pub fn cancel_close(&mut self) {
        self.guard = None;
    }

    pub fn change_session(&mut self) {
        self.session += 1;
        self.reads.clear();
        self.writes.clear();
        self.dirty.clear();
        self.guard = None;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Override<T> {
    Omit,
    Clear,
    Set(T),
}

pub fn changed_override<T: PartialEq + Clone>(
    hydrated: bool,
    baseline: &Option<T>,
    draft: &Option<T>,
) -> Override<T> {
    if !hydrated || baseline == draft {
        Override::Omit
    } else {
        match draft {
            Some(value) => Override::Set(value.clone()),
            None => Override::Clear,
        }
    }
}

pub fn needs_agent_refresh(
    revision: (u64, u64, u32),
    seen: Option<&(u64, u64, u32)>,
    busy: bool,
    loading: bool,
) -> bool {
    revision != (0, 0, 0) && seen != Some(&revision) && !busy && !loading
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_agent_refreshes_for_skill_integration_and_configuration_changes() {
        for revision in [(0, 0, 1), (0, 1, 0), (1, 0, 0)] {
            assert!(needs_agent_refresh(revision, None, false, false));
            assert!(!needs_agent_refresh(
                revision,
                Some(&revision),
                false,
                false
            ));
        }
        assert!(!needs_agent_refresh((0, 0, 0), None, false, false));
    }

    #[test]
    fn deferred_refresh_replays_after_write_and_initial_read_settle() {
        let previous = (0, 0, 1);
        let latest = (0, 0, 3);
        assert!(!needs_agent_refresh(latest, Some(&previous), true, false));
        assert!(!needs_agent_refresh(latest, Some(&previous), false, true));
        assert!(needs_agent_refresh(latest, Some(&previous), false, false));
    }

    fn agent(id: &str) -> Target {
        Target::Agent(id.into())
    }

    // Pure paused-task simulation. The production boundary calls this exact
    // predicate after waking; real App transport/browser proof is separate.
    fn dispatch_mock_post(
        life: &Lifecycle,
        ticket: &Ticket,
        live: bool,
        capable: bool,
        posts: &mut usize,
    ) {
        if life.can_dispatch_write(ticket, live, capable) {
            *posts += 1;
        }
    }

    #[test]
    fn paused_before_first_dispatch_session_change_sends_zero_posts() {
        let mut life = Lifecycle::default();
        let queued = life.begin_write(agent("a")).unwrap();
        life.change_session();
        let mut posts = 0;
        dispatch_mock_post(&life, &queued, true, true, &mut posts);
        assert_eq!(posts, 0);
    }

    #[test]
    fn paused_before_first_dispatch_unmount_or_revoked_capability_sends_zero_posts() {
        let mut life = Lifecycle::default();
        let queued = life.begin_write(agent("a")).unwrap();
        let mut posts = 0;
        dispatch_mock_post(&life, &queued, false, true, &mut posts);
        dispatch_mock_post(&life, &queued, true, false, &mut posts);
        assert_eq!(posts, 0);
        assert!(life.finish_write(&queued, false));
        assert!(!life.any_pending());
    }

    #[test]
    fn paused_between_preflight_and_mutation_rechecks_dispatch_ticket() {
        let mut life = Lifecycle::default();
        let queued = life.begin_write(Target::Settings).unwrap();
        assert!(life.can_dispatch_write(&queued, true, true));
        life.change_session();
        let mut posts = 0;
        dispatch_mock_post(&life, &queued, true, true, &mut posts);
        assert_eq!(posts, 0);
    }

    #[test]
    fn successful_save_or_manual_revert_reconciles_only_clean_settled_guard() {
        let mut life = Lifecycle::default();
        life.set_dirty(Target::Settings, true);
        let save = life.begin_write(Target::Settings).unwrap();
        assert!(!life.request_close(Target::Settings));
        assert!(life.finish_write(&save, true));
        assert!(life.reconcile_guard(false));
        assert_eq!(life.guard, None);
        life.set_dirty(Target::Settings, true);
        assert!(!life.request_close(Target::Settings));
        life.set_dirty(Target::Settings, false); // manual revert, no write
        assert!(life.reconcile_guard(false));
    }

    #[test]
    fn unrelated_pending_save_blocks_clean_guard_reconciliation() {
        let mut life = Lifecycle::default();
        let settings = life.begin_write(Target::Settings).unwrap();
        let other = life.begin_write(agent("other")).unwrap();
        assert!(!life.request_close(Target::Settings));
        assert!(life.finish_write(&settings, true));
        assert!(!life.reconcile_guard(false));
        assert_eq!(life.guard, Some(Target::Settings));
        assert!(life.discard().is_none());
        assert!(life.finish_write(&other, true));
        assert!(life.reconcile_guard(false));
    }

    #[test]
    fn unrelated_success_never_clears_dirty_or_error_guard() {
        let mut life = Lifecycle::default();
        life.set_dirty(Target::Settings, true);
        assert!(!life.request_close(Target::Settings));
        let other = life.begin_write(agent("other")).unwrap();
        assert!(life.finish_write(&other, true));
        assert!(!life.reconcile_guard(false));
        life.set_dirty(Target::Settings, false);
        assert!(!life.reconcile_guard(true));
        assert_eq!(life.guard, Some(Target::Settings));
    }

    #[test]
    fn unknown_and_unchanged_overrides_are_omitted_not_cleared() {
        assert_eq!(
            changed_override(false, &Some("secret"), &None),
            Override::Omit
        );
        assert_eq!(
            changed_override(true, &Some("x"), &Some("x")),
            Override::Omit
        );
        assert_eq!(changed_override(true, &Some("x"), &None), Override::Clear);
        assert_eq!(
            changed_override(true, &None, &Some("x")),
            Override::Set("x")
        );
    }

    #[test]
    fn later_hydration_and_save_supersede_older_reads() {
        let mut life = Lifecycle::default();
        let old = life.begin_read(agent("a"));
        let new = life.begin_read(agent("a"));
        assert!(!life.current_read(&old));
        assert!(life.current_read(&new));
        let write = life.begin_write(agent("a")).unwrap();
        assert!(!life.current_read(&new));
        assert!(life.finish_write(&write, true));
        assert!(!life.current_read(&new));
    }

    #[test]
    fn session_change_rejects_all_completions() {
        let mut life = Lifecycle::default();
        let read = life.begin_read(Target::Settings);
        let write = life.begin_write(agent("a")).unwrap();
        life.change_session();
        assert!(!life.current_read(&read));
        assert!(!life.finish_write(&write, true));
        assert!(!life.any_pending());
    }

    #[test]
    fn overlapping_target_saves_lock_guard_wide_discard() {
        let mut life = Lifecycle::default();
        life.set_dirty(agent("a"), true);
        life.set_dirty(Target::Settings, true);
        let a = life.begin_write(agent("a")).unwrap();
        let settings = life.begin_write(Target::Settings).unwrap();
        assert!(life.begin_write(agent("a")).is_none());
        assert!(!life.request_close(agent("a")));
        assert!(life.discard().is_none());
        life.finish_write(&a, true);
        assert!(life.discard().is_none());
        life.finish_write(&settings, false);
        assert_eq!(life.discard(), Some(agent("a")));
        assert!(!life.request_close(Target::Settings));
    }

    #[test]
    fn failed_write_keeps_draft_and_close_intent() {
        let mut life = Lifecycle::default();
        let target = agent("a");
        life.set_dirty(target.clone(), true);
        let write = life.begin_write(target.clone()).unwrap();
        assert!(!life.request_close(target.clone()));
        let mock_transport: Result<(), &str> = Err("offline");
        life.finish_write(&write, mock_transport.is_ok());
        assert_eq!(life.guard, Some(target.clone()));
        assert!(!life.request_close(target));
        life.cancel_close();
        assert!(life.guard.is_none());
        assert!(!life.request_close(agent("a")));
    }

    #[test]
    fn navigation_keeps_other_targets_drafts_and_reset_is_target_only() {
        let mut life = Lifecycle::default();
        life.set_dirty(agent("a"), true);
        life.set_dirty(agent("b"), true);
        assert!(!life.request_close(agent("a")));
        assert_eq!(life.discard(), Some(agent("a")));
        assert!(life.request_close(agent("a")));
        assert!(!life.request_close(agent("b")));
    }
    #[test]
    fn editor_save_blocks_discard_in_other_configuration_target() {
        let mut life = Lifecycle::default();
        let editor = Target::Skill("shared-skill".into());
        let save = life.begin_write(editor.clone()).unwrap();
        assert!(life.busy(&editor));
        life.set_dirty(Target::Settings, true);
        assert!(!life.request_close(Target::Settings));
        assert_eq!(life.discard(), None);
        life.finish_write(&save, false);
        assert!(!life.busy(&editor));
        assert_eq!(life.discard(), Some(Target::Settings));
    }
}
