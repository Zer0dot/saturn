//! Pure request/race bookkeeping. This is not an agent/selection/callback store.
use std::collections::{HashMap, HashSet};
use std::future::Future;

/// No await is allowed between this first-poll check and creating/polling the
/// actual mutation. Creating this future itself never admits a request.
pub async fn guarded_dispatch<T, F: Future<Output = T>>(
    current: impl FnOnce() -> bool,
    mutation: impl FnOnce() -> F,
) -> Option<T> {
    if !current() {
        return None;
    }
    Some(mutation().await)
}

pub struct DispatchContext<'a> {
    pub user: Option<&'a str>,
    pub selected: Option<&'a str>,
    pub alive: bool,
    pub supported: bool,
    pub connected: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Stop,
    Retry,
    Duplicate,
}
impl Action {
    pub fn requires_confirmation(self) -> bool {
        self == Self::Stop
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ticket {
    pub serial: u64,
    pub session: u64,
    pub user_id: String,
    pub agent_id: String,
    pub action: Action,
    pub selection_revision: u64,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Requests {
    pub user_id: Option<String>,
    pub session: u64,
    pub selection_revision: u64,
    pub observed_selection: Option<String>,
    serial: u64,
    pub pending: HashMap<String, Ticket>,
    pub favorites: HashSet<String>,
    pub notice: Option<String>,
    pub error: Option<(String, String)>,
}
impl Requests {
    /// Logout/relogin, including A→B→A, invalidates every previous completion.
    pub fn observe(&mut self, user: Option<&str>, selected: Option<&str>) {
        if self.user_id.as_deref() != user {
            let session = self.session.wrapping_add(1);
            let serial = self.serial;
            *self = Self {
                session,
                serial,
                user_id: user.map(str::to_owned),
                ..Self::default()
            };
        }
        if self.observed_selection.as_deref() != selected {
            self.selection_revision = self.selection_revision.wrapping_add(1);
            self.observed_selection = selected.map(str::to_owned);
            self.error = None;
        }
    }
    pub fn begin(&mut self, user: &str, agent: &str, action: Action) -> Option<Ticket> {
        if self.user_id.as_deref() != Some(user) || self.pending.contains_key(agent) {
            return None;
        }
        self.serial = self.serial.wrapping_add(1);
        let ticket = Ticket {
            serial: self.serial,
            session: self.session,
            user_id: user.into(),
            agent_id: agent.into(),
            action,
            selection_revision: self.selection_revision,
        };
        self.pending.insert(agent.into(), ticket.clone());
        self.error = None;
        self.notice = Some(
            match action {
                Action::Stop => "Stopping current turn…",
                Action::Retry => "Retrying agent…",
                Action::Duplicate => "Duplicating agent…",
            }
            .into(),
        );
        Some(ticket)
    }
    pub fn can_dispatch(&self, ticket: &Ticket, context: DispatchContext<'_>) -> bool {
        context.alive
            && context.supported
            && context.connected
            && self.is_current(ticket, context.user)
            && self.may_navigate(ticket, context.user, context.selected)
    }
    pub fn is_current(&self, ticket: &Ticket, current_user: Option<&str>) -> bool {
        self.user_id.as_deref() == current_user
            && current_user == Some(ticket.user_id.as_str())
            && self.session == ticket.session
            && self.pending.get(&ticket.agent_id) == Some(ticket)
    }
    pub fn finish(&mut self, ticket: &Ticket, current_user: Option<&str>) -> bool {
        if !self.is_current(ticket, current_user) {
            return false;
        }
        self.pending.remove(&ticket.agent_id);
        true
    }
    pub fn may_navigate(
        &self,
        ticket: &Ticket,
        user: Option<&str>,
        selected: Option<&str>,
    ) -> bool {
        user == Some(ticket.user_id.as_str())
            && self.session == ticket.session
            && self.selection_revision == ticket.selection_revision
            && selected == Some(ticket.agent_id.as_str())
    }
}

pub(super) fn record_recent(recent: &mut Vec<String>, id: &str) {
    recent.retain(|held| held != id);
    recent.insert(0, id.to_owned());
    recent.truncate(5);
}

#[cfg(test)]
mod tests {
    #[test]
    fn retry_does_not_require_stop_consent() {
        assert!(super::Action::Stop.requires_confirmation());
        assert!(!super::Action::Retry.requires_confirmation());
        assert!(!super::Action::Duplicate.requires_confirmation());
    }

    use super::*;
    fn active() -> Requests {
        let mut r = Requests::default();
        r.observe(Some("u"), Some("a"));
        r
    }
    #[test]
    fn current_agent_activation_is_unique_mru_and_caps_at_five() {
        let mut recent = Vec::new();
        for id in ["a", "b", "c", "d", "e", "f", "f", "c"] {
            record_recent(&mut recent, id);
        }
        assert_eq!(recent, ["c", "f", "e", "d", "b"]);
    }
    #[test]
    fn one_pending_per_agent_and_duplicate_event_does_not_repeat_post() {
        let mut r = active();
        let t = r.begin("u", "a", Action::Stop).unwrap();
        assert!(r.begin("u", "a", Action::Stop).is_none());
        assert!(r.finish(&t, Some("u")));
        assert!(!r.finish(&t, Some("u")));
        assert!(r.begin("u", "a", Action::Retry).is_some());
    }
    #[test]
    fn logout_relogin_same_user_cannot_accept_old_response() {
        let mut r = active();
        let t = r.begin("u", "a", Action::Duplicate).unwrap();
        r.favorites.insert("a".into());
        r.observe(None, None);
        r.observe(Some("u"), Some("a"));
        assert!(!r.finish(&t, Some("u")));
        assert!(r.favorites.is_empty());
    }
    #[test]
    fn new_user_never_receives_old_result_or_favorites() {
        let mut r = active();
        let t = r.begin("u", "a", Action::Retry).unwrap();
        r.observe(Some("v"), Some("a"));
        assert!(!r.finish(&t, Some("v")));
    }
    #[test]
    fn away_and_back_does_not_allow_late_duplicate_focus_theft() {
        let mut r = active();
        let t = r.begin("u", "a", Action::Duplicate).unwrap();
        assert!(r.may_navigate(&t, Some("u"), Some("a")));
        r.observe(Some("u"), Some("b"));
        r.observe(Some("u"), Some("a"));
        assert!(r.finish(&t, Some("u")));
        assert!(!r.may_navigate(&t, Some("u"), Some("a")));
    }
    #[test]
    fn finish_with_unobserved_session_change_still_rejects() {
        let mut r = active();
        let t = r.begin("u", "a", Action::Stop).unwrap();
        assert!(!r.finish(&t, None));
        assert!(!r.finish(&t, Some("v")));
    }
    // The production helper is deliberately left UNPOLLED, then its live inputs
    // change. This proves no mutation starts, not merely that its result is ignored.
    #[test]
    fn queued_first_poll_invalidation_sends_zero_network_mutations() {
        use std::{
            cell::{Cell, RefCell},
            rc::Rc,
            task::{Context, Poll, Waker},
        };
        #[derive(Clone, Copy, Debug)]
        enum Invalidate {
            Auth,
            Session,
            Ticket,
            Selection,
            Capability,
            Connection,
            Unmount,
        }
        for action in [Action::Stop, Action::Retry, Action::Duplicate] {
            for invalidation in [
                Invalidate::Auth,
                Invalidate::Session,
                Invalidate::Ticket,
                Invalidate::Selection,
                Invalidate::Capability,
                Invalidate::Connection,
                Invalidate::Unmount,
            ] {
                let mut requests = active();
                let ticket = requests.begin("u", "a", action).unwrap();
                let local = Rc::new(RefCell::new(requests));
                let alive = Cell::new(true);
                let supported = Cell::new(true);
                let connected = Cell::new(true);
                let user = RefCell::new(Some("u".to_owned()));
                let selected = RefCell::new(Some("a".to_owned()));
                let network_mutations = Cell::new(0);
                let queued = guarded_dispatch(
                    || {
                        local.borrow().can_dispatch(
                            &ticket,
                            DispatchContext {
                                user: user.borrow().as_deref(),
                                selected: selected.borrow().as_deref(),
                                alive: alive.get(),
                                supported: supported.get(),
                                connected: connected.get(),
                            },
                        )
                    },
                    || async {
                        network_mutations.set(network_mutations.get() + 1);
                    },
                );
                match invalidation {
                    Invalidate::Auth => *user.borrow_mut() = None,
                    Invalidate::Session => {
                        local.borrow_mut().observe(None, None);
                        local.borrow_mut().observe(Some("u"), Some("a"));
                    }
                    Invalidate::Ticket => {
                        local.borrow_mut().pending.remove("a");
                    }
                    Invalidate::Selection => *selected.borrow_mut() = Some("b".into()),
                    Invalidate::Capability => supported.set(false),
                    Invalidate::Connection => connected.set(false),
                    Invalidate::Unmount => alive.set(false),
                }
                let waker = Waker::noop();
                let mut context = Context::from_waker(waker);
                assert!(
                    matches!(
                        std::pin::pin!(queued).as_mut().poll(&mut context),
                        Poll::Ready(None)
                    ),
                    "{action:?}/{invalidation:?}"
                );
                assert_eq!(network_mutations.get(), 0, "{action:?}/{invalidation:?}");
            }
        }
    }
    #[test]
    fn valid_first_poll_dispatches_once_for_each_supported_action() {
        use std::{
            cell::Cell,
            task::{Context, Poll, Waker},
        };
        for action in [Action::Stop, Action::Retry, Action::Duplicate] {
            let mut local = active();
            let ticket = local.begin("u", "a", action).unwrap();
            let network_mutations = Cell::new(0);
            let queued = guarded_dispatch(
                || {
                    local.can_dispatch(
                        &ticket,
                        DispatchContext {
                            user: Some("u"),
                            selected: Some("a"),
                            alive: true,
                            supported: true,
                            connected: true,
                        },
                    )
                },
                || async {
                    network_mutations.set(network_mutations.get() + 1);
                },
            );
            let waker = Waker::noop();
            let mut context = Context::from_waker(waker);
            assert!(matches!(
                std::pin::pin!(queued).as_mut().poll(&mut context),
                Poll::Ready(Some(()))
            ));
            assert_eq!(network_mutations.get(), 1);
        }
    }
}
