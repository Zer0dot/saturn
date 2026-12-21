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
    /// Category shown in Settings; `None` while Settings is closed.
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
    fn close_and_discard_depend_only_on_the_target_itself() {
        let base = SectionTarget::default;
        let error = Some("failed".to_string());
        for (case, target, blocks, discardable) in [
            (
                "pending untouched",
                SectionTarget {
                    pending: true,
                    ..base()
                },
                true,
                false,
            ),
            (
                "failed unknown outcome",
                SectionTarget {
                    needs_guard: true,
                    error: error.clone(),
                    ..base()
                },
                true,
                true,
            ),
            (
                "load error alone",
                SectionTarget { error, ..base() },
                false,
                true,
            ),
            (
                "dirty",
                SectionTarget {
                    dirty: true,
                    ..base()
                },
                true,
                true,
            ),
        ] {
            assert_eq!(target.blocks_close(), blocks, "{case}");
            assert_eq!(target.can_discard(), discardable, "{case}");
        }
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
