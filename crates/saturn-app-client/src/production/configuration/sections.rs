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

    /// The session a section holds is still the current one.
    pub fn live(&self, held: Option<&SectionSession>) -> bool {
        held.is_some_and(|session| self.accepts(session))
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

/// What one section contributes to the shared close guard.
pub struct Section {
    pub targets: Vec<SectionTarget>,
    pub read_targets: Callback<(), Vec<SectionTarget>>,
    /// Discards the draft behind one target; false when it isn't this section's.
    pub on_discard: Callback<String, bool>,
}

/// The newest input, for async work and effects that outlive a render.
pub fn use_latest_input(input: &SectionsInput) -> Signal<SectionsInput> {
    let mut latest = use_signal(|| input.clone());
    if *latest.peek() != *input {
        latest.set(input.clone());
    }
    latest
}

/// A section over `state`, silent unless the session `state` holds is current.
pub fn use_section<S: 'static>(
    mut state: Signal<S>,
    input: Signal<SectionsInput>,
    session: fn(&S) -> Option<&SectionSession>,
    targets: fn(&S) -> Vec<SectionTarget>,
    discard: fn(&mut S, &str) -> bool,
) -> Section {
    let live = move || input.peek().live(session(&state.peek()));
    let shown = session(&state.peek()) == input.peek().session.as_ref();
    Section {
        targets: if shown {
            targets(&state.read())
        } else {
            Vec::new()
        },
        read_targets: use_callback(move |_| {
            if live() {
                targets(&state.peek())
            } else {
                Vec::new()
            }
        }),
        on_discard: use_callback(move |id: String| live() && discard(&mut state.write(), &id)),
    }
}

#[derive(Clone, Default)]
pub struct SectionCoordinator {
    pub readers: Vec<Callback<(), Vec<SectionTarget>>>,
    pub discards: Vec<Callback<String, bool>>,
}

impl SectionCoordinator {
    pub fn new(sections: &[Section]) -> Self {
        Self {
            readers: sections
                .iter()
                .map(|section| section.read_targets)
                .collect(),
            discards: sections.iter().map(|section| section.on_discard).collect(),
        }
    }

    pub fn targets(&self) -> Vec<SectionTarget> {
        self.readers.iter().flat_map(|read| read.call(())).collect()
    }

    pub fn discard(&self, id: &str) -> bool {
        self.discards.iter().any(|discard| discard.call(id.into()))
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
    fn section_reads_and_discards_only_for_the_live_session() {
        type Held = (Option<SectionSession>, bool);
        fn root() -> Element {
            let user = |id: &str| SectionSession {
                user_id: id.into(),
                epoch: 1,
            };
            let mut current = use_signal(|| true);
            let mut state = use_signal(|| (Some(user("alice")), true));
            let input = use_signal(|| SectionsInput {
                session: Some(user("alice")),
                active: None,
                is_current: Callback::new(move |_| *current.peek()),
            });
            // Hooks can't run in a loop: one section per held session.
            let mut foreign = use_signal(|| (Some(user("bob")), true));
            let section = |state| {
                use_section(
                    state,
                    input,
                    |held: &Held| held.0.as_ref(),
                    |held| {
                        vec![SectionTarget {
                            id: "cap".into(),
                            dirty: held.1,
                            ..Default::default()
                        }]
                    },
                    |held, id| id == "cap" && std::mem::take(&mut held.1),
                )
            };
            let (own, other) = (section(state), section(foreign));
            let rendered = |section: &Section| section.targets.len();
            assert_eq!((rendered(&own), rendered(&other)), (1, 0));

            let other = SectionCoordinator::new(&[other]);
            assert!(other.targets().is_empty());
            assert!(!other.discard("cap"));
            assert!(foreign.write().1);

            let own = SectionCoordinator::new(&[own]);
            current.set(false);
            assert!(own.targets().is_empty());
            assert!(!own.discard("cap"));
            assert!(state.write().1);

            current.set(true);
            assert_eq!(own.targets().len(), 1);
            assert!(!own.discard("another"));
            assert!(own.discard("cap"));
            assert!(!own.targets()[0].dirty);
            rsx! {}
        }
        crate::helpers::testing::check_component(root);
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
                discards: vec![Callback::new(move |_| !*pending.peek())],
            };
            assert!(!coordinator.targets()[0].blocks_close());
            pending.set(true);
            assert!(coordinator.targets()[0].blocks_close());
            assert!(!coordinator.discard("cap"));
            pending.set(false);
            assert!(coordinator.discard("cap"));
            rsx! {}
        }
        crate::helpers::testing::check_component(root);
    }
}
