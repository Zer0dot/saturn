use dioxus::prelude::*;
use saturn_app_client::surfaces::settings::Category;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SectionSession {
    pub user_id: String,
    pub epoch: u64,
}

#[derive(Clone, PartialEq)]
pub struct SectionsInput {
    pub session: Option<SectionSession>,
    pub active: Option<Category>,
    pub is_current: Callback<SectionSession, bool>,
}

impl SectionsInput {
    pub fn accepts(&self, expected: &SectionSession) -> bool {
        self.session.as_ref() == Some(expected) && self.is_current.call(expected.clone())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SectionTarget {
    pub id: String,
    pub label: String,
    pub dirty: bool,
    pub pending: bool,
    pub needs_guard: bool,
    pub error: Option<String>,
}

impl SectionTarget {
    pub fn blocks_close(&self) -> bool {
        self.dirty || self.pending || self.needs_guard
    }

    pub fn can_discard(&self) -> bool {
        !self.pending
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SectionGuardCommand {
    Discard(String),
}

pub struct SectionsOutput {
    pub models: Element,
    /// Models-wide actions shown beside the category title.
    pub models_actions: Element,
    pub connections: Element,
    pub overlays: Element,
    pub targets: Vec<SectionTarget>,
    pub read_targets: Callback<(), Vec<SectionTarget>>,
    pub on_guard: Callback<SectionGuardCommand, bool>,
}

impl Default for SectionsOutput {
    fn default() -> Self {
        Self {
            models: rsx! {},
            models_actions: rsx! {},
            connections: rsx! {},
            overlays: rsx! {},
            targets: Vec::new(),
            read_targets: Callback::new(|_| Vec::new()),
            on_guard: Callback::new(|_| false),
        }
    }
}

#[derive(Clone, Default)]
pub struct SectionCoordinator {
    pub readers: Vec<Callback<(), Vec<SectionTarget>>>,
    pub guards: Vec<Callback<SectionGuardCommand, bool>>,
}

impl SectionCoordinator {
    pub fn targets(&self) -> Vec<SectionTarget> {
        self.readers.iter().flat_map(|read| read.call(())).collect()
    }

    pub fn command(&self, command: SectionGuardCommand) -> bool {
        self.guards.iter().any(|guard| guard.call(command.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_untouched_target_cannot_close_or_discard() {
        let target = SectionTarget {
            pending: true,
            ..Default::default()
        };
        assert!(target.blocks_close());
        assert!(!target.can_discard());
    }

    #[test]
    fn failed_unknown_outcome_stays_guarded_without_dirty_input() {
        let target = SectionTarget {
            needs_guard: true,
            error: Some("Canonical refresh failed".into()),
            ..Default::default()
        };
        assert!(target.blocks_close());
        assert!(target.can_discard());
    }

    #[test]
    fn load_error_alone_does_not_invent_unapplied_changes() {
        let target = SectionTarget {
            error: Some("Could not load".into()),
            ..Default::default()
        };
        assert!(!target.blocks_close());
        assert!(target.can_discard());
    }

    #[test]
    fn discardability_is_target_local_not_error_or_sibling_dependent() {
        let targets = [
            SectionTarget {
                id: "provider:one".into(),
                dirty: true,
                ..Default::default()
            },
            SectionTarget {
                id: "github:pat".into(),
                pending: true,
                ..Default::default()
            },
        ];
        assert!(targets.iter().all(SectionTarget::blocks_close));
        assert!(targets[0].can_discard());
        assert!(!targets[1].can_discard());
    }
    #[test]
    fn coordinator_rechecks_live_pending_and_requires_discard_acknowledgement() {
        fn root() -> Element {
            let mut pending = use_signal(|| false);
            let coordinator = SectionCoordinator {
                readers: vec![Callback::new(move |_| {
                    vec![SectionTarget {
                        id: "cap".into(),
                        pending: *pending.peek(),
                        ..Default::default()
                    }]
                })],
                guards: vec![Callback::new(move |_| !*pending.peek())],
            };
            assert!(!coordinator.targets()[0].blocks_close());
            pending.set(true);
            assert!(coordinator.targets()[0].blocks_close());
            assert!(!coordinator.command(SectionGuardCommand::Discard("cap".into())));
            pending.set(false);
            assert!(coordinator.command(SectionGuardCommand::Discard("cap".into())));
            rsx! {}
        }
        VirtualDom::new(root).rebuild_in_place();
    }
}
