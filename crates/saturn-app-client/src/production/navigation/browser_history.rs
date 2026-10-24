//! Entry identity survives rejected pops; selection remains the conversation owner's.
use super::routes::Route;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Entry {
    pub index: i32,
    pub route: Route,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Change {
    None,
    Go(i32),
    Push(Entry),
    Replace(Entry),
    Request(Entry),
}

pub(super) struct Entries {
    accepted: Entry,
    restoring: bool,
    replay: Option<Entry>,
    rejected: Vec<Entry>,
}

impl Entries {
    pub fn new(accepted: Entry) -> Self {
        Self {
            accepted,
            restoring: false,
            replay: None,
            rejected: Vec::new(),
        }
    }

    pub fn pop(&mut self, target: Entry) -> Change {
        if self.restoring {
            if target == self.accepted {
                self.restoring = false;
                return Change::None;
            }
            return Change::Go(self.accepted.index - target.index);
        }
        if self.replay.as_ref() == Some(&target) {
            self.accepted = target;
            self.replay = None;
            self.rejected.clear();
            return Change::None;
        }
        self.replay = None;
        if target == self.accepted {
            Change::None
        } else {
            Change::Request(target)
        }
    }

    pub fn decide(&mut self, target: Entry, admitted: bool) -> Change {
        if admitted {
            self.accepted = target;
            self.rejected.clear();
            Change::None
        } else {
            self.rejected.retain(|entry| entry.index != target.index);
            self.rejected.push(target.clone());
            if self.rejected.len() > 32 {
                self.rejected.remove(0);
            }
            self.restoring = true;
            Change::Go(self.accepted.index - target.index)
        }
    }

    pub fn project(&mut self, route: Route, replace: bool) -> Change {
        if self.restoring || self.replay.is_some() {
            return Change::None;
        }
        if route == self.accepted.route {
            return if replace {
                Change::Replace(self.accepted.clone())
            } else {
                Change::None
            };
        }
        if let Some(target) = self
            .rejected
            .iter()
            .rev()
            .find(|entry| entry.route == route)
            .cloned()
        {
            let delta = target.index - self.accepted.index;
            self.replay = Some(target);
            return Change::Go(delta);
        }
        self.rejected.clear();
        self.accepted = Entry {
            index: self.accepted.index + i32::from(!replace),
            route,
        };
        if replace {
            Change::Replace(self.accepted.clone())
        } else {
            Change::Push(self.accepted.clone())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn entry(index: i32, id: &str) -> Entry {
        Entry {
            index,
            route: Route::Chat(id.into()),
        }
    }
    #[test]
    fn keep_then_retry_discard_preserves_back_and_forward_entries() {
        let (a, b) = (entry(3, "a"), entry(4, "b"));
        let mut history = Entries::new(b.clone());
        for _ in 0..3 {
            assert_eq!(history.pop(a.clone()), Change::Request(a.clone()));
            assert_eq!(history.decide(a.clone(), false), Change::Go(1));
            assert_eq!(history.project(b.route.clone(), false), Change::None);
            assert_eq!(history.pop(b.clone()), Change::None);
        }
        assert_eq!(history.project(a.route.clone(), false), Change::Go(-1));
        assert_eq!(history.pop(a.clone()), Change::None);
        assert_eq!(history.pop(b.clone()), Change::Request(b.clone()));
        assert_eq!(history.decide(b.clone(), true), Change::None);
        assert_eq!(history.pop(a.clone()), Change::Request(a));
    }
    #[test]
    fn rapid_pop_during_rollback_never_rewrites_or_swallows_the_next_real_pop() {
        let (a, b, c) = (entry(2, "a"), entry(3, "b"), entry(4, "c"));
        let mut history = Entries::new(c.clone());
        assert_eq!(history.pop(b.clone()), Change::Request(b.clone()));
        assert_eq!(history.decide(b, false), Change::Go(1));
        assert_eq!(history.pop(a.clone()), Change::Go(2));
        assert_eq!(history.pop(c.clone()), Change::None);
        assert_eq!(history.pop(a.clone()), Change::Request(a.clone()));
        assert_eq!(history.decide(a.clone(), false), Change::Go(2));
        assert_eq!(history.pop(c), Change::None);
        assert_eq!(history.project(a.route.clone(), false), Change::Go(-2));
        assert_eq!(history.pop(a), Change::None);
    }
    #[test]
    fn deferred_selection_waits_for_restore_and_normal_selection_still_pushes() {
        let (a, b, c) = (entry(1, "a"), entry(2, "b"), entry(3, "c"));
        let mut history = Entries::new(b.clone());
        history.decide(a.clone(), false);
        assert_eq!(history.project(a.route.clone(), false), Change::None);
        assert_eq!(history.pop(b), Change::None);
        assert_eq!(history.project(a.route.clone(), false), Change::Go(-1));
        assert_eq!(history.pop(a), Change::None);
        assert_eq!(
            history.project(c.route.clone(), false),
            Change::Push(entry(2, "c"))
        );
    }
}
